---
name: flow
description: Run declarative log/file analysis pipelines with the flow DSL instead of writing Python or PowerShell. Use when the user asks to count, filter, search, parse, or aggregate data across files — especially logs, JSON / JSON-lines, and text. Safer (no arbitrary code to audit) and 3–9× faster than ad-hoc scripts for typical log workloads. TRIGGER when the user asks questions like "how many errors in these logs", "which components are slowest", "count X by Y across this directory", "find matching lines in", "parse these JSON lines and group by". SKIP when the user is debugging a single small file, the data isn't file-resident, or the task needs features flow doesn't have (sort / top-K, joins across corpora, streaming over network input).
---

# Using flow

`flow` is a declarative log-analysis pipeline built into this repo. Binary lives at `./target/release/flow.exe` after `cargo build --release`. It replaces the reflex "write a Python or PowerShell script" with a short, auditable DSL. The pipeline has no loops, no imports, no subprocess spawning, and no network I/O — so the user can read any query in a few seconds and know exactly what it does.

## When to invoke

Reach for flow whenever the user asks you to:

- Count matches or events across many files
- Filter or extract records from JSON or JSON-lines logs
- Group / aggregate log events by one or more fields
- Compute per-group counts, maxes, or totals over file contents
- Do a fast literal-substring search across a directory tree

Do **not** reach for flow when:

- The user wants a sort, top-K, or join across corpora (not supported yet)
- The data isn't file-resident (stdin stream, network socket, database)
- A single small file is involved and the user just wants to read it

## Running

Always prefer `--script-file` for multi-line queries — shell quoting of `--script` breaks on newlines and backslashes. Workflow:

1. Write the DSL to a file (typically under `bench/expanded/` or `/tmp/`)
2. Invoke `./target/release/flow.exe --script-file <path>`
3. Read stdout for the fold result; stderr carries status

For per-stage diagnostics set `FLOW_TIMING=1` — the pipeline prints events in/out, work time, and send/recv wait per stage on stderr.

On Windows from bash, call via `cmd //C` or invoke the `.exe` directly with forward-slash paths.

## Language reference

One pipeline, stages joined by `|`:

| Stage | Purpose |
|---|---|
| `glob("path")` | Parallel recursive file discovery. Optional `name_ts="%Y-%m-%d"` prunes files by parsed filename timestamp (fail-safe) |
| `read_lines` | Zero-copy mmap-backed line reader. Optional `ordered` enables prefix-skip / early-stop when the file is time-sorted (trust-me) |
| `read_file` | Emit one event per whole-file payload |
| `search "literal"` or `search ["a", "b", ...]` | SIMD literal-substring filter; single pattern uses `memchr::memmem`, multiple use Aho-Corasick. Any match wins. Drops non-matches before VRL |
| `filter { VRL }` | Keep events where VRL evaluates to true |
| `map { VRL }` | Replace the event body with VRL's result |
| `parse_json` | Sugar for `map { . = parse_json!(.) }` — replaces `.` with the parsed JSON structure |
| `discover(paths = <field-or-block>)` | Feed new file paths back into the pipeline. Accepts either `.field` or an inline `{ VRL }` block returning a path / array / null. Dedup + cycle-safe termination. |
| `search "literal" context N` | Grep-style: emit N lines before and N after each match |
| `fold by <fields> init { VRL } reduce { VRL }` | Grouped aggregation with a typed initial state |
| `count [by <fields>]` | Sugar for the common counter fold (`.count = .count + 1`) |
| `sort by <path> [desc] [limit N]` | Order events by an integer key; `limit N` for top-K |
| `since <source> "<time>"` | Keep events whose timestamp ≥ `<time>`, extracted directly from raw bytes |
| `until <source> "<time>"` | Keep events whose timestamp ≤ `<time>` |
| `between <source> "<from>" .. "<to>"` | Sugar for `since … \| until …` with a shared source |

Time-window `<source>` options:
- `.ts` / `.timestamp` / `.<fieldname>` — JSON needle scan for `"<fieldname>":`, handles both bare integers and quoted ISO strings. Works on raw JSON bytes before any `map`.
- `@leading` — timestamp is the first token on the line (unix int or ISO prefix). Python / Log4j / Logback / unix-style app logs.
- `@bracketed` — first `[...]` content parsed as unix int or ISO.
- `@clf` — Apache / nginx Common Log Format: `[15/Jan/2024:14:30:22 +0000]`.

Time-value strings: `"1h ago"`, `"30m ago"`, `"2d ago"`, `"now"`, or absolute ISO like `"2024-01-15"`, `"2024-01-15T10:30:00Z"`. Relative times are resolved once at pipeline compile time.

For a tight bounded window prefer `between`:

```
| between .ts "2024-01-15T10:00:00Z" .. "2024-01-15T11:00:00Z"
```

It lowers to a `since` + `until` sharing the same source, so you can't accidentally type two different field names for the two bounds.

Pipelines that do **not** end in `fold` emit their surviving events in
grep-style `path:line_number:content` on stdout by default. So
`glob("logs") | read_lines | search "ERROR"` already produces visible
output — no extra stage required.

**VRL data model** (Vector convention): `.` is the event body (raw line
bytes after `read_lines`, or whatever a prior `map` / `parse_json` set
it to). `%` is file-level metadata: `%path`, `%size`, `%line_number`.
Replacing `.` via `map` doesn't affect `%`, so file context survives
transforms. Paths in `fold by` / `count by` / `sort by` accept both
roots and arbitrary depth: `.meta.region`, `%path`, `.state.count`.

