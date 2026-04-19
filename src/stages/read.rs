use std::fs::File;
use std::sync::Arc;
use crossbeam_channel::{Receiver, Sender};
use memmap2::MmapOptions;
use rayon::prelude::*;

use crate::event::{Event, FileMetadata, Payload};

const TINY_FILE_THRESHOLD: u64 = 16 * 1024; // 16KB

/// The read stage consumes `FileMetadata` records and emits `Event`s containing file payloads.
pub fn read_file_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Event>) {
    // par_bridge() automatically converts the crossbeam receiver into a parallel iterator.
    // Rayon worker threads will steal paths from the channel as they arrive and process them concurrently.
    rx.into_iter().par_bridge().for_each_with(tx, |tx, meta| {
        let payload = match read_payload(&meta) {
            Ok(p) => p,
            Err(e) => {
                // In a robust implementation, this would emit an error event or use tracing/log
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let len = payload.as_slice().len();
        let event = Event::new_raw(meta, payload, 0..len, 1);

        // Ignore send errors, which just mean the downstream pipeline was closed/cancelled
        let _ = tx.send(event);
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
        // Mmap
        // SAFETY: mmap is unsafe because another process could truncate the file, causing a SIGBUS.
        // For a read-only data processing tool, this is an accepted risk.
        let mmap_opts = MmapOptions::new();
        let mmap = unsafe { mmap_opts.map(&file)? };
        
        // Madvise sequential for aggressive read-ahead on Unix platforms
        #[cfg(unix)]
        {
            let _ = mmap.advise(memmap2::Advice::Sequential);
        }

        Ok(Payload::Mmap(Arc::new(mmap)))
    }
}

/// The read_lines stage consumes `FileMetadata` records and emits one `Event` per line.
pub fn read_lines_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Event>) {
    use bstr::ByteSlice;

    rx.into_iter().par_bridge().for_each_with(tx, |tx, meta| {
        let payload = match read_payload(&meta) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let slice = payload.as_slice();
        let base_ptr = slice.as_ptr() as usize;

        let mut line_number = 1;
        // Iterate over lines (including terminators for exact reconstruction).
        // This avoids allocations and mandatory UTF-8 validation overhead.
        for line in slice.lines_with_terminator() {
            let line_ptr = line.as_ptr() as usize;
            let offset = line_ptr - base_ptr;
            
            let event = Event::new_raw(
                meta.clone(),
                payload.clone(), // This is just bumping an Arc refcount
                offset..(offset + line.len()),
                line_number,
            );
            
            line_number += 1;

            // Ignore send errors, which just mean downstream is closed
            if tx.send(event).is_err() {
                break;
            }
        }
    });
}

