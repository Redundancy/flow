mod ast;
mod compiler;
mod config;
mod event;
mod parser;
mod stages;
mod stats;

use clap::Parser;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Inline DSL script. Mutually exclusive with --script-file.
    #[arg(short, long, conflicts_with = "script_file")]
    script: Option<String>,

    /// Path to a file containing the DSL script. Preferred for multi-line
    /// scripts where shell quoting of --script becomes brittle.
    #[arg(long)]
    script_file: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    
    // Initialize Rayon thread pool explicitly
    rayon::ThreadPoolBuilder::new()
        .build_global()
        .unwrap_or(());

    let start_time = Instant::now();

    let script_src = match (args.script, args.script_file) {
        (Some(s), _) => s,
        (None, Some(p)) => std::fs::read_to_string(&p)
            .map_err(|e| anyhow::anyhow!("failed to read {:?}: {}", p, e))?,
        (None, None) => anyhow::bail!("must provide --script or --script-file"),
    };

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
