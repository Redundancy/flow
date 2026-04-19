glob("@PATH@")
| read_lines
| map { . = parse_json!(string!(.line)) }
| fold by .level
    init { .count = 0 }
    reduce { .count = .count + 1 }
