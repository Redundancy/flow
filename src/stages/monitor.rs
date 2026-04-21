use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use crossbeam_channel::{select, Receiver, Sender};

use crate::event::FileMetadata;

/// Fan-in + quiescence monitor for discover pipelines.
///
/// Why exists: the discover feedback loop creates a cycle where every
/// sender on a single meta channel is held by a thread whose only exit
/// condition is the channel closing. We break the cycle by making the
/// monitor the *sole* sender on the meta channel — glob and every
/// discover stage write to their own side-channels that the monitor
/// drains into meta.
///
/// Termination is then deterministic:
///
///   1. Glob finishes its walker, drops `glob_tx`, so `glob_rx` returns
///      `Disconnected` once we've drained the last announcement. No
///      AtomicBool needed — channel close IS the signal.
///   2. `in_flight` tracks units of work that could still cause a file
///      to be announced: files in the meta channel not yet fully read,
///      plus chunks between read_lines and the last discover stage.
///      Increments happen before a chunk/path is sent, decrements after
///      the consuming stage is done with it.
///   3. Once `glob_rx` is drained-and-closed AND `in_flight == 0`, no
///      further announcement can possibly arrive. We drop `meta_tx`,
///      meta closes, read stages drain, chunk channels close, discover
///      stages drop `discover_tx`, and discover_rx closes at our end
///      (which only triggers after we've already exited).
pub fn monitor_loop(
    glob_rx: Receiver<Arc<FileMetadata>>,
    discover_rx: Receiver<Arc<FileMetadata>>,
    meta_tx: Sender<Arc<FileMetadata>>,
    in_flight: Arc<AtomicUsize>,
) {
    let tick = Duration::from_millis(5);
    let mut glob_closed = false;

    loop {
        if glob_closed {
            // Drain any path that raced in during the transition.
            while let Ok(path) = discover_rx.try_recv() {
                if meta_tx.send(path).is_err() {
                    return;
                }
            }
            if in_flight.load(Ordering::Acquire) == 0 {
                drop(meta_tx);
                return;
            }
            // Still waiting on in-flight chunks/files; sleep a bit and
            // re-check. Any discover emissions during the wait will
            // land on discover_rx for the next iteration.
            std::thread::sleep(tick);
            continue;
        }

        // Glob still producing — fan-in with crossbeam's select!.
        select! {
            recv(glob_rx) -> msg => match msg {
                Ok(path) => {
                    if meta_tx.send(path).is_err() { return; }
                }
                Err(_) => { glob_closed = true; }
            },
            recv(discover_rx) -> msg => match msg {
                Ok(path) => {
                    if meta_tx.send(path).is_err() { return; }
                }
                Err(_) => {
                    // discover_rx closed while glob still open — means
                    // all discover stages exited early. Treat the same
                    // as usual: if in_flight zero we're done.
                    glob_closed = true;
                }
            },
        }
    }
}
