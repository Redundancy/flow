glob("@PATH@")
| read_lines
| filter { contains(string!(.), "ERROR") }
| fold by
    init { .count = 0 }
    reduce { .count = .count + 1 }
