use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use dashmap::DashSet;
use vrl::value::{Secrets, Value};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TargetValueRef, TimeZone};

use crate::event::{Chunk, Event, EventData, FileMetadata};
use crate::stages::monitor::InFlight;
use crate::stats::StageStats;

/// Feedback-loop file discovery. Runs a VRL expression against each event
/// to pull out one or more path strings, then pushes any paths we haven't
/// seen before back to the shared file queue that `read_lines` / `read_file`
/// are consuming from. Events themselves are passed through unchanged so
/// the pipeline can also do other things with them.
///
/// Termination: when this stage's input event channel closes, the function
/// returns and the held `meta_tx` clone drops. Once every producer (the
/// initial glob walker plus every discover stage) drops, the meta channel
/// closes, read stages see EOF, and the pipeline quiesces.
pub fn discover_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    meta_tx: Sender<Arc<FileMetadata>>,
    seen: Arc<DashSet<PathBuf>>,
    in_flight: Arc<InFlight>,
    path_program: Arc<Program>,
    stats: Arc<StageStats>,
) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let meta_tx = meta_tx.clone();
            let seen = seen.clone();
            let in_flight = in_flight.clone();
            let path_program = path_program.clone();
            let stats = stats.clone();

            s.spawn(move || {
                let mut runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
                let tz = TimeZone::default();
                // Pre-populated metadata map — refreshed in place per event.
                let mut meta_scratch = {
                    let mut obj = BTreeMap::new();
                    obj.insert("path".into(), Value::Null);
                    obj.insert("size".into(), Value::Null);
                    obj.insert("line_number".into(), Value::Null);
                    Value::Object(obj)
                };
                let mut secrets = Secrets::new();

                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.add_in(chunk.len() as u64);

                    stats.time_work(|| {
                        for event in &chunk {
                            refresh_metadata(&mut meta_scratch, event);
                            let mut event_value = build_event_value(event);
                            let mut target = TargetValueRef {
                                value: &mut event_value,
                                metadata: &mut meta_scratch,
                                secrets: &mut secrets,
                            };
                            runtime.clear();
                            match runtime.resolve(&mut target, &path_program, &tz) {
                                Ok(Value::Bytes(b)) => {
                                    emit_path(&b, &seen, &in_flight, &meta_tx);
                                }
                                Ok(Value::Array(items)) => {
                                    for item in items {
                                        if let Value::Bytes(b) = item {
                                            emit_path(&b, &seen, &in_flight, &meta_tx);
                                        }
                                    }
                                }
                                Ok(_) => {
                                    // Null / wrong type — silently ignore.
                                }
                                Err(e) => {
                                    eprintln!(
                                        "VRL Discover Error on file {:?}: {}",
                                        event.meta.path, e
                                    );
                                }
                            }
                        }
                    });

                    // Chunk is fully processed — any new-path side effects
                    // have already bumped in_flight via emit_path. Dropping
                    // the chunk's own in_flight contribution here is the
                    // load-bearing decrement that lets the monitor see
                    // quiescence when no more work remains.
                    in_flight.dec();

                    // Pass-through: forward the chunk unchanged.
                    let emitted = chunk.len() as u64;
                    let t_send = Instant::now();
                    if tx.send(chunk).is_err() {
                        break;
                    }
                    stats.add_send_wait(t_send.elapsed());
                    stats.add_out(emitted);
                }
            });
        }
    });
}

/// Insert into the dedup set and, if the path is fresh and actually
/// exists on disk, bump the in-flight counter and send a new
/// `FileMetadata` to the meta channel. The counter is what the
/// discover-mode monitor thread watches for quiescence, so incrementing
/// before sending is load-bearing: it guarantees the monitor sees
/// "work pending" before any downstream stage could observe the file.
fn emit_path(
    bytes: &[u8],
    seen: &DashSet<PathBuf>,
    in_flight: &InFlight,
    meta_tx: &Sender<Arc<FileMetadata>>,
) {
    let Ok(s) = std::str::from_utf8(bytes) else { return };
    // VRL string splitting often leaves a trailing newline on path
    // strings extracted from a line — strip whitespace before we
    // hand the path to the filesystem.
    let s = s.trim();
    if s.is_empty() {
        return;
    }
    let path = PathBuf::from(s);
    if !seen.insert(path.clone()) {
        // Already processed (or being processed) elsewhere.
        return;
    }
    let size = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => m.len(),
        _ => return,
    };
    in_flight.inc();
    let meta = Arc::new(FileMetadata::new(path, size));
    // If the meta channel is closed (pipeline tearing down), the path is
    // dropped — monitor has already decided we're done. Balance the
    // optimistic increment.
    if meta_tx.send(meta).is_err() {
        in_flight.dec();
    }
}

/// `.` = event body (raw bytes or structured value). File-level facts
/// live under `%` and are populated by [`refresh_metadata`].
fn build_event_value(event: &Event) -> Value {
    match &event.data {
        EventData::Raw(line) => Value::Bytes(line.clone()),
        EventData::Structured(val) => val.clone(),
    }
}

/// Overwrite the three pre-existing keys in the scratch metadata map
/// for the current event — no allocation, no key churn.
fn refresh_metadata(metadata: &mut Value, event: &Event) {
    if let Value::Object(obj) = metadata {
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
}

// Exposed so the compiler can resolve a relative path in discover's
// extracted path strings against the caller's CWD if we ever want that
// behaviour. For now unused — paths are taken as-is.
#[allow(dead_code)]
fn _absolutise(_path: &Path) {}
