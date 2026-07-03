use chumsky::prelude::*;
use crate::ast::{Pipeline, Stage, TimeSource};

pub fn parser() -> impl Parser<char, Pipeline, Error = Simple<char>> {
    let str_val = just('"')
        .ignore_then(filter(|c: &char| *c != '"').repeated())
        .then_ignore(just('"'))
        .collect::<String>();

    let block = recursive(|block| {
        choice((
            filter(|c: &char| *c != '{' && *c != '}').repeated().at_least(1).collect::<String>(),
            just('{').ignore_then(block).then_ignore(just('}')).map(|s: String| format!("{{{}}}", s)),
        ))
        .repeated()
        .collect::<Vec<String>>()
        .map(|v| v.join(""))
    });

    let top_block = just('{')
        .ignore_then(block)
        .then_ignore(just('}'))
        .padded()
        .map(|s| s.trim().to_string());

    // Single-segment field reference used in a few places (time-source
    // path, discover field). Kept narrow for those.
    let field = just('.')
        .ignore_then(text::ident())
        .map(|s| format!(".{}", s));

    // Multi-segment path: `.a`, `.a.b.c`, `%path`, `%meta.region`. Used by
    // `fold by`, `count by`, `sort by`. Accepts either the `.` (event body)
    // or `%` (event metadata) root so users can aggregate by file-level
    // facts as naturally as by parsed fields.
    let multi_path = choice((
        just('.')
            .ignore_then(text::ident())
            .then(just('.').ignore_then(text::ident()).repeated())
            .map(|(first, rest): (String, Vec<String>)| {
                let mut out = format!(".{}", first);
                for seg in rest {
                    out.push('.');
                    out.push_str(&seg);
                }
                out
            }),
        just('%')
            .ignore_then(text::ident())
            .then(just('.').ignore_then(text::ident()).repeated())
            .map(|(first, rest): (String, Vec<String>)| {
                let mut out = format!("%{}", first);
                for seg in rest {
                    out.push('.');
                    out.push_str(&seg);
                }
                out
            }),
    ));

    // Optional `, name_ts="..."` trailing kwarg after the path. The comma
    // is required (mirrors Python/Rust kwarg style); the keyword must be
    // `name_ts` with a quoted strftime value. Anything else fails the
    // parser so typos don't silently become no-ops.
    let name_ts_kwarg = just(',')
        .padded()
        .ignore_then(text::keyword("name_ts").padded())
        .ignore_then(just('=').padded())
        .ignore_then(str_val.clone().padded());
    let glob = text::keyword("glob")
        .padded()
        .ignore_then(just('('))
        .ignore_then(str_val.clone().padded())
        .then(name_ts_kwarg.or_not())
        .then_ignore(just(')'))
        .map(|(path, name_ts)| Stage::Glob { path, name_ts });

    // `read_lines` optionally followed by `ordered` — a bare keyword, not
    // a kwarg. Marks the file set as time-ordered so the reader can
    // short-circuit scans when a time-window is active. See AST doc for
    // the correctness caveat.
    let read_lines = text::keyword("read_lines")
        .padded()
        .ignore_then(text::keyword("ordered").padded().or_not())
        .map(|ordered| Stage::ReadLines { ordered: ordered.is_some() });

    let read_file = text::keyword("read_file")
        .padded()
        .map(|_| Stage::ReadFile);

    let map_stage = text::keyword("map")
        .padded()
        .ignore_then(top_block.clone())
        .map(Stage::Map);

    let filter_stage = text::keyword("filter")
        .padded()
        .ignore_then(top_block.clone())
        .map(Stage::Filter);

    let fold_by = multi_path.clone().separated_by(just(',').padded());
    let fold_stage = text::keyword("fold")
        .padded()
        .ignore_then(text::keyword("by").padded())
        .ignore_then(fold_by)
        .then_ignore(text::keyword("init").padded())
        .then(top_block.clone())
        .then_ignore(text::keyword("reduce").padded())
        .then(top_block.clone())
        .map(|((by, init), reduce)| Stage::Fold { by, init, reduce });

    // `discover(paths = ...)` accepts either a simple field path
    // (`discover(paths = .ref)`) or a full VRL block for inline
    // extraction (`discover(paths = { l = string!(.); ... })`). The
    // block form lets users extract from raw line bytes without an
    // intermediate `map` that would restructure the event.
    let discover_paths_expr = choice((top_block.clone(), field.clone()));
    let discover_stage = text::keyword("discover")
        .padded()
        .ignore_then(just('(').padded())
        .ignore_then(text::keyword("paths").padded())
        .ignore_then(just('=').padded())
        .ignore_then(discover_paths_expr)
        .then_ignore(just(')').padded())
        .map(Stage::Discover);

    // `search "literal"` or `search ["a", "b", "c"]`. Single form maps
    // to a one-element vec so the runtime can unconditionally treat
    // patterns as a list, with a fast path when len == 1.
    let str_list = just('[')
        .padded()
        .ignore_then(str_val.clone().padded().separated_by(just(',').padded()))
        .then_ignore(just(']'))
        .padded();
    let search_patterns = choice((
        str_list,
        str_val.clone().padded().map(|s| vec![s]),
    ));
    let search_stage = text::keyword("search")
        .padded()
        .ignore_then(search_patterns)
        .then(
            text::keyword("context")
                .padded()
                .ignore_then(text::int::<char, Simple<char>>(10))
                .map(|s: String| s.parse::<usize>().unwrap())
                .or_not(),
        )
        .map(|(patterns, context)| Stage::Search {
            patterns,
            context: context.unwrap_or(0),
        });

    let time_source = choice((
        just('@').ignore_then(text::ident()).try_map(|name: String, span| {
            match name.as_str() {
                "leading"   => Ok(TimeSource::Leading),
                "bracketed" => Ok(TimeSource::Bracketed),
                "clf"       => Ok(TimeSource::Clf),
                _ => Err(Simple::custom(span, format!(
                    "unknown time source @{} (expected @leading, @bracketed, or @clf)", name))),
            }
        }),
        field.clone().map(|f| TimeSource::Field(f)),
    ));

    let since_stage = text::keyword("since")
        .padded()
        .ignore_then(time_source.clone().padded())
        .then(str_val.clone().padded())
        .map(|(source, time)| Stage::Since { source, time });

    let until_stage = text::keyword("until")
        .padded()
        .ignore_then(time_source.clone().padded())
        .then(str_val.clone().padded())
        .map(|(source, time)| Stage::Until { source, time });

    let between_stage = text::keyword("between")
        .padded()
        .ignore_then(time_source.clone().padded())
        .then(str_val.clone().padded())
        .then_ignore(just("..").padded())
        .then(str_val.clone().padded())
        .map(|((source, from), to)| Stage::Between { source, from, to });

    // `parse_json` lowers to a map that replaces `.` with the parsed
    // JSON. Under Vector semantics `.` is the event body, so this is
    // clean: `.` was the raw line bytes, now it's the parsed object.
    // File-level facts (`%path`, `%line_number`, `%size`) live on `%`
    // and are untouched by replacing `.`.
    let parse_json_stage = text::keyword("parse_json")
        .padded()
        .map(|_| Stage::Map(". = parse_json!(.)".to_string()));

    // `parse_frontmatter` lowers the same way `parse_json` does — sugar
    // for a `map` that replaces `.` with the parsed
    // `{ frontmatter, body }` shape. `parse_frontmatter!` is a flow
    // extension (src/yaml_ext.rs), not VRL stdlib.
    let parse_frontmatter_stage = text::keyword("parse_frontmatter")
        .padded()
        .map(|_| Stage::Map(". = parse_frontmatter!(.)".to_string()));

    // `count` is pure sugar: `count` alone → `fold by init { .count = 0 }
    // reduce { .count = .count + 1 }`; `count by .level` adds the
    // grouping keys. Lowered at parse time so the runtime sees a plain
    // Fold and all the downstream optimisations (init pre-evaluation,
    // shard batching, etc.) apply automatically.
    let count_stage = text::keyword("count")
        .padded()
        .ignore_then(
            text::keyword("by")
                .padded()
                .ignore_then(multi_path.clone().separated_by(just(',').padded()))
                .or_not(),
        )
        .map(|by_opt| Stage::Fold {
            by: by_opt.unwrap_or_default(),
            init: ".count = 0".to_string(),
            reduce: ".count = .count + 1".to_string(),
        });

    // sort by <dotted.path> [desc|asc] [limit N]
    // The `by` expression is stored as a VRL source string and compiled
    // normally; at runtime the sort stage evaluates it per event to pull
    // the sort key. Multi-segment paths like `.state.count` work because
    // VRL handles them natively.
    let sort_path = just('.')
        .ignore_then(text::ident())
        .then(just('.').ignore_then(text::ident()).repeated())
        .map(|(first, rest): (String, Vec<String>)| {
            let mut out = format!(".{}", first);
            for seg in rest {
                out.push('.');
                out.push_str(&seg);
            }
            out
        });

    let sort_dir = choice((
        text::keyword("desc").to(true),
        text::keyword("asc").to(false),
    ));

    let sort_limit = text::keyword("limit")
        .padded()
        .ignore_then(text::int::<char, Simple<char>>(10))
        .map(|s: String| s.parse::<usize>().unwrap());

    let sort_stage = text::keyword("sort")
        .padded()
        .ignore_then(text::keyword("by").padded())
        .ignore_then(sort_path.padded())
        .then(sort_dir.padded().or_not())
        .then(sort_limit.padded().or_not())
        .map(|((by, desc), limit)| Stage::Sort {
            by,
            desc: desc.unwrap_or(false),
            limit,
        });

    let stage = choice((
        glob,
        read_lines,
        read_file,
        map_stage,
        filter_stage,
        fold_stage,
        discover_stage,
        search_stage,
        since_stage,
        until_stage,
        between_stage,
        parse_json_stage,
        parse_frontmatter_stage,
        count_stage,
        sort_stage,
    ));

    stage
        .padded()
        .separated_by(just('|'))
        .map(|stages| Pipeline { stages })
        .then_ignore(end())
}

pub fn parse(input: &str) -> Result<Pipeline, Vec<Simple<char>>> {
    parser().parse(input)
}
