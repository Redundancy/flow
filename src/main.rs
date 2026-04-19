mod ast;
mod compiler;
mod event;
mod parser;
mod stages;
mod stats;

use clap::Parser;
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The pipeline DSL script to run
    #[arg(short, long)]
    script: String,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    
    // Initialize Rayon thread pool explicitly
    rayon::ThreadPoolBuilder::new()
        .build_global()
        .unwrap_or(());

    let start_time = Instant::now();

    // 1. Parse the DSL script
    let pipeline = match parser::parse(&args.script) {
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
