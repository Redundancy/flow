use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};

use crate::event::{Chunk, Event, EventData};
use crate::stages::matcher::SearchMatcher;
use crate::stats::StageStats;

/// Grep-style N-lines-before / N-lines-after context around each literal
/// match.
///
/// Single worker by design: the stage maintains per-file state (a ring
/// buffer of recently-seen lines and an "after-count" counter), and that
/// state is easiest to reason about serially. Throughput cost is tiny
/// because context queries are inherently human-scale output — the user
/// wants to look at the matches with surround, not batch-crunch gigabytes.
///
/// Per-file ordering is preserved because one file's line events all
/// come from a single rayon worker inside `read_lines` and are sent in
/// order; even when chunks from different files interleave on the wire,
/// this stage keys all buffering on `Arc<FileMetadata>` so each file's
/// before-buffer and after-counter track its own lines correctly.
pub fn context_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    patterns: Vec<String>,
    context: usize,
    stats: Arc<StageStats>,
) {
    let matcher = SearchMatcher::new(&patterns);

    // Per-file ring buffer of the last `context` raw events. When a match
    // is seen we drain this into the output before emitting the match.
    let mut before: HashMap<PathBuf, VecDeque<Event>> = HashMap::new();
    // Per-file remaining after-count — how many more events from this
    // file should be emitted as trailing context.
    let mut after: HashMap<PathBuf, usize> = HashMap::new();

    loop {
        let t_recv = Instant::now();
        let chunk = match rx.recv() {
            Ok(c) => c,
            Err(_) => break,
        };
        stats.add_recv_wait(t_recv.elapsed());
        stats.add_in(chunk.len() as u64);

        let mut out = Vec::new();
        stats.time_work(|| {
            for event in chunk {
                let path = event.meta.path.clone();

                let is_match = match &event.data {
                    EventData::Raw(line) => matcher.is_match(line),
                    // Structured events don't go through context today —
                    // `search` (and therefore this stage) is a raw-bytes
                    // filter. Drop structured events from the context
                    // window entirely.
                    EventData::Structured(_) => false,
                };

                if is_match {
                    // Drain the before-buffer (oldest first).
                    if let Some(buf) = before.get_mut(&path) {
                        while let Some(prev) = buf.pop_front() {
                            out.push(prev);
                        }
                    }
                    out.push(event);
                    after.insert(path, context);
                } else {
                    let remaining = after.get(&path).copied().unwrap_or(0);
                    if remaining > 0 {
                        out.push(event);
                        after.insert(path, remaining - 1);
                    } else if context > 0 {
                        let buf = before.entry(path).or_insert_with(VecDeque::new);
                        buf.push_back(event);
                        if buf.len() > context {
                            buf.pop_front();
                        }
                    }
                    // else: context == 0 and no after-window => drop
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

    // Un-emitted buffered lines are intentionally dropped — they were
    // never confirmed as the before-window of any match.
}
