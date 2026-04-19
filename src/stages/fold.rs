use std::sync::{Arc, Mutex};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::collections::hash_map::DefaultHasher;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use vrl::value::{Value, Secrets};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TimeZone, TargetValueRef};
use std::collections::BTreeMap;
use crate::event::{Chunk, Event, EventData};
use crate::stats::StageStats;

/// The fold stage computes a grouping key from each event (`by_programs`) and
/// accumulates state into a sharded hashmap (`code_program`).
pub fn fold_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    by_programs: Vec<Arc<Program>>,
    code_program: Arc<Program>,
    stats: Arc<StageStats>,
) {
    const SHARDS: usize = 32;
    let shards: Arc<Vec<Mutex<HashMap<Vec<Value>, Value>>>> = Arc::new(
        (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
    );

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let by_programs = by_programs.clone();
            let code_program = code_program.clone();
            let shards = shards.clone();
            let stats = stats.clone();

            s.spawn(move || {
                let mut by_runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let mut code_runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                // Scratch reused across events (and chunks) instead of
                // allocated per-event.
                let mut by_meta = Value::Object(BTreeMap::new());
                let mut by_secrets = Secrets::new();
                let mut code_secrets = Secrets::new();

                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.add_in(chunk.len() as u64);

                    stats.time_work(|| {
                        for event in chunk {
                            let mut event_value = build_event_value(&event);

                            // 1. Evaluate the `by` grouping key
                            let mut by_key = Vec::with_capacity(by_programs.len());
                            for by_prog in &by_programs {
                                by_runtime.clear();
                                let mut target = TargetValueRef {
                                    value: &mut event_value,
                                    metadata: &mut by_meta,
                                    secrets: &mut by_secrets,
                                };
                                match by_runtime.resolve(&mut target, by_prog, &tz) {
                                    Ok(res) => by_key.push(res),
                                    Err(_) => by_key.push(Value::Null),
                                }
                            }

                            // 2. Hash the key to find the shard
                            let mut hasher = DefaultHasher::new();
                            by_key.hash(&mut hasher);
                            let shard_idx = (hasher.finish() as usize) % SHARDS;

                            // 3. Lock the specific shard and update state
                            let mut shard = shards[shard_idx].lock().unwrap();
                            let state_val = shard
                                .entry(by_key)
                                .or_insert_with(|| Value::Object(BTreeMap::new()));

                            // For the aggregation code:
                            // `target` (.) is the state to be mutated.
                            // `metadata` (%) is the incoming event payload providing the data.
                            let mut target = TargetValueRef {
                                value: state_val,
                                metadata: &mut event_value,
                                secrets: &mut code_secrets,
                            };

                            code_runtime.clear();
                            if let Err(e) = code_runtime.resolve(&mut target, &code_program, &tz) {
                                eprintln!("VRL Fold Error on file {:?}: {}", event.meta.path, e);
                            }
                        }
                    });
                }
            });
        }
    });

    // 4. After the input stream is fully consumed, emit all accumulated states
    //    as a single terminal chunk downstream.
    let shards_owned = Arc::try_unwrap(shards).expect("Shards still referenced");
    let mut out: Chunk = Vec::new();
    for shard in shards_owned {
        let map = shard.into_inner().unwrap();
        for (key, state_val) in map {
            let dummy_meta = Arc::new(crate::event::FileMetadata::new(
                std::path::PathBuf::from("aggregation"),
                0,
            ));

            let mut final_obj = BTreeMap::new();
            final_obj.insert("_key".into(), Value::Array(key));
            final_obj.insert("state".into(), state_val);

            out.push(Event {
                meta: dummy_meta,
                line_number: 0,
                data: EventData::Structured(Value::Object(final_obj)),
            });
        }
    }

    if !out.is_empty() {
        let emitted = out.len() as u64;
        let t_send = Instant::now();
        let _ = tx.send(out);
        stats.add_send_wait(t_send.elapsed());
        stats.add_out(emitted);
    }
}

fn build_event_value(event: &Event) -> Value {
    match &event.data {
        EventData::Raw(line) => {
            let mut obj = BTreeMap::new();
            obj.insert("line".into(), Value::Bytes(line.clone()));
            obj.insert("path".into(), Value::Bytes(event.meta.path_bytes.clone()));
            obj.insert("size".into(), Value::Integer(event.meta.size as i64));
            obj.insert("line_number".into(), Value::Integer(event.line_number as i64));
            Value::Object(obj)
        }
        EventData::Structured(val) => val.clone(),
    }
}
