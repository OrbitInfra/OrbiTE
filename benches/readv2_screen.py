"""Check whether the historical protected owner reproduces its CPU regression."""
import json
import os
from pathlib import Path
from statistics import median

from readv2_hosted import SIZE, read, run_one, save

base = Path(os.environ["RUNNER_TEMP"])
toolchain = os.environ["JOB_TOOLCHAIN"]
out = base / ("readv2-" + toolchain) / "receipts"
ext = base / "probe-ext4" / toolchain
meta = read(out / "meta.json")
groups = ("fixed", "tent", "old_reclaim", "parent")
trials = {group: [] for group in groups}
for number, ordered in enumerate((groups, groups[::-1], groups[2:] + groups[:2]), 1):
    for group in ordered:
        name = f"screen-{group}-{number}"
        row, _ = run_one(out, ext, meta, group, name, 12, {}, True)
        cpu = sum(row["cpu_ns"]) / len(row["cpu_ns"]) / 1e6
        rate = len(row["samples_ns"]) * SIZE * 1e9 / sum(row["samples_ns"]) / (1 << 30)
        trials[group].append({"cpu_ms": cpu, "verified_GiB_s": rate})
values = {g: {m: median(x[m] for x in rows) for m in rows[0]} for g, rows in trials.items()}
allowed = 1.10 * min(values[g]["cpu_ms"] for g in ("fixed", "tent"))
reproduced = values["old_reclaim"]["cpu_ms"] > allowed
receipt = dict(boot_id=meta["boot_id"], compiler=meta["compiler"], host=meta["host"],
               mount=meta["mount"], trials=trials, medians=values,
               cpu_ceiling_ms=allowed, reproduced=reproduced)
save(out / "screen.json", receipt)
print(json.dumps(receipt, indent=2), flush=True)
with open(os.environ["GITHUB_OUTPUT"], "a") as output:
    print("reproduced=" + str(reproduced).lower(), file=output)
