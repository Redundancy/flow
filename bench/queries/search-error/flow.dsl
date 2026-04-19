glob("@PATH@")
| read_lines
| search "ERROR"
| fold by { .count = (to_int(.count) ?? 0) + 1 }
