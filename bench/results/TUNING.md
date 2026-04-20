# Tuning — validated defaults

Every magic number in the runtime is exposed as a `FLOW_*` environment
variable (see `src/config.rs`). Below are sweeps against the chained
(`search | since | count`) and `group-by-level` workloads on text/medium
and jsonl/medium, validating that the defaults are in the flat part of
the curve and pinning down when you might reasonably deviate.

## `FLOW_CHUNK_SIZE` — events per chunk (default **1024**)

Workload: chained on text/medium (1 M input lines, 200 k after search,
116 k after the time window).

| chunk | wall | CPU (user) |
|---:|---:|---:|
| 64 | 97.5 ms | 437 ms |
| 256 | 71.5 ms | 184 ms |
| **1024** | **56.1 ms** | **137 ms** |
| 4096 | 55.7 ms | 134 ms |
| 16384 | 59.3 ms | 142 ms |

Sweet spot: 1024–4096. At 64 we pay 75 % more wall-clock and 3× the CPU
to move the same data (overhead-bound). At 16384 the inner loop starts
losing cache residency. The 1024 default is safe; only reach for
`FLOW_CHUNK_SIZE=4096` if your CPU has a big L2 and you're feeding it
from fast I/O.

## `FLOW_FOLD_SHARDS` — fold hashmap shards (default **32**)

### group-by-level (5 distinct keys)

| shards | wall |
|---:|---:|
| 1 | 242 ms |
| **4** | **228 ms** |
| 16 | 230 ms |
| 32 | 230 ms |
| 128 | 230 ms |

1 → 4 saves 14 ms of contention; beyond 4 the curve is flat (5 groups
always hit 5 distinct shards).

### count-error (1 distinct key — degenerate `count`)

| shards | wall |
|---:|---:|
| 1 | 126.9 ms |
| 4 | 128.3 ms |
| 32 | 128.8 ms |
| 128 | 126.9 ms |

**No measurable difference** regardless of shard count. The per-chunk
shard-batching means one global key still takes only one lock
acquisition per chunk — shard count doesn't enter the picture for the
degenerate case. 32 is safe everywhere; 4 would save a tiny amount of
per-worker allocation for pipelines that `fold by` very few keys.

## `FLOW_CHANNEL_DEPTH` — chunks buffered per inter-stage channel (default **32**)

Not swept yet in this round — every adjacent pure-CPU pair is fused
into one worker pool already, so the channels that matter are the ones
between `read_lines`/`read_file`, the fused super-stage, and `fold`.
Default of 32 (≈ 32 k events buffered per hop at `CHUNK_SIZE=1024`)
hasn't shown backpressure stalls in any bench to date; worth a sweep
if someone observes producer/consumer imbalance.

## `FLOW_TINY_FILE_THRESHOLD_BYTES` — mmap-vs-buffer cutoff (default **16 KiB**)

Baseline intuition: below a page or two, mmap setup dominates over the
actual read. The json-small corpus (files ~200 B) exercises the
buffer path. Not formally swept; worth revisiting if someone profiles
the `read_lines` stage on an all-tiny corpus.

## How to sweep

`bench/sweep.ps1` runs hyperfine against one DSL file while sweeping
one env var:

```
powershell -NoProfile -File bench/sweep.ps1 `
  -Var FLOW_CHUNK_SIZE `
  -Values @(64,256,1024,4096,16384) `
  -Script bench\expanded\chained-medium.dsl
```

The script clears the other two tunables so each run uses only the
single override.
