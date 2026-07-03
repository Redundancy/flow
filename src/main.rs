mod ast;
mod compiler;
mod config;
mod event;
mod mcp;
mod parser;
mod preprocess;
mod stages;
mod stats;
mod yaml_ext;

use clap::Parser;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Inline DSL script. Mutually exclusive with --script-file and the
    /// positional form.
    #[arg(short, long, conflicts_with_all = ["script_file", "script_pos"])]
    script: Option<String>,

    /// Path to a file containing the DSL script. Preferred for multi-line
    /// scripts where shell quoting of --script becomes brittle. `-` reads
    /// the script from stdin.
    #[arg(long, conflicts_with = "script_pos")]
    script_file: Option<PathBuf>,

    /// Inline DSL script as a positional argument. Use `-` to read from
    /// stdin explicitly. If omitted entirely and stdin is a pipe, the
    /// script is read from stdin automatically.
    script_pos: Option<String>,

    /// Start an MCP (Model Context Protocol) server on stdio, exposing
    /// `flow_run` and `flow_help` tools. When set, all other script
    /// arguments are ignored; the process becomes a JSON-RPC server
    /// speaking newline-delimited messages on stdin/stdout.
    #[arg(long)]
    mcp: bool,
}

fn read_stdin() -> anyhow::Result<String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| anyhow::anyhow!("failed to read script from stdin: {}", e))?;
    Ok(buf)
}

/// Where the script originated. Used by the preprocessor to resolve
/// `include "…"` relative to the including file, or (for stdin / inline)
/// relative to the CWD.
enum ScriptOrigin {
    File(PathBuf),
    Stdin,
    Inline,
}

fn load_script(args: Args) -> anyhow::Result<(String, ScriptOrigin)> {
    if let Some(s) = args.script {
        return Ok((s, ScriptOrigin::Inline));
    }
    if let Some(p) = args.script_file {
        if p == Path::new("-") {
            return Ok((read_stdin()?, ScriptOrigin::Stdin));
        }
        let src = std::fs::read_to_string(&p)
            .map_err(|e| anyhow::anyhow!("failed to read {:?}: {}", p, e))?;
        return Ok((src, ScriptOrigin::File(p)));
    }
    if let Some(s) = args.script_pos {
        if s == "-" {
            return Ok((read_stdin()?, ScriptOrigin::Stdin));
        }
        return Ok((s, ScriptOrigin::Inline));
    }
    if !std::io::stdin().is_terminal() {
        return Ok((read_stdin()?, ScriptOrigin::Stdin));
    }
    anyhow::bail!(
        "no script provided — pass it as a positional argument, via --script / --script-file, or on stdin"
    );
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // Initialize Rayon thread pool explicitly
    rayon::ThreadPoolBuilder::new()
        .build_global()
        .unwrap_or(());

    // MCP mode short-circuits the normal script-loading path — the
    // server owns stdin/stdout and runs pipelines per tool call. The
    // rayon pool is already initialised above, so per-request runs
    // reuse it without re-init cost.
    if args.mcp {
        return mcp::run_stdio_server();
    }

    let start_time = Instant::now();

    let (raw_src, origin) = load_script(args)?;

    // Preprocessor pass: auto-include ./lib.flow if present, expand any
    // explicit `include "…"` directives, collect `macro` declarations,
    // and splice `&name(…)` invocations. Produces a string the existing
    // chumsky parser accepts unchanged.
    let cwd = std::env::current_dir()?;
    let origin_path: Option<&Path> = match &origin {
        ScriptOrigin::File(p) => Some(p.as_path()),
        _ => None,
    };
    let script_src = preprocess::expand(&raw_src, origin_path, &cwd)?;

    // 1. Parse the DSL script
    let pipeline = match parser::parse(&script_src) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("DSL Syntax Error: {}", e);
            }
            anyhow::bail!("Failed to parse pipeline script.");
        }
    };

    eprintln!("Parsed Pipeline: {:#?}", pipeline);

    // 2. Compile and run the pipeline
    compiler::compile_and_run(pipeline)?;

    let elapsed = start_time.elapsed();
    eprintln!("Execution Complete in {:?}", elapsed);

    Ok(())
}
