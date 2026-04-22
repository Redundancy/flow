import glob, sys, calendar, time

# Window: 2024-01-20T10:00:00Z .. 2024-01-20T11:00:00Z (inclusive both ends,
# matching flow's between semantics).
SINCE = calendar.timegm(time.strptime("2024-01-20T10:00:00Z", "%Y-%m-%dT%H:%M:%SZ"))
UNTIL = calendar.timegm(time.strptime("2024-01-20T11:00:00Z", "%Y-%m-%dT%H:%M:%SZ"))

path = sys.argv[1]
count = 0
for p in glob.glob(path + "/**/*.log", recursive=True):
    with open(p, "rb") as f:
        for line in f:
            # Leading integer timestamp, same shape as @leading.
            sp = line.find(b" ")
            if sp <= 0:
                continue
            try:
                ts = int(line[:sp])
            except ValueError:
                continue
            if SINCE <= ts <= UNTIL:
                count += 1
print(count)
