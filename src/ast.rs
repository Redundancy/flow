#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    /// Recursive file discovery.
    ///
    /// `name_ts` (opt-in) is a chrono strftime describing how to parse a
    /// timestamp out of each filename's stem. When set AND the pipeline
    /// contains a time-window stage, the glob prunes files whose filename
    /// timestamp is outside `[since, until]` *before* they are read. The
    /// prune is fail-safe: files without a parseable name timestamp, and
    /// files we can't confidently place outside the window, always pass
    /// through — a wrong strftime silently degrades to no pruning, never
    /// to dropped events.
    Glob { path: String, name_ts: Option<String> },
    /// Line-oriented mmap reader.
    ///
    /// `ordered` (opt-in) is a user promise that each file's records are
    /// already in timestamp order. When set AND the pipeline has a
    /// time-window stage, the reader skips past the out-of-window prefix
    /// and stops the moment a line falls past `until`. UNLIKE `name_ts`,
    /// this hint is NOT fail-safe: an unordered file with `ordered` set
    /// can silently drop events. Document at the callsite.
    ReadLines { ordered: bool },
    ReadFile,
    Map(String),
    Filter(String),
    Fold {
        by: Vec<String>,
        /// Initial state program — run once per new group key to seed the
        /// accumulator (mutates `.`). Freed from `?? 0` boilerplate and lets
        /// the reduce block see a concretely typed state on first event.
        init: String,
        /// Per-event accumulator program. `.` is the mutable state for the
        /// group, `%` is the incoming event.
        reduce: String,
    },
    Discover(String),
    /// SIMD-accelerated literal-substring filter. Bypasses VRL entirely
    /// — matches against the raw payload bytes. A single pattern uses
    /// `memchr::memmem::Finder`; multiple patterns use Aho-Corasick
    /// (one-pass multi-literal scan, same engine ripgrep uses for
    /// literal alternations).
    ///
    /// `context` (default 0) requests grep-style surround: when > 0 the
    /// compiler routes this stage through a dedicated single-worker
    /// context stage that emits `context` lines before and `context`
    /// lines after each match in addition to the match itself.
    Search { patterns: Vec<String>, context: usize },
    /// Keep events whose timestamp is >= the resolved bound.
    Since { source: TimeSource, time: String },
    /// Keep events whose timestamp is <= the resolved bound.
    Until { source: TimeSource, time: String },
    /// Sugar for `since <source> <from> | until <source> <to>` — lowered
    /// to two consecutive time-window ops by the compiler. The DSL form
    /// `between .ts "X" .. "Y"` keeps the interval visually tight and
    /// removes the risk of mis-spelling the source twice.
    Between { source: TimeSource, from: String, to: String },
    /// Sort events by a VRL-evaluated integer key. A barrier stage — all
    /// upstream events must arrive before any can be emitted. `limit` turns
    /// on the bounded-heap top-K path instead of a full sort.
    Sort { by: String, desc: bool, limit: Option<usize> },
}

/// How to locate the timestamp in an event's raw bytes. Determined at parse
/// time from the DSL source; one of these becomes the extractor used by the
/// runtime stage.
#[derive(Debug, Clone, PartialEq)]
pub enum TimeSource {
    /// `.field` — a JSON-shaped needle scan for `"field":` (bare name).
    Field(String),
    /// `@leading` — timestamp is the first token on the line (unix int
    /// or ISO-prefixed string). Covers Python/Log4j/Logback/unix app logs.
    Leading,
    /// `@bracketed` — first `[...]` content parsed as unix int or ISO.
    Bracketed,
    /// `@clf` — Apache / nginx Common Log Format: first `[...]` content
    /// parsed as `DD/Mon/YYYY:HH:MM:SS ±ZZZZ`.
    Clf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
}
