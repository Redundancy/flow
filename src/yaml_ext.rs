//! Custom VRL functions flow adds on top of `vrl::stdlib::all()`.
//!
//! VRL 0.32.0 ships `parse_json` but no YAML equivalent. Two functions
//! here fill that gap:
//!
//! - `parse_yaml!(.)` — general-purpose YAML parsing, the direct
//!   analogue of `parse_json!(.)`.
//! - `parse_frontmatter!(.)` — a dedicated function for the
//!   split-then-parse-YAML-prefix shape markdown frontmatter needs.
//!   Fence detection is done in Rust (line-based scan), not via a VRL
//!   `split()` call, so an indented YAML block scalar that happens to
//!   contain `---` mid-line can't be mistaken for the closing fence —
//!   only a line that *starts* the file/frontmatter with exactly
//!   `---` (open) or `---`/`...` (close) counts.
//!
//! Both rely on `vrl::value::Value` implementing `serde::Deserialize`
//! generically (`deserializer.deserialize_any(ValueVisitor)`), the same
//! mechanism `parse_json` uses via `serde_json::from_slice::<Value>`.
//! `serde_yaml_ng::from_str::<Value>(...)` gets the same free ride — no
//! manual YAML-to-VRL conversion needed.

use vrl::compiler::prelude::*;

// ---------------------------------------------------------------------
// parse_yaml
// ---------------------------------------------------------------------

fn parse_yaml(value: &Value) -> Resolved {
    let bytes = value.clone().try_bytes()?;
    let s = std::str::from_utf8(&bytes).map_err(|e| format!("invalid utf-8: {e}"))?;
    serde_yaml_ng::from_str::<Value>(s)
        .map_err(|e| format!("unable to parse yaml: {e}").into())
}

/// Permissive return-type shape shared by `parse_yaml` and the
/// `frontmatter` field of `parse_frontmatter` — mirrors VRL's own
/// (private) `json_type_def()` since YAML documents can bottom out in
/// any of these VRL kinds.
fn yaml_inner_kind() -> Kind {
    Kind::null()
        | Kind::bytes()
        | Kind::integer()
        | Kind::float()
        | Kind::boolean()
        | Kind::array(Collection::any())
        | Kind::object(Collection::any())
}

fn yaml_type_def() -> TypeDef {
    TypeDef::bytes()
        .fallible()
        .or_boolean()
        .or_integer()
        .or_float()
        .add_null()
        .or_null()
        .or_array(Collection::from_unknown(yaml_inner_kind()))
        .or_object(Collection::from_unknown(yaml_inner_kind()))
}

#[derive(Clone, Copy, Debug)]
pub struct ParseYaml;

impl Function for ParseYaml {
    fn identifier(&self) -> &'static str {
        "parse_yaml"
    }

    fn summary(&self) -> &'static str {
        "parse a string to a YAML type"
    }

    fn usage(&self) -> &'static str {
        indoc! {"
            Parses the provided `value` as YAML.

            Only the value types YAML supports are returned (null, bool, int,
            float, string, array, object). This is the YAML analogue of
            `parse_json`.
        "}
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &["`value` is not a valid YAML-formatted payload."]
    }

    fn return_kind(&self) -> u16 {
        kind::BOOLEAN
            | kind::INTEGER
            | kind::FLOAT
            | kind::BYTES
            | kind::OBJECT
            | kind::ARRAY
            | kind::NULL
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[Parameter::required(
            "value",
            kind::BYTES,
            "The string representation of the YAML to parse.",
        )];
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse YAML",
                source: r#"parse_yaml!("key: val")"#,
                result: Ok(r#"{ "key": "val" }"#),
            },
            example! {
                title: "Parse YAML sequence",
                source: r#"parse_yaml!("- 1\n- 2\n- 3")"#,
                result: Ok("[1, 2, 3]"),
            },
            example! {
                title: "Invalid YAML value",
                source: r#"parse_yaml!("key: [unterminated")"#,
                result: Err(
                    r#"function call error for "parse_yaml" at (0:33): unable to parse yaml: while parsing a flow sequence, did not find expected ',' or ']' at line 1 column 6"#,
                ),
            },
        ]
    }

    fn compile(
        &self,
        _state: &state::TypeState,
        _ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        let value = arguments.required("value");
        Ok(ParseYamlFn { value }.as_expr())
    }
}

#[derive(Debug, Clone)]
struct ParseYamlFn {
    value: Box<dyn Expression>,
}

impl FunctionExpression for ParseYamlFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        parse_yaml(&value)
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        yaml_type_def()
    }
}

// ---------------------------------------------------------------------
// parse_frontmatter
// ---------------------------------------------------------------------

