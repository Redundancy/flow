glob("@PATH@")
| read_lines
| parse_json
| count by .level
