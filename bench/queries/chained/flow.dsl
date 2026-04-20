glob("@PATH@")
| read_lines
| search "ERROR"
| since @leading "2020-11-01"
| fold by
    init { .count = 0 }
    reduce { .count = .count + 1 }
