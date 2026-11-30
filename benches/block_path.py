"""Join a serial, byte-verified READV to block transfers using FIEMAP and observed remaps."""
import re
from bisect import bisect_right
from collections import defaultdict
from dataclasses import dataclass

DEVICE = r"(\d+,\d+)"
SECTORS = r"(\d+)\s+\+\s+(\d+)"
HEAD = DEVICE + r"\s+(\S+)\s+"
REMAP = re.compile(HEAD + SECTORS + r"\s+<-\s+\(" + DEVICE + r"\)\s+(\d+)(?:\s+.*)?$")
REQUEST = re.compile(HEAD + r"(?:(?:\d+\s+)?\([^)]*\)\s+)?" + SECTORS + r"\s+(?:[\w]+,\d+,\d+\s+)?\[(.*?)\]$")
MAX_HOPS = 8

def require(ok, why):
    if not ok:
        raise ValueError(why)

def cover(sectors):
    result = []
    for low, high in sorted(sectors):
        require(low < high, "empty sector range")
        if result and low == result[-1][1]:
            result[-1] = (result[-1][0], high)
        else:
            require(not result or result[-1][1] < low, "overlapping or repeated sectors")
            result.append((low, high))
    return result

def ordered_receipts(older,newer):
    """Every overlapping predecessor must already have occurred on this clock."""
    prev=sorted(older)
    ends=[v[1] for v in prev]
    for lo,hi,ts in newer:
        pos=bisect_right(ends,lo)
        while pos<len(prev) and prev[pos][0]<hi:
            if prev[pos][2]>ts:return False
            pos+=1
    return True

def intersects(interval, targets):
    return any(low < interval[1] and interval[0] < high for low, high in targets)

@dataclass(frozen=True)
class Path:
    device: str
    sectors: tuple
    via: tuple
    traced: bool = False
    latest_remap: tuple = ()

def classify(events):
    records = defaultdict(list)
    remaps = defaultdict(list)
    for ts, proc, tid, name, text in events:
        name = name.split(":")[-1]
        if name in ("block_bio_remap", "block_rq_remap"):
            hit = REMAP.fullmatch(text.strip())
            require(hit, f"unknown {name} format: {text[:100]}")
            new, op, new_start, length, old, old_start = hit.groups()
            if op.startswith("R") and int(length):
                remaps[(name, old, new)].append((int(old_start), int(new_start), int(length), ts, proc, tid))
        elif name in ("block_rq_issue", "block_rq_complete", "block_bio_queue", "block_bio_complete"):
            hit = REQUEST.fullmatch(text.strip())
            require(hit, f"unknown {name} format: {text[:100]}")
            device, op, start, length, result = hit.groups()
            if op.startswith("R") and int(length):
                records[(name, device)].append((int(start), int(start) + int(length), ts, proc, tid, result))
    return records, remaps

def observed_paths(root, sectors, remaps, records, pid, tid, partitions):
    pending = [Path(root, tuple(cover(sectors)), (root,))]
    visited = set()
    by_device = defaultdict(set)
    while pending:
        cur = pending.pop()
        state = (cur.device, cur.sectors, cur.traced, cur.latest_remap)
        if state in visited:
            continue
        visited.add(state)
        by_device[cur.device].add(cur.sectors)
        require(len(by_device[cur.device]) == 1, "conflicting geometry for one device")
        yield cur
        require(len(cur.via) <= MAX_HOPS, "excessive remap chain")
        if cur.device in partitions:
            parent, offset = partitions[cur.device]
            if parent != cur.device and parent not in cur.via:
                intervals = tuple(cover((a+offset,b+offset) for a,b in cur.sectors))
                timeline = tuple((a+offset,b+offset,ts) for a,b,ts in cur.latest_remap)
                pending.append(Path(parent,intervals,cur.via+(parent,),cur.traced,timeline))
        for (_, old, new), edges in remaps.items():
            if old != cur.device or new in cur.via:
                continue
            candidates = [r for r in edges if intersects((r[0], r[0]+r[2]), cur.sectors)]
            if not candidates:
                continue
            if cover((src, src + n) for src, _, n, *_ in candidates) != list(cur.sectors):
                continue
            translated = cover((dst, dst + n) for _, dst, n, *_ in candidates)
            if cur.traced:
                require(ordered_receipts(cur.latest_remap, ((src,src+n,ts) for src,_,n,ts,*_ in candidates)),
                        "remap order mismatch")
            elif not all(r[4:6] == (pid,tid) for r in candidates):
                root_bios = [r for r in records[("block_bio_queue", cur.device)] if intersects(r[:2], cur.sectors)]
                if cover(r[:2] for r in root_bios) != list(cur.sectors) or not all(r[3:5]==(pid,tid) for r in root_bios):
                    continue
                if not all(all(r[2] <= ts for r in root_bios if intersects((src,src+n), [r[:2]]))
                           for src,_,n,ts,*_ in candidates):
                    continue
            timeline = tuple((dst,dst+n,ts) for _,dst,n,ts,*_ in candidates)
            pending.append(Path(new, tuple(translated), cur.via + (new,), True, timeline))

