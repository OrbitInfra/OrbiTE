"""Report diagnostic hosts including those on which the old regression was absent."""
from pathlib import Path
import json
import sys
from readv2_hosted import SIZE, read

root = Path(sys.argv[1])
seen = set()
cells = {}
for slot, first in (("stable-first", "stable"), ("msrv-first", "1.85.0")):
    screen = read(root / f"readv2-{slot}-{first}" / "screen.json")
    boot = screen["boot_id"]
    if boot in seen:
        raise ValueError("non-independent hosts")
    seen.add(boot)
    print(slot, "historical comparison:", json.dumps(screen["medians"]), flush=True)
    if not screen["reproduced"]:
        print(slot, "CPU regression absent from the shorter same-boot check")
        continue
    receipts = []
    for tc in ("stable", "1.85.0"):
        path = root / f"readv2-{slot}-{tc}"
        q,m = read(path / "recalculated.json"), read(path / "meta.json")
        if (q["runner_slot"], q["compiler"], q["boot_id"]) != (slot, tc, boot):
            raise ValueError("mismatched formal cell")
        receipts.append((m["host"], m["mount"], m["executables"]["tent"]["sha256"], m["sources"], m["workflow_revision"]))
        values = q["timed_medians"]
        budget = 1.10 * min(values[g]["cpu_ns_per_byte"] for g in ("fixed", "tent"))
        over = (values["old_reclaim"]["cpu_ns_per_byte"] - budget) * SIZE / 1e6
        cells[slot + "/" + tc] = {
            "historical_cpu_above_limit_ms": over,
            "candidate_pass": {k: q["results"][k]["passed"] for k in ("candidate","distributed","distributed_half")}
        }
    if receipts[0] != receipts[1]:
        raise ValueError("frozen sources, binary or filesystem changed")
print(json.dumps(cells, indent=2), flush=True)
if not any(k.endswith("/1.85.0") and v["historical_cpu_above_limit_ms"] > 0 for k,v in cells.items()):
    sys.exit("Historical Rust 1.85 CPU regression not reproduced in the formal cells")
if not any(all(cell["candidate_pass"][group] for cell in cells.values()) for group in ("candidate","distributed","distributed_half")):
    sys.exit("No implementation met all original limits in every measured cell")