Inside VRL blocks the bindings are:

- `.` — the current event (or, inside `reduce`, the group's mutable state)
- `%` — in `reduce`, the incoming event

`fold by` accepts simple `.ident` paths; the `by` list can be empty (`fold by init { ... } reduce { ... }`) for a single global aggregate. For nested-field grouping, insert a `map` that lifts the field to the top level first.

`init` is evaluated **once at compile time** to (a) seed every new group without re-running VRL and (b) give `reduce` a concrete Kind — so `.count + 1` type-checks and no `?? 0` fallbacks are needed. Always seed every field you plan to accumulate.

## Patterns

### Print matching lines (grep-style)

```
glob("logs")
| read_lines
| search "ERROR"
```

Output is one `path:line_number:content` line per match, printed by the
default sink because there is no trailing `fold`.

### Count occurrences of a literal pattern across text logs

```
glob("logs")
| read_lines
| search "ERROR"
| count
```

`count` lowers to the equivalent fold at parse time; prefer it for readability.

### Top N groups by count

```
glob("logs")
| read_lines
| parse_json
| count by .component
| sort by .state.count desc limit 10
```

After `fold` (or `count by …`), each event has the shape `{ "_key": [...], "state": {...} }`. Sort on `.state.count` (or any other accumulator field).

### Equivalent fold form — use this when you need a non-count accumulator

### Count JSON log entries by level

```
glob("logs")
| read_lines
| parse_json
| count by .level
```

### Pre-filter with SIMD before JSON parse

Use this pattern whenever only a small fraction of lines will match — `search` skips the parse for ~80% of lines, which is a big win:

```
glob("logs")
| read_lines
| search "ERROR"
| parse_json
| fold by .component
    init { .count = 0 }
    reduce { .count = .count + 1 }
```

### Time-window filter on JSON logs

```
glob("logs")
| read_lines
| since .ts "24h ago"
| parse_json
| fold by .level
    init { .count = 0 }
    reduce { .count = .count + 1 }
```

Put `since` / `until` **before** `map { . = parse_json!(...) }`. It extracts the timestamp by scanning the raw bytes for `"ts":` and dropping out-of-window lines before the expensive JSON parse ever runs.

### Narrow windows on rotated logs — `name_ts` + `ordered`

When querying a time window across daily-rotated files, two opt-in hints skip work that a plain time filter can't:

```
glob("logs", name_ts="%Y-%m-%d")
| read_lines ordered
| between @leading "2024-03-15T10:00:00Z" .. "2024-03-15T11:00:00Z"
| count
```

- `name_ts="..."` — chrono strftime parsed from each filename stem. Files clearly outside `[since, until]` are never opened. **Fail-safe**: unparseable filenames always pass through, so a wrong strftime just degrades to no-pruning.
- `read_lines ordered` — user promise that each file's records are in timestamp order. Lets the reader skip the out-of-window prefix and stop at the upper edge. **Trust-me**: lying about order silently drops events. Only set it when log rotation guarantees order (most tools do).

Use both when possible; either alone is safe to use on its own. Skip both when file timestamps aren't reliable in the filename OR records might be written out of order (concurrent writers with buffering can reorder).

### Multi-key aggregation with two counters

```
glob("logs")
| read_lines
| parse_json
| fold by .level, .component
    init { .count = 0, .total_latency = 0 }
    reduce {
      .count = .count + 1
      .total_latency = .total_latency + (to_int(%latency_ms) ?? 0)
    }
```

### Maximum per key alongside a count

```
fold by .component
  init { .count = 0, .max_ms = 0 }
  reduce {
    .count = .count + 1
    incoming = to_int(%latency_ms) ?? 0
    if incoming > .max_ms { .max_ms = incoming }
  }
```

## Gotchas

- DSL string literals do **not** support escape sequences; they cannot contain `"`. Choose search patterns that don't need quotes inside.
- `fold by` only accepts simple `.ident` paths. For nested paths, add a `map` that surfaces the field first.
- Pipelines without a trailing `fold` auto-print their events as `path:line_number:content`. If you want a count instead of the lines themselves, add a `fold by init { .count = 0 } reduce { .count = .count + 1 }`.
- `init` types the `reduce` target. If you forget to seed a field in `init` but reference it in `reduce`, compilation fails — seed everything you will touch.
- `%` in `reduce` is whatever the upstream event was: raw bytes (with `line`/`path`/`size`/`line_number` fields) if no prior `map`, or the parsed value if there is one.
- The `search` stage only matches raw bytes. Putting `search` **after** a `map { . = parse_json!(...) }` will drop everything because the events are no longer raw.

## Validating

Before running a large query:

1. Run against the smallest relevant subdirectory first to check the shape of the output
2. Check the `_key` values in fold output — empty `_key: []` means the `by` list was empty; unexpected null `_key` values usually mean the field didn't exist at that nesting level

If cross-verification is needed, a one-line Python reference (`sum(1 for line in open(p, 'rb') if b"ERROR" in line)`) is acceptable for a single sanity check, but don't make it the primary path.

## Scaling hints

- Large text corpus with a simple literal filter: use `search`, not `filter { contains(...) }`. Order of magnitude faster.
- Many tiny files (thousands): `glob` + `read_lines` is already parallel; no special handling needed.
- JSON-heavy workloads: put the cheapest filter upstream. A `search` or `filter { .level == "ERROR" }` before `parse_json!` saves the per-line parse cost on non-matches.
