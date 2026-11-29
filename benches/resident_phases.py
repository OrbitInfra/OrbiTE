"""Separate diagnosis of host overwrite costs using the frozen caller and a clock-only derivative."""
from pathlib import Path
import difflib
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import time

import readv2_hosted as host
from run import check_caller_dep_info

ROOT = Path(__file__).resolve().parents[1]
SHARED = Path(os.environ["RUNNER_TEMP"])
TC = os.environ["JOB_TOOLCHAIN"]
TMP = SHARED / ("readv2-" + TC)
EXT = SHARED / "probe-ext4" / TC
OUT = TMP / "receipts"
SPECFILE = ROOT / "benches/resident_sources.json"
PHASES = ["iteration","image","local_temp","local_write","local_free","remote_write","pre_read","read","verify"]
STOCK = "4ba461cc4995a1a8e834c946039d04878942e6046977e3797cd6280589cc24bb"

def instrument(source):
    def replace_once(original, replacement):
        nonlocal source
        assert source.count(original) == 1, original
        source = source.replace(original, replacement)
    replace_once("        let image = p.image(i);\n        local.write(0, &vec![0xa5; local.len()])?;\n        remote.write(0, &vec![0xa5; remote.len()])?;", """        let iteration_start = cpu_ns()?;
        let image = p.image(i);
        let materialize = cpu_ns()?;
        let local_reset = vec![0xa5; local.len()];
        let writing = cpu_ns()?;
        local.write(0, &local_reset)?;
        let written = cpu_ns()?;
        drop(local_reset);
        let released = cpu_ns()?;
        remote.write(0, &vec![0xa5; remote.len()])?;
        let remote_done = cpu_ns()?;""")
    replace_once("        let c = cpu_ns()?;\n        let start = Instant::now();\n        let mut batch = requester.allocate_batch", "        let start_read_cpu = cpu_ns()?;\n        let c = start_read_cpu;\n        let start = Instant::now();\n        let mut batch = requester.allocate_batch")
    replace_once("        if i >= p.warmup {\n            ns.push(elapsed);\n            cpus.push(c);\n        }\n    }\n    #[cfg(feature = \"io-uring\")]", """        drop(image);
        let done = cpu_ns()?;
        eprintln!("RESIDENT_ITER i={i} iteration={} image={} local_temp={} local_write={} local_free={} remote_write={} pre_read={} read={c} verify={}",
            done - iteration_start, materialize - iteration_start, writing - materialize, written - writing,
            released - written, remote_done - released, start_read_cpu - remote_done, done - start_read_cpu - c);
        if i >= p.warmup {
            ns.push(elapsed);
            cpus.push(c);
        }
    }
    #[cfg(feature = "io-uring")]""")
    return source

def checkout(spec, label, revision):
    assert re.fullmatch("[0-9a-f]{40}", revision)
    path = TMP / ("phase-src-" + label)
    subprocess.run(["git","worktree","add","--quiet","--detach",str(path),revision],cwd=ROOT,check=True)
    assert host.output("git","rev-parse","HEAD",cwd=path) == revision
    return path

def build_one(src, target, caller):
    cmd=["cargo","+"+TC,"build","--release","--locked","--features","io-uring","--bench","transfer","--message-format=json"]
    options={"RUSTC_WORKSPACE_WRAPPER":str(caller.parent/"build_caller.py"),"CARGO_TARGET_DIR":str(target)}
    proc=subprocess.run(cmd,check=True,cwd=src,env=host.env(**options),text=True,stdout=subprocess.PIPE)
    paths=[r["executable"] for l in proc.stdout.splitlines() if (r:=json.loads(l)).get("target",{}).get("name")=="transfer" and r.get("executable")]
    assert len(paths)==1
    exe=Path(paths[0]).resolve(strict=True)
    assert exe.is_relative_to(target)
    check_caller_dep_info(exe.with_suffix(".d").read_text(),exe,caller)
    return {"path":str(exe),"sha256":host.sha(exe),"commit":host.output("git","rev-parse","HEAD",cwd=src),"caller_sha256":host.sha(caller),"command":cmd,"env":options}

