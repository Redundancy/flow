//! Fluent `Pipeline` construction without going through the DSL parser.
//!
//! `Stage` / `Pipeline` are public structs already (Rust makes every
//! field of a public enum's variants public too), so a Rust caller can
//! always build a `Pipeline` by hand: `Pipeline { stages: vec![Stage::Glob
//! { path: ..., name_ts: None }, ...] }`. This module exists for
//! ergonomics on top of that, not to unlock something otherwise
//! impossible: one method per DSL stage, plus the same sugar the DSL
//! parser lowers at parse time (`count`, `parse_json`,
//! `parse_frontmatter`) — see [`crate::parser`] for the DSL-side
//! shapes this mirrors exactly, kept in parity by
//! `tests::builder_matches_parser_sugar` below.
//!
//! ```
//! use flow::PipelineBuilder;
//!
//! let pipeline = PipelineBuilder::new()
//!     .glob("logs")
//!     .read_lines()
//!     .search("ERROR")
//!     .count()
//!     .build();
//! ```

use crate::ast::{Pipeline, Stage, TimeSource};

/// Consuming, chainable builder for [`Pipeline`]. Each method appends
/// one stage and returns `Self`, mirroring the DSL's `|`-joined stage
/// sequence in method-call form. Call [`build`](Self::build) to obtain
/// the finished `Pipeline`.
#[derive(Debug, Default, Clone)]
pub struct PipelineBuilder {
    stages: Vec<Stage>,
}

impl PipelineBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an already-constructed `Stage` — an escape hatch for any
    /// shape this builder doesn't have a named method for yet.
    pub fn stage(mut self, stage: Stage) -> Self {
        self.stages.push(stage);
        self
    }

    pub fn glob(self, path: impl Into<String>) -> Self {
        self.stage(Stage::Glob { path: path.into(), name_ts: None })
    }

    /// `glob` with the `name_ts` filename-timestamp pruning hint (see
    /// [`Stage::Glob`]'s docs for the fail-safe pruning semantics).
    pub fn glob_with_name_ts(self, path: impl Into<String>, name_ts: impl Into<String>) -> Self {
        self.stage(Stage::Glob { path: path.into(), name_ts: Some(name_ts.into()) })
    }

    pub fn read_lines(self) -> Self {
        self.stage(Stage::ReadLines { ordered: false })
    }

    /// `read_lines ordered` — see [`Stage::ReadLines`]'s docs for the
    /// NOT-fail-safe correctness caveat before setting this.
    pub fn read_lines_ordered(self) -> Self {
        self.stage(Stage::ReadLines { ordered: true })
    }

    pub fn read_file(self) -> Self {
        self.stage(Stage::ReadFile)
    }

    pub fn map(self, vrl: impl Into<String>) -> Self {
        self.stage(Stage::Map(vrl.into()))
    }

    pub fn filter(self, vrl: impl Into<String>) -> Self {
        self.stage(Stage::Filter(vrl.into()))
    }

    /// Sugar matching the DSL's bare `parse_json` keyword.
    pub fn parse_json(self) -> Self {
        self.map(". = parse_json!(.)")
    }

    /// Sugar matching the DSL's bare `parse_frontmatter` keyword.
    pub fn parse_frontmatter(self) -> Self {
        self.map(". = parse_frontmatter!(.)")
    }

    pub fn fold(
        self,
        by: Vec<String>,
        init: impl Into<String>,
        reduce: impl Into<String>,
    ) -> Self {
        self.stage(Stage::Fold { by, init: init.into(), reduce: reduce.into() })
    }

    /// Sugar matching the DSL's bare `count` keyword (no `by`).
    pub fn count(self) -> Self {
        self.fold(Vec::new(), ".count = 0", ".count = .count + 1")
    }

    /// Sugar matching the DSL's `count by <fields>`.
    pub fn count_by(self, by: Vec<String>) -> Self {
        self.fold(by, ".count = 0", ".count = .count + 1")
    }

    pub fn discover(self, path_expr: impl Into<String>) -> Self {
        self.stage(Stage::Discover(path_expr.into()))
    }

    pub fn search(self, pattern: impl Into<String>) -> Self {
        self.stage(Stage::Search { patterns: vec![pattern.into()], context: 0 })
    }

    pub fn search_many(self, patterns: Vec<String>) -> Self {
        self.stage(Stage::Search { patterns, context: 0 })
    }

    pub fn search_with_context(self, pattern: impl Into<String>, context: usize) -> Self {
        self.stage(Stage::Search { patterns: vec![pattern.into()], context })
    }

    pub fn since(self, source: TimeSource, time: impl Into<String>) -> Self {
        self.stage(Stage::Since { source, time: time.into() })
    }

    pub fn until(self, source: TimeSource, time: impl Into<String>) -> Self {
        self.stage(Stage::Until { source, time: time.into() })
    }

    pub fn between(
        self,
        source: TimeSource,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Self {
        self.stage(Stage::Between { source, from: from.into(), to: to.into() })
    }

    pub fn sort_by(self, path: impl Into<String>, desc: bool, limit: Option<usize>) -> Self {
        self.stage(Stage::Sort { by: path.into(), desc, limit })
    }

    pub fn build(self) -> Pipeline {
        Pipeline { stages: self.stages }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser;

    /// Every sugar method must lower to exactly the `Stage` the DSL
    /// parser produces for the equivalent script — this is what keeps
    /// the builder's sugar from silently drifting out of sync with
    /// `parser.rs` as the DSL evolves.
    #[test]
    fn builder_matches_parser_sugar() {
        let cases: &[(&str, PipelineBuilder)] = &[
            ("count", PipelineBuilder::new().count()),
            ("count by .a, .b", PipelineBuilder::new().count_by(vec![".a".into(), ".b".into()])),
            ("parse_json", PipelineBuilder::new().parse_json()),
            ("parse_frontmatter", PipelineBuilder::new().parse_frontmatter()),
        ];
        for (script, builder) in cases {
            let parsed = parser::parse(script).unwrap_or_else(|e| {
                panic!("failed to parse {script:?}: {e:?}")
            });
            assert_eq!(
                parsed.stages,
                builder.clone().build().stages,
                "builder/parser mismatch for {script:?}"
            );
        }
    }

    #[test]
    fn full_pipeline_matches_parser() {
        let script = r#"glob("logs") | read_lines | search "ERROR" | count"#;
        let parsed = parser::parse(script).unwrap();
        let built = PipelineBuilder::new()
            .glob("logs")
            .read_lines()
            .search("ERROR")
            .count()
            .build();
        assert_eq!(parsed.stages, built.stages);
    }

    #[test]
    fn escape_hatch_stage_method_appends_raw_variant() {
        let built = PipelineBuilder::new()
            .stage(Stage::ReadFile)
            .build();
        assert_eq!(built.stages, vec![Stage::ReadFile]);
    }
}
