# TODO

## Language / semantics

- **Fold: `init` + `reduce` instead of `??` initial-state pattern.**
  Replace `fold by [...] { .count = (to_int(.count) ?? 0) + 1 }` with explicit
  initial state and a reducer that sees a typed state value. Goals: (1) no more
  `?? 0` boilerplate for every accumulator field, (2) VRL compiler knows the
  state kind at `reduce` time so type errors surface early, (3) reducer code
  can be a closure over `(state, event)` with clear semantics rather than
  mutating a shared target.
  Shape under consideration:
  ```
  fold by .level
    init { .count = 0, .total_latency = 0 }
    reduce {
      .count = .count + 1
      .total_latency = .total_latency + int!(%latency_ms)
    }
  ```

## Performance

- **SIMD-accelerated `search "literal"` stage.** Add a DSL stage that runs
  `memchr::memmem::Finder` directly on raw event bytes and drops non-matching
  events without touching VRL. Only lines that hit the literal search go on
  to any downstream VRL `filter`/`map`/`fold`. Per-event cost should drop
  from ~2.7 µs (current VRL `contains` filter) to tens of ns.

- **Chunked events on channels.** Currently each line is its own `Event`
  crossing a `crossbeam-channel` hop per stage, so a 1 M-line text/medium
  run does ~3 M channel send/recv pairs end-to-end. Each hop is cheap in
  isolation but the aggregate is measurable, and it also prevents
  amortizing VRL runtime setup across many rows.
  Proposal: a stage boundary transports `Arc<EventChunk>` (capacity in the
  256–4096 range, tunable), and stages iterate within the chunk before
  crossing the channel. Expected wins: fewer atomic ops on the channel,
  better L1/L2 residency for the inner loop, and a natural substrate for
  running VRL against a vector of targets in the future. Pairs well with
  the SIMD search stage — a chunk of raw lines is exactly what
  `memmem::Finder` wants to scan in a tight loop.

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
  Composes cleanly with the chunked-events change above: a chunk arrives
  at a fused super-stage, the whole sub-pipeline runs over it in a tight
  loop, and the surviving chunk emerges on the output channel.

## Other

- `Stage::Discover` currently `todo!()`s — planned Phase 4.
