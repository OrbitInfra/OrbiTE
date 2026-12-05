"""Match the scalar READ to the same ext4 inode and separate timing from diagnostics."""
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys

import shared_fixture as fixture
import shared_tent
from resident_phases import OUT, SHARED, TMP, build_one, checkout, host
from block_path import require
import phase_kit

FIXED = "12d1e83964a596d9b578e9d2879b5cd78e776da6"
HEAD = "7dc2fa16e407c6e84d06760d8f9b708f4e3422a5"
RESULTS = SHARED / "scalar-stages"
RUNS = (("fixed", "single", "tent"), ("tent", "fixed", "single"), ("single", "tent", "fixed"))


def build():
    fixture.probe = phase_kit.instrument
    shared_tent.build()
    src = checkout(None, "fixed-scalar", FIXED)
    manifest = json.loads((OUT / "build.json").read_text())
    manifest["fixed-plain"] = build_one(src, TMP / "fixed-target", TMP / "derived-caller/transfer.rs")
    fixture.emit(OUT / "build.json", manifest)


def run():
    RESULTS.mkdir()
    require(os.uname().machine == "x86_64" and host.output("findmnt", "-n", "-o", "FSTYPE", "-T", SHARED) == "ext4", "native x86 ext4 required")
    fixture.emit(RESULTS / "host.json", dict(boot=Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
        uname=list(os.uname()), lsblk=json.loads(host.output("lsblk", "-O", "-J")), mount=host.output("findmnt", "-T", SHARED),
        compiler=host.output("rustc", "+stable", "-Vv"), runner=os.environ.get("RUNNER_NAME")))
    manifest = json.loads((OUT / "build.json").read_text())
    require(manifest["single-plain"]["commit"] == HEAD and manifest["fixed-plain"]["commit"] == FIXED, "source mismatch")
    size = fixture.SIZE
    rows = []
    with fixture.FILE.open("xb") as anchor:
        os.posix_fallocate(anchor.fileno(), 0, size+8192)
        for i in range(64):
            anchor.write(bytes([i])*(1<<20))
        anchor.write(bytes(8192))
        anchor.flush()
        os.fdatasync(anchor.fileno())
        original = fixture.snap()
        fixture.emit(RESULTS / "layout.json", original)
        identity = ",".join(str(original[k]) for k in ("raw_dev","ino","size"))

        def sample(role, trial, mode, events=()):
            traced = mode != "plain"
            instrumented = role == "single" and traced
            binary = manifest[role+("-traced" if instrumented else "-plain")]
            require(host.sha(Path(binary["path"])) == binary["sha256"] and fixture.snap() == original,"binary or FIEMAP changed")
            name = f"{trial}-{mode}-{role}"
            cmd = ["env", "SHARED_FIXTURE="+identity,"MC_RPC_CLIENT_IO_THREADS=2","MC_TE_RPC_CLIENT_IO_THREADS=2"]
            if traced:
                cmd.append("ORBITE_BENCH_TAIL_TRACE=1")
            cmd += [binary["path"], "io_uring","read",str(size),"1","contiguous","3","100","2",str(fixture.FILE)]
            timed = ["/usr/bin/time","-o",str(RESULTS/(name+".rss")),"-f","%M %I",*cmd]
            if events:
                p=fixture.perf_run(name,events,timed,RESULTS)
            else:
                fixture.emit(RESULTS/(name+".command.json"), timed)
                p=subprocess.run(timed,capture_output=True,text=True,timeout=400)
                (RESULTS/(name+".stdout")).write_text(p.stdout)
                (RESULTS/(name+".stderr")).write_text(p.stderr)
                p.check_returncode()
            require(fixture.snap()==original and "SHARED_FIXTURE "+identity in p.stderr,"inode or allocation changed")
            if role == "tent":
                import re
                require(re.search(r"^FROZEN_TENT_DIRECT_FDS [1-9][0-9]*$",p.stderr,re.M),"TENT direct descriptor missing")
            data=json.loads(p.stdout)
            host.checked(data,100,role)
            rss,blocks=map(int,(RESULTS/(name+".rss")).read_text().split())
            require(blocks>0,"no block I/O counted")
            m=host.metrics(data,rss)
            rows.append(dict(process=name,trial=trial,mode=mode,role=role,**m))
            fixture.emit(RESULTS/"processes.json",rows)
            print(name,m,flush=True)

        # Every role gets all three positions on the same open inode.
        for trial,order in enumerate(RUNS,1):
            for role in order:
                sample(role,trial,"plain")
        # Collect bounded userspace markers without any kernel tracing.
        for trial in range(1,4):
            sample("single",trial,"clock")
        # Use separate processes for the kernel correlation. Calibrate the exact
        # guest sector range once. Per-READ data excludes the noisy remap stream.
        submit="io_uring:io_uring_submit_req"
        if subprocess.run(["sudo","-n","test","-e","/sys/kernel/tracing/events/io_uring/io_uring_submit_req/format"]).returncode:
            submit="io_uring:io_uring_submit_sqe"
        fixture.perf_run("sector-calibration",["block:block_bio_remap","block:block_rq_issue","block:block_rq_complete"],
            ["dd","if="+str(fixture.FILE),"of=/dev/null","bs=1M","iflag=direct,skip_bytes,count_bytes","skip=4096","count="+str(size),"status=none"],RESULTS)
        events=[submit,"io_uring:io_uring_complete","block:block_rq_issue","block:block_rq_complete"]
        for role in ("single","tent","fixed"):
            sample(role,1,"kernel",events)
        require(os.fstat(anchor.fileno()).st_ino==original["ino"] and fixture.snap()==original,"anchor changed")

if __name__=="__main__":
    {"build":build, "run":run}[sys.argv[1]]()
