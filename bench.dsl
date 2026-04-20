glob("bench_data/text/medium")
| read_lines
| filter { contains(string(.line), "ERROR") }
| count
