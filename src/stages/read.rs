use std::fs::File;
use std::sync::Arc;
use std::time::Instant;
use bytes::Bytes;
use crossbeam_channel::{Receiver, Sender};
use memmap2::MmapOptions;
use rayon::prelude::*;

use crate::event::{Event, FileMetadata};
use crate::stats::StageStats;

const TINY_FILE_THRESHOLD: u64 = 16 * 1024; // 16KB

/// Read a whole file's bytes as a `Bytes` handle. For mmap-sized files this
/// wraps the Mmap via `Bytes::from_owner` so that subsequent line-slicing
/// is zero-copy: each line is a sub-`Bytes` pointing into the same mapping.
fn read_bytes(meta: &FileMetadata) -> anyhow::Result<Bytes> {
    let mut file = File::open(&meta.path)?;

    if meta.size < TINY_FILE_THRESHOLD {
        // Tiny files: the mmap page-fault overhead is worse than a plain
        // read into a heap buffer. `Bytes::from(Vec<u8>)` consumes the
        // Vec without copying.
        use std::io::Read;
        let mut buffer = Vec::with_capacity(meta.size as usize);
        file.read_to_end(&mut buffer)?;
        Ok(Bytes::from(buffer))
    } else {
        let mmap = unsafe { MmapOptions::new().map(&file)? };
        #[cfg(unix)]
        {
            let _ = mmap.advise(memmap2::Advice::Sequential);
        }
        // SAFETY of mmap + from_owner: the Mmap is held by the Bytes until
        // the last clone is dropped; no one can truncate the file under us
        // for the duration of this pipeline.
        Ok(Bytes::from_owner(mmap))
    }
}

/// Consumes `FileMetadata` records and emits one `Event` per whole-file payload.
pub fn read_file_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Event>, stats: Arc<StageStats>) {
    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let bytes = match stats.time_work(|| read_bytes(&meta)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let event = Event::new_raw(meta, bytes, 1);
        let ts = Instant::now();
        let _ = tx.send(event);
        stats.add_send_wait(ts.elapsed());
        stats.inc_out();
    });
}

/// Consumes `FileMetadata` records and emits one `Event` per line.
pub fn read_lines_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Event>, stats: Arc<StageStats>) {
    use bstr::ByteSlice;

    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let full = match stats.time_work(|| read_bytes(&meta)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let slice = full.as_ref();
        let mut line_number = 1;
        for line in slice.lines_with_terminator() {
            // slice_ref turns a borrowed sub-slice back into an owned
            // Bytes handle over the same underlying memory.
            let line_bytes = full.slice_ref(line);
            let event = Event::new_raw(meta.clone(), line_bytes, line_number);
            line_number += 1;

            let ts = Instant::now();
            if tx.send(event).is_err() {
                break;
            }
            stats.add_send_wait(ts.elapsed());
            stats.inc_out();
        }
    });
}
