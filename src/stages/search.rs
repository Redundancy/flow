use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use memchr::memmem::Finder;

use crate::event::{Chunk, EventData, CHUNK_SIZE};
use crate::stats::StageStats;

/// SIMD-accelerated literal substring filter. Runs `memmem::Finder`
/// against the raw `Bytes` payload of each event in a chunk; surviving
/// events are packed into a new chunk that's shipped downstream.
pub fn search_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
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
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    let chunk_len = chunk.len() as u64;
                    stats.add_in(chunk_len);

                    let mut out: Chunk = Vec::with_capacity(CHUNK_SIZE);
                    stats.time_work(|| {
                        for event in chunk {
                            let keep = match &event.data {
                                EventData::Raw(line) => finder.find(line).is_some(),
                                EventData::Structured(_) => false,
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
