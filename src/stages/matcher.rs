//! Literal-substring matcher used by `search` and `search ... context N`.
//!
//! Collapses one-vs-many pattern dispatch into a single `is_match` call
//! at the hot loop. The single-pattern case keeps the tighter
//! `memchr::memmem::Finder` (a compiled SIMD literal finder); multiple
//! patterns run under Aho-Corasick — the standard multi-literal
//! single-pass scanner (same engine ripgrep uses for `-F` with multiple
//! `-e` arguments). Both paths are SIMD-accelerated on x86-64 with AVX2.

use aho_corasick::AhoCorasick;
use memchr::memmem::Finder;

pub enum SearchMatcher {
    /// Hot-path fast case: one literal, compiled memmem finder.
    Single(Finder<'static>),
    /// Two or more literals: shared Aho-Corasick automaton, one pass
    /// per line regardless of pattern count.
    Multi(AhoCorasick),
}

impl SearchMatcher {
    pub fn new(patterns: &[String]) -> Self {
        match patterns.len() {
            0 => panic!("SearchMatcher: at least one pattern required"),
            1 => Self::Single(Finder::new(patterns[0].as_bytes()).into_owned()),
            _ => Self::Multi(
                AhoCorasick::new(patterns.iter().map(|s| s.as_bytes()))
                    .expect("Aho-Corasick compilation should not fail for non-empty literal set"),
            ),
        }
    }

    #[inline]
    pub fn is_match(&self, haystack: &[u8]) -> bool {
        match self {
            Self::Single(f) => f.find(haystack).is_some(),
            Self::Multi(ac) => ac.is_match(haystack),
        }
    }
}
