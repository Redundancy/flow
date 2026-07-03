//! DSL preprocessor: `macro` declarations, `include` directives, and
//! `&name(args)` invocation substitution — all textual, all resolved
//! before the chumsky parser sees the script.
//!
//! Design summary (see `plans/based-on-testing-flow-idempotent-naur.md`):
//! - Auto-load `./lib.flow` if it exists — a shared macros file for the CWD.
//! - `include "path"` — splice in another file, resolved relative to the
//!   including file. Cycle-safe via a canonicalised visited-set.
//! - `macro NAME = { … }` / `macro NAME(a, b) = { … }` — register a named
//!   VRL fragment. Zero-arg form omits the parens.
//! - `&NAME` / `&NAME(arg1, arg2)` — invocation. Textually replaced with
//!   the macro body; `$a`, `$b` in the body are substituted with the
//!   caller's raw argument expressions.
//! - Macros are text-substitution, not functions: no lexical scope, no
//!   single-evaluation of args. Composition is expected at the pipe
//!   boundary (`| filter &is_slow | filter &is_live`), not intra-block.

use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
struct MacroDef {
    params: Vec<String>,
    body: String,
    /// `path:line` where the macro was declared — used for redefinition
    /// error messages so the second site can point back at the first.
    origin: String,
}

struct Ctx {
    macros: HashMap<String, MacroDef>,
    /// Canonicalised paths of files already fully processed. A repeat
    /// `include` of the same file is a silent no-op.
    visited: HashSet<PathBuf>,
}

const MAX_INCLUDE_DEPTH: usize = 16;

pub fn expand(script: &str, origin: Option<&Path>, cwd: &Path) -> Result<String> {
    let mut ctx = Ctx {
        macros: HashMap::new(),
        visited: HashSet::new(),
    };

    // Auto-load ./lib.flow (relative to CWD). Its macros become visible
    // to every script; its body is required to be macro/include only —
    // any pipeline content there is almost certainly a mistake.
    let auto_lib = cwd.join("lib.flow");
    if auto_lib.is_file() {
        let canonical = fs::canonicalize(&auto_lib).unwrap_or_else(|_| auto_lib.clone());
        // Insert first so an explicit `include "lib.flow"` in the main
        // script is a no-op (matches the general include idempotence rule).
        ctx.visited.insert(canonical);
        let src = fs::read_to_string(&auto_lib)
            .map_err(|e| anyhow::anyhow!("failed to read lib.flow: {}", e))?;
        let body = process_source(&src, &auto_lib, &mut ctx, 0)?;
        // After stripping macros and includes, only comments/whitespace
        // should remain. Reject anything else with a clear message so a
        // silently-included pipeline doesn't produce a mysterious parse
        // error downstream.
        let residual: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        if !residual.trim().is_empty() {
            bail!(
                "auto-included lib.flow must contain only `macro` and `include` directives; got:\n{}",
                residual.trim()
            );
        }
    }

    // Origin path: file the script came from (for relative include
    // resolution). For stdin / inline, use the CWD as the base.
    let origin_path: PathBuf = origin
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.join("<inline>"));

    let body = process_source(script, &origin_path, &mut ctx, 0)?;
    substitute_invocations(&body, &ctx.macros)
}

