use std::sync::Arc;
use crossbeam_channel::{bounded, Receiver};
use std::collections::BTreeMap;
use memchr::memmem::Finder;
use vrl::compiler::Program;
use vrl::compiler::state::ExternalEnv;
use vrl::compiler::CompileConfig;
use vrl::value::{Kind, Value};
use crate::ast::{Pipeline, Stage};
use crate::config;
use crate::event::{Chunk, EventData, FileMetadata};
use crate::stages;
use crate::stages::fused::PureOp;
use crate::stages::timewindow::{self, Comparison};
use crate::stats::{self, StageStats};

pub fn compile_vrl(src: &str) -> anyhow::Result<Program> {
    let builtins = vrl::stdlib::all();
    
    let mut fields = BTreeMap::new();
    fields.insert("line".into(), Kind::bytes());
    fields.insert("path".into(), Kind::bytes());
    fields.insert("size".into(), Kind::integer());
    fields.insert("line_number".into(), Kind::integer());
    
    let target_kind = Kind::object(fields);
    let metadata_kind = Kind::object(BTreeMap::new());
    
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
            anyhow::bail!("VRL Compilation Error:\n{}", formatter);
        }
    }
}

/// Compile the `init` block of a fold. It runs once per new group key to
/// seed the accumulator and sees no incoming event, so metadata is an
/// empty object and the target starts as an empty object that the init
/// program populates.
pub fn compile_vrl_for_fold_init(src: &str) -> anyhow::Result<Program> {
    let builtins = vrl::stdlib::all();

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
            anyhow::bail!("VRL Fold Init Compilation Error:\n{}", formatter);
        }
    }
}

/// Compile the `reduce` block of a fold. The target kind is supplied by
/// the caller — it is whatever the compiled `init` block actually produces
/// when evaluated, so `.count + 1` type-checks without requiring the user
/// to write `?? 0` or `int!` noise.
pub fn compile_vrl_for_fold_reduce(src: &str, target_kind: Kind) -> anyhow::Result<Program> {
    let builtins = vrl::stdlib::all();

    let mut fields = BTreeMap::new();
    fields.insert("line".into(), Kind::bytes());
    fields.insert("path".into(), Kind::bytes());
    fields.insert("size".into(), Kind::integer());
    fields.insert("line_number".into(), Kind::integer());

    let metadata_kind = Kind::object(fields);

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
            anyhow::bail!("VRL Fold Reduce Compilation Error:\n{}", formatter);
        }
    }
}

/// Compile the `by` expression of a sort stage. Target kind is permissive
/// (any_object) because sort typically runs after fold whose output shape
/// isn't statically known — nested paths like `.state.count` still resolve
/// dynamically at runtime.
pub fn compile_vrl_for_sort_key(src: &str) -> anyhow::Result<Program> {
    let builtins = vrl::stdlib::all();
    let target_kind = Kind::any_object();
    let metadata_kind = Kind::object(BTreeMap::new());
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
            anyhow::bail!("VRL Sort Key Compilation Error:\n{}", formatter);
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

pub fn compile_and_run(pipeline: Pipeline) -> anyhow::Result<()> {
    if pipeline.stages.is_empty() {
        return Ok(());
    }

    let timing_enabled = stats::enabled_from_env();
    let mut all_stats: Vec<Arc<StageStats>> = Vec::new();

    std::thread::scope(|s| -> anyhow::Result<()> {
        // We initialize channels lazily depending on the stages.
        let (meta_tx, meta_rx) = bounded::<Arc<FileMetadata>>(1000);
        let mut meta_rx_opt: Option<Receiver<Arc<FileMetadata>>> = Some(meta_rx);
        let mut event_rx_opt: Option<Receiver<Chunk>> = None;
        // Adjacent pure stages (search/filter/map/since/until) accumulate
        // here and are spawned together as a single fused worker pool the
        // moment a non-pure stage appears or the pipeline ends.
        let mut pending_pure: Vec<PureOp> = Vec::new();

        macro_rules! flush_pure {
            () => {
                if !pending_pure.is_empty() {
                    let ops = Arc::new(std::mem::take(&mut pending_pure));
                    let in_rx = event_rx_opt
                        .take()
                        .expect("pure stages must follow a reading stage");
                    let (tx_new, rx_new) = bounded::<Chunk>(config::channel_depth());
                    s.spawn(move || {
                        stages::fused::fused_stage(in_rx, tx_new, ops);
                    });
                    event_rx_opt = Some(rx_new);
                }
            };
        }

        for stage in pipeline.stages {
            match stage {
                Stage::Glob(pattern) => {
                    let tx = meta_tx.clone();
                    let st = StageStats::new("glob", timing_enabled);
                    all_stats.push(st.clone());
                    s.spawn(move || {
                        stages::glob::glob_stage(&pattern, tx, st);
                    });
                }
                Stage::ReadLines => {
                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(meta_in) = meta_rx_opt.take() {
                        let st = StageStats::new("read_lines", timing_enabled);
                        all_stats.push(st.clone());
                        s.spawn(move || {
                            stages::read::read_lines_stage(meta_in, tx, st);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: read_lines must follow a file-discovery stage.");
                    }
                }
                Stage::ReadFile => {
                    let (tx, rx) = bounded::<Chunk>(config::channel_depth());
                    if let Some(meta_in) = meta_rx_opt.take() {
                        let st = StageStats::new("read_file", timing_enabled);
                        all_stats.push(st.clone());
                        s.spawn(move || {
                            stages::read::read_file_stage(meta_in, tx, st);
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
                Stage::Search(pattern) => {
                    let finder = Arc::new(Finder::new(pattern.as_bytes()).into_owned());
                    let st = StageStats::new("search", timing_enabled);
                    all_stats.push(st.clone());
                    pending_pure.push(PureOp::Search { finder, stats: st });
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
                Stage::Discover(_) => {
                    flush_pure!();
                    todo!("Discover stage is planned for Phase 4.");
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
