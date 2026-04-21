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
use crate::config;
use crate::event::{Chunk, Event, EventData};
use crate::stats::StageStats;

/// The fold stage computes a grouping key from each event (`by_programs`),
/// creates an initial state on first sighting of that key (`init_program`),
/// and folds each subsequent event into the state (`reduce_program`).
///
/// Concurrency is split two ways:
///   * Multiple worker threads race to consume chunks from the channel.
///   * A sharded map (`config::fold_shards()` mutexes) lets different keys
///     update state without contending. Per chunk we bucket events by
///     shard index up front, then take each shard's lock exactly once —
///     cutting single-shard contention (e.g. `fold by []`) from
///     O(events-per-chunk) to O(1).
pub fn fold_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    by_programs: Vec<Arc<Program>>,
    initial_state: Arc<Value>,
    reduce_program: Arc<Program>,
    stats: Arc<StageStats>,
) {
    let shards_count = config::fold_shards();
    let shards: Arc<Vec<Mutex<HashMap<Vec<Value>, Value>>>> = Arc::new(
        (0..shards_count).map(|_| Mutex::new(HashMap::new())).collect(),
    );

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let by_programs = by_programs.clone();
            let initial_state = initial_state.clone();
            let reduce_program = reduce_program.clone();
            let shards = shards.clone();
            let stats = stats.clone();

            s.spawn(move || {
                let mut by_runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let mut reduce_runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                // `by` sees Vector-style `.` = event body, `%` = file
                // metadata. Pre-populate the metadata map so per-event
                // refreshes are in-place value swaps.
                let mut by_meta = {
                    let mut obj = BTreeMap::new();
                    obj.insert("path".into(), Value::Null);
                    obj.insert("size".into(), Value::Null);
                    obj.insert("line_number".into(), Value::Null);
                    Value::Object(obj)
                };
                let mut by_secrets = Secrets::new();
                let mut reduce_secrets = Secrets::new();

                // Per-chunk per-shard pending-update buckets. `usize` is the
                // index into the event-values vector so the closure in
                // `time_work` can find the precomputed event payload.
                let mut buckets: Vec<Vec<(Vec<Value>, usize)>> =
                    (0..shards_count).map(|_| Vec::new()).collect();

                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.add_in(chunk.len() as u64);

                    stats.time_work(|| {
                        // 1. Build per-event VRL values and bucket by shard.
                        //    No locks held during this pass.
                        let mut event_values: Vec<Value> = Vec::with_capacity(chunk.len());
                        for event in &chunk {
                            // Refresh `%` (file metadata) in place for this event.
                            if let Value::Object(obj) = &mut by_meta {
                                if let Some(v) = obj.get_mut("path") {
                                    *v = Value::Bytes(event.meta.path_bytes.clone());
                                }
                                if let Some(v) = obj.get_mut("size") {
                                    *v = Value::Integer(event.meta.size as i64);
                                }
                                if let Some(v) = obj.get_mut("line_number") {
                                    *v = Value::Integer(event.line_number as i64);
                                }
                            }
                            let mut event_value = build_event_value(event);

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

                            let mut hasher = DefaultHasher::new();
                            by_key.hash(&mut hasher);
                            let shard_idx = (hasher.finish() as usize) % shards_count;

                            let idx = event_values.len();
                            event_values.push(event_value);
                            buckets[shard_idx].push((by_key, idx));
                        }

                        // 2. For each populated shard, lock once and apply
                        //    every pending update.
                        for (shard_idx, entries) in buckets.iter_mut().enumerate() {
                            if entries.is_empty() {
                                continue;
                            }

                            let mut shard = shards[shard_idx].lock().unwrap();
                            for (by_key, event_idx) in entries.drain(..) {
                                // New groups seed from the pre-computed
                                // initial state; cloning the Value is the
                                // same cost as running init once, but done
                                // without touching VRL at runtime.
                                let state_val = shard
                                    .entry(by_key)
                                    .or_insert_with(|| (*initial_state).clone());

                                let mut target = TargetValueRef {
                                    value: state_val,
                                    metadata: &mut event_values[event_idx],
                                    secrets: &mut reduce_secrets,
                                };
                                reduce_runtime.clear();
                                if let Err(e) = reduce_runtime.resolve(&mut target, &reduce_program, &tz) {
                                    eprintln!("VRL Fold Reduce Error: {}", e);
                                }
                            }
                        }
                    });
                }
            });
        }
    });

    // After the input stream is fully consumed, emit all accumulated
    // states as a single terminal chunk downstream.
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

/// `.` = event body; file-level facts live on `%`. For Raw events that's
/// just the line bytes; Structured events are carried through unchanged.
fn build_event_value(event: &Event) -> Value {
    match &event.data {
        EventData::Raw(line) => Value::Bytes(line.clone()),
        EventData::Structured(val) => val.clone(),
    }
}