/// Scan `src` line-by-line, extracting `include` and `macro` directives
/// and appending everything else to the returned body string.
fn process_source(
    src: &str,
    origin: &Path,
    ctx: &mut Ctx,
    depth: usize,
) -> Result<String> {
    if depth > MAX_INCLUDE_DEPTH {
        bail!(
            "include depth exceeded {} at {} (cycle?)",
            MAX_INCLUDE_DEPTH,
            origin.display()
        );
    }
    let base_dir = origin.parent().unwrap_or_else(|| Path::new("."));
    let origin_hint = origin.to_string_lossy().to_string();

    let mut out = String::with_capacity(src.len());
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        if let Some(rest) = trimmed.strip_prefix("include ") {
            let rest = rest.trim();
            let path_str = parse_quoted_string(rest).map_err(|e| {
                anyhow::anyhow!("{}:{}: bad include: {}", origin_hint, i + 1, e)
            })?;
            let inc_path = base_dir.join(&path_str);
            let canonical =
                fs::canonicalize(&inc_path).unwrap_or_else(|_| inc_path.clone());
            if ctx.visited.insert(canonical) {
                let inc_src = fs::read_to_string(&inc_path).map_err(|e| {
                    anyhow::anyhow!(
                        "{}:{}: failed to read include {}: {}",
                        origin_hint,
                        i + 1,
                        inc_path.display(),
                        e
                    )
                })?;
                let inc_body = process_source(&inc_src, &inc_path, ctx, depth + 1)?;
                out.push_str(&inc_body);
                if !inc_body.ends_with('\n') {
                    out.push('\n');
                }
            }
            i += 1;
            continue;
        }

        if trimmed.starts_with("macro ") || trimmed == "macro" {
            // Collect lines until braces balance — bodies can span
            // multiple lines. Brace count is quote-aware so `"{"` inside
            // a string doesn't throw off the balance.
            let start_line = i + 1;
            let mut accum = String::new();
            accum.push_str(line);
            let (opens0, closes0) = brace_counts(line);
            let mut balance: i64 = opens0 as i64 - closes0 as i64;
            let mut seen_open = opens0 > 0;
            while !(seen_open && balance == 0) {
                i += 1;
                if i >= lines.len() {
                    bail!(
                        "{}:{}: macro body has unbalanced braces",
                        origin_hint,
                        start_line
                    );
                }
                accum.push('\n');
                accum.push_str(lines[i]);
                let (o, c) = brace_counts(lines[i]);
                balance += o as i64 - c as i64;
                if o > 0 {
                    seen_open = true;
                }
            }
            let (name, params, body) =
                parse_macro_decl(&accum).map_err(|e| {
                    anyhow::anyhow!("{}:{}: {}", origin_hint, start_line, e)
                })?;
            if let Some(prev) = ctx.macros.get(&name) {
                bail!(
                    "{}:{}: macro `{}` redefined (previous declaration at {})",
                    origin_hint,
                    start_line,
                    name,
                    prev.origin
                );
            }
            ctx.macros.insert(
                name,
                MacroDef {
                    params,
                    body,
                    origin: format!("{}:{}", origin_hint, start_line),
                },
            );
            i += 1;
            continue;
        }

        out.push_str(line);
        out.push('\n');
        i += 1;
    }
    Ok(out)
}