/// Locate a leading YAML frontmatter block. Returns
/// `Some((frontmatter_src, body))` when the file opens with a `---`
/// fence line and a later line closes it with `---` or `...`;
/// otherwise `None` (no frontmatter — whole input is body).
///
/// Fence lines must consist of exactly the marker plus optional
/// trailing whitespace — a `---` appearing mid-line (e.g. inside an
/// indented YAML block scalar, or a markdown horizontal rule in the
/// body) is never mistaken for a fence.
fn split_frontmatter(s: &str) -> Option<(&str, &str)> {
    // Tolerate a UTF-8 BOM before the opening fence.
    let s = s.strip_prefix('\u{feff}').unwrap_or(s);

    let mut offset = 0usize;
    let mut lines = s.split_inclusive('\n');

    let first = lines.next()?;
    if first.trim_end_matches(['\r', '\n']).trim_end() != "---" {
        return None;
    }
    offset += first.len();

    let fm_start = offset;
    for line in lines {
        let trimmed = line.trim_end_matches(['\r', '\n']).trim_end();
        if trimmed == "---" || trimmed == "..." {
            let fm_end = offset;
            let body_start = offset + line.len();
            return Some((&s[fm_start..fm_end], &s[body_start..]));
        }
        offset += line.len();
    }
    None
}

fn parse_frontmatter(value: &Value) -> Resolved {
    let bytes = value.clone().try_bytes()?;
    let s = std::str::from_utf8(&bytes).map_err(|e| format!("invalid utf-8: {e}"))?;

    let mut out = ObjectMap::new();
    match split_frontmatter(s) {
        Some((fm_src, body)) => {
            let fm = serde_yaml_ng::from_str::<Value>(fm_src)
                .map_err(|e| format!("unable to parse frontmatter: {e}"))?;
            out.insert("frontmatter".into(), fm);
            out.insert("body".into(), Value::from(body));
        }
        None => {
            out.insert("frontmatter".into(), Value::Null);
            out.insert("body".into(), Value::from(s));
        }
    }
    Ok(Value::Object(out))
}

fn frontmatter_type_def() -> TypeDef {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("frontmatter".into(), yaml_inner_kind());
    fields.insert("body".into(), Kind::bytes());
    TypeDef::object(Collection::from(fields)).fallible()
}

#[derive(Clone, Copy, Debug)]
pub struct ParseFrontmatter;

impl Function for ParseFrontmatter {
    fn identifier(&self) -> &'static str {
        "parse_frontmatter"
    }

    fn summary(&self) -> &'static str {
        "split a markdown-style leading YAML frontmatter block from its body"
    }

    fn usage(&self) -> &'static str {
        indoc! {"
            Parses `value` as a file that may open with a YAML frontmatter
            block delimited by a `---` line and closed by a later `---` or
            `...` line, e.g. Jekyll/Hugo/Zola/Astro/mkdocs markdown.

            Returns `{ \"frontmatter\": <parsed yaml or null>, \"body\": <string> }`.
            When the input has no valid opening+closing fence pair,
            `frontmatter` is `null` and `body` is the entire input — this
            never errors on plain markdown with no frontmatter.
        "}
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &["the frontmatter block is present but is not valid YAML."]
    }

    fn return_kind(&self) -> u16 {
        kind::OBJECT
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[Parameter::required(
            "value",
            kind::BYTES,
            "The file content to split.",
        )];
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse frontmatter",
                source: r#"parse_frontmatter!("---\ntitle: Hi\n---\nBody text")"#,
                result: Ok(r#"{ "frontmatter": { "title": "Hi" }, "body": "Body text" }"#),
            },
            example! {
                title: "No frontmatter",
                source: r#"parse_frontmatter!("Just markdown, no fence.")"#,
                result: Ok(r#"{ "frontmatter": null, "body": "Just markdown, no fence." }"#),
            },
        ]
    }

    fn compile(
        &self,
        _state: &state::TypeState,
        _ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        let value = arguments.required("value");
        Ok(ParseFrontmatterFn { value }.as_expr())
    }
}

#[derive(Debug, Clone)]
struct ParseFrontmatterFn {
    value: Box<dyn Expression>,
}

