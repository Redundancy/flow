use std::fs::File;
use std::sync::Arc;
use std::time::Instant;
use bytes::Bytes;
use crossbeam_channel::{Receiver, Sender};
use memmap2::MmapOptions;
use rayon::prelude::*;

use crate::config;
use crate::event::{Chunk, Event, FileMetadata};
use crate::stages::monitor::InFlight;
use crate::stages::timewindow::Extractor;
use crate::stats::StageStats;

/// When the user sets `read_lines ordered` and the pipeline carries a
/// time window, this bundle arrives at the reader so it can skip past
/// the out-of-window prefix and stop early past the upper edge.
///
/// TRUST: this is a user promise, not a check. If a file passed here
/// is NOT in fact ordered by `extractor`, we may silently drop events.
/// Document at the DSL callsite.
pub struct OrderedWindow {
    pub extractor: Arc<Extractor>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

/// Threshold for switching between the linear-skip reader (below) and
/// the binary-search reader (at or above). Tuned via a sweep over the
/// `time-window` corpus. The crossover has a flat floor so the exact
/// number isn't load-bearing — anywhere in [512 KB, 4 MB] behaves nearly
/// identically on realistic integer-leading logs.
///
/// The `FLOW_ordered_binsearch_min()` env var overrides at process start
/// (in bytes). Primarily there for the sweep bench; also a useful
/// escape hatch when an extractor's probe cost is much higher or lower
/// than integer-leading.
fn ordered_binsearch_min() -> u64 {
    use std::sync::OnceLock;
    static CACHED: OnceLock<u64> = OnceLock::new();
    *CACHED.get_or_init(|| {
        std::env::var("FLOW_ordered_binsearch_min()")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1 * 1024 * 1024)
    })
}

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
    in_flight: Arc<InFlight>,
    stats: Arc<StageStats>,
) {
    rx.into_iter().par_bridge().for_each_with((tx, stats), |(tx, stats), meta| {
        stats.inc_in();
        let bytes = match stats.time_work(|| read_bytes(&meta)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
                in_flight.dec();
                return;
            }
        };

        let chunk: Chunk = vec![Event::new_raw(meta, bytes, 1)];
        // Chunk count goes up before we hand it off; file count goes down
        // after, so a brief moment sees "file + chunk" — never a gap.
        in_flight.inc();
        let ts = Instant::now();
        if tx.send(chunk).is_err() {
            in_flight.dec();
        }
        stats.add_send_wait(ts.elapsed());
        stats.inc_out();
        in_flight.dec();
    });
}

/// Consumes `FileMetadata` records and emits chunks of line events.
///
/// When `ordered` is `Some(_)`, the reader assumes each file is ordered
/// by the given extractor and uses the window bounds to skip the
/// out-of-window prefix (and stop past the upper edge). Strategy is
/// picked per-file by size: files at or above `ordered_binsearch_min()`
/// get a binary-search probe; below that threshold we linearly scan
/// but early-exit. For unordered reads pass `None` — that's identical
/// to the pre-hint behaviour.
pub fn read_lines_stage(
    rx: Receiver<Arc<FileMetadata>>,
    tx: Sender<Chunk>,
    ordered: Option<OrderedWindow>,
    in_flight: Arc<InFlight>,
    stats: Arc<StageStats>,
) {
    let ordered = ordered.map(Arc::new);
    rx.into_iter().par_bridge().for_each_with(
        (tx, stats, ordered),
        |(tx, stats, ordered), meta| {
            read_one_file(tx, stats, ordered.clone(), in_flight.clone(), meta);
        },
    );
}

fn read_one_file(
    tx: &Sender<Chunk>,
    stats: &Arc<StageStats>,
    ordered: Option<Arc<OrderedWindow>>,
    in_flight: Arc<InFlight>,
    meta: Arc<FileMetadata>,
) {
    stats.inc_in();
    let full = match stats.time_work(|| read_bytes(&meta)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Warning: Failed to read {:?}: {}", meta.path, e);
            in_flight.dec();
            return;
        }
    };

    let emitted = match ordered.as_deref() {
        Some(win) if meta.size >= ordered_binsearch_min() => {
            emit_ordered_binsearch(tx, &in_flight, &meta, &full, win, stats)
        }
        Some(win) => emit_ordered_linear(tx, &in_flight, &meta, &full, win, stats),
        None => emit_all_lines(tx, &in_flight, &meta, &full, stats),
    };

    stats.add_out(emitted);
    in_flight.dec();
}

