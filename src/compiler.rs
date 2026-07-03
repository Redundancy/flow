use std::path::PathBuf;
use std::sync::Arc;
use crossbeam_channel::{bounded, unbounded, Receiver};
use std::collections::BTreeMap;
use dashmap::DashSet;
use vrl::compiler::Program;
use vrl::compiler::state::ExternalEnv;
use vrl::compiler::CompileConfig;
use vrl::value::{Kind, Value};
use crate::ast::{Pipeline, Stage};
use crate::config;
use crate::event::{Chunk, EventData, FileMetadata};
use crate::stages;
use crate::stages::fused::PureOp;
use crate::stages::matcher::SearchMatcher;
use crate::stages::monitor::InFlight;
use crate::stages::timewindow::{self, Comparison, Extractor};
use crate::stats::{self, StageStats};

/// The builtin VRL function set every compile site uses: VRL's own
/// stdlib plus flow's custom additions (`parse_yaml`, `parse_frontmatter`
/// — see [`crate::yaml_ext`]). Centralized so the five `compile_vrl_*`
/// functions below don't each have to remember to register new
/// extensions individually.
fn flow_builtins() -> Vec<Box<dyn vrl::compiler::Function>> {
    let mut fns = vrl::stdlib::all();
    fns.push(Box::new(crate::yaml_ext::ParseYaml));
    fns.push(Box::new(crate::yaml_ext::ParseFrontmatter));
    fns
}

/// Build the `%` metadata kind seen by filter / map / sort / discover / fold-by
/// VRL programs. We put file-level facts here — path, size of the file, and
/// the 1-based line number of this event — so replacing `.` via a map never
/// loses them. Matches Vector's `. = body, % = metadata` convention.
fn event_metadata_kind() -> Kind {
    let mut fields = BTreeMap::new();
    fields.insert("path".into(), Kind::bytes());
    fields.insert("size".into(), Kind::integer());
    fields.insert("line_number".into(), Kind::integer());
    Kind::object(fields)
}

/// Scan the (already-preprocessed) VRL source for the source-attribution
/// comments the preprocessor injects at each macro expansion — lines of
/// the form `# from PATH:LINE (macro NAME)`. Returns a short suffix
/// like `\n  (via macro `foo` at lib.flow:3)` for the compile-error
/// message. Empty if the source has no expansions (i.e. inline VRL —
/// the existing diagnostic caret is already sufficient).
fn macro_attribution(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("# from ") {
            out.push_str("\n  (via macro ");
            // rest = "PATH:LINE (macro NAME)" — pull NAME and the
            // "PATH:LINE" prefix apart for a compact one-liner.
            if let Some(paren) = rest.find("(macro ") {
                let origin = rest[..paren].trim();
                let name_part = &rest[paren + "(macro ".len()..];
                let name = name_part.trim_end_matches(')').trim();
                out.push('`');
                out.push_str(name);
                out.push_str("` at ");
                out.push_str(origin);
            } else {
                out.push_str(rest.trim());
            }
            out.push(')');
        }
    }
    out
}

pub fn compile_vrl(src: &str) -> anyhow::Result<Program> {
    let builtins = flow_builtins();

    // `.` can be anything: bytes for a raw read_lines event, or whatever the
    // user's prior map / parse_json set it to. Permissive target keeps the
    // compiler out of the way and pushes type discipline into the VRL
    // source itself (via `!` / `??` where needed).
    let target_kind = Kind::any();
    let metadata_kind = event_metadata_kind();

    let external = ExternalEnv::new_with_kind(target_kind, metadata_kind);
    let config = CompileConfig::default();

    let result = vrl::compiler::compile_with_external(src, &builtins, &external, config);
    match result {
        Ok(res) => {
            if !res.warnings.is_empty() {
                let formatter = vrl::diagnostic::Formatter::new(src, res.warnings).colored();
                eprintln!("VRL Warnings:\n{}", formatter);
            }
            Ok(res.program)
        }
        Err(errs) => {
            let formatter = vrl::diagnostic::Formatter::new(src, errs).colored();
            anyhow::bail!("VRL Compilation Error:\n{}{}", formatter, macro_attribution(src));
        }
    }
}

