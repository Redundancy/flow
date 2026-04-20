use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use memchr::{memchr, memmem::Finder};

use crate::event::{Chunk, EventData, CHUNK_SIZE};
use crate::stats::StageStats;

/// Which direction the bound cuts. Runtime compares extracted timestamp
/// (unix seconds) against `bound` and drops the event on the other side.
#[derive(Copy, Clone)]
pub enum Comparison {
    /// Keep when `ts >= bound`.
    AtOrAfter,
    /// Keep when `ts <= bound`.
    AtOrBefore,
}

/// How to pull a unix-seconds timestamp out of a raw event. Built once at
/// pipeline compile time; called on every event.
pub enum Extractor {
    /// JSON-ish: scan raw bytes for `"<field>":` then parse what follows.
    JsonField(Finder<'static>),
    /// Parse an integer or ISO 8601 value starting at offset 0.
    Leading,
    /// Parse the first `[...]` content as integer or ISO 8601.
    Bracketed,
    /// Parse the first `[...]` content as Common Log Format date
    /// (`DD/Mon/YYYY:HH:MM:SS ±ZZZZ`).
    Clf,
}

impl Extractor {
    /// Extract unix seconds. Returns None on any parse failure; the caller
    /// treats that as "not in window" (drop).
    pub fn extract(&self, line: &[u8]) -> Option<i64> {
        match self {
            Extractor::JsonField(finder) => {
                let hit = finder.find(line)?;
                let rest = &line[hit + finder.needle().len()..];
                parse_json_value(rest)
            }
            Extractor::Leading => parse_timestamp_prefix(skip_ws(line)),
            Extractor::Bracketed => {
                let l = memchr(b'[', line)?;
                let r = memchr(b']', &line[l + 1..])?;
                parse_timestamp_prefix(&line[l + 1..l + 1 + r])
            }
            Extractor::Clf => {
                let l = memchr(b'[', line)?;
                let r = memchr(b']', &line[l + 1..])?;
                parse_clf(&line[l + 1..l + 1 + r])
            }
        }
    }
}

/// Scan past ASCII whitespace.
fn skip_ws(s: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    &s[i..]
}

/// Parse a JSON value slice (right after a `"field":`) as a unix timestamp.
/// Handles both bare integers (`1609459400`) and quoted ISO strings
/// (`"2024-01-15T10:30:00Z"`).
fn parse_json_value(s: &[u8]) -> Option<i64> {
    let s = skip_ws(s);
    if s.first().copied() == Some(b'"') {
        // Quoted string: find the closing quote, parse as ISO.
        let end = memchr(b'"', &s[1..])?;
        let inner = std::str::from_utf8(&s[1..1 + end]).ok()?;
        parse_iso(inner)
    } else {
        parse_integer_prefix(s)
    }
}

/// Parse whatever's at the start of `s` as a unix timestamp: try integer
/// first, then ISO 8601. Trailing content is ignored.
fn parse_timestamp_prefix(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    if s[0].is_ascii_digit() && looks_like_iso_after_digits(s) {
        // Leading digits followed by `-` or `/` → likely ISO (`2024-01-15…`)
        // or date-like; hand to ISO parser.
        let end = iso_end(s);
        let candidate = std::str::from_utf8(&s[..end]).ok()?;
        return parse_iso(candidate);
    }
    if s[0].is_ascii_digit() {
        // Pure integer.
        return parse_integer_prefix(s);
    }
    None
}

/// Does `s` look like `YYYY-` or `YYYY/` after the first four digits?
fn looks_like_iso_after_digits(s: &[u8]) -> bool {
    s.len() >= 5
        && s[0].is_ascii_digit()
        && s[1].is_ascii_digit()
        && s[2].is_ascii_digit()
        && s[3].is_ascii_digit()
        && (s[4] == b'-' || s[4] == b'/')
}

/// Return the byte index of the first character that cannot belong to an ISO
/// 8601 timestamp. Conservative — accepts digits, `-`, `:`, `T`, `.`, `Z`,
/// `+`, and space.
fn iso_end(s: &[u8]) -> usize {
    s.iter()
        .position(|&b| {
            !(b.is_ascii_digit()
                || b == b'-'
                || b == b':'
                || b == b'T'
                || b == b'.'
                || b == b'Z'
                || b == b'+'
                || b == b' ')
        })
        .unwrap_or(s.len())
}

/// Parse a leading unsigned integer. Auto-scales obvious milliseconds
/// (values >= 10^12) to seconds.
fn parse_integer_prefix(s: &[u8]) -> Option<i64> {
    let mut n: i64 = 0;
    let mut any = false;
    for &b in s {
        if b.is_ascii_digit() {
            n = n.checked_mul(10)?.checked_add((b - b'0') as i64)?;
            any = true;
        } else {
            break;
        }
    }
    if !any {
        return None;
    }
    // 10^12 ≈ 2001 in ms but year ~33650 in seconds — the boundary is clean.
    if n >= 1_000_000_000_000 {
        Some(n / 1000)
    } else {
        Some(n)
    }
}

/// Parse an ISO 8601 / RFC 3339 string to unix seconds. Tries a few common
/// shapes.
fn parse_iso(s: &str) -> Option<i64> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime};

    let s = s.trim();

    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    // Treat naive datetimes as UTC — consistent with the common
    // "logs are in UTC" convention.
    for fmt in &[
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S,%3f", // Python/Log4j: `2024-01-15 10:30:00,123`
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt.and_utc().timestamp());
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp());
    }
    None
}