impl FunctionExpression for ParseFrontmatterFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        parse_frontmatter(&value)
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        frontmatter_type_def()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Plain #[test] fns calling the free `parse_yaml`/`parse_frontmatter`
    // functions directly, rather than `test_function!`/`func_args!` —
    // those macros require the vrl crate's own `test` cargo feature,
    // which we don't want to force on for a normal build. `value!` is
    // also sidestepped (its re-export through the prelude glob is
    // ambiguous with the `vrl::value::value` module of the same name)
    // in favor of this tiny local builder.
    fn obj(pairs: &[(&str, Value)]) -> Value {
        let mut m = ObjectMap::new();
        for (k, v) in pairs {
            m.insert((*k).into(), v.clone());
        }
        Value::Object(m)
    }

    fn arr(items: &[Value]) -> Value {
        Value::Array(items.to_vec())
    }

    #[test]
    fn parse_yaml_scalar() {
        assert_eq!(parse_yaml(&Value::from("42")).unwrap(), Value::Integer(42));
    }

    #[test]
    fn parse_yaml_mapping() {
        assert_eq!(
            parse_yaml(&Value::from("key: val\nnum: 3")).unwrap(),
            obj(&[("key", Value::from("val")), ("num", Value::Integer(3))])
        );
    }

    #[test]
    fn parse_yaml_sequence() {
        assert_eq!(
            parse_yaml(&Value::from("- 1\n- 2\n- 3")).unwrap(),
            arr(&[Value::Integer(1), Value::Integer(2), Value::Integer(3)])
        );
    }

    #[test]
    fn parse_yaml_null_tilde() {
        assert_eq!(
            parse_yaml(&Value::from("key: ~")).unwrap(),
            obj(&[("key", Value::Null)])
        );
    }

    #[test]
    fn parse_yaml_nested() {
        assert_eq!(
            parse_yaml(&Value::from("outer:\n  inner: [a, b]\n  flag: true")).unwrap(),
            obj(&[(
                "outer",
                obj(&[
                    ("inner", arr(&[Value::from("a"), Value::from("b")])),
                    ("flag", Value::Boolean(true)),
                ])
            )])
        );
    }

    #[test]
    fn parse_yaml_invalid_errors() {
        let err = parse_yaml(&Value::from("key: [unterminated")).unwrap_err();
        assert!(
            format!("{err}").contains("unable to parse yaml"),
            "got: {err}"
        );
    }

    #[test]
    fn non_string_mapping_key() {
        // YAML permits non-string scalar keys; document actual behavior
        // rather than assuming. serde's map-key deserialization for a
        // `KeyString` target coerces the scalar to its string form.
        let v = parse_yaml(&Value::from("1: one\ntrue: yes")).unwrap();
        match v {
            Value::Object(map) => {
                assert!(map.contains_key("1"), "map: {:?}", map);
                assert!(map.contains_key("true"), "map: {:?}", map);
            }
            other => panic!("expected object, got {:?}", other),
        }
    }

    #[test]
    fn frontmatter_well_formed() {
        let input = "---\ntitle: Hi\ndraft: false\n---\nBody text\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        assert_eq!(
            map.get("frontmatter"),
            Some(&obj(&[
                ("title", Value::from("Hi")),
                ("draft", Value::Boolean(false)),
            ]))
        );
        assert_eq!(map.get("body"), Some(&Value::from("Body text\n")));
    }

    #[test]
    fn frontmatter_closed_by_ellipsis() {
        let input = "---\nk: v\n...\nBody\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        assert_eq!(map.get("frontmatter"), Some(&obj(&[("k", Value::from("v"))])));
        assert_eq!(map.get("body"), Some(&Value::from("Body\n")));
    }

    #[test]
    fn no_opening_fence_is_whole_body() {
        let input = "# Just markdown\n\nNo frontmatter here.\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        assert_eq!(map.get("frontmatter"), Some(&Value::Null));
        assert_eq!(map.get("body"), Some(&Value::from(input)));
    }

    #[test]
    fn opening_fence_no_closing_fence_is_whole_body() {
        let input = "---\ntitle: Unterminated\n\nNever closes.\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        assert_eq!(map.get("frontmatter"), Some(&Value::Null));
        assert_eq!(map.get("body"), Some(&Value::from(input)));
    }

    #[test]
    fn body_horizontal_rule_not_mistaken_for_reopening() {
        let input = "---\ntitle: Hi\n---\nBefore\n\n---\n\nAfter\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        assert_eq!(map.get("frontmatter"), Some(&obj(&[("title", Value::from("Hi"))])));
        assert_eq!(
            map.get("body"),
            Some(&Value::from("Before\n\n---\n\nAfter\n"))
        );
    }

    #[test]
    fn block_scalar_dashes_not_mistaken_for_closing_fence() {
        // A YAML block scalar (`|`) inside the frontmatter can contain a
        // line that is indented and merely *contains* "---" — must not
        // be mistaken for the closing fence, which requires the line to
        // consist of exactly "---" (no leading indentation, no other
        // content).
        let input = "---\nnote: |\n  see --- section below\n---\nBody\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        let Some(Value::Object(fm)) = map.get("frontmatter") else {
            panic!("expected frontmatter object, got {:?}", map.get("frontmatter"))
        };
        assert!(
            fm.get("note")
                .and_then(|v| v.as_bytes())
                .map(|b| String::from_utf8_lossy(b).contains("see --- section below"))
                .unwrap_or(false),
            "note field missing block scalar content: {:?}",
            fm.get("note")
        );
        assert_eq!(map.get("body"), Some(&Value::from("Body\n")));
    }

    #[test]
    fn frontmatter_with_crlf_line_endings() {
        let input = "---\r\ntitle: Hi\r\n---\r\nBody\r\n";
        let v = parse_frontmatter(&Value::from(input)).unwrap();
        let Value::Object(map) = v else { panic!("expected object") };
        assert_eq!(map.get("frontmatter"), Some(&obj(&[("title", Value::from("Hi"))])));
        assert_eq!(map.get("body"), Some(&Value::from("Body\r\n")));
    }
}
