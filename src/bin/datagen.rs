use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use clap::Parser;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Output directory for benchmark data
    #[arg(short, long, default_value = "bench_data")]
    out_dir: PathBuf,

    /// Random seed for deterministic generation
    #[arg(short, long, default_value_t = 42)]
    seed: u64,

    /// Total number of lines to generate
    #[arg(short, long, default_value_t = 1_000_000)]
    lines: usize,
    
    /// Number of files to split the lines across
    #[arg(short, long, default_value_t = 100)]
    files: usize,
}

// Simple PCG random number generator for zero-dependency deterministic generation
struct Pcg32 {
    state: u64,
    inc: u64,
}

impl Pcg32 {
    fn new(seed: u64, seq: u64) -> Self {
        let mut pcg = Pcg32 { state: 0, inc: (seq << 1) | 1 };
        pcg.next_u32();
        pcg.state = pcg.state.wrapping_add(seed);
        pcg.next_u32();
        pcg
    }

    fn next_u32(&mut self) -> u32 {
        let oldstate = self.state;
        self.state = oldstate.wrapping_mul(6364136223846793005).wrapping_add(self.inc);
        let xorshifted = (((oldstate >> 18) ^ oldstate) >> 27) as u32;
        let rot = (oldstate >> 59) as u32;
        (xorshifted >> rot) | (xorshifted << ((rot.wrapping_neg()) & 31))
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    
    std::fs::create_dir_all(&args.out_dir)?;
    
    let mut rng = Pcg32::new(args.seed, 1);
    
    let lines_per_file = args.lines / args.files;
    
    let levels = ["INFO", "WARN", "ERROR", "DEBUG", "FATAL"];
    let components = ["db", "api", "auth", "worker", "frontend"];
    
    println!("Generating {} files with {} lines each in {:?}", args.files, lines_per_file, args.out_dir);
    
    for i in 0..args.files {
        let path = args.out_dir.join(format!("log_{:04}.log", i));
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        
        for j in 0..lines_per_file {
            let ts = 1600000000 + rng.next_u32() % 10000000;
            let level = levels[(rng.next_u32() as usize) % levels.len()];
            let component = components[(rng.next_u32() as usize) % components.len()];
            let latency = rng.next_u32() % 5000;
            
            writeln!(writer, "{} [{}] {} - processed request {} in {}ms", ts, level, component, j, latency)?;
        }
    }
    
    println!("Data generation complete.");
    Ok(())
}
