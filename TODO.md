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

## Other

- `Stage::Discover` currently `todo!()`s — planned Phase 4.
