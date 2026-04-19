use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::Sender;
use ignore::WalkBuilder;
use crate::event::FileMetadata;
use crate::stats::StageStats;

/// A parallel file discovery stage.
pub fn glob_stage(path: &str, tx: Sender<Arc<FileMetadata>>, stats: Arc<StageStats>) {
    let walker = WalkBuilder::new(path)
        .hidden(false)
        .build_parallel();

    walker.run(|| {
        let tx = tx.clone();
        let stats = stats.clone();
        Box::new(move |result| {
            if let Ok(entry) = result {
                if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                    if let Ok(metadata) = entry.metadata() {
                        let meta = Arc::new(FileMetadata {
                            path: entry.into_path(),
                            size: metadata.len(),
                        });
                        let ts = Instant::now();
                        if tx.send(meta).is_err() {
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