/// Compile the `init` block of a fold. It runs once per new group key to
/// seed the accumulator and sees no incoming event, so metadata is an
/// empty object and the target starts as an empty object that the init
/// program populates.
pub fn compile_vrl_for_fold_init(src: &str) -> anyhow::Result<Program> {
    let builtins = flow_builtins();

    let target_kind = Kind::any_object();
    let metadata_kind = Kind::object(BTreeMap::new());

    let external = ExternalEnv::new_with_kind(target_kind, metadata_kind);
    let config = CompileConfig::default();

    match vrl::compiler::compile_with_external(src, &builtins, &external, config) {
        Ok(res) => {
            if !res.warnings.is_empty() {
                let formatter = vrl::diagnostic::Formatter::new(src, res.warnings).colored();
                eprintln!("VRL Warnings (fold init):\n{}", formatter);
            }
            Ok(res.program)
        }
        Err(errs) => {
            let formatter = vrl::diagnostic::Formatter::new(src, errs).colored();
            anyhow::bail!("VRL Fold Init Compilation Error:\n{}{}", formatter, macro_attribution(src));
        }
    }
}

/// Compile the `reduce` block of a fold. Target kind is whatever the
/// compiled `init` block actually produces (so `.count + 1` type-checks
/// without `?? 0` noise). Metadata is the incoming *event body* — this
/// is the one place we deviate from the "%" = file-metadata convention,
/// because reduce fundamentally needs both state (target) and event
/// (metadata) and we have only two slots.
pub fn compile_vrl_for_fold_reduce(src: &str, target_kind: Kind) -> anyhow::Result<Program> {
    let builtins = flow_builtins();

    // Metadata in reduce is the incoming event body. Users reach file-level
    // fields via an upstream `map { .path = %path }` — rare in practice.
    let metadata_kind = Kind::any();

    let external = ExternalEnv::new_with_kind(target_kind, metadata_kind);
    let config = CompileConfig::default();

    match vrl::compiler::compile_with_external(src, &builtins, &external, config) {
        Ok(res) => {
            if !res.warnings.is_empty() {
                let formatter = vrl::diagnostic::Formatter::new(src, res.warnings).colored();
                eprintln!("VRL Warnings (fold reduce):\n{}", formatter);
            }
            Ok(res.program)
        }
        Err(errs) => {
            let formatter = vrl::diagnostic::Formatter::new(src, errs).colored();
            anyhow::bail!("VRL Fold Reduce Compilation Error:\n{}{}", formatter, macro_attribution(src));
        }
    }
}

/// Compile a discover path expression. Target kind is `bytes` — the
/// common case is `discover(paths = { ... })` running against raw
/// line bytes straight out of `read_lines`. This lets users write
/// `starts_with(., "source ")` without a `string!(.)` coercion, since
/// VRL represents strings as UTF-8 bytes already. Discovery against
/// a post-map structured `.` is still possible — users coerce
/// explicitly with `.foo` access and `!` if the type narrows.
pub fn compile_vrl_for_discover_path(src: &str) -> anyhow::Result<Program> {
    let builtins = flow_builtins();

    let target_kind = Kind::bytes();
    let metadata_kind = event_metadata_kind();

    let external = ExternalEnv::new_with_kind(target_kind, metadata_kind);
    let config = CompileConfig::default();

    match vrl::compiler::compile_with_external(src, &builtins, &external, config) {
        Ok(res) => {
            if !res.warnings.is_empty() {
                let formatter = vrl::diagnostic::Formatter::new(src, res.warnings).colored();
                eprintln!("VRL Warnings (discover path):\n{}", formatter);
            }
            Ok(res.program)
        }
        Err(errs) => {
            let formatter = vrl::diagnostic::Formatter::new(src, errs).colored();
            anyhow::bail!("VRL Discover Path Compilation Error:\n{}{}", formatter, macro_attribution(src));
        }
    }
}

