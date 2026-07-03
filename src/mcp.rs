//! Stdio JSON-RPC MCP server. Speaks the Model Context Protocol
//! (2024-11-05) over newline-delimited JSON on stdin/stdout so an LLM
//! host (Claude Code, Claude Desktop, etc.) can invoke flow pipelines
//! directly without going through the Bash tool.
//!
//! Two tools are exposed:
//!
//! - `flow_run` — takes `{ script: string }`, runs the pipeline, and
//!   returns the emitted events as structured JSON (up to a cap), with
//!   VRL / parse errors surfaced as a dedicated `error` field. The LLM
//!   never has to grep stderr text.
//!
//! - `flow_help` — takes no args, returns the DSL cheat-sheet as text
//!   so an LLM can self-ground before writing its first script instead
//!   of relying on system-prompt context.
//!
//! Wire format: each JSON-RPC 2.0 message is a single line terminated
//! by `\n`. Requests get responses in order; notifications get no
//! response. Errors during tool execution are reported per the spec as
//! `{ isError: true, content: [...] }` inside a successful JSON-RPC
//! response — NOT as JSON-RPC errors — so the LLM can inspect and
//! recover.

use crate::{compiler, parser, preprocess};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const PROTOCOL_VERSION: &str = "2024-11-05";
const CAP_EVENTS: usize = 1000;
const CAP_BYTES: usize = 1024 * 1024;

pub fn run_stdio_server() -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let mut reader = stdin.lock();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            // EOF — host closed the pipe.
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                // -32700: Parse error (JSON-RPC standard code).
                write_error(&mut stdout, Value::Null, -32700, &format!("parse error: {}", e))?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let is_request = id.is_some();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if is_request {
                    write_response(&mut stdout, id, initialize_result())?;
                }
            }
            "notifications/initialized" | "notifications/cancelled" => {
                // Notifications: silently accept. No response.
            }
            "tools/list" => {
                if is_request {
                    write_response(&mut stdout, id, tools_list_result())?;
                }
            }
            "tools/call" => {
                if is_request {
                    let result = handle_tools_call(params);
                    write_response(&mut stdout, id, result)?;
                }
            }
            "ping" => {
                if is_request {
                    write_response(&mut stdout, id, json!({}))?;
                }
            }
            _ => {
                if is_request {
                    write_error(
                        &mut stdout,
                        id.unwrap_or(Value::Null),
                        -32601,
                        &format!("method not found: {}", method),
                    )?;
                }
                // Notifications with unknown methods: ignore (per spec).
            }
        }
    }
    Ok(())
}

fn write_response<W: Write>(w: &mut W, id: Option<Value>, result: Value) -> Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "result": result,
    });
    writeln!(w, "{}", serde_json::to_string(&msg)?)?;
    w.flush()?;
    Ok(())
}

fn write_error<W: Write>(w: &mut W, id: Value, code: i64, message: &str) -> Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    });
    writeln!(w, "{}", serde_json::to_string(&msg)?)?;
    w.flush()?;
    Ok(())
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {
            "tools": { "listChanged": false }
        },
        "serverInfo": {
            "name": "flow",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

fn tools_list_result() -> Value {
    json!({
        "tools": [
            {
                "name": "flow_run",
                "description": "Run a flow DSL pipeline against files on disk. Returns emitted events as structured JSON. VRL compile errors and parse errors come back in the `error` field of the result payload — no need to parse stderr. Events are capped at 1000 items or 1MB (whichever comes first); `truncated: true` indicates the cap was hit.\n\nIf you don't know the DSL, call `flow_help` first.\n\nExample: `{\"script\": \"glob(\\\"logs\\\") | read_lines | search \\\"ERROR\\\" | count\"}`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "script": {
                            "type": "string",
                            "description": "The flow DSL pipeline. Can span multiple lines. `include \"path\"` and `macro NAME = { ... }` directives are supported."
                        }
                    },
                    "required": ["script"],
                }
            },
            {
                "name": "flow_help",
                "description": "Return the flow DSL cheat-sheet: stage syntax, VRL block conventions, macro / include directives, and the composition rules. Call this before writing your first `flow_run` script if you don't already know the DSL.",
                "inputSchema": { "type": "object" }
            },
        ]
    })
}

fn handle_tools_call(params: Value) -> Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    match name {
        "flow_run" => tool_flow_run(args),
        "flow_help" => tool_flow_help(),
        _ => tool_error(&format!("unknown tool: {}", name)),
    }
}

fn tool_error(msg: &str) -> Value {
    json!({
        "content": [ { "type": "text", "text": msg } ],
        "isError": true,
    })
}

