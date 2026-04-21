use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use crossbeam_channel::Sender;
use dashmap::DashSet;
use ignore::WalkBuilder;
use crate::event::FileMetadata;
use crate::stats::StageStats;

/// A parallel file discovery stage.
///
/// `seen` is the pipeline-global dedup set shared with any `discover`
/// stages — a path can only enter the pipeline from one producer.
///
/// `in_flight` increments per path handed off. It's only read by the
/// discover-mode monitor, but incrementing unconditionally keeps the
/// glob signature simple; non-discover pipelines just never observe
/// the counter.
///
/// When the walker returns, the `tx` this function was called with is
/// dropped as we return. In discover mode that closes `glob_rx` on
/// the monitor's end — the "glob is finished" signal is simply the
/// channel going disconnected. No explicit AtomicBool needed.
pub fn glob_stage(
    path: &str,
    tx: Sender<Arc<FileMetadata>>,
    seen: Arc<DashSet<PathBuf>>,
    in_flight: Arc<AtomicUsize>,
    stats: Arc<StageStats>,
) {
    let walker = WalkBuilder::new(path).hidden(false).build_parallel();

    walker.run(|| {
        let tx = tx.clone();
        let seen = seen.clone();
        let in_flight = in_flight.clone();
        let stats = stats.clone();
        Box::new(move |result| {
            if let Ok(entry) = result {
                if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                    if let Ok(metadata) = entry.metadata() {
                        let path = entry.into_path();
                        if !seen.insert(path.clone()) {
                            return ignore::WalkState::Continue;
                        }
                        in_flight.fetch_add(1, Ordering::AcqRel);
                        let meta = Arc::new(FileMetadata::new(path, metadata.len()));
                        let ts = Instant::now();
                        if tx.send(meta).is_err() {
                            in_flight.fetch_sub(1, Ordering::AcqRel);
                            return ignore::WalkState::Quit;
                        }
                        stats.add_send_wait(ts.elapsed());
                        stats.inc_out();
                    }
                }
            }
            ignore::WalkState::Continue
        })
    });
}