def run_lifecycle(manifest, mode, case, sampling):
    fixture = EXT / case
    assert not fixture.exists()
    binary = manifest["executables"][mode]
    assert host.sha(Path(binary["path"])) == binary["sha256"]
    args = [binary["path"], "io_uring", "read", str(host.SIZE), "1", "contiguous",
            "3", str(sampling), "2", str(fixture)]
    cmd = {"source": mode, "command": args, "boot_id": manifest["boot_id"],
           "executable_sha256": binary["sha256"], "warmup": 3, "sampling": sampling}
    host.save(OUT / (case + ".command.json"), cmd)
    stdout = OUT / (case + ".stdout")
    stderr = OUT / (case + ".stderr")
    with stdout.open("wb") as out, stderr.open("wb") as err:
        wall = time.monotonic()
        child = subprocess.Popen(args, env=host.env(), stdout=out, stderr=err)
        pid, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        assert pid == child.pid and child.returncode == 0, case
        wall = time.monotonic() - wall
    r = dict(maxrss_kib=usage.ru_maxrss, inblock=usage.ru_inblock,
             utime_seconds=usage.ru_utime, stime_seconds=usage.ru_stime, wall_seconds=wall)
    assert r["inblock"] > 0 and r["maxrss_kib"] > 0
    host.save(OUT / (case + ".rusage.json"), r)
    row=host.read(stdout)
    host.checked(row, sampling, mode)
    assert fixture.is_file()
    fixture.unlink()
    return row, stderr.read_text(), r

def main():
    meta=host.read(OUT/"meta.json")
    assert meta["boot_id"]==Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    spec=host.read(SPECFILE)
    frozen=TMP/"caller"/"benches"/"transfer.rs"
    assert host.sha(frozen)==STOCK
    callerdir=TMP/"phase-caller";callerdir.mkdir()
    shutil.copy2(frozen.parent/"build_caller.py",callerdir/"build_caller.py")
    phase=callerdir/"transfer.rs";phase.write_text(instrument(frozen.read_text()))
    (OUT/"phase-caller.patch").write_text("".join(difflib.unified_diff(frozen.read_text().splitlines(keepends=True),phase.read_text().splitlines(keepends=True),fromfile="frozen/transfer.rs",tofile="phases/transfer.rs")))
    base=checkout(spec,"demand",spec["demand"])
    inventory=checkout(spec,"inventory",spec["inventory"])
    stock=build_one(base,TMP/"phase-build-demand-stock",frozen)
    witness=build_one(inventory,TMP/"phase-build-inventory",frozen)
    exe=dict(demand=stock, candidate=meta["executables"]["candidate"])
    for label,src in [("demand",base),("candidate",TMP/"candidate")]:
        exe[label+"-phases"]=build_one(src,TMP/("phase-build-"+label+"-phases"),phase)
    extra=spec.get("candidate_witness")
    if extra:
        wsrc=checkout(spec,"donor",extra["revision"])
        exe["candidate-witness"]=build_one(wsrc,TMP/"phase-build-donor",frozen)
    m=dict(meta,executables={**exe,"inventory":witness})
    host.save(OUT/"phases-build.json",m)
    # Inventory runs are detached from the timed public caller and matched phase trials.
    host.run_one(OUT,EXT,m,"inventory","stock-inventory",3,{"ORBITE_OBSERVE_STOCK_DONORS":"1"},True)
    if extra:
        _, log=host.run_one(OUT,EXT,m,"candidate-witness","stock-candidate-witness",3,extra["env"],True)
        for pattern,count in extra["counts"].items():assert len(re.findall(pattern,log,flags=re.M))==count,pattern
    modes=("demand","candidate","candidate-phases","demand-phases")
    rows=[]
    for turn,order in enumerate([modes,modes[::-1],modes[2:]+modes[:2]],1):
        for position,mode in enumerate(order):
            case=f"lifecycle-{mode}-{turn}"
            row,log,usage=run_lifecycle(m,mode,case,20)
            data={"mode":mode,"trial":turn,"position":position,
                "sampled_read_cpu_ms":statistics.mean(row["cpu_ns"])/1e6,
                "whole_process_ms_per_iteration":(usage["utime_seconds"]+usage["stime_seconds"])*1000/23,
                "rss_MiB":usage["maxrss_kib"]/1024}
            raw=[{k:int(v) for k,v in re.findall(r"(\w+)=(\d+)",l)} for l in log.splitlines() if l.startswith("RESIDENT_ITER ")]
            if mode.endswith("-phases"):
                assert [r["i"] for r in raw]==list(range(23))
                assert [r["read"] for r in raw[3:]] == row["cpu_ns"]
                assert all(sum(r[k] for k in PHASES[1:])==r["iteration"] for r in raw)
                data["phases_ms"]={k:statistics.mean(r[k] for r in raw[3:])/1e6 for k in PHASES}
            else: assert not raw
            rows.append(data)
            print("LIFECYCLE",json.dumps(data),flush=True)
    host.save(OUT/"phases-summary.json",{"rows":rows,"boot":m["boot_id"],"spec":spec})
if __name__=="__main__":main()
