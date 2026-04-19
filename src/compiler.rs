use std::sync::Arc;
use crossbeam_channel::{bounded, Receiver};
use std::collections::BTreeMap;
use vrl::compiler::Program;
use vrl::compiler::state::ExternalEnv;
use vrl::compiler::CompileConfig;
use vrl::value::Kind;
use crate::ast::{Pipeline, Stage};
use crate::event::{Event, EventData, FileMetadata};
use crate::stages;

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

pub fn compile_vrl_for_fold_code(src: &str) -> anyhow::Result<Program> {
    let builtins = vrl::stdlib::all();
    
    let target_kind = Kind::any_object();
    
    let mut fields = BTreeMap::new();
    fields.insert("line".into(), Kind::bytes());
    fields.insert("path".into(), Kind::bytes());
    fields.insert("size".into(), Kind::integer());
    fields.insert("line_number".into(), Kind::integer());
    
    let metadata_kind = Kind::object(fields);
    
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
            anyhow::bail!("VRL Fold Code Compilation Error:\n{}", formatter);
        }
    }
}

pub fn compile_and_run(pipeline: Pipeline) -> anyhow::Result<()> {
    if pipeline.stages.is_empty() {
        return Ok(());
    }

    std::thread::scope(|s| -> anyhow::Result<()> {
        // We initialize channels lazily depending on the stages.
        let (meta_tx, meta_rx) = bounded::<Arc<FileMetadata>>(1000);
        let mut meta_rx_opt: Option<Receiver<Arc<FileMetadata>>> = Some(meta_rx);
        let mut event_rx_opt: Option<Receiver<Event>> = None;

        for stage in pipeline.stages {
            match stage {
                Stage::Glob(pattern) => {
                    let tx = meta_tx.clone();
                    s.spawn(move || {
                        stages::glob::glob_stage(&pattern, tx);
                    });
                }
                Stage::ReadLines => {
                    let (tx, rx) = bounded::<Event>(1000);
                    if let Some(meta_in) = meta_rx_opt.take() {
                        s.spawn(move || {
                            stages::read::read_lines_stage(meta_in, tx);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: read_lines must follow a file-discovery stage.");
                    }
                }
                Stage::ReadFile => {
                    let (tx, rx) = bounded::<Event>(1000);
                    if let Some(meta_in) = meta_rx_opt.take() {
                        s.spawn(move || {
                            stages::read::read_file_stage(meta_in, tx);
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: read_file must follow a file-discovery stage.");
                    }
                }
                Stage::Map(vrl_src) => {
                    let program = compile_vrl(&vrl_src)?;
                    let (tx, rx) = bounded::<Event>(1000);
                    if let Some(in_rx) = event_rx_opt.take() {
                        s.spawn(move || {
                            stages::transform::map_stage(in_rx, tx, Arc::new(program));
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: map stage must follow a reading stage.");
                    }
                }
                Stage::Filter(vrl_src) => {
                    let program = compile_vrl(&vrl_src)?;
                    let (tx, rx) = bounded::<Event>(1000);
                    if let Some(in_rx) = event_rx_opt.take() {
                        s.spawn(move || {
                            stages::transform::filter_stage(in_rx, tx, Arc::new(program));
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: filter stage must follow a reading stage.");
                    }
                }
                Stage::Fold { by, code } => {
                    let mut by_programs = Vec::new();
                    for expr in by {
                        let prog = compile_vrl(&expr)?;
                        by_programs.push(Arc::new(prog));
                    }
                    
                    let code_program = compile_vrl_for_fold_code(&code)?;
                    
                    let (tx, rx) = bounded::<Event>(1000);
                    if let Some(in_rx) = event_rx_opt.take() {
                        s.spawn(move || {
                            stages::fold::fold_stage(in_rx, tx, by_programs, Arc::new(code_program));
                        });
                        event_rx_opt = Some(rx);
                    } else {
                        eprintln!("Error: fold stage must follow a reading stage.");
                    }
                }
                Stage::Discover(_) => {
                    todo!("Discover stage is planned for Phase 4.");
                }
            }
        }

        // Sink: write event data to stdout, diagnostics to stderr.
        if let Some(rx) = event_rx_opt {
            s.spawn(move || {
                use std::io::Write;
                let stdout = std::io::stdout();
                let mut out = std::io::BufWriter::new(stdout.lock());
                let mut count: u64 = 0;
                for event in rx {
                    match &event.data {
                        EventData::Raw { payload, range } => {
                            let bytes = &payload.as_slice()[range.clone()];
                            let _ = out.write_all(bytes);
                            if !bytes.ends_with(b"\n") {
                                let _ = out.write_all(b"\n");
                            }
                        }
                        EventData::Structured(val) => {
                            let _ = writeln!(out, "{}", val);
                        }
                    }
                    count += 1;
                }
                let _ = out.flush();
                eprintln!("Pipeline finished. Emitted {} events.", count);
            });
        } else if let Some(rx) = meta_rx_opt {
            s.spawn(move || {
                use std::io::Write;
                let stdout = std::io::stdout();
                let mut out = std::io::BufWriter::new(stdout.lock());
                let mut count: u64 = 0;
                for meta in rx {
                    let _ = writeln!(out, "{}", meta.path.display());
                    count += 1;
                }
                let _ = out.flush();
                eprintln!("Pipeline finished. Discovered {} files.", count);
            });
        }

        Ok(())
    })?;

    Ok(())
}
