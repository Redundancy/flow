import glob
import time

start = time.time()
count = 0

for path in glob.glob("bench_data/text/medium/**/*.log", recursive=True):
    with open(path, "rb") as f:
        for line in f:
            if b"ERROR" in line:
                count += 1

end = time.time()
print(f"Python found {count} ERROR logs in {end - start:.4f} seconds")