/// Baseline reader — emits every line in the file. Identical behaviour to
/// the pre-ordered-hint implementation.
fn emit_all_lines(
    tx: &Sender<Chunk>,
    in_flight: &Arc<InFlight>,
    meta: &Arc<FileMetadata>,
    full: &Bytes,
    stats: &Arc<StageStats>,
) -> u64 {
    use bstr::ByteSlice;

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
            let full_chunk = std::mem::replace(&mut chunk, Vec::with_capacity(config::chunk_size()));
            let ts = Instant::now();
            in_flight.inc();
            if tx.send(full_chunk).is_err() {
                in_flight.dec();
                return emitted;
            }
            stats.add_send_wait(ts.elapsed());
        }
    }

    if !chunk.is_empty() {
        emitted += chunk.len() as u64;
        let ts = Instant::now();
        in_flight.inc();
        if tx.send(chunk).is_err() {
            in_flight.dec();
            return emitted;
        }
        stats.add_send_wait(ts.elapsed());
    }

    emitted
}

/// Linear-skip reader. Walks lines in order, discarding any line whose
/// extracted timestamp falls below `since`, emitting while in-window,
/// and stopping the moment a line's timestamp exceeds `until`. Lines
/// whose timestamp can't be extracted (`None`) pass through to the
/// downstream `since`/`until` filter — the reader refuses to guess.
///
/// Used for files below `ordered_binsearch_min()` where the binary-search
/// setup cost outweighs its savings.
fn emit_ordered_linear(
    tx: &Sender<Chunk>,
    in_flight: &Arc<InFlight>,
    meta: &Arc<FileMetadata>,
    full: &Bytes,
    win: &OrderedWindow,
    stats: &Arc<StageStats>,
) -> u64 {
    use bstr::ByteSlice;

    let slice = full.as_ref();
    let mut chunk: Chunk = Vec::with_capacity(config::chunk_size());
    let mut line_number = 1usize;
    let mut emitted = 0u64;
    let mut in_window = win.since.is_none();

    for line in slice.lines_with_terminator() {
        // Trim trailing newline only for the extractor check; the event
        // itself keeps its terminator for the downstream sink.
        let trimmed = trim_line_terminator(line);
        let ts = win.extractor.extract(trimmed);

        if !in_window {
            if let (Some(ts), Some(since)) = (ts, win.since) {
                if ts < since {
                    line_number += 1;
                    continue;
                }
                in_window = true;
            } else {
                // No timestamp parsed — emit; downstream since/until
                // will test again with the same extractor.
                in_window = true;
            }
        }

        if let (Some(ts), Some(until)) = (ts, win.until) {
            if ts > until {
                break;
            }
        }

        let line_bytes = full.slice_ref(line);
        chunk.push(Event::new_raw(meta.clone(), line_bytes, line_number));
        line_number += 1;

        if chunk.len() >= config::chunk_size() {
            emitted += chunk.len() as u64;
            let full_chunk = std::mem::replace(&mut chunk, Vec::with_capacity(config::chunk_size()));
            let ts = Instant::now();
            in_flight.inc();
            if tx.send(full_chunk).is_err() {
                in_flight.dec();
                return emitted;
            }
            stats.add_send_wait(ts.elapsed());
        }
    }

    if !chunk.is_empty() {
        emitted += chunk.len() as u64;
        let ts = Instant::now();
        in_flight.inc();
        if tx.send(chunk).is_err() {
            in_flight.dec();
            return emitted;
        }
        stats.add_send_wait(ts.elapsed());
    }

    emitted
}

