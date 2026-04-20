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

    let field = just('.')
        .ignore_then(text::ident())
        .map(|s| format!(".{}", s));

    let glob = text::keyword("glob")
        .padded()
        .ignore_then(just('('))
        .ignore_then(str_val.clone().padded())
        .then_ignore(just(')'))
        .map(Stage::Glob);

    let read_lines = text::keyword("read_lines")
        .padded()
        .map(|_| Stage::ReadLines);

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

    let fold_by = field.clone().separated_by(just(',').padded());
    let fold_stage = text::keyword("fold")
        .padded()
        .ignore_then(text::keyword("by").padded())
        .ignore_then(fold_by)
        .then_ignore(text::keyword("init").padded())
        .then(top_block.clone())
        .then_ignore(text::keyword("reduce").padded())
        .then(top_block.clone())
        .map(|((by, init), reduce)| Stage::Fold { by, init, reduce });

    let discover_stage = text::keyword("discover")
        .padded()
        .ignore_then(just('(').padded())
        .ignore_then(text::keyword("paths").padded())
        .ignore_then(just('=').padded())
        .ignore_then(field.clone())
        .then_ignore(just(')').padded())
        .map(Stage::Discover);

    let search_stage = text::keyword("search")
        .padded()
        .ignore_then(str_val.clone().padded())
        .map(Stage::Search);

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
