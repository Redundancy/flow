# TODO

## Language / semantics

- ~~**Fold: `init` + `reduce` instead of `??` initial-state pattern.**~~ Done.
  `fold by <fields> init { ... } reduce { ... }` is the new syntax. Init
  is evaluated once at pipeline compile time to (a) seed every group
  without re-running VRL at runtime and (b) provide a concrete `Kind`
  to the reduce block, so `.count + 1` type-checks without any `?? 0`
  noise.

## Performance

- ~~**SIMD-accelerated `search "literal"` stage.**~~ Done (memchr::memmem).

- ~~**Chunked events on channels.**~~ Done (CHUNK_SIZE = 1024).

- ~~**Per-chunk shard batching in fold.**~~ Done. Events are bucketed by
  target shard before locking; each shard's mutex is taken exactly once
  per chunk. `fold by []` (single shard) drops from
  O(events-per-chunk) lock acquisitions to O(1).

- **Stage fusion for adjacent pure-CPU stages.** A run of contiguous
  `filter` / `map` / `search` stages has no reason to cross a channel
  between them — they are all per-event pure functions. The compiler can
  compose them into a single fused closure that runs `filter → map →
  filter → map → ...` inline on each event inside one worker loop. Only
  stages with fan-out or stateful aggregation (read, fold, explicit
  parallel splits) need to sit on their own channel.
  Expected wins: (1) zero channel overhead across the fused run, (2) the
  fused body stays in registers / L1 for the whole event, and (3) VRL
  runtime state (`Runtime`, `TimeZone`, the `Value::Object` scratch) can
  be set up once per chunk and reused across the fused sub-pipeline.
  Composes cleanly with chunked transport: a chunk arrives at a fused
  super-stage, the whole sub-pipeline runs over it in a tight loop, and
  the surviving chunk emerges on the output channel.

- **`count` fold primitive / no-VRL fast path.** The most common
  accumulator (`.count = .count + 1` with an integer init) could
  bypass VRL entirely — the fold stage recognises the shape at compile
  time and runs a pure Rust `u64 += 1` per event under the shard lock.
  Useful both as a perf win and as a stepping stone for fused accumulators.

## Features

- **Sort / top-K stage.** Currently fold output comes out in whatever
  order the shards yield. Add a `sort by <expr>` (and maybe `limit N`)
  stage so queries like "ten slowest endpoints" or "error counts
  descending" are expressible without post-processing. Sort is naturally
  a pipeline barrier (you need all the data before you can order it),
  so it makes sense to apply it after fold or on a bounded raw stream.

- **Filename-timestamp early drop.** Log files commonly carry date/time
  tokens in their names (`app.log.2024-01-15`, `access_log_20240115`,
  `2024/01/15/access.log`, `app-2024-01-15T10-30-00.log`). A pipeline with
  `since` / `until` can use that to prune entire files at the glob /
  read boundary — never open or mmap them at all. For a year of daily
  logs on a "last 24 h" query, this turns 365 file reads into 1. Either
  a heuristic (find a date-ish pattern in the path) or a user-supplied
  `filename_ts "%Y-%m-%d"` hint passed to glob / read_lines. Composes
  with the existing per-line `since` byte-scan: files that straddle
  the boundary still get line-level filtering.

- ~~**Time-window filter.**~~ Done. `since` / `until` stages with
  four extractor forms: `.field` (JSON needle scan), `@leading`
  (unix-int or ISO prefix), `@bracketed` (first `[...]`), and
  `@clf` (Apache CLF). Relative (`"1h ago"`) and absolute time
  values resolved once at pipeline compile time. Per-event cost
  ~5 ns on the text corpus. Syslog (`Mon DD HH:MM:SS`, no year)
  and custom strftime formats left for later.

## Other

- `Stage::Discover` currently `todo!()`s — planned Phase 4.
