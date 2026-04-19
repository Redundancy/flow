#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Glob(String),
    ReadLines,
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
    /// SIMD-accelerated literal-substring filter. Bypasses VRL entirely:
    /// matches directly against the raw payload bytes using
    /// `memchr::memmem::Finder` so a hit costs tens of ns instead of the
    /// ~2.7 µs VRL `contains` path.
    Search(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
}
