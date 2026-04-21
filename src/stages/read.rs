use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use bytes::Bytes;
use crossbeam_channel::{Receiver, Sender};
use memmap2::MmapOptions;
use rayon::prelude::*;

use crate::config;
use crate::event::{Chunk, Event, FileMetadata};
use crate::stats::StageStats;

/// Read a whole file's bytes as a `Bytes` handle. For mmap-sized files this
/// wraps the Mmap via `Bytes::from_owner` so that subsequent line-slicing
/// is zero-copy: each line is a sub-`Bytes` pointing into the same mapping.
fn read_bytes(meta: &FileMetadata) -> anyhow::Result<Bytes> {
    let mut file = File::open(&meta.path)?;

    if meta.size < config::tiny_file_threshold() {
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
///
/// `in_flight` accounting: +1 per chunk emitted (for the discover monitor's
/// chunk-tracking), then -1 for the file itself after the chunk is sent
/// (the file-announcement contribution). Net effect: we swap one unit of
/// "file pending read" for one unit of "chunk pending discover".
pub fn read_file_stage(
    rx: Receiver<Arc<FileMetadata>>,
    tx: Sender<Chunk>,
    in_flight: Arc<AtomicUsize>,
    stats: Arc<StageStats>,
) {
    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let bytes = match stats.time_work(|| read_bytes(&meta)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                in_flight.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        };

        let chunk: Chunk = vec![Event::new_raw(meta, bytes, 1)];
        // Chunk count goes up before we hand it off; file count goes down
        // after, so a brief moment sees "file + chunk" — never a gap.
        in_flight.fetch_add(1, Ordering::AcqRel);
        let ts = Instant::now();
        if tx.send(chunk).is_err() {
            in_flight.fetch_sub(1, Ordering::AcqRel);
        }
        stats.add_send_wait(ts.elapsed());
        stats.inc_out();
        in_flight.fetch_sub(1, Ordering::AcqRel);
    });
}

/// Consumes `FileMetadata` records and emits chunks of line events.
pub fn read_lines_stage(
    rx: Receiver<Arc<FileMetadata>>,
    tx: Sender<Chunk>,
    in_flight: Arc<AtomicUsize>,
    stats: Arc<StageStats>,
) {
    use bstr::ByteSlice;

    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let full = match stats.time_work(|| read_bytes(&meta)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                in_flight.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        };

        let slice = full.as_ref();
        let mut chunk: Chunk = Vec::with_capacity(config::chunk_size());
        let mut line_number = 1usize;
        let mut emitted = 0u64;

        for line in slice.lines_with_terminator() {
            let line_bytes = full.slice_ref(line);
            chunk.push(Event::new_raw(meta.clone(), line_bytes, line_number));
            line_number += 1;

            if chunk.len() >= config::chunk_size() {
                emitted += chunk.len() as u64;
                let ts = Instant::now();
                let full_chunk = std::mem::replace(&mut chunk, Vec::with_capacity(config::chunk_size()));
                // Each emitted chunk is a unit of potential discover work.
                in_flight.fetch_add(1, Ordering::AcqRel);
                if tx.send(full_chunk).is_err() {
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    stats.add_out(emitted);
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
                stats.add_send_wait(ts.elapsed());
            }
        }

        if !chunk.is_empty() {
            emitted += chunk.len() as u64;
            let ts = Instant::now();
            in_flight.fetch_add(1, Ordering::AcqRel);
            if tx.send(chunk).is_err() {
                in_flight.fetch_sub(1, Ordering::AcqRel);
            }
            stats.add_send_wait(ts.elapsed());
        }

        stats.add_out(emitted);
        // File is fully emitted — drop the file-level contribution now
        // that every chunk carries its own.
        in_flight.fetch_sub(1, Ordering::AcqRel);
    });
}