/// Count `{` and `}` occurrences on a line, ignoring content inside
/// `"…"` strings and anything after a `#` comment start. Returns
/// `(opens, closes)` so callers can distinguish "no braces at all" (a
/// prelude line of the macro decl) from "opened and closed on the same
/// line" (a single-line body — done immediately).
fn brace_counts(line: &str) -> (usize, usize) {
    let mut opens = 0usize;
    let mut closes = 0usize;
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut esc = false;
    for &b in bytes {
        if esc {
            esc = false;
            continue;
        }
        if in_str {
            if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'#' => break,
            b'{' => opens += 1,
            b'}' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

/// Extract the payload of a single leading `"…"` string. Rejects
/// anything else on the line (a defensive check for typos like
/// `include foo.flow`).
fn parse_quoted_string(s: &str) -> Result<String> {
    let s = s.trim();
    if !s.starts_with('"') {
        bail!("expected a quoted path, got: {}", s);
    }
    let inner = &s[1..];
    let end = inner
        .find('"')
        .ok_or_else(|| anyhow::anyhow!("unterminated string in include"))?;
    let tail = inner[end + 1..].trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        bail!("unexpected trailing content after include path: {}", tail);
    }
    Ok(inner[..end].to_string())
}

/// Parse a raw `macro NAME[(a, b)] = { BODY }` blob. Whitespace between
/// tokens is flexible; `BODY` is captured verbatim including any nested
/// braces and quoted strings.
fn parse_macro_decl(src: &str) -> Result<(String, Vec<String>, String)> {
    let after_kw = src
        .trim_start()
        .strip_prefix("macro")
        .ok_or_else(|| anyhow::anyhow!("expected `macro` keyword"))?;
    let rest = after_kw.trim_start();
    if rest.is_empty() {
        bail!("macro declaration missing name");
    }

    // Name is [A-Za-z_][A-Za-z0-9_]*.
    let name_end = rest
        .char_indices()
        .find(|(_, c)| !is_ident_cont(*c))
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    if name_end == 0 || !rest.chars().next().map(is_ident_start).unwrap_or(false) {
        bail!("macro name must start with a letter or underscore");
    }
    let name = rest[..name_end].to_string();
    let after_name = &rest[name_end..];

    // Optional `(a, b)`.
    let (params, after_params) = if let Some(after_paren) = after_name.trim_start().strip_prefix('(') {
        let close = after_paren
            .find(')')
            .ok_or_else(|| anyhow::anyhow!("macro `{}`: missing `)` in parameter list", name))?;
        let inner = &after_paren[..close];
        let params: Vec<String> = if inner.trim().is_empty() {
            Vec::new()
        } else {
            inner
                .split(',')
                .map(|p| p.trim().to_string())
                .collect()
        };
        for p in &params {
            if p.is_empty() || !p.chars().next().map(is_ident_start).unwrap_or(false)
                || !p.chars().all(is_ident_cont)
            {
                bail!("macro `{}`: invalid parameter name `{}`", name, p);
            }
        }
        (params, &after_paren[close + 1..])
    } else {
        (Vec::new(), after_name)
    };

    // `=` then `{ BODY }`.
    let after_eq = after_params
        .trim_start()
        .strip_prefix('=')
        .ok_or_else(|| anyhow::anyhow!("macro `{}`: expected `=` after name/params", name))?
        .trim_start();
    let body_src = after_eq
        .strip_prefix('{')
        .ok_or_else(|| anyhow::anyhow!("macro `{}`: body must start with `{{`", name))?;
    // Find the matching closing brace, quote-aware.
    let mut depth: i64 = 1;
    let mut in_str = false;
    let mut esc = false;
    let bytes = body_src.as_bytes();
    let mut end: Option<usize> = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        if in_str {
            if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end.ok_or_else(|| anyhow::anyhow!("macro `{}`: unclosed body", name))?;
    let body = body_src[..end].trim().to_string();
    // Anything trailing the closing brace should be blank / comment.
    let tail = body_src[end + 1..].trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        bail!("macro `{}`: unexpected content after body: {}", name, tail);
    }
    Ok((name, params, body))
}

/// Walk the preprocessed body and replace every `&NAME[(args)]`
/// occurrence with the macro body, substituting parameter references
/// (`$name`) with the caller's raw argument text. Skips content inside
/// `"…"` string literals so a literal `&foo` in a search pattern is
/// left alone.
fn substitute_invocations(
    body: &str,
    macros: &HashMap<String, MacroDef>,
) -> Result<String> {
    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if esc {
            esc = false;
            out.push(b);
            i += 1;
            continue;
        }
        if in_str {
            if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'&' && i + 1 < bytes.len() {
            let next = bytes[i + 1] as char;
            if is_ident_start(next) {
                // Reject the "call site wearing braces" mistake up front
                // — `filter { &foo }` — because if we let it through,
                // substitution produces `filter { { … } }` and VRL's
                // resulting error ("unexpected `{`") gives no hint that
                // the fix is to drop the outer braces. The scan
                // guarantees this only fires for a real `&NAME` (we
                // already know `next` is an identifier start), so `&&`
                // in VRL logical-and expressions is unaffected.
                let last_nonws = out.iter().rev().find(|&&c| !c.is_ascii_whitespace());
                if last_nonws == Some(&b'{') {
                    // Parse the name (for the message) then bail.
                    let mut j = i + 1;
                    while j < bytes.len() && is_ident_cont(bytes[j] as char) {
                        j += 1;
                    }
                    let name = std::str::from_utf8(&bytes[i + 1..j])?;
                    bail!(
                        "macro invocations don't take braces at the call site — write `&{}` (or `&{}(…)`) as the whole stage body, not `{{ &{} }}`. Macros expand into the braces themselves.",
                        name, name, name
                    );
                }
                // Parse the identifier.
                let name_start = i + 1;
                let mut j = name_start;
                while j < bytes.len() && is_ident_cont(bytes[j] as char) {
                    j += 1;
                }
                let name = std::str::from_utf8(&bytes[name_start..j])?.to_string();
                // Optional argument list.
                let (args, end) = if j < bytes.len() && bytes[j] == b'(' {
                    let (a, consumed) = parse_arg_list(&bytes[j..])?;
                    (a, j + consumed)
                } else {
                    (Vec::new(), j)
                };
                let mdef = macros.get(&name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown macro `&{}` — declare it with `macro {} = {{ … }}` or add an `include`",
                        name,
                        name
                    )
                })?;
                if args.len() != mdef.params.len() {
                    bail!(
                        "macro `&{}` expected {} argument(s), got {}",
                        name,
                        mdef.params.len(),
                        args.len()
                    );
                }
                let mut expanded = mdef.body.clone();
                for (p, a) in mdef.params.iter().zip(args.iter()) {
                    // `$name` — replace occurrences that aren't part of a
                    // longer identifier. Simple string replace is fine
                    // because parameter names are validated identifiers
                    // and VRL identifiers cannot start with `$`.
                    expanded = replace_param(&expanded, p, a);
                }
                // Wrap in braces so the invocation site `filter &foo`
                // produces `filter { … }` — matching the shape the
                // existing chumsky parser already accepts at every
                // stage-body slot (`filter { … }`, `map { … }`, `fold …
                // init { … } reduce { … }`, `discover(paths = { … })`).
                // Intra-block use like `filter { &foo && .live }` will
                // produce `filter { { … } && .live }` which VRL rejects
                // — that surfaces the "macros are stage-level only" rule
                // via the compiler rather than a bespoke check.
                //
                // The `# from …` line is a VRL comment (VRL treats `#`
                // as line-comment to end-of-line). It has no runtime
                // effect but survives to the VRL diagnostic's source
                // window, so a bad-VRL macro body shows `# from
                // lib.flow:N (macro name)` right above the offending
                // token — the user sees which macro to fix without
                // grepping the whole library.
                out.push(b'{');
                out.push(b' ');
                out.push(b'#');
                out.push(b' ');
                out.extend_from_slice(
                    format!("from {} (macro {})", mdef.origin, name).as_bytes(),
                );
                out.push(b'\n');
                out.extend_from_slice(expanded.as_bytes());
                out.push(b' ');
                out.push(b'}');
                i = end;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).map_err(|e| anyhow::anyhow!("invalid UTF-8 after expansion: {}", e))
}

/// Replace `$param` with `arg`, only when the `$name` isn't followed by
/// an identifier continuation character (so `$m` doesn't clobber
/// `$ms`).
fn replace_param(src: &str, param: &str, arg: &str) -> String {
    let needle = format!("${}", param);
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let nb = needle.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + nb.len() <= bytes.len() && &bytes[i..i + nb.len()] == nb {
            // Check the byte after doesn't continue the identifier.
            let after_ok = i + nb.len() == bytes.len()
                || !is_ident_cont(bytes[i + nb.len()] as char);
            if after_ok {
                out.push_str(arg);
                i += nb.len();
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Parse `(a, b, c)` — respects nested parens, braces, and quoted
/// strings so args can themselves be VRL expressions containing any of
/// those. Returns the list of trimmed argument slices and the number
/// of bytes consumed (including the outer parens).
fn parse_arg_list(bytes: &[u8]) -> Result<(Vec<String>, usize)> {
    debug_assert_eq!(bytes[0], b'(');
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut depth_paren: i64 = 1;
    let mut depth_brace: i64 = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut i = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if esc {
            esc = false;
            cur.push(b as char);
            i += 1;
            continue;
        }
        if in_str {
            cur.push(b as char);
            if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_str = true;
                cur.push('"');
            }
            b'(' => {
                depth_paren += 1;
                cur.push('(');
            }
            b')' => {
                depth_paren -= 1;
                if depth_paren == 0 {
                    let s = cur.trim().to_string();
                    if !s.is_empty() || !args.is_empty() {
                        args.push(s);
                    }
                    return Ok((args, i + 1));
                }
                cur.push(')');
            }
            b'{' => {
                depth_brace += 1;
                cur.push('{');
            }
            b'}' => {
                depth_brace -= 1;
                cur.push('}');
            }
            b',' if depth_paren == 1 && depth_brace == 0 => {
                args.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(b as char),
        }
        i += 1;
    }
    bail!("unterminated argument list in macro invocation")
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_ident_cont(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        std::env::temp_dir()
    }

    #[test]
    fn passthrough_when_no_directives() {
        let script = "glob(\"src\") | read_lines | search \"fn\"";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert_eq!(out.trim(), script.trim());
    }

    #[test]
    fn zero_arg_macro() {
        let script = "\
macro bump = { .count = .count + 1 }
glob(\"src\") | read_lines | fold by .path init { .count = 0 } reduce &bump
";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains(".count = .count + 1"), "expanded body missing: {}", out);
        assert!(!out.contains("&bump"));
        // The declaration line `macro bump = { … }` is stripped; the
        // only remaining "macro bump" mention should be the injected
        // source-attribution comment `# from …:1 (macro bump)`.
        assert!(!out.contains("macro bump = "));
    }

    #[test]
    fn param_macro_named_substitution() {
        let script = "\
macro at_least(n) = { .len >= $n }
glob(\"x\") | read_lines | filter &at_least(10)
";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains(".len >= 10"), "expected substitution, got: {}", out);
    }

    #[test]
    fn param_prefix_not_clobbered() {
        // $m should not match inside $ms
        let script = "\
macro f(ms) = { $ms }
glob(\"x\") | read_lines | filter &f(500)
";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains("500"), "got: {}", out);
    }

    #[test]
    fn redefinition_errors() {
        let script = "\
macro bump = { .a = 1 }
macro bump = { .a = 2 }
glob(\"x\")
";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("redefined"), "got: {}", msg);
    }

    #[test]
    fn unknown_macro_errors() {
        let script = "glob(\"x\") | filter &nope";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        assert!(format!("{}", err).contains("unknown macro"));
    }

    #[test]
    fn string_literal_leaves_amp_alone() {
        let script = "glob(\"x\") | search \"&foo\"";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains("\"&foo\""), "got: {}", out);
    }

    #[test]
    fn multiline_macro_body() {
        let script = "\
macro seed = {
  .count = 0
  .max = 0
}
glob(\"x\") | fold by .k init &seed reduce { .count = .count + 1 }
";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains(".count = 0"));
        assert!(out.contains(".max = 0"));
    }

    #[test]
    fn arg_count_mismatch_errors() {
        let script = "\
macro f(a, b) = { $a + $b }
glob(\"x\") | filter &f(1)
";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        assert!(format!("{}", err).contains("expected 2"));
    }

    #[test]
    fn call_site_with_braces_errors_clearly() {
        // The v1 rule: macro invocations are the WHOLE stage body, not
        // wrapped in `{ … }`. Detect and hint before we substitute
        // (which would produce nested braces VRL can't parse).
        let script = "\
macro bump = { .count = .count + 1 }
glob(\"x\") | filter { &bump }
";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("don't take braces"), "got: {}", msg);
        assert!(msg.contains("&bump"), "got: {}", msg);
    }

    #[test]
    fn call_site_without_braces_ok_next_to_open_brace_from_earlier_stage() {
        // `filter &bump` following an earlier `{` — the earlier brace
        // is followed by a non-`{` token (e.g. `.a = 1 }`), so the
        // "last non-ws char is `{`" heuristic doesn't false-positive.
        let script = "\
macro bump = { .count = .count + 1 }
glob(\"x\") | read_lines | filter { .a } | filter &bump
";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains(".count = .count + 1"));
    }

    #[test]
    fn logical_and_operator_untouched() {
        // VRL's `&&` starts with `&` but the next char isn't an ident
        // start, so the scanner skips it and no expansion is attempted.
        let script = "glob(\"x\") | read_lines | filter { .a && .b }";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains(".a && .b"), "got: {}", out);
    }

    #[test]
    fn macro_missing_equals_errors() {
        let script = "\
macro bump { .count = .count + 1 }
glob(\"x\")
";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("expected `=`"), "got: {}", msg);
    }

    #[test]
    fn macro_missing_body_open_brace_errors() {
        let script = "\
macro bump = .count = .count + 1
glob(\"x\")
";
        // Without any `{` on the line, the multi-line collector never
        // meets its "seen_open && balance == 0" exit and reports the
        // unbalanced-braces message. That's an acceptable diagnostic
        // for this input.
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("unbalanced braces") || msg.contains("body must start with"),
            "got: {}",
            msg
        );
    }

    #[test]
    fn macro_missing_name_errors() {
        let script = "\
macro = { .a = 1 }
glob(\"x\")
";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("missing name") || msg.contains("must start with"),
            "got: {}",
            msg
        );
    }

    #[test]
    fn include_bad_quotes_errors() {
        let script = "include foo.flow\nglob(\"x\")";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("expected a quoted path") || msg.contains("bad include"),
            "got: {}",
            msg
        );
    }

    #[test]
    fn include_unterminated_string_errors() {
        let script = "include \"foo.flow\nglob(\"x\")";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("unterminated"), "got: {}", msg);
    }

    #[test]
    fn arg_list_unterminated_errors() {
        let script = "\
macro f(a) = { $a }
glob(\"x\") | filter &f(1
";
        let err = expand(script, None, &tmpdir()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("unterminated"), "got: {}", msg);
    }

    #[test]
    fn arg_with_nested_parens_and_commas() {
        // Args are parsed with respect to nested delimiters and quoted
        // strings — a function call inside an arg, or a comma inside a
        // string, must not split the arg list.
        let script = "\
macro f(a, b) = { $a + $b }
glob(\"x\") | filter &f(to_int(x, 10), \"c,d\")
";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.contains("to_int(x, 10) + \"c,d\""), "got: {}", out);
    }

    #[test]
    fn empty_script_passthrough() {
        let out = expand("", None, &tmpdir()).unwrap();
        assert_eq!(out.trim(), "");
    }

    #[test]
    fn only_directives_yields_empty_body() {
        // Script that's nothing but macro decls (would be a downstream
        // parse error, but the preprocessor itself shouldn't complain).
        let script = "macro a = { .x = 1 }\nmacro b = { .y = 2 }\n";
        let out = expand(script, None, &tmpdir()).unwrap();
        assert!(out.trim().is_empty(), "got: {:?}", out);
    }
}
