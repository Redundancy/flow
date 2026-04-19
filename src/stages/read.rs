use std::fs::File;
use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use memmap2::MmapOptions;
use rayon::prelude::*;

use crate::event::{Event, FileMetadata, Payload};
use crate::stats::StageStats;

const TINY_FILE_THRESHOLD: u64 = 16 * 1024; // 16KB

/// Consumes `FileMetadata` records and emits one `Event` per whole-file payload.
pub fn read_file_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Event>, stats: Arc<StageStats>) {
    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let payload = match stats.time_work(|| read_payload(&meta)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let len = payload.as_slice().len();
        let event = Event::new_raw(meta, payload, 0..len, 1);

        let ts = Instant::now();
        let _ = tx.send(event);
        stats.add_send_wait(ts.elapsed());
        stats.inc_out();
    });
}

fn read_payload(meta: &FileMetadata) -> anyhow::Result<Payload> {
    let mut file = File::open(&meta.path)?;

    if meta.size < TINY_FILE_THRESHOLD {
        // Fallback for tiny files: standard buffered I/O avoids mmap page-fault overhead
        use std::io::Read;
        let mut buffer = Vec::with_capacity(meta.size as usize);
        file.read_to_end(&mut buffer)?;
        Ok(Payload::Buffer(Arc::new(buffer)))
    } else {
        let mmap_opts = MmapOptions::new();
        let mmap = unsafe { mmap_opts.map(&file)? };
        #[cfg(unix)]
        {
            let _ = mmap.advise(memmap2::Advice::Sequential);
        }
        Ok(Payload::Mmap(Arc::new(mmap)))
    }
}

/// Consumes `FileMetadata` records and emits one `Event` per line.
pub fn read_lines_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Event>, stats: Arc<StageStats>) {
    use bstr::ByteSlice;

    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let payload = match stats.time_work(|| read_payload(&meta)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let slice = payload.as_slice();
        let base_ptr = slice.as_ptr() as usize;

        let mut line_number = 1;
        for line in slice.lines_with_terminator() {
            let line_ptr = line.as_ptr() as usize;
            let offset = line_ptr - base_ptr;

            let event = Event::new_raw(
                meta.clone(),
                payload.clone(),
                offset..(offset + line.len()),
                line_number,
            );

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
