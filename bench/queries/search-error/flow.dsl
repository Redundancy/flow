glob("@PATH@")
| read_lines
| search "ERROR"
| count