/// Parse a Common Log Format date — `15/Jan/2024:14:30:22 +0000`.
fn parse_clf(bytes: &[u8]) -> Option<i64> {
    use chrono::DateTime;
    let s = std::str::from_utf8(bytes).ok()?;
    DateTime::parse_from_str(s, "%d/%b/%Y:%H:%M:%S %z")
        .ok()
        .map(|dt| dt.timestamp())
}

/// The runtime stage. Workers consume chunks, apply the extractor to each
/// Raw event, and forward those inside the window. Structured events pass
/// through unchanged — they'll have been parsed upstream, at which point
/// a VRL-based `filter { .ts > ... }` is the right tool.
pub fn timewindow_stage(
    rx: Receiver<Chunk>,
    tx: Sender<Chunk>,
    extractor: Arc<Extractor>,
    bound: i64,
    cmp: Comparison,
    stats: Arc<StageStats>,
) {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = rx.clone();
            let tx = tx.clone();
            let stats = stats.clone();
            let extractor = extractor.clone();

            s.spawn(move || {
                loop {
                    let t_recv = Instant::now();
                    let chunk = match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    stats.add_recv_wait(t_recv.elapsed());
                    stats.add_in(chunk.len() as u64);

                    let mut out: Chunk = Vec::with_capacity(CHUNK_SIZE);
                    stats.time_work(|| {
                        for event in chunk {
                            let keep = match &event.data {
                                EventData::Raw(line) => match extractor.extract(line) {
                                    Some(ts) => match cmp {
                                        Comparison::AtOrAfter => ts >= bound,
                                        Comparison::AtOrBefore => ts <= bound,
                                    },
                                    None => false, // drop unparseable — the user asked for a window
                                },
                                EventData::Structured(_) => true, // let downstream VRL decide
                            };
                            if keep {
                                out.push(event);
                            }
                        }
                    });

                    if !out.is_empty() {
                        let emitted = out.len() as u64;
                        let t_send = Instant::now();
                        if tx.send(out).is_err() {
                            break;
                        }
                        stats.add_send_wait(t_send.elapsed());
                        stats.add_out(emitted);
                    }
                }
            });
        }
    });
}

/// Compile a `TimeSource` into a runtime extractor. Field paths are lowered
/// to a pre-built `memmem::Finder` over `"<name>":` so the hot loop just
/// indexes into SIMD code.
pub fn compile_extractor(source: &crate::ast::TimeSource) -> Extractor {
    match source {
        crate::ast::TimeSource::Field(path) => {
            // `.ts` → strip the leading `.` → needle is `"ts":`.
            let name = path.trim_start_matches('.');
            let needle = format!("\"{}\":", name);
            Extractor::JsonField(Finder::new(needle.as_bytes()).into_owned())
        }
        crate::ast::TimeSource::Leading => Extractor::Leading,
        crate::ast::TimeSource::Bracketed => Extractor::Bracketed,
        crate::ast::TimeSource::Clf => Extractor::Clf,
    }
}

/// Resolve a DSL time string (`"1h ago"`, `"2024-01-15"`, `"now"`, etc.) to
/// a unix-seconds instant. Called once at pipeline compile time.
pub fn resolve_time(s: &str) -> anyhow::Result<i64> {
    let s = s.trim();

    if s == "now" {
        return Ok(chrono::Utc::now().timestamp());
    }

    if let Some(rest) = s.strip_suffix(" ago") {
        return resolve_relative(rest.trim());
    }

    parse_iso(s).ok_or_else(|| anyhow::anyhow!("could not parse time value: {:?}", s))
}

fn resolve_relative(s: &str) -> anyhow::Result<i64> {
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: i64 = num
        .parse()
        .map_err(|_| anyhow::anyhow!("bad relative time {:?}", s))?;
    let seconds = match unit.trim() {
        "s" | "sec" | "secs" | "second" | "seconds" => n,
        "m" | "min" | "mins" | "minute" | "minutes" => n * 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => n * 3600,
        "d" | "day" | "days" => n * 86400,
        "w" | "week" | "weeks" => n * 604800,
        _ => anyhow::bail!("unknown time unit {:?} in {:?}", unit, s),
    };
    Ok(chrono::Utc::now().timestamp() - seconds)
}