/// Compile the `by` expression of a sort stage. Target is permissive
/// because sort typically runs after fold whose output shape isn't
/// statically known — nested paths like `.state.count` resolve
/// dynamically at runtime.
pub fn compile_vrl_for_sort_key(src: &str) -> anyhow::Result<Program> {
    let builtins = flow_builtins();
    let target_kind = Kind::any();
    let metadata_kind = event_metadata_kind();
    let external = ExternalEnv::new_with_kind(target_kind, metadata_kind);
    let config = CompileConfig::default();

    match vrl::compiler::compile_with_external(src, &builtins, &external, config) {
        Ok(res) => {
            if !res.warnings.is_empty() {
                let formatter = vrl::diagnostic::Formatter::new(src, res.warnings).colored();
                eprintln!("VRL Warnings (sort key):\n{}", formatter);
            }
            Ok(res.program)
        }
        Err(errs) => {
            let formatter = vrl::diagnostic::Formatter::new(src, errs).colored();
            anyhow::bail!("VRL Sort Key Compilation Error:\n{}{}", formatter, macro_attribution(src));
        }
    }
}

/// Evaluate a compiled `init` program once against an empty target to
/// produce the concrete initial state, then derive its `Kind`. This runs
/// at pipeline compile time (not per-group) so we catch init errors early
/// and can give `reduce` a sharply typed target.
pub fn eval_init_kind(init_program: &Program) -> anyhow::Result<(Value, Kind)> {
    use vrl::value::Secrets;
    let mut runtime = vrl::compiler::runtime::Runtime::new(
        vrl::compiler::state::RuntimeState::default(),
    );
    let tz = vrl::compiler::TimeZone::default();
    let mut state = Value::Object(BTreeMap::new());
    let mut meta = Value::Object(BTreeMap::new());
    let mut secrets = Secrets::new();
    let mut target = vrl::compiler::TargetValueRef {
        value: &mut state,
        metadata: &mut meta,
        secrets: &mut secrets,
    };
    runtime
        .resolve(&mut target, init_program, &tz)
        .map_err(|e| anyhow::anyhow!("fold init evaluation failed: {}", e))?;
    let kind = state.kind().clone();
    Ok((state, kind))
}

