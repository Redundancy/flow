//! Tuning knobs with documented defaults and env-var overrides.
//!
//! Each value is read from the environment once on first access and cached
//! for the process lifetime, so callers can use the getters freely in
//! hot-path setup without paying repeated `env::var` cost.
//!
//! Defaults were chosen by benchmarking on a chained workload (search +
//! since + count over text/{small,medium,large}); the `FLOW_*` env vars
//! exist so anyone whose workload or hardware differs can validate or
//! re-tune without recompiling.

use std::sync::OnceLock;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Events carried across a stage boundary in one chunk.
///
/// Too small: per-chunk overhead (channel send/recv atomics, stats
/// batching, VRL scratch setup) dominates.
/// Too large: a single worker holds the pipeline longer, cache residency
/// suffers on the inner loop, tail latency grows.
///
/// Comparable systems: DuckDB 2048, Polars 1024–4096, ClickHouse 65536.
/// Default: 1024.
pub fn chunk_size() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| env_usize("FLOW_CHUNK_SIZE", 1024))
}

/// Depth of the bounded channel between adjacent (non-fused) stages,
/// measured in chunks. The total in-flight event budget per channel is
/// `chunk_size() * channel_depth()`.
///
/// Too shallow: producers stall waiting for consumers.
/// Too deep: memory balloons and tail latency grows.
///
/// Default: 32 (≈ 32 k events in flight per hop at CHUNK_SIZE=1024).
pub fn channel_depth() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| env_usize("FLOW_CHANNEL_DEPTH", 32))
}

/// Number of hash shards in the fold stage. Each shard owns one mutex
/// plus one hashmap. Per-chunk we bucket events by shard index and take
/// each shard's lock exactly once, so contention is a function of how
/// many shards have work in a single chunk.
///
/// Too few: multiple workers queue on the same mutex.
/// Too many: each worker allocates more per-chunk bucket Vecs and the
/// shard table itself gets bigger.
///
/// Default: 32 — comfortable for ≤16-core machines.
pub fn fold_shards() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| env_usize("FLOW_FOLD_SHARDS", 32))
}

/// File-size threshold (bytes) below which `read_lines` / `read_file`
/// use a heap buffer instead of `mmap`. Below ~page-size, mmap setup
/// costs more than a plain read.
///
/// Default: 16 KiB.
pub fn tiny_file_threshold() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("FLOW_TINY_FILE_THRESHOLD_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(16 * 1024)
    })
}
