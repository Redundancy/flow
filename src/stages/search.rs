use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use memchr::memmem::Finder;

use crate::event::{Event, EventData};
use crate::stats::StageStats;

/// SIMD-accelerated literal substring filter.
///
/// Pre-compiles a `memmem::Finder` once from the stage pattern and, for each
/// incoming event, checks whether the needle appears in the raw byte range.
/// Non-matching events are dropped without ever touching VRL. Structured
/// events (coming out of a prior `map` that restructured the payload) do not
/// carry raw bytes and are dropped — `search` is intended to sit directly
/// after `read_lines` / `read_file`.
pub fn search_stage(
    rx: Receiver<Event>,
    tx: Sender<Event>,
    pattern: String,
    stats: Arc<StageStats>,
) {
    // Build the finder once; clone into each worker. `into_owned` lets the
    // Finder outlive the borrowed pattern bytes so it is cheaply shareable.
    let finder = Arc::new(Finder::new(pattern.as_bytes()).into_owned());

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let stats = stats.clone();
            let finder = finder.clone();

            s.spawn(move || {
                loop {
                    let t_recv = Instant::now();
                    let event = match rx.recv() {
                        Ok(e) => e,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.inc_in();

                    let keep = stats.time_work(|| match &event.data {
                        EventData::Raw { payload, range } => {
                            finder.find(&payload.as_slice()[range.clone()]).is_some()
                        }
                        EventData::Structured(_) => false,
                    });

                    if keep {
                        let t_send = Instant::now();
                        if tx.send(event).is_err() {
                            break;
                        }
                        stats.add_send_wait(t_send.elapsed());
                        stats.inc_out();
                    }
                }
            });
        }
    });
}
