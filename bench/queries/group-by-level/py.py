import glob, sys, json

path = sys.argv[1]
counts = {}
for p in glob.glob(path + "/**/*.jsonl", recursive=True):
    with open(p, "rb") as f:
        for line in f:
            if not line.strip():
                continue
            d = json.loads(line)
            lvl = d["level"]
            counts[lvl] = counts.get(lvl, 0) + 1

for k in sorted(counts):
    print(f"{k}: {counts[k]}")
