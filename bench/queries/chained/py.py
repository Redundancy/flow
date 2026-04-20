import glob, sys

path = sys.argv[1]
bound = 1604188800  # 2020-11-01 UTC
count = 0
for p in glob.glob(path + "/**/*.log", recursive=True):
    with open(p, "rb") as f:
        for line in f:
            if b"ERROR" not in line:
                continue
            sp = line.find(b" ")
            if sp <= 0:
                continue
            try:
                ts = int(line[:sp])
            except ValueError:
                continue
            if ts >= bound:
                count += 1
print(count)
