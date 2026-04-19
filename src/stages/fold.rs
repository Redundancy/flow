use std::sync::{Arc, Mutex};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::collections::hash_map::DefaultHasher;
use crossbeam_channel::{Receiver, Sender};
use vrl::value::{Value, Secrets};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TimeZone, TargetValueRef};
use std::collections::BTreeMap;
use bytes::Bytes;
use crate::event::{Event, EventData};

/// The fold stage computes a grouping key from the incoming event using `by_programs`,
/// and then aggregates the event into a state map using `code_program`.
/// It is heavily parallelized using Rayon and a sharded hash map.
pub fn fold_stage(
    rx: Receiver<Event>,
    tx: Sender<Event>,
    by_programs: Vec<Arc<Program>>,
    code_program: Arc<Program>,
) {
    const SHARDS: usize = 32;
    // We use a sharded Mutex design to prevent lock contention across Rayon threads.
    // Each shard contains a HashMap mapping a grouped key `Vec<Value>` to its aggregated state `Value`.
    let shards: Arc<Vec<Mutex<HashMap<Vec<Value>, Value>>>> = Arc::new((0..SHARDS)
        .map(|_| Mutex::new(HashMap::new()))
        .collect());

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let by_programs = by_programs.clone();
            let code_program = code_program.clone();
            let shards = shards.clone();
            
            s.spawn(move || {
                let mut by_runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let mut code_runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                
                for event in rx {
                    let mut event_value = match &event.data {
                        EventData::Raw { payload, range } => {
                            let slice = &payload.as_slice()[range.clone()];
                            let mut obj = BTreeMap::new();
                            obj.insert("line".into(), Value::Bytes(Bytes::copy_from_slice(slice)));
                            obj.insert("path".into(), Value::Bytes(Bytes::from(event.meta.path.to_string_lossy().into_owned())));
                            obj.insert("size".into(), Value::Integer(event.meta.size as i64));
                            obj.insert("line_number".into(), Value::Integer(event.line_number as i64));
                            Value::Object(obj)
                        },
                        EventData::Structured(val) => val.clone(),
                    };

                    // 1. Evaluate the `by` grouping key
                    let mut by_key = Vec::with_capacity(by_programs.len());
                    
                    for by_prog in &by_programs {
                        by_runtime.clear();
                        let mut metadata = Value::Object(BTreeMap::new());
                        let mut secrets = Secrets::new();
                        
                        let mut target = TargetValueRef {
                            value: &mut event_value,
                            metadata: &mut metadata,
                            secrets: &mut secrets,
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

                    // 3. Lock the specific shard and update the state
                    let mut shard = shards[shard_idx].lock().unwrap();
                    let state_val = shard.entry(by_key).or_insert_with(|| Value::Object(BTreeMap::new()));

                    let mut secrets = Secrets::new();
                    
                    // For the aggregation code:
                    // `target` (.) is the state to be mutated.
                    // `metadata` (%) is the incoming event payload providing the data.
                    let mut target = TargetValueRef {
                        value: state_val,
                        metadata: &mut event_value,
                        secrets: &mut secrets,
                    };

                    code_runtime.clear();
                    if let Err(e) = code_runtime.resolve(&mut target, &code_program, &tz) {
                        eprintln!("VRL Fold Error on file {:?}: {}", event.meta.path, e);
                    }
                }
            });
        }
    });

    // 4. After the input stream is fully consumed, emit all accumulated states downstream.
    let shards_owned = Arc::try_unwrap(shards).expect("Shards still referenced");
    for shard in shards_owned {
        let map = shard.into_inner().unwrap();
        for (key, state_val) in map {
            let dummy_meta = Arc::new(crate::event::FileMetadata {
                path: std::path::PathBuf::from("aggregation"),
                size: 0,
            });
            
            let mut final_obj = BTreeMap::new();
            final_obj.insert("_key".into(), Value::Array(key));
            final_obj.insert("state".into(), state_val);
            
            let ev = Event {
                meta: dummy_meta,
                line_number: 0,
                data: EventData::Structured(Value::Object(final_obj)),
            };
            
            let _ = tx.send(ev);
        }
    }
}