/// Binary-search reader. Finds the byte offset of the first line whose
/// timestamp is >= `since`, counts the preceding newlines to recover
/// the right `line_number`, then emits linearly from there, stopping
/// when a line's timestamp exceeds `until`.
fn emit_ordered_binsearch(
    tx: &Sender<Chunk>,
    in_flight: &Arc<InFlight>,
    meta: &Arc<FileMetadata>,
    full: &Bytes,
    win: &OrderedWindow,
    stats: &Arc<StageStats>,
) -> u64 {
    use bstr::ByteSlice;

    let slice = full.as_ref();
    let start_offset = match win.since {
        Some(since) => find_first_in_window(slice, &win.extractor, since),
        None => 0,
    };
    // Line numbers: count newlines in the skipped prefix. memchr over a
    // mmap range is cheap — it's not a second scan of the whole file,
    // just the prefix we're already about to skip.
    let skipped_newlines = memchr::memchr_iter(b'\n', &slice[..start_offset]).count();
    let mut line_number = 1 + skipped_newlines;

    let mut chunk: Chunk = Vec::with_capacity(config::chunk_size());
    let mut emitted = 0u64;

    for line in slice[start_offset..].lines_with_terminator() {
        let trimmed = trim_line_terminator(line);
        if let (Some(ts), Some(until)) = (win.extractor.extract(trimmed), win.until) {
            if ts > until {
                break;
            }
        }

        let line_bytes = full.slice_ref(line);
        chunk.push(Event::new_raw(meta.clone(), line_bytes, line_number));
        line_number += 1;

        if chunk.len() >= config::chunk_size() {
            emitted += chunk.len() as u64;
            let full_chunk = std::mem::replace(&mut chunk, Vec::with_capacity(config::chunk_size()));
            let ts = Instant::now();
            in_flight.inc();
            if tx.send(full_chunk).is_err() {
                in_flight.dec();
                return emitted;
            }
            stats.add_send_wait(ts.elapsed());
        }
    }

    if !chunk.is_empty() {
        emitted += chunk.len() as u64;
        let ts = Instant::now();
        in_flight.inc();
        if tx.send(chunk).is_err() {
            in_flight.dec();
            return emitted;
        }
        stats.add_send_wait(ts.elapsed());
    }

    emitted
}

/// Binary-search by byte offset: returns the byte index of the first
/// line whose extracted timestamp is >= `since`. Each probe snaps to
/// the start of the line containing that byte (via `memchr::memrchr`
/// of `\n`), runs the extractor on the first following line, and moves
/// the search window accordingly.
///
/// Lines whose timestamp can't be extracted are treated as "too small"
/// — this biases toward preserving events. Combined with the downstream
/// `since`/`until` safety net, it means a few unparseable lines in the
/// middle of an ordered file cost us at most a partial redundant scan,
/// never dropped events.
fn find_first_in_window(bytes: &[u8], extractor: &Extractor, since: i64) -> usize {
    let mut lo = 0usize;
    let mut hi = bytes.len();

    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        // Snap mid back to the start of its line (or 0 if no '\n' precedes).
        let line_start = match memchr::memrchr(b'\n', &bytes[..mid]) {
            Some(idx) => idx + 1,
            None => 0,
        };
        // Find the end of this line.
        let line_end = line_start + memchr::memchr(b'\n', &bytes[line_start..]).unwrap_or(bytes.len() - line_start);
        let line = &bytes[line_start..line_end];

        match extractor.extract(line) {
            Some(ts) if ts >= since => {
                // This line qualifies; search earlier for a potentially
                // earlier qualifying line.
                if line_start == 0 { return 0; }
                hi = line_start;
            }
            Some(_) => {
                // Too early; search after this line.
                lo = line_end + 1;
            }
            None => {
                // Unparseable: treat as too early (preserve events).
                lo = line_end + 1;
            }
        }
    }

    lo.min(bytes.len())
}

/// Strip a single trailing `\n` (and optional preceding `\r`) so the
/// extractor sees just the line content. We don't allocate; we just
/// narrow the slice.
fn trim_line_terminator(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    if end > 0 && line[end - 1] == b'\n' { end -= 1; }
    if end > 0 && line[end - 1] == b'\r' { end -= 1; }
    &line[..end]
}
