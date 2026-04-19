use std::sync::Arc;
use std::collections::BTreeMap;
use crossbeam_channel::{Receiver, Sender};
use vrl::value::{Value, Secrets};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TimeZone, TargetValueRef};
use bytes::Bytes;
use crate::event::{Event, EventData};

/// The map stage executes a compiled VRL program against each event, transforming its payload.
pub fn map_stage(rx: Receiver<Event>, tx: Sender<Event>, program: Arc<Program>) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let program = program.clone();
            
            s.spawn(move || {
                let mut runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                
                for mut event in rx {
                    let mut event_value = match event.data {
                        EventData::Raw { ref payload, ref range } => {
                            let slice = &payload.as_slice()[range.clone()];
                            let mut obj = BTreeMap::new();
                            obj.insert("line".into(), Value::Bytes(Bytes::copy_from_slice(slice)));
                            obj.insert("path".into(), Value::Bytes(Bytes::from(event.meta.path.to_string_lossy().into_owned())));
                            obj.insert("size".into(), Value::Integer(event.meta.size as i64));
                            obj.insert("line_number".into(), Value::Integer(event.line_number as i64));
                            Value::Object(obj)
                        },
                        EventData::Structured(val) => val,
                    };

                    let mut metadata = Value::Object(BTreeMap::new());
                    let mut secrets = Secrets::new();
                    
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
                        let _ = tx.send(event);
                    }
                }
            });
        }
    });
}

/// The filter stage evaluates a VRL expression and drops the event if it evaluates to false.
pub fn filter_stage(rx: Receiver<Event>, tx: Sender<Event>, program: Arc<Program>) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let program = program.clone();
            
            s.spawn(move || {
                let mut runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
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

                    let mut metadata = Value::Object(BTreeMap::new());
                    let mut secrets = Secrets::new();
                    
                    let mut target = TargetValueRef {
                        value: &mut event_value,
                        metadata: &mut metadata,
                        secrets: &mut secrets,
                    };

                    runtime.clear();
                    let success = match runtime.resolve(&mut target, &program, &tz) {
                        Ok(res) => {
                            if let Value::Boolean(true) = res {
                                true
                            } else {
                                false
                            }
                        }
                        Err(e) => {
                            eprintln!("VRL Filter Error on file {:?}: {}", event.meta.path, e);
                            false
                        }
                    };

                    if success {
                        let _ = tx.send(event);
                    }
                }
            });
        }
    });
}