def layer(records, path, pid, tid, begin_name, end_name):
    begin = [r for r in records[(begin_name, path.device)] if intersects(r[:2], path.sectors)]
    end = [r for r in records[(end_name, path.device)] if intersects(r[:2], path.sectors)]
    require(cover(r[:2] for r in begin) == list(path.sectors), "issue sectors unmatched")
    require(cover(r[:2] for r in end) == list(path.sectors), "completion sectors unmatched")
    # Direct requests have matching native issuer TID. Only a fully identified remap
    # permits an async block issuer, and that case is reported separately.
    issuer_matches = all(r[3:5] == (pid, tid) for r in begin)
    require(issuer_matches or path.traced, "foreign issuer without a traced remap")
    require(all(r[5] == "0" for r in end), "block completion error")
    # Partial completions may split an issue; a completion cannot belong to two issues.
    if path.traced:
        require(ordered_receipts(path.latest_remap, (r[:3] for r in begin)), "issue before remap")
    indexed = sorted(begin)
    pos = 0
    for lo, hi, ts, *_ in sorted(end):
        while pos < len(indexed) and indexed[pos][1] <= lo:
            pos += 1
        require(pos < len(indexed), "completion without issue")
        issue = indexed[pos]
        require(issue[0] <= lo and hi <= issue[1] and issue[2] <= ts, "completion cannot be joined to a single issue")
    return {"device": path.device, "via": path.via, "issued_by_native_tid": issuer_matches,
            "operations": len(begin), "completions": len(end),
            "sectors": sum(b-a for a,b in path.sectors),
            "first_issue": min(r[2] for r in begin), "last_issue": max(r[2] for r in begin),
            "first_complete": min(r[2] for r in end), "last_complete": max(r[2] for r in end)}

def match(events, layout, intervals, pid, tid, leaves=None, partitions=None):
    records, remaps = classify(events)
    root = layout["device"].replace(":", ",")
    parent = layout.get("partition_parent", "").replace(":", ",")
    offset = int(layout.get("partition_offset_sectors", 0))
    partitions = dict(partitions or {})
    if root != parent and parent:
        require(root not in partitions or partitions[root]==(parent,offset), "partition origin changed")
        partitions[root]=(parent,offset)
    paths = list(observed_paths(root, intervals, remaps, records, pid, tid, partitions))
    logical, driver, skipped = [], [], {}
    for path in paths:
        for kind, first, last, rows in (
            ("bio", "block_bio_queue", "block_bio_complete", logical),
            ("request", "block_rq_issue", "block_rq_complete", driver)):
            try:
                data = layer(records, path, pid, tid, first, last)
            except ValueError as err:
                skipped[f"{kind}/{path.device}"] = str(err)
            else:
                if not any(r["device"]==data["device"] for r in rows):
                    rows.append(data)
    if leaves is not None:
        driver = [d for d in driver if d["device"] in leaves]
    return {"bios": logical, "requests": driver, "rejected": skipped}