/// Resolved window for the `name_ts` / `ordered` optimisations.
///
/// Built by scanning the pipeline before spawn so glob and read can prune
/// without opening or fully scanning every file. Carries the shared
/// extractor plus whichever of `since` / `until` the DSL actually specified.
/// `None` of both means there's no window and no pruning applies.
#[derive(Clone)]
pub struct WindowBounds {
    pub extractor: Arc<Extractor>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

/// Pre-scan pipeline stages for the leading time-window and compile it into
/// a `WindowBounds`. We take the first `Since` / `Until` / `Between` we
/// encounter and absorb any immediately-following time-window stages whose
/// source matches — so `since .ts X | until .ts Y` and `between .ts X .. Y`
/// both yield both bounds. A second time-window with a *different* source
/// is ignored (the first one wins; the later one still runs as a regular
/// pure stage downstream).
fn resolve_window_bounds(pipeline: &Pipeline) -> anyhow::Result<Option<WindowBounds>> {
    let mut extractor: Option<(Arc<Extractor>, crate::ast::TimeSource)> = None;
    let mut since: Option<i64> = None;
    let mut until: Option<i64> = None;

    for stage in &pipeline.stages {
        match stage {
            Stage::Since { source, time } => {
                match &extractor {
                    None => {
                        extractor = Some((
                            Arc::new(timewindow::compile_extractor(source)),
                            source.clone(),
                        ));
                    }
                    Some((_, s)) if s != source => break,
                    _ => {}
                }
                let b = timewindow::resolve_time(time)?;
                // Multiple `since` → take the tightest (max).
                since = Some(since.map_or(b, |prev| prev.max(b)));
            }
            Stage::Until { source, time } => {
                match &extractor {
                    None => {
                        extractor = Some((
                            Arc::new(timewindow::compile_extractor(source)),
                            source.clone(),
                        ));
                    }
                    Some((_, s)) if s != source => break,
                    _ => {}
                }
                let b = timewindow::resolve_time(time)?;
                // Multiple `until` → take the tightest (min).
                until = Some(until.map_or(b, |prev| prev.min(b)));
            }
            Stage::Between { source, from, to } => {
                match &extractor {
                    None => {
                        extractor = Some((
                            Arc::new(timewindow::compile_extractor(source)),
                            source.clone(),
                        ));
                    }
                    Some((_, s)) if s != source => break,
                    _ => {}
                }
                let from_b = timewindow::resolve_time(from)?;
                let to_b = timewindow::resolve_time(to)?;
                since = Some(since.map_or(from_b, |prev| prev.max(from_b)));
                until = Some(until.map_or(to_b, |prev| prev.min(to_b)));
            }
            _ => {}
        }
    }

    Ok(extractor.map(|(extractor, _)| WindowBounds { extractor, since, until }))
}

/// Convert one runtime event into a JSON object for the Collect sink.
/// Raw events keep their file/line context alongside the line text
/// (UTF-8 lossy — raw log bytes aren't guaranteed to be valid UTF-8,
/// and the LLM consumer wants a string it can display, not an error).
/// Structured events are serialized via VRL's `Value` → `serde_json`
/// bridge.
fn event_to_json(event: &crate::event::Event) -> serde_json::Value {
    use crate::event::EventData;
    match &event.data {
        EventData::Raw(line) => serde_json::json!({
            "kind": "raw",
            "path": event.meta.path.to_string_lossy(),
            "line_number": event.line_number,
            "line": String::from_utf8_lossy(line),
        }),
        EventData::Structured(val) => {
            // vrl::value::Value serializes to serde_json::Value via
            // Serde. Fall back to a Display-string if that ever fails
            // (shouldn't for well-formed values).
            let inner = serde_json::to_value(val).unwrap_or_else(|_| {
                serde_json::Value::String(format!("{}", val))
            });
            serde_json::json!({
                "kind": "structured",
                "path": event.meta.path.to_string_lossy(),
                "line_number": event.line_number,
                "value": inner,
            })
        }
    }
}

/// Where the pipeline's final events go. `Stdout` is the CLI default —
/// grep-style raw events + Display-formatted structured events to
/// stdout. `Collect` is for programmatic consumers (the MCP server):
/// events are converted to JSON and appended to a shared buffer, up to
/// per-count and per-byte caps. Once either cap is hit the sink keeps
/// draining (so upstream workers don't deadlock) but stops appending
/// and sets `truncated` so the caller can flag it in the response.
pub enum EventSink {
    Stdout,
    Collect {
        buf: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        cap_events: usize,
        cap_bytes: usize,
        truncated: std::sync::Arc<std::sync::atomic::AtomicBool>,
        emitted: std::sync::Arc<std::sync::atomic::AtomicU64>,
    },
}

pub fn compile_and_run(pipeline: Pipeline) -> anyhow::Result<()> {
    compile_and_run_with_sink(pipeline, EventSink::Stdout)
}

pub fn compile_and_run_with_sink(pipeline: Pipeline, sink: EventSink) -> anyhow::Result<()> {
    if pipeline.stages.is_empty() {
        return Ok(());
    }

    let timing_enabled = stats::enabled_from_env();
    let mut all_stats: Vec<Arc<StageStats>> = Vec::new();

    // Resolve any leading since/until/between bounds *before* spawning
    // glob/read. The hints on those stages need these bounds to prune.
    let window_bounds = resolve_window_bounds(&pipeline)?;

    // Detect feedback-loop topology at compile time: only discover
    // pipelines need the quiescence monitor.
    let has_discover = pipeline
        .stages
        .iter()
        .any(|s| matches!(s, Stage::Discover(_)));

    std::thread::scope(|s| -> anyhow::Result<()> {
        // Meta channel: read_lines / read_file consume. In non-discover
        // pipelines glob writes directly. In discover mode the monitor
        // is the *sole* sender, with glob and discover writing to side
        // channels the monitor drains into meta.
        let (meta_tx, meta_rx) = unbounded::<Arc<FileMetadata>>();
        // Shared dedup — every producer (glob and every discover stage)
        // inserts on first sight so a path only enters the pipeline once,
        // even if glob and a discover both name the same file.
        let seen: Arc<DashSet<PathBuf>> = Arc::new(DashSet::new());

        // In discover mode: a monitored counter that fires a notify
        // channel every time it reaches zero; the monitor `select!`s
        // on that channel to wake up without polling. Non-discover
        // pipelines get an unmonitored counter — stages still call
        // `.inc` / `.dec` (so the plumbing is uniform) but nothing
        // watches it.
        let (in_flight, notify_rx_opt) = if has_discover {
            let (c, rx) = InFlight::monitored();
            (c, Some(rx))
        } else {
            (InFlight::unmonitored(), None)
        };

        // In discover mode we split the source channels so glob's
        // natural drop (walker finished) closes `glob_rx` at the
        // monitor — and discover's feedback path is fully mediated
        // by the monitor so the old cycle (discover holds meta_tx →
        // meta_tx never closes) disappears.
        let (glob_side_tx, glob_side_rx) = unbounded::<Arc<FileMetadata>>();
        let (discover_tx, discover_rx) = unbounded::<Arc<FileMetadata>>();

        // Glob writes either directly into meta (non-discover mode)
        // or into its own side channel (discover mode).
        let glob_target: crossbeam_channel::Sender<Arc<FileMetadata>> =
            if has_discover { glob_side_tx } else { meta_tx.clone() };

        if let Some(notify_rx) = notify_rx_opt {
            let glob_rx = glob_side_rx.clone();
            let discover_rx = discover_rx.clone();
            let meta_tx = meta_tx.clone();
            let in_flight = in_flight.clone();
            s.spawn(move || {
                stages::monitor::monitor_loop(
                    glob_rx, discover_rx, notify_rx, meta_tx, in_flight,
                );
            });
        }
        // Drop our side-channel references so only the intended
        // producers hold them open.
        drop(glob_side_rx);
        drop(discover_rx);

        let mut meta_rx_opt: Option<Receiver<Arc<FileMetadata>>> = Some(meta_rx);
        let mut event_rx_opt: Option<Receiver<Chunk>> = None;
        // Adjacent pure stages (search/filter/map/since/until) accumulate
        // here and are spawned together as a single fused worker pool the
        // moment a non-pure stage appears or the pipeline ends.
        let mut pending_pure: Vec<PureOp> = Vec::new();
        // Track whether a `discover` has appeared upstream of the
        // pending fused block. If it has, chunks arriving at this
        // fused are *post-discover* — discover already decremented
        // their in_flight contribution. Passing the monitored counter
        // to such a fused would cause empty-chunk drops to double-
        // decrement and the monitor to close early. Switch to an
        // unmonitored counter whose decrements nobody watches.
        let mut saw_discover = false;

        macro_rules! flush_pure {
            () => {
                if !pending_pure.is_empty() {
                    let ops = Arc::new(std::mem::take(&mut pending_pure));
                    let in_rx = event_rx_opt
                        .take()
                        .expect("pure stages must follow a reading stage");
                    let (tx_new, rx_new) = bounded::<Chunk>(config::channel_depth());
                    let in_flight_for_fused = if saw_discover {
                        InFlight::unmonitored()
                    } else {
                        in_flight.clone()
                    };
                    s.spawn(move || {
                        stages::fused::fused_stage(in_rx, tx_new, ops, in_flight_for_fused);
                    });
                    event_rx_opt = Some(rx_new);
                }
            };
        }

        for stage in pipeline.stages {
            match stage {
                Stage::Glob { path: pattern, name_ts } => {
                    let tx = glob_target.clone();
                    let seen = seen.clone();
                    let in_flight = in_flight.clone();
                    let st = StageStats::new("glob", timing_enabled);
                    all_stats.push(st.clone());
                    // Opt-in filename-timestamp prune. When both the user
                    // provided a strftime AND the pipeline has a time window
                    // we can resolve, glob buffers + prunes before emitting.
                    // Otherwise it streams inline exactly as before.
                    let prune = match (&name_ts, &window_bounds) {
                        (Some(fmt), Some(wb)) => Some(stages::glob::NamePrune {
                            strftime: fmt.clone(),
                            since: wb.since,
                            until: wb.until,
                        }),
                        _ => None,
                    };
                    s.spawn(move || {
                        stages::glob::glob_stage(&pattern, prune, tx, seen, in_flight, st);
                    });
                }
                Stage::ReadLines { ordered } => {
                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(meta_in) = meta_rx_opt.take() {
                        let in_flight = in_flight.clone();
                        let st = StageStats::new("read_lines", timing_enabled);
                        all_stats.push(st.clone());
                        // Only engage the ordered-skip reader when the user
                        // opted in AND there's a resolvable window.
                        let ordered_window = if ordered {
                            window_bounds.as_ref().map(|wb| stages::read::OrderedWindow {
                                extractor: wb.extractor.clone(),
                                since: wb.since,
                                until: wb.until,
                            })
                        } else {
                            None
                        };
                        s.spawn(move || {
                            stages::read::read_lines_stage(meta_in, tx, ordered_window, in_flight, st);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: read_lines must follow a file-discovery stage.");
                    }
                }
                Stage::ReadFile => {
                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(meta_in) = meta_rx_opt.take() {
                        let in_flight = in_flight.clone();
                        let st = StageStats::new("read_file", timing_enabled);
                        all_stats.push(st.clone());
                        s.spawn(move || {
                            stages::read::read_file_stage(meta_in, tx, in_flight, st);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: read_file must follow a file-discovery stage.");
                    }
                }
                Stage::Map(vrl_src) => {
                    let program = Arc::new(compile_vrl(&vrl_src)?);
                    let st = StageStats::new("map", timing_enabled);
                    all_stats.push(st.clone());
                    pending_pure.push(PureOp::Map { program, stats: st });
                }
                Stage::Filter(vrl_src) => {
                    let program = Arc::new(compile_vrl(&vrl_src)?);
                    let st = StageStats::new("filter", timing_enabled);
                    all_stats.push(st.clone());
                    pending_pure.push(PureOp::Filter { program, stats: st });
                }
                Stage::Search { patterns, context } => {
                    if context == 0 {
                        // Fused, zero-overhead path for the common case.
                        let matcher = Arc::new(SearchMatcher::new(&patterns));
                        let st = StageStats::new("search", timing_enabled);
                        all_stats.push(st.clone());
                        pending_pure.push(PureOp::Search { matcher, stats: st });
                    } else {
                        // context > 0 needs per-file state; run as its own
                        // single-worker stage (see stages/context.rs for why).
                        flush_pure!();
                        let st = StageStats::new("search+context", timing_enabled);
                        all_stats.push(st.clone());
                        let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                        if let Some(in_rx) = event_rx_opt.take() {
                            s.spawn(move || {
                                stages::context::context_stage(in_rx, tx, patterns, context, st);
                            });
                            event_rx_opt = Some(rx);
                        } else {
                            eprintln!("Error: search stage must follow a reading stage.");
                        }
                    }
                }
                Stage::Since { source, time } => {
                    let bound = timewindow::resolve_time(&time)?;
                    let extractor = Arc::new(timewindow::compile_extractor(&source));
                    let st = StageStats::new("since", timing_enabled);
                    all_stats.push(st.clone());
                    pending_pure.push(PureOp::TimeWindow {
                        extractor, bound, cmp: Comparison::AtOrAfter, stats: st,
                    });
                }
                Stage::Until { source, time } => {
                    let bound = timewindow::resolve_time(&time)?;
                    let extractor = Arc::new(timewindow::compile_extractor(&source));
                    let st = StageStats::new("until", timing_enabled);
                    all_stats.push(st.clone());
                    pending_pure.push(PureOp::TimeWindow {
                        extractor, bound, cmp: Comparison::AtOrBefore, stats: st,
                    });
                }
                Stage::Between { source, from, to } => {
                    // Lower to a since op + until op sharing the same
                    // compiled extractor. Two stats rows appear in the
                    // FLOW_TIMING summary (`since` / `until`) so the
                    // diagnostics remain granular.
                    let from_bound = timewindow::resolve_time(&from)?;
                    let to_bound = timewindow::resolve_time(&to)?;
                    let extractor = Arc::new(timewindow::compile_extractor(&source));
                    let st_since = StageStats::new("since", timing_enabled);
                    let st_until = StageStats::new("until", timing_enabled);
                    all_stats.push(st_since.clone());
                    all_stats.push(st_until.clone());
                    pending_pure.push(PureOp::TimeWindow {
                        extractor: extractor.clone(),
                        bound: from_bound,
                        cmp: Comparison::AtOrAfter,
                        stats: st_since,
                    });
                    pending_pure.push(PureOp::TimeWindow {
                        extractor, bound: to_bound,
                        cmp: Comparison::AtOrBefore, stats: st_until,
                    });
                }
                Stage::Fold { by, init, reduce } => {
                    flush_pure!();
                    let mut by_programs = Vec::new();
                    for expr in by {
                        let prog = compile_vrl(&expr)?;
                        by_programs.push(Arc::new(prog));
                    }

                    let init_program = compile_vrl_for_fold_init(&init)?;
                    // Pre-evaluate init once to get the concrete initial
                    // state Value + its Kind. We then clone the state for
                    // each new group key at runtime, skipping repeated VRL
                    // execution of a deterministic seed.
                    let (initial_state, init_kind) = eval_init_kind(&init_program)?;
                    let reduce_program = Arc::new(compile_vrl_for_fold_reduce(&reduce, init_kind)?);
                    let initial_state = Arc::new(initial_state);

                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(in_rx) = event_rx_opt.take() {
                        let st = StageStats::new("fold", timing_enabled);
                        all_stats.push(st.clone());
                        s.spawn(move || {
                            stages::fold::fold_stage(in_rx, tx, by_programs, initial_state, reduce_program, st);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: fold stage must follow a reading stage.");
                    }
                }
                Stage::Sort { by, desc, limit } => {
                    flush_pure!();
                    let key_program = Arc::new(compile_vrl_for_sort_key(&by)?);
                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(in_rx) = event_rx_opt.take() {
                        let st = StageStats::new("sort", timing_enabled);
                        all_stats.push(st.clone());
                        s.spawn(move || {
                            stages::sort::sort_stage(in_rx, tx, key_program, desc, limit, st);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: sort stage must follow a reading stage.");
                    }
                }
                Stage::Discover(vrl_expr) => {
                    flush_pure!();
                    // Any downstream fused stages are now post-discover
                    // and must NOT share the monitored in_flight counter.
                    saw_discover = true;
                    let path_program = Arc::new(compile_vrl_for_discover_path(&vrl_expr)?);
                    let st = StageStats::new("discover", timing_enabled);
                    all_stats.push(st.clone());
                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(in_rx) = event_rx_opt.take() {
                        // Discover announces new paths on the discover
                        // side channel; the monitor drains it into the
                        // meta channel. This is what breaks the cycle.
                        let meta_out = discover_tx.clone();
                        let seen = seen.clone();
                        let in_flight_d = in_flight.clone();
                        s.spawn(move || {
                            stages::discover::discover_stage(
                                in_rx, tx, meta_out, seen, in_flight_d, path_program, st,
                            );
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: discover stage must follow a reading stage.");
                    }
                }
            }
        }

        // Any pure stages trailing the pipeline (no fold, just a chain of
        // filter/search/map) need their own fused worker spawned so events
        // flow to the sink.
        flush_pure!();

        // Sink. Structured events (fold aggregates, parsed JSON, etc.) are
        // rendered via VRL's Display on stdout. Raw events — events that
        // would otherwise be silently discarded because the pipeline had no
        // trailing fold — are emitted in grep-style
        // `path:line_number:content`, so `search "X"` and friends produce
        // visible output by default. Status lines stay on stderr.
        if let Some(rx) = event_rx_opt {
            match sink {
                EventSink::Stdout => {
                    s.spawn(move || {
                        use std::io::Write;
                        let stdout = std::io::stdout();
                        let mut out = std::io::BufWriter::new(stdout.lock());
                        let mut count: u64 = 0;
                        for chunk in rx {
                            for event in chunk {
                                match &event.data {
                                    EventData::Raw(line) => {
                                        let _ = out.write_all(&event.meta.path_bytes);
                                        let _ = out.write_all(b":");
                                        let _ = write!(out, "{}", event.line_number);
                                        let _ = out.write_all(b":");
                                        let _ = out.write_all(line);
                                        if !line.ends_with(b"\n") {
                                            let _ = out.write_all(b"\n");
                                        }
                                    }
                                    EventData::Structured(val) => {
                                        let _ = writeln!(out, "{}", val);
                                    }
                                }
                                count += 1;
                            }
                        }
                        let _ = out.flush();
                        eprintln!("Pipeline finished. Emitted {} events.", count);
                    });
                }
                EventSink::Collect {
                    buf,
                    cap_events,
                    cap_bytes,
                    truncated,
                    emitted,
                } => {
                    s.spawn(move || {
                        use std::sync::atomic::Ordering;
                        let mut bytes_accum: usize = 0;
                        for chunk in rx {
                            for event in chunk {
                                emitted.fetch_add(1, Ordering::Relaxed);
                                if truncated.load(Ordering::Relaxed) {
                                    // Cap already hit — keep draining so
                                    // upstream workers don't block on the
                                    // channel, but stop appending.
                                    continue;
                                }
                                let value = event_to_json(&event);
                                // Rough byte accounting via the JSON
                                // serialization length. Cheaper than a
                                // second walk and tight enough for a cap
                                // that's a safety valve, not a budget.
                                let approx_len = serde_json::to_string(&value)
                                    .map(|s| s.len())
                                    .unwrap_or(0);
                                let mut guard = match buf.lock() {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                                if guard.len() + 1 > cap_events
                                    || bytes_accum + approx_len > cap_bytes
                                {
                                    truncated.store(true, Ordering::Relaxed);
                                    continue;
                                }
                                guard.push(value);
                                bytes_accum += approx_len;
                            }
                        }
                    });
                }
            }
        } else if let Some(rx) = meta_rx_opt {
            s.spawn(move || {
                let mut count: u64 = 0;
                for _ in rx {
                    count += 1;
                }
                eprintln!("Pipeline finished. Discovered {} files.", count);
            });
        }

        Ok(())
    })?;

    if timing_enabled {
        stats::print_summary(&all_stats);
    }

    Ok(())
}
