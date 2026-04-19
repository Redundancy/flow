glob("@PATH@")
| read_lines
| search "ERROR"
| fold by
    init { .count = 0 }
    reduce { .count = .count + 1 }
