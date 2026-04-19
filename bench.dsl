glob("bench_data/text/medium")
| read_lines
| filter { contains(string(.line), "ERROR") }
| fold by
    init { .count = 0 }
    reduce { .count = .count + 1 }
