//! `flow` as a library: parse and run flow DSL pipelines from Rust code
//! without shelling out to the CLI binary or the MCP server. See the
//! crate's README for the DSL itself — this crate-level doc covers the
//! Rust API surface.
//!
//! ```no_run
//! let pipeline = flow::parse(r#"glob("logs") | read_lines | count"#).unwrap();
//! flow::compile_and_run(pipeline).unwrap();
//! ```
//!
//! To capture events programmatically instead of printing to stdout —
//! e.g. embedding flow in another Rust program — use
//! [`compiler::EventSink::Collect`] via [`compile_and_run_with_sink`].
//! [`mcp::run_stdio_server`] is itself just such a consumer: it's the
//! same building blocks this crate exposes, wired to JSON-RPC over
//! stdio instead of a `fn main`.
//!
//! Scripts written with `include` / `macro` directives should be run
//! through [`preprocess::expand`] before [`parse`] — the CLI binary
//! does this automatically; library consumers that skip it simply get
//! plain DSL with no macro/include support, which is fine if the
//! script doesn't use those features.
//!
//! To build a `Pipeline` without parsing DSL text at all, use
//! [`PipelineBuilder`]:
//!
//! ```
//! let pipeline = flow::PipelineBuilder::new()
//!     .glob("logs")
//!     .read_lines()
//!     .search("ERROR")
//!     .count()
//!     .build();
//! ```

pub mod ast;
pub mod builder;
pub mod compiler;
pub mod config;
pub mod event;
pub mod mcp;
pub mod parser;
pub mod preprocess;
pub mod stages;
pub mod stats;
pub mod yaml_ext;

// Flattened re-exports for the handful of entry points most library
// consumers need, so `flow::parse(...)` / `flow::compile_and_run(...)`
// work without spelling out the submodule path. Everything else
// (custom sinks, individual VRL compile functions, stage internals) is
// still reachable through the full `pub mod` paths above.
pub use ast::{Pipeline, Stage, TimeSource};
pub use builder::PipelineBuilder;
pub use compiler::{compile_and_run, compile_and_run_with_sink, EventSink};
pub use event::{Chunk, Event, EventData, FileMetadata};
pub use parser::parse;
