use std::sync::Arc;
use std::time::Instant;
use std::collections::BTreeMap;
use crossbeam_channel::{Receiver, Sender};
use vrl::value::{Value, Secrets};
use vrl::compiler::runtime::Runtime;
use vrl::compiler::{Program, TimeZone, TargetValueRef};

use crate::event::{Chunk, Event, EventData};
use crate::stats::StageStats;

/// Barrier stage: buffer every event with a pre-extracted integer sort
/// key, then sort at input close and emit.
///
/// `limit` truncates after the sort; it is intentionally a post-sort
/// truncate rather than a bounded heap in this first cut — sort inputs
/// are typically small (fold output: one event per group), and keeping
/// the code simple is worth more than the memory win that a heap would
/// give on a hypothetical N-million-row sort. If that shows up on a
/// real workload we can switch to a bounded BinaryHeap.
pub fn sort_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    key_program: Arc<Program>,
    desc: bool,
    limit: Option<usize>,
    stats: Arc<StageStats>,
) {
    let mut runtime = Runtime::new(vrl::compiler::state::RuntimeState::default());
    let tz = TimeZone::default();
    // Pre-populated `%` metadata: scratch updated in place per event.
    let mut meta = {
        let mut obj = BTreeMap::new();
        obj.insert("path".into(), Value::Null);
        obj.insert("size".into(), Value::Null);
        obj.insert("line_number".into(), Value::Null);
        Value::Object(obj)
    };
    let mut secrets = Secrets::new();

    let mut buffer: Vec<(i64, Event)> = Vec::new();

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
                let key = extract_key(&event, &mut runtime, &tz, &mut meta, &mut secrets, &key_program);
                buffer.push((key, event));
            }
        });
    }

    stats.time_work(|| {
        if desc {
            buffer.sort_by(|a, b| b.0.cmp(&a.0));
        } else {
            buffer.sort_by(|a, b| a.0.cmp(&b.0));
        }
        if let Some(k) = limit {
            buffer.truncate(k);
        }
    });

    if !buffer.is_empty() {
        let out: Chunk = buffer.into_iter().map(|(_, e)| e).collect();
        let n = out.len() as u64;
        let t_send = Instant::now();
        let _ = tx.send(out);
        stats.add_send_wait(t_send.elapsed());
        stats.add_out(n);
    }
}

/// Resolve the user's `by` expression to an i64. Unextractable keys
/// (missing field, wrong type) collapse to 0 — the event still appears
/// in the output, just ordered with the zeroes.
fn extract_key(
    event: &Event,
    runtime: &mut Runtime,
    tz: &TimeZone,
    meta: &mut Value,
    secrets: &mut Secrets,
    program: &Program,
) -> i64 {
    // `.` = event body; file-level facts live on `%` (updated below).
    let mut event_value = match &event.data {
        EventData::Raw(line) => Value::Bytes(line.clone()),
        EventData::Structured(val) => val.clone(),
    };
    if let Value::Object(obj) = meta {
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
    let mut target = TargetValueRef {
        value: &mut event_value,
        metadata: meta,
        secrets,
    };
    runtime.clear();
    match runtime.resolve(&mut target, program, tz) {
        Ok(Value::Integer(n)) => n,
        Ok(Value::Float(f)) => f.into_inner() as i64,
        _ => 0,
    }
}
