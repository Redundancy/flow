use std::fs::File;
use std::sync::Arc;
use std::time::Instant;
use bytes::Bytes;
use crossbeam_channel::{Receiver, Sender};
use memmap2::MmapOptions;
use rayon::prelude::*;

use crate::event::{Chunk, Event, FileMetadata, CHUNK_SIZE};
use crate::stats::StageStats;

const TINY_FILE_THRESHOLD: u64 = 16 * 1024; // 16KB

/// Read a whole file's bytes as a `Bytes` handle. For mmap-sized files this
/// wraps the Mmap via `Bytes::from_owner` so that subsequent line-slicing
/// is zero-copy: each line is a sub-`Bytes` pointing into the same mapping.
fn read_bytes(meta: &FileMetadata) -> anyhow::Result<Bytes> {
    let mut file = File::open(&meta.path)?;

    if meta.size < TINY_FILE_THRESHOLD {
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
        Ok(Bytes::from_owner(mmap))
    }
}

/// Emit one `Event` per whole-file payload, one per chunk.
pub fn read_file_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Chunk>, stats: Arc<StageStats>) {
    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let bytes = match stats.time_work(|| read_bytes(&meta)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                return;
            }
        };

        let chunk: Chunk = vec![Event::new_raw(meta, bytes, 1)];
        let ts = Instant::now();
        let _ = tx.send(chunk);
        stats.add_send_wait(ts.elapsed());
        stats.inc_out();
    });
}

/// Consumes `FileMetadata` records and emits chunks of line events.
pub fn read_lines_stage(rx: Receiver<Arc<FileMetadata>>, tx: Sender<Chunk>, stats: Arc<StageStats>) {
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
        let mut chunk: Chunk = Vec::with_capacity(CHUNK_SIZE);
        let mut line_number = 1usize;
        let mut emitted = 0u64;

        for line in slice.lines_with_terminator() {
            let line_bytes = full.slice_ref(line);
            chunk.push(Event::new_raw(meta.clone(), line_bytes, line_number));
            line_number += 1;

            if chunk.len() >= CHUNK_SIZE {
                emitted += chunk.len() as u64;
                let ts = Instant::now();
                let full_chunk = std::mem::replace(&mut chunk, Vec::with_capacity(CHUNK_SIZE));
                if tx.send(full_chunk).is_err() {
                    stats.add_out(emitted);
                    return;
                }
                stats.add_send_wait(ts.elapsed());
            }
        }

        if !chunk.is_empty() {
            emitted += chunk.len() as u64;
            let ts = Instant::now();
            let _ = tx.send(chunk);
            stats.add_send_wait(ts.elapsed());
        }

        stats.add_out(emitted);
    });
}
