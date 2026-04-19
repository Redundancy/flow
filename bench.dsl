glob("bench_data/text/medium")
| read_lines
| filter { contains(string(.line), "ERROR") }
| fold by { .count = (to_int(.count) ?? 0) + 1 }
