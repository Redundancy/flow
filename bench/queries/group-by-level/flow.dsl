glob("@PATH@")
| read_lines
| map { . = parse_json!(string!(.line)) }
| fold by .level { .count = (to_int(.count) ?? 0) + 1 }
