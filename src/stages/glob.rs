use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use crossbeam_channel::Sender;
use dashmap::DashSet;
use ignore::WalkBuilder;
use crate::event::FileMetadata;
use crate::stages::monitor::InFlight;
use crate::stats::StageStats;

/// Opt-in filename-timestamp prune configuration.
///
/// When set, glob parses a timestamp out of each filename's stem using
/// the given strftime, then after the walk finishes applies a one-pass
/// prune against the time window:
/// - files with `file_ts > until` are dropped.
/// - files with `file_ts` in `(since, until]` are emitted.
/// - among files with `file_ts <= since` only the latest one is kept
///   (the one straddling the window's lower edge).
/// - files with unparseable names are always kept — the hint is
///   advisory, misconfigured strftimes degrade to a no-op.
pub struct NamePrune {
    pub strftime: String,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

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
/// When `prune` is `None` (the common case) glob emits inline as each
/// file is found. When `prune` is `Some` the walker collects pairs into
/// a shared Vec, then after the walk runs a single-pass prune and emits
/// the survivors. That small buffering cost is paid for handsomely by
/// the skipped reads.
///
/// When the walker returns, the `tx` this function was called with is
/// dropped as we return. In discover mode that closes `glob_rx` on
/// the monitor's end — the "glob is finished" signal is simply the
/// channel going disconnected. No explicit AtomicBool needed.
pub fn glob_stage(
    path: &str,
    prune: Option<NamePrune>,
    tx: Sender<Arc<FileMetadata>>,
    seen: Arc<DashSet<PathBuf>>,
    in_flight: Arc<InFlight>,
    stats: Arc<StageStats>,
) {
    match prune {
        None => glob_stream(path, tx, seen, in_flight, stats),
        Some(prune) => glob_with_prune(path, prune, tx, seen, in_flight, stats),
    }
}

/// Streaming path — identical to pre-prune behaviour.
fn glob_stream(
    path: &str,
    tx: Sender<Arc<FileMetadata>>,
    seen: Arc<DashSet<PathBuf>>,
    in_flight: Arc<InFlight>,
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
                        in_flight.inc();
                        let meta = Arc::new(FileMetadata::new(path, metadata.len()));
                        let ts = Instant::now();
                        if tx.send(meta).is_err() {
                            in_flight.dec();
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

/// Buffered path — collect every candidate, then prune in a single pass.
fn glob_with_prune(
    path: &str,
    prune: NamePrune,
    tx: Sender<Arc<FileMetadata>>,
    seen: Arc<DashSet<PathBuf>>,
    in_flight: Arc<InFlight>,
    stats: Arc<StageStats>,
) {
    // Single shared collector behind a Mutex. File-count is O(thousands),
    // so contention on the final per-entry lock is negligible vs the
    // cost of a real parallel collect via per-thread Vecs.
    let collected: Arc<Mutex<Vec<(Arc<FileMetadata>, Option<i64>)>>> =
        Arc::new(Mutex::new(Vec::new()));

    let walker = WalkBuilder::new(path).hidden(false).build_parallel();
    {
        let prune_fmt = prune.strftime.clone();
        let seen = seen.clone();
        let collected = collected.clone();
        walker.run(|| {
            let seen = seen.clone();
            let collected = collected.clone();
            let prune_fmt = prune_fmt.clone();
            Box::new(move |result| {
                if let Ok(entry) = result {
                    if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                        if let Ok(metadata) = entry.metadata() {
                            let p = entry.into_path();
                            if !seen.insert(p.clone()) {
                                return ignore::WalkState::Continue;
                            }
                            let file_ts = parse_filename_ts(&p, &prune_fmt);
                            let meta = Arc::new(FileMetadata::new(p, metadata.len()));
                            collected.lock().unwrap().push((meta, file_ts));
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });
    }

    // Single-pass prune: track the max pre-window file, keep in-window
    // files, drop everything after the window's upper edge. Unparseable
    // names always fall through.
    let entries = std::mem::take(&mut *collected.lock().unwrap());
    let since = prune.since;
    let until = prune.until;

    let mut keepers: Vec<Arc<FileMetadata>> = Vec::with_capacity(entries.len());
    let mut pre_window_boundary: Option<(i64, Arc<FileMetadata>)> = None;

    for (meta, file_ts) in entries {
        match file_ts {
            None => keepers.push(meta),
            Some(ts) => {
                if let Some(u) = until {
                    if ts > u { continue; }
                }
                if let Some(s) = since {
                    if ts <= s {
                        match &pre_window_boundary {
                            Some((prev_ts, _)) if *prev_ts >= ts => {}
                            _ => pre_window_boundary = Some((ts, meta)),
                        }
                        continue;
                    }
                }
                // ts is in (since, until] (or since is None and ts <= until).
                keepers.push(meta);
            }
        }
    }
    if let Some((_, meta)) = pre_window_boundary {
        keepers.push(meta);
    }

    // Emit the survivors with full in_flight accounting.
    for meta in keepers {
        in_flight.inc();
        let ts = Instant::now();
        if tx.send(meta).is_err() {
            in_flight.dec();
            return;
        }
        stats.add_send_wait(ts.elapsed());
        stats.inc_out();
    }
}

/// Parse a timestamp out of the filename stem using chrono's strftime.
/// Returns `None` when the pattern doesn't match — the caller treats that
/// as "keep this file" (advisory hint, not a hard requirement).
///
/// Tries, in order: full DateTime parse, NaiveDateTime (UTC-assumed),
/// NaiveDate (midnight UTC). That ordering matches common log-rotation
/// filename conventions: `app-20240115T103000.log` → DateTime,
/// `app-20240115_103000.log` → NaiveDateTime, `app-2024-01-15.log`
/// → NaiveDate.
pub fn parse_filename_ts(path: &Path, fmt: &str) -> Option<i64> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime};

    let stem = path.file_stem()?.to_str()?;

    if let Ok(dt) = DateTime::parse_from_str(stem, fmt) {
        return Some(dt.timestamp());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(stem, fmt) {
        return Some(ndt.and_utc().timestamp());
    }
    if let Ok(nd) = NaiveDate::parse_from_str(stem, fmt) {
        return Some(nd.and_hms_opt(0, 0, 0)?.and_utc().timestamp());
    }
    // Also try the full filename (including extension) — some users'
    // rotators bake the timestamp right up against ".log".
    let full = path.file_name()?.to_str()?;
    if let Ok(nd) = NaiveDate::parse_from_str(full, fmt) {
        return Some(nd.and_hms_opt(0, 0, 0)?.and_utc().timestamp());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_naive_date_from_stem() {
        let p = PathBuf::from("/logs/app-2024-01-15.log");
        let ts = parse_filename_ts(&p, "app-%Y-%m-%d").unwrap();
        // 2024-01-15 UTC midnight
        assert_eq!(ts, 1705276800);
    }

    #[test]
    fn parses_naive_datetime() {
        let p = PathBuf::from("/logs/app-20240115_103000.log");
        let ts = parse_filename_ts(&p, "app-%Y%m%d_%H%M%S").unwrap();
        // 2024-01-15T10:30:00 UTC
        assert_eq!(ts, 1705314600);
    }

    #[test]
    fn returns_none_on_mismatch() {
        let p = PathBuf::from("/logs/no-date-here.log");
        assert!(parse_filename_ts(&p, "app-%Y-%m-%d").is_none());
    }
}
