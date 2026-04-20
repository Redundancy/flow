glob("@PATH@")
| read_lines
| search "ERROR"
| since @leading "2020-11-01"
| count
