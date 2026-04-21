use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use std::collections::BTreeMap;
use crossbeam_channel::{Receiver, Sender};
use memchr::memmem::Finder;
use vrl::value::{Value, Secrets};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TimeZone, TargetValueRef};

use crate::event::{Chunk, Event, EventData};
use crate::stats::StageStats;
use crate::stages::timewindow::{Comparison, Extractor};

/// A single pure-function operation in a fused chain. Each variant owns the
/// runtime objects it needs plus a `StageStats` so the fused stage can still
/// report per-operation diagnostics even though everything runs in one
/// worker loop.
pub enum PureOp {
    Search {
        finder: Arc<Finder<'static>>,
        stats: Arc<StageStats>,
    },
    Filter {
        program: Arc<Program>,
        stats: Arc<StageStats>,
    },
    Map {
        program: Arc<Program>,
        stats: Arc<StageStats>,
    },
    TimeWindow {
        extractor: Arc<Extractor>,
        bound: i64,
        cmp: Comparison,
        stats: Arc<StageStats>,
    },
}

impl PureOp {
    fn stats(&self) -> &Arc<StageStats> {
        match self {
            PureOp::Search { stats, .. }
            | PureOp::Filter { stats, .. }
            | PureOp::Map { stats, .. }
            | PureOp::TimeWindow { stats, .. } => stats,
        }
    }
}

/// Worker-local state shared across every op in the chain. `runtime`,
/// `metadata`, and `secrets` would otherwise be per-stage allocations —
/// collapsing them into one per worker is a meaningful chunk of the win
/// fusion delivers. `metadata` is pre-populated with the three file-level
/// keys so per-event updates are in-place value swaps with no allocation.
struct WorkerScratch {
    runtime: Runtime,
    tz: TimeZone,
    metadata: Value,
    secrets: Secrets,
}

impl WorkerScratch {
    fn new() -> Self {
        let mut meta_obj = BTreeMap::new();
        meta_obj.insert("path".into(), Value::Null);
        meta_obj.insert("size".into(), Value::Null);
        meta_obj.insert("line_number".into(), Value::Null);
        Self {
            runtime: Runtime::new(vrl::compiler::state::RuntimeState::default()),
            tz: TimeZone::default(),
            metadata: Value::Object(meta_obj),
            secrets: Secrets::new(),
        }
    }

    /// Update `%path`, `%size`, `%line_number` in place for this event.
    /// Called before each VRL resolve; overwrites the existing slot
    /// values without touching the map's allocation.
    fn refresh_metadata(&mut self, event: &Event) {
        if let Value::Object(obj) = &mut self.metadata {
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
}

/// Fused stage: a shared worker pool drains chunks, applies each op in
/// sequence to the events in place, then forwards the survivors. Only the
/// first op sees a real `recv_wait` and only the last op sees a real
/// `send_wait`; intermediate ops report only work time and event counts.
pub fn fused_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    ops: Arc<Vec<PureOp>>,
    in_flight: Arc<AtomicUsize>,
) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let ops = ops.clone();
            let in_flight = in_flight.clone();

            s.spawn(move || {
                let mut scratch = WorkerScratch::new();
                let first_stats = ops.first().unwrap().stats().clone();
                let last_stats = ops.last().unwrap().stats().clone();

                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    first_stats.add_recv_wait(t_recv.elapsed());

                    let mut events = chunk;
                    for op in ops.iter() {
                        op.stats().add_in(events.len() as u64);
                        op.stats().time_work(|| apply_op(op, &mut events, &mut scratch));
                        op.stats().add_out(events.len() as u64);
                        if events.is_empty() {
                            // No need to run remaining ops on an empty chunk.
                            break;
                        }
                    }

                    if !events.is_empty() {
                        let t_send = Instant::now();
                        if tx.send(events).is_err() {
                            break;
                        }
                        last_stats.add_send_wait(t_send.elapsed());
                    } else {
                        // Every event in this chunk was filtered out.
                        // We don't forward the empty chunk — but we
                        // still account for the chunk's disappearance
                        // so the discover-mode monitor's in-flight
                        // counter stays accurate. Symmetric with the
                        // per-chunk +1 read_lines does on emit and the
                        // -1 discover does on receive: one unit of
                        // potential-discover-work is retired here.
                        in_flight.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            });
        }
    });
}

/// Apply one op to the event list in place. Filters use `retain`; map
/// rewrites via `retain_mut` (dropping events that VRL maps to `null`).
fn apply_op(op: &PureOp, events: &mut Vec<Event>, scratch: &mut WorkerScratch) {
    match op {
        PureOp::Search { finder, .. } => {
            events.retain(|e| match &e.data {
                EventData::Raw(line) => finder.find(line).is_some(),
                EventData::Structured(_) => false,
            });
        }
        PureOp::TimeWindow { extractor, bound, cmp, .. } => {
            let bound = *bound;
            let cmp = *cmp;
            events.retain(|e| match &e.data {
                EventData::Raw(line) => match extractor.extract(line) {
                    Some(ts) => match cmp {
                        Comparison::AtOrAfter => ts >= bound,
                        Comparison::AtOrBefore => ts <= bound,
                    },
                    None => false,
                },
                EventData::Structured(_) => true,
            });
        }
        PureOp::Filter { program, .. } => {
            events.retain(|event| {
                scratch.refresh_metadata(event);
                let mut event_value = build_event_value(event);
                let mut target = TargetValueRef {
                    value: &mut event_value,
                    metadata: &mut scratch.metadata,
                    secrets: &mut scratch.secrets,
                };
                scratch.runtime.clear();
                matches!(
                    scratch.runtime.resolve(&mut target, program, &scratch.tz),
                    Ok(Value::Boolean(true))
                )
            });
        }
        PureOp::Map { program, .. } => {
            events.retain_mut(|event| {
                scratch.refresh_metadata(event);
                let mut event_value = build_event_value(event);
                let mut target = TargetValueRef {
                    value: &mut event_value,
                    metadata: &mut scratch.metadata,
                    secrets: &mut scratch.secrets,
                };
                scratch.runtime.clear();
                match scratch.runtime.resolve(&mut target, program, &scratch.tz) {
                    Ok(_) => {
                        // The new event body is the final state of `.`,
                        // not the program's return value. Matches VRL's
                        // convention where `.` is the message.
                        event.data = EventData::Structured(event_value);
                        true
                    }
                    Err(e) => {
                        eprintln!("VRL Map Error on file {:?}: {}", event.meta.path, e);
                        false
                    }
                }
            });
        }
    }
}

/// Build the `.` value VRL sees. Under Vector semantics `.` IS the
/// event body: raw bytes from read_lines, or whatever prior map /
/// parse_json produced. File-level facts live on `%` instead (see
/// `WorkerScratch::refresh_metadata`), so replacing `.` never loses them.
fn build_event_value(event: &Event) -> Value {
    match &event.data {
        EventData::Raw(line) => Value::Bytes(line.clone()),
        EventData::Structured(val) => val.clone(),
    }
}
