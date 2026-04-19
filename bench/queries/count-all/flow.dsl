glob("@PATH@")
| read_lines
| fold by
    init { .count = 0 }
    reduce { .count = .count + 1 }