fn tool_flow_run(args: Value) -> Value {
    let script = match args.get("script").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => return tool_error("missing required argument: script (string)"),
    };

    // Preprocess: auto lib.flow, includes, macro expansion.
    let cwd = match std::env::current_dir() {
        Ok(p) => p,
        Err(e) => return tool_error(&format!("cannot resolve cwd: {}", e)),
    };
    let expanded = match preprocess::expand(&script, None, &cwd) {
        Ok(s) => s,
        Err(e) => return run_error_result("preprocess", &strip_ansi(&format!("{}", e))),
    };

    // Parse the DSL.
    let pipeline = match parser::parse(&expanded) {
        Ok(p) => p,
        Err(errs) => {
            let joined = errs
                .iter()
                .map(|e| format!("{}", e))
                .collect::<Vec<_>>()
                .join("\n");
            return run_error_result("parse", &joined);
        }
    };

    // Run with a Collect sink.
    let buf: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let truncated = Arc::new(AtomicBool::new(false));
    let emitted = Arc::new(AtomicU64::new(0));
    let sink = compiler::EventSink::Collect {
        buf: buf.clone(),
        cap_events: CAP_EVENTS,
        cap_bytes: CAP_BYTES,
        truncated: truncated.clone(),
        emitted: emitted.clone(),
    };

    if let Err(e) = compiler::compile_and_run_with_sink(pipeline, sink) {
        return run_error_result("compile_or_run", &strip_ansi(&format!("{}", e)));
    }

    let events = std::mem::take(&mut *buf.lock().unwrap());
    let event_count = emitted.load(Ordering::Relaxed);
    let was_truncated = truncated.load(Ordering::Relaxed);
    let returned = events.len();

    let payload = json!({
        "ok": true,
        "event_count": event_count,
        "returned_count": returned,
        "truncated": was_truncated,
        "events": events,
    });

    // MCP result contract: a `content` array of text/image blocks. We
    // stringify the payload as pretty JSON so the LLM sees a single
    // legible block instead of many small ones.
    json!({
        "content": [ {
            "type": "text",
            "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        } ],
        "isError": false,
    })
}

fn run_error_result(kind: &str, message: &str) -> Value {
    let payload = json!({
        "ok": false,
        "error": { "kind": kind, "message": message },
    });
    json!({
        "content": [ {
            "type": "text",
            "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        } ],
        "isError": true,
    })
}

fn tool_flow_help() -> Value {
    json!({
        "content": [ { "type": "text", "text": HELP_TEXT } ],
        "isError": false,
    })
}

/// Strip ANSI CSI escape sequences (`\x1b[…m`, etc.) from compiler
/// diagnostics — VRL's `Formatter::colored()` embeds them, and the LLM
/// gets a cleaner view without them. Terse hand-rolled scanner instead
/// of a dep; only handles the CSI form because that's all VRL emits.
fn strip_ansi(s: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // Skip until the final byte of the CSI sequence (in the
            // 0x40..=0x7e range). All bytes in a CSI sequence are ASCII,
            // so byte-level scanning here is safe.
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            // Copy the byte verbatim — CSI-safe positions preserve any
            // multi-byte UTF-8 sequences (e.g. VRL's box-drawing chars
            // in diagnostic frames) without splitting them into
            // individual `char`s.
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned())
}

const HELP_TEXT: &str = r#"flow DSL cheat-sheet

A pipeline is stages joined by `|`. Read left to right.

STAGES
  glob("path"[, name_ts="%Y-%m-%d"])   Discover files under path.
  read_lines [ordered]                 Emit one event per line.
  read_file                            Emit one event per whole file.
  search "TEXT" [context N]            SIMD literal filter. Also: search ["a", "b"].
  since @leading|@bracketed|@clf|.field "TIME"
  until  @leading|@bracketed|@clf|.field "TIME"
  between SRC "FROM" .. "TO"
  parse_json                           Sugar: `. = parse_json!(.)`.
  parse_frontmatter                    Sugar: `. = parse_frontmatter!(.)`. See below.
  filter { VRL_BOOL_EXPR }
  map    { VRL_ASSIGNMENTS }
  count [by .a, .b, %meta]             Sugar for a counter fold.
  fold by .a, .b init { INIT_VRL } reduce { REDUCE_VRL }
  sort by .path.to.field [desc|asc] [limit N]
  discover(paths = .field | { VRL_EXPR })   Feedback-loop file discovery.

VRL BLOCKS
  `.` = event body (mutable in map/reduce/init).
  `%` = file metadata: %path, %line_number, %size.
  Fallible ops need `!` (int!, string!, parse_json!, parse_yaml!) or `??` fallback.

YAML (flow extensions, not VRL stdlib)
  parse_yaml!(.)                        General YAML parse, like parse_json! for YAML.
  parse_frontmatter!(.)                 Splits a leading `---`-fenced YAML block from
                                         its body: { "frontmatter": <yaml|null>, "body": "..." }.
                                         Opening fence must be line 1, exactly `---`.
                                         Closing fence: first later line that's exactly
                                         `---` or `...`. No fence pair -> frontmatter: null,
                                         body: whole file (never errors on plain markdown).
  Example: glob("posts") | read_file | parse_frontmatter | filter { !bool!(.frontmatter.draft) }

TIME
  Relative: "1h ago", "24h ago", "7d ago", "now".
  Absolute: "2024-01-15", "2024-01-15T10:30:00Z".

MACROS + INCLUDES (preprocessor — textual substitution, not functions)
  macro NAME       = { VRL_BODY }
  macro NAME(a, b) = { ... $a ... $b ... }
  &NAME  or  &NAME(arg, ...)           Bracket-free at stage-body position.
  include "path.flow"                   Idempotent, relative to including file.
  ./lib.flow                            Auto-loaded from CWD if present.

  Compose macros at the pipe boundary, NOT inside a block:
    ✗ filter { &is_slow && &is_live }
    ✓ filter &is_slow | filter &is_live

OUTPUT SHAPE (via MCP flow_run)
  Raw events (no trailing fold):
    { "kind": "raw", "path": "...", "line_number": N, "line": "..." }
  Structured events (after parse_json / fold / etc.):
    { "kind": "structured", "path": "...", "line_number": N, "value": {...} }
  Events are capped at 1000 / 1 MB; check `truncated` in the payload.

EXAMPLES
  glob("logs") | read_lines | search "ERROR" | count
  glob("logs") | read_lines | since @leading "1h ago" | parse_json | count by .component
  glob("logs") | read_lines | parse_json | fold by .component init { .n = 0 } reduce { .n = .n + 1 }
  glob("posts") | read_file | parse_frontmatter | filter { !bool!(.frontmatter.draft) } | count
"#;
