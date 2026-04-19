use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use clap::Parser;
use rayon::prelude::*;

#[derive(Parser, Debug)]
#[command(author, version, about = "Generate benchmark corpora for flow", long_about = None)]
struct Args {
    /// Output directory root
    #[arg(short, long, default_value = "bench_data")]
    out_dir: PathBuf,

    /// Base random seed (each file derives its seed from this)
    #[arg(short, long, default_value_t = 42)]
    seed: u64,

    /// Comma-separated formats: text, json-small, jsonl, or all
    #[arg(long, default_value = "all")]
    format: String,

    /// Comma-separated sizes: small, medium, large, or all
    #[arg(long, default_value = "all")]
    size: String,

    /// Regenerate even if a corpus has a `.done` marker
    #[arg(long)]
    force: bool,
}

const ALL_FORMATS: &[&str] = &["text", "json-small", "jsonl"];
const ALL_SIZES: &[&str] = &["small", "medium", "large"];

const LEVELS: &[&str] = &["INFO", "WARN", "ERROR", "DEBUG", "FATAL"];
const COMPONENTS: &[&str] = &["db", "api", "auth", "worker", "frontend"];
const REGIONS: &[&str] = &["us-east", "us-west", "eu-central", "ap-south"];

/// Small PCG32 PRNG — no dependency, deterministic for a given seed.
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
        self.state = oldstate
            .wrapping_mul(6364136223846793005)
            .wrapping_add(self.inc);
        let xorshifted = (((oldstate >> 18) ^ oldstate) >> 27) as u32;
        let rot = (oldstate >> 59) as u32;
        (xorshifted >> rot) | (xorshifted << ((rot.wrapping_neg()) & 31))
    }
}

/// (num_files, lines_per_file) for each (format, size) pair.
fn corpus_shape(format: &str, size: &str) -> (usize, usize) {
    match (format, size) {
        ("text", "small")         => (10,       10_000),
        ("text", "medium")        => (100,      10_000),
        ("text", "large")         => (300,      10_000),
        ("json-small", "small")   => (1_000,    1),
        ("json-small", "medium")  => (10_000,   1),
        ("json-small", "large")   => (100_000,  1),
        ("jsonl", "small")        => (10,       4_000),
        ("jsonl", "medium")       => (50,       8_000),
        ("jsonl", "large")        => (150,      8_000),
        _ => unreachable!("validated by parse_selection"),
    }
}

fn file_ext(format: &str) -> &'static str {
    match format {
        "text" => "log",
        "json-small" => "json",
        "jsonl" => "jsonl",
        _ => unreachable!(),
    }
}

fn parse_selection(arg: &str, all: &[&str]) -> anyhow::Result<Vec<String>> {
    if arg == "all" {
        return Ok(all.iter().map(|s| s.to_string()).collect());
    }
    let picked: Vec<String> = arg.split(',').map(|s| s.trim().to_string()).collect();
    for p in &picked {
        if !all.contains(&p.as_str()) {
            anyhow::bail!("unknown value {:?}; allowed: {:?} or 'all'", p, all);
        }
    }
    Ok(picked)
}

fn write_text_record<W: Write>(w: &mut W, rng: &mut Pcg32, j: usize) -> std::io::Result<()> {
    let ts = 1_600_000_000u64 + (rng.next_u32() % 10_000_000) as u64;
    let level = LEVELS[(rng.next_u32() as usize) % LEVELS.len()];
    let component = COMPONENTS[(rng.next_u32() as usize) % COMPONENTS.len()];
    let latency = rng.next_u32() % 5000;
    writeln!(w, "{} [{}] {} - processed request {} in {}ms", ts, level, component, j, latency)
}

fn write_json_record<W: Write>(w: &mut W, rng: &mut Pcg32, j: usize) -> std::io::Result<()> {
    let ts = 1_600_000_000u64 + (rng.next_u32() % 10_000_000) as u64;
    let level = LEVELS[(rng.next_u32() as usize) % LEVELS.len()];
    let component = COMPONENTS[(rng.next_u32() as usize) % COMPONENTS.len()];
    let latency = rng.next_u32() % 5000;
    let user_id = rng.next_u32() % 100_000;
    let region = REGIONS[(rng.next_u32() as usize) % REGIONS.len()];
    writeln!(
        w,
        r#"{{"ts":{},"level":"{}","component":"{}","latency_ms":{},"msg":"processed request {}","meta":{{"user_id":{},"region":"{}"}}}}"#,
        ts, level, component, latency, j, user_id, region
    )
}

fn generate_corpus(
    dir: &Path,
    format: &str,
    num_files: usize,
    lines_per_file: usize,
    base_seed: u64,
    force: bool,
) -> anyhow::Result<()> {
    let marker = dir.join(".done");
    if marker.exists() && !force {
        println!("[skip] {} (use --force to regenerate)", dir.display());
        return Ok(());
    }

    std::fs::create_dir_all(dir)?;
    let ext = file_ext(format);
    let total_bytes = AtomicU64::new(0);

    let start = Instant::now();

    (0..num_files).into_par_iter().try_for_each(|i| -> anyhow::Result<()> {
        let path = dir.join(format!("log_{:06}.{}", i, ext));
        // Seed per-file so parallel generation is deterministic.
        let mut rng = Pcg32::new(base_seed.wrapping_add(i as u64).wrapping_mul(2654435761), 1);
        let file = File::create(&path)?;
        let mut writer = BufWriter::new(file);

        for j in 0..lines_per_file {
            match format {
                "text" => write_text_record(&mut writer, &mut rng, j)?,
                "json-small" | "jsonl" => write_json_record(&mut writer, &mut rng, j)?,
                _ => unreachable!(),
            }
        }
        writer.flush()?;

        let sz = std::fs::metadata(&path)?.len();
        total_bytes.fetch_add(sz, Ordering::Relaxed);
        Ok(())
    })?;

    std::fs::write(&marker, "")?;

    let elapsed = start.elapsed();
    let bytes = total_bytes.load(Ordering::Relaxed);
    println!(
        "[done] {:<40} {:>6} files, {:>8.2} MB, in {:>6.2}s",
        dir.display().to_string(),
        num_files,
        bytes as f64 / 1_048_576.0,
        elapsed.as_secs_f64()
    );
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let formats = parse_selection(&args.format, ALL_FORMATS)?;
    let sizes = parse_selection(&args.size, ALL_SIZES)?;

    for format in &formats {
        for size in &sizes {
            let (files, lines) = corpus_shape(format, size);
            let dir = args.out_dir.join(format).join(size);
            generate_corpus(&dir, format, files, lines, args.seed, args.force)?;
        }
    }

    Ok(())
}
