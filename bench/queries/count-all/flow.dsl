glob("@PATH@")
| read_lines
| fold by { .count = (to_int(.count) ?? 0) + 1 }
