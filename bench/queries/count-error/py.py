import glob, sys

path = sys.argv[1]
count = 0
for p in glob.glob(path + "/**/*.log", recursive=True):
    with open(p, "rb") as f:
        for line in f:
            if b"ERROR" in line:
                count += 1
print(count)
