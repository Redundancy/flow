glob("@PATH@", name_ts="%Y-%m-%d")
| read_lines ordered
| between @leading "2024-01-20T10:00:00Z" .. "2024-01-20T11:00:00Z"
| count
