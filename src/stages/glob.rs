use std::sync::Arc;
use crossbeam_channel::Sender;
use ignore::WalkBuilder;
use crate::event::FileMetadata;

/// A parallel file discovery stage.
pub fn glob_stage(path: &str, tx: Sender<Arc<FileMetadata>>) {
    // Treat the input string as a base path for traversal for now.
    // In the future, this should support true glob pattern compilation and filtering.
    let walker = WalkBuilder::new(path)
        .hidden(false) // Optionally configure based on DSL
        .build_parallel();
    
    walker.run(|| {
        let tx = tx.clone();
        Box::new(move |result| {
            if let Ok(entry) = result {
                if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                    if let Ok(metadata) = entry.metadata() {
                        let meta = Arc::new(FileMetadata {
                            path: entry.into_path(),
                            size: metadata.len(),
                        });
                        // If channel is closed/disconnected, stop walking
                        if tx.send(meta).is_err() {
                            return ignore::WalkState::Quit;
                        }
                    }
                }
            }
            ignore::WalkState::Continue
        })
    });
}
