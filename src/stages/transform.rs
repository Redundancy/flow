use std::sync::Arc;
use std::collections::BTreeMap;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use vrl::value::{Value, Secrets};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TimeZone, TargetValueRef};
use crate::event::{Chunk, Event, EventData, CHUNK_SIZE};
use crate::stats::StageStats;

/// The map stage executes a compiled VRL program against each event, transforming its payload.
pub fn map_stage(rx: Receiver<Chunk>, tx: Sender<Chunk>, program: Arc<Program>, stats: Arc<StageStats>) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let program = program.clone();
            let stats = stats.clone();

            s.spawn(move || {
                let mut runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                // Scratch buffers reused across every event in every chunk.
                // Before chunking these were constructed per-event.
                let mut metadata = Value::Object(BTreeMap::new());
                let mut secrets = Secrets::new();

                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.add_in(chunk.len() as u64);

                    let mut out: Chunk = Vec::with_capacity(CHUNK_SIZE);
                    stats.time_work(|| {
                        for mut event in chunk {
                            let mut event_value = build_event_value(&event);

                            let mut target = TargetValueRef {
                                value: &mut event_value,
                                metadata: &mut metadata,
                                secrets: &mut secrets,
                            };

                            runtime.clear();
                            let success = match runtime.resolve(&mut target, &program, &tz) {
                                Ok(res) => {
                                    if res == Value::Null {
                                        false
                                    } else {
                                        event_value = res;
                                        true
                                    }
                                }
                                Err(e) => {
                                    eprintln!("VRL Map Error on file {:?}: {}", event.meta.path, e);
                                    false
                                }
                            };

                            if success {
                                event.data = EventData::Structured(event_value);
                                out.push(event);
                            }
                        }
                    });

                    if !out.is_empty() {
                        let emitted = out.len() as u64;
                        let t_send = Instant::now();
                        if tx.send(out).is_err() {
                            break;
                        }
                        stats.add_send_wait(t_send.elapsed());
                        stats.add_out(emitted);
                    }
                }
            });
        }
    });
}

/// The filter stage evaluates a VRL expression and drops the event if it evaluates to false.
pub fn filter_stage(rx: Receiver<Chunk>, tx: Sender<Chunk>, program: Arc<Program>, stats: Arc<StageStats>) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let program = program.clone();
            let stats = stats.clone();

            s.spawn(move || {
                let mut runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                let mut metadata = Value::Object(BTreeMap::new());
                let mut secrets = Secrets::new();

                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.add_in(chunk.len() as u64);

                    let mut out: Chunk = Vec::with_capacity(CHUNK_SIZE);
                    stats.time_work(|| {
                        for event in chunk {
                            let mut event_value = build_event_value(&event);

                            let mut target = TargetValueRef {
                                value: &mut event_value,
                                metadata: &mut metadata,
                                secrets: &mut secrets,
                            };

                            runtime.clear();
                            let keep = match runtime.resolve(&mut target, &program, &tz) {
                                Ok(Value::Boolean(true)) => true,
                                Ok(_) => false,
                                Err(e) => {
                                    eprintln!("VRL Filter Error on file {:?}: {}", event.meta.path, e);
                                    false
                                }
                            };

                            if keep {
                                out.push(event);
                            }
                        }
                    });

                    if !out.is_empty() {
                        let emitted = out.len() as u64;
                        let t_send = Instant::now();
                        if tx.send(out).is_err() {
                            break;
                        }
                        stats.add_send_wait(t_send.elapsed());
                        stats.add_out(emitted);
                    }
                }
            });
        }
    });
}

/// Construct the Value that VRL sees as the event payload — either the parsed
/// line wrapped in its metadata fields, or a previously structured value.
/// Both `.line` and `.path` are zero-copy: the former shares the mmap via a
/// refcounted `Bytes` slice, the latter shares the cached path `Bytes` from
/// the file metadata allocated once at discovery time.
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
