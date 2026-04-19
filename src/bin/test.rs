use chumsky::prelude::*;

#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Glob(String),
    ReadLines,
    ReadFile,
    Map(String),
    Filter(String),
    Fold { by: Vec<String>, code: String },
    Discover(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub stages: Vec<Stage>,
}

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

    let top_block = just('{').ignore_then(block).then_ignore(just('}')).padded().map(|s| s.trim().to_string());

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
        .then(top_block.clone())
        .map(|(by, code)| Stage::Fold { by, code });

    let discover_stage = text::keyword("discover")
        .padded()
        .ignore_then(just('(').padded())
        .ignore_then(text::keyword("paths").padded())
        .ignore_then(just('=').padded())
        .ignore_then(field.clone())
        .then_ignore(just(')').padded())
        .map(Stage::Discover);

    let stage = choice((
        glob,
        read_lines,
        read_file,
        map_stage,
        filter_stage,
        fold_stage,
        discover_stage,
    ));

    stage
        .padded()
        .separated_by(just('|'))
        .map(|stages| Pipeline { stages })
        .then_ignore(end())
}

fn main() {
    let code = r#"
        glob("**/*.rs") 
        | read_lines 
        | filter { .size > 0 && .path != "{ignore}" }
        | map { 
            . = parse_json!(.line) 
            .nested = { "a": 1 }
          }
        | fold by .appname, .status {
            state.count = object_default(state.count, 0) + 1
          }
        | discover(paths = .include_files)
    "#;
    match parser().parse(code) {
        Ok(ast) => println!("Success: {:#?}", ast),
        Err(errs) => {
            for e in errs {
                println!("Error: {:?}", e);
            }
        }
    }
}
