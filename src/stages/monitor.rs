use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use crossbeam_channel::{bounded, select, Receiver, Sender};

use crate::event::FileMetadata;

/// Units of discoverable work currently in flight through the pipeline.
///
/// Increments happen before any unit of potential discovery work (a path
/// on glob / discover, a chunk on read_lines / read_file) crosses the
/// boundary where it becomes observable. Decrements happen after the last
/// stage that could trigger further discovery is done with it (discover
/// for chunks, read-stage for files). When the counter crosses to zero,
/// the optional notifier signals once — that's the monitor's cue to
/// re-check exit conditions without polling.
pub struct InFlight {
    counter: AtomicUsize,
    notify: Option<Sender<()>>,
}

impl InFlight {
    /// Construct a monitored counter: caller gets the counter plus a
    /// receiver that fires once each time the counter transitions to 0.
    /// Bounded(1) semantics: duplicate notifications from simultaneous
    /// decrements coalesce — the monitor only needs to wake once per
    /// quiescence event to re-check.
    pub fn monitored() -> (Arc<Self>, Receiver<()>) {
        let (tx, rx) = bounded::<()>(1);
        let this = Arc::new(Self {
            counter: AtomicUsize::new(0),
            notify: Some(tx),
        });
        (this, rx)
    }

    /// Construct a standalone counter with no notifier — for non-discover
    /// pipelines where quiescence detection isn't needed. The counter is
    /// still kept for uniform plumbing but every `dec` is a plain atomic.
    pub fn unmonitored() -> Arc<Self> {
        Arc::new(Self {
            counter: AtomicUsize::new(0),
            notify: None,
        })
    }

    #[inline]
    pub fn inc(&self) {
        self.counter.fetch_add(1, Ordering::AcqRel);
    }

    /// Decrement by one; if the counter just transitioned to zero AND
    /// a notifier is attached, fire a single non-blocking wake on it.
    /// `try_send` on a full bounded(1) is a no-op, which is exactly
    /// what we want — any pending notification is enough for the
    /// monitor to re-check.
    #[inline]
    pub fn dec(&self) {
        let prev = self.counter.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            if let Some(ref tx) = self.notify {
                let _ = tx.try_send(());
            }
        }
    }

    #[inline]
    pub fn load(&self) -> usize {
        self.counter.load(Ordering::Acquire)
    }
}

/// Fan-in + quiescence monitor for discover pipelines.
///
/// Blocks in a single `select!` that covers glob's side channel,
/// discover's side channel, and a notification channel the in-flight
/// counter fires on when it reaches zero. No polling, no sleep —
/// closure is deterministic.
///
/// Exit rule: glob's side channel has drained-and-closed AND the
/// in-flight counter is zero. Each wakeup (real path or notification)
/// re-checks the condition at the top of the loop, so a spurious
/// notification (counter hit zero briefly then went back up) is
/// harmless — the `select!` below will block again on the next
/// iteration.
pub fn monitor_loop(
    glob_rx: Receiver<Arc<FileMetadata>>,
    discover_rx: Receiver<Arc<FileMetadata>>,
    notify_rx: Receiver<()>,
    meta_tx: Sender<Arc<FileMetadata>>,
    in_flight: Arc<InFlight>,
) {
    let mut glob_closed = false;

    loop {
        // Exit condition first, so a notification that fires just as
        // we're about to block goes through cleanly.
        if glob_closed && in_flight.load() == 0 {
            // One last drain in case a path arrived between the load
            // and this drain — the path would be on discover_rx, not
            // the counter, so we check here.
            while let Ok(path) = discover_rx.try_recv() {
                if meta_tx.send(path).is_err() {
                    return;
                }
            }
            if in_flight.load() == 0 {
                // Dropping meta_tx closes the channel; read stages
                // see EOF and drain the rest of the pipeline.
                drop(meta_tx);
                return;
            }
            // Race: new work arrived between checks — fall through to
            // the select below.
        }

        if !glob_closed {
            // Glob still producing; wait on either source channel or
            // the counter notification.
            select! {
                recv(glob_rx) -> msg => match msg {
                    Ok(path) => {
                        if meta_tx.send(path).is_err() { return; }
                    }
                    Err(_) => {
                        glob_closed = true;
                    }
                },
                recv(discover_rx) -> msg => match msg {
                    Ok(path) => {
                        if meta_tx.send(path).is_err() { return; }
                    }
                    Err(_) => {
                        // All discover stages gone while glob still
                        // open — unusual, but no further path can
                        // arrive on this channel. Treat as quiescence.
                        glob_closed = true;
                    }
                },
                recv(notify_rx) -> _ => {
                    // Counter hit zero; re-check exit at top of loop.
                }
            }
        } else {
            // Glob finished. Select only on the paths that can still
            // produce work — leaving glob_rx in the set would spin
            // because `recv` on a closed channel is always `ready`
            // with Err.
            select! {
                recv(discover_rx) -> msg => match msg {
                    Ok(path) => {
                        if meta_tx.send(path).is_err() { return; }
                    }
                    Err(_) => { /* fall through to re-check exit */ }
                },
                recv(notify_rx) -> _ => {
                    // Counter hit zero; re-check exit at top of loop.
                }
            }
        }
    }
}
