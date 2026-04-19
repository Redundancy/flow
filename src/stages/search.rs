use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use memchr::memmem::Finder;

use crate::event::{Event, EventData};
use crate::stats::StageStats;

/// SIMD-accelerated literal substring filter. Runs `memmem::Finder`
/// directly against the raw `Bytes` payload; non-matching events are
/// dropped without crossing into VRL.
pub fn search_stage(
    rx: Receiver<Event>,
    tx: Sender<Event>,
    pattern: String,
    stats: Arc<StageStats>,
) {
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
                        EventData::Raw(line) => finder.find(line).is_some(),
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
