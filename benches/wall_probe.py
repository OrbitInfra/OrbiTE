"""Measure a public scalar READ and join owner timestamps to each individual request."""
from pathlib import Path
import difflib
import os
import re
import shutil
import subprocess
from statistics import median

from resident_phases import ROOT, SHARED, TC, TMP, EXT, OUT, checkout, build_one, host
from run import tent_build_command

MARKER = """
use std::sync::{LazyLock, Mutex};

static EVENTS: LazyLock<Mutex<Vec<(&'static str, u64, u64, i32, std::thread::ThreadId)>>> =
    LazyLock::new(|| Mutex::new(Vec::with_capacity(4096)));

#[allow(unsafe_code)]
pub(super) fn mark(name: &'static str, tag: u64, value: i32) {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: CLOCK_MONOTONIC writes one timespec into live process memory.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    assert_eq!(status, 0);
    let ns = t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64;
    EVENTS.lock().unwrap().push((name, ns, tag, value, std::thread::current().id()));
}

pub(super) fn flush() {
    for (name, stamp, tag, value, thread) in EVENTS.lock().unwrap().drain(..) {
        eprintln!("READ_WALL {name} {stamp} {tag} {value} {thread:?}");
    }
}
"""

def replace(s, old, new):
    assert s.count(old) == 1, (old, s.count(old))
    return s.replace(old, new)

def engine(src):
    d=src/"src/transport/io_uring"
    (d/"wall.rs").write_text(MARKER)
    p=d/"mod.rs"; s=p.read_text()
    s=replace(s,"mod ring;", "mod ring;\nmod wall;")
    s=replace(s,"pub(crate) fn close(&self) -> Result<()> {","pub(crate) fn close(&self) -> Result<()> {\n        wall::flush();")
    s=replace(s,"let task = &mut tasks[index];\n    if !task.complete", "let task = &mut tasks[index];\n    wall::mark(\"observe\", index as u64, result);\n    if !task.complete")
    s=replace(s,"    if let Some((p, first)) = progress {\n        p.posted(first + index);", "    wall::mark(\"task_done\", index as u64, result);\n    if let Some((p, first)) = progress {\n        p.posted(first + index);")
    s=replace(s,"// remain live. The shared submission owner also retains admission and file leases.\n        report","// remain live. The shared submission owner also retains admission and file leases.\n        wall::mark(\"retired\", 0, 0);\n        report")
    p.write_text(s)
    p=d/"ring.rs"; s=p.read_text()
    s=replace(s,"        // SAFETY: count covers only published SQEs", "        super::wall::mark(\"enter\", 0, count as i32);\n        // SAFETY: count covers only published SQEs")
    s=replace(s,"        unsafe { self.submitter().enter::<libc::sigset_t>(count, 0, 0, None) }", "        let result = unsafe { self.submitter().enter::<libc::sigset_t>(count, 0, 0, None) };\n        super::wall::mark(\"entered\", 0, result.as_ref().map_or(-1, |v| *v as i32));\n        result")
    s=replace(s,".map(|cqe| (cqe.user_data(), cqe.result()))",'.map(|cqe| { super::wall::mark("cqe", cqe.user_data(), cqe.result()); (cqe.user_data(), cqe.result()) })')
    s=replace(s,"return Ok((cqe.user_data(), cqe.result()));",'super::wall::mark("cqe", cqe.user_data(), cqe.result());\n                return Ok((cqe.user_data(), cqe.result()));')
    p.write_text(s)
    p=d/"task.rs";s=p.read_text()
    if 'if private.publish(memory, length).is_err() {' in s:
        s=replace(s,'                    if private.publish(memory, length).is_err() {\n                        return false;\n                    }','                    super::wall::mark("publish_begin", 0, 0);\n                    if private.publish(memory, length).is_err() {\n                        return false;\n                    }\n                    super::wall::mark("publish_end", 0, 0);')
        s=replace(s,'        if self.finish_staging().is_err() {','        super::wall::mark("stage_begin", 0, 0);\n        if self.finish_staging().is_err() {')
        s=replace(s,'        self.result = Some(result);\n        self.late = late;', '        super::wall::mark("stage_end", 0, 0);\n        self.result = Some(result);\n        self.late = late;')
    p.write_text(s)

def caller(s):
    s=replace(s,'        batch.submit(p.op, target, &requests, None, TIMEOUT)?;','        let submit_begin = clock_ns(libc::CLOCK_MONOTONIC)?;\n        batch.submit(p.op, target, &requests, None, TIMEOUT)?;\n        let submit_end = clock_ns(libc::CLOCK_MONOTONIC)?;')
    s=replace(s,'        batch.free()?;\n        let elapsed', '        let free_begin = clock_ns(libc::CLOCK_MONOTONIC)?;\n        batch.free()?;\n        let elapsed')
    s=replace(s,'            eprintln!("ORBITE_POLL {i} {poll_start} {poll_end} {}", polls + 1);','            eprintln!("ORBITE_POLL {i} {poll_start} {poll_end} {}", polls + 1);\n            eprintln!("READ_API {i} {submit_begin} {submit_end} {free_begin}");')
    return s

def build():
    TMP.mkdir(parents=True,exist_ok=True); OUT.mkdir(exist_ok=True); EXT.mkdir(parents=True,exist_ok=True)
    plan=host.read(ROOT/"benches/readv2_plan.json")
    stock=checkout(None,"caller",host.CALLER)/"benches"
    assert host.sha(stock/"transfer.rs")=="4ba461cc4995a1a8e834c946039d04878942e6046977e3797cd6280589cc24bb"
    diag=TMP/"diag-caller";diag.mkdir()
    shutil.copy2(stock/"build_caller.py",diag)
    (diag/"transfer.rs").write_text(caller((stock/"transfer.rs").read_text()))
    (OUT/"caller.patch").write_text("".join(difflib.unified_diff((stock/"transfer.rs").read_text().splitlines(True),(diag/"transfer.rs").read_text().splitlines(True))))
    meta=host.system(TMP,EXT,OUT,plan,TC)
    meta["executables"]={}
    for name in ("fixed","candidate"):
        for traced in (False,True):
            label=name+("_wall" if traced else "")
            src=checkout(None,label,plan[name])
            if traced:
                engine(src)
                subprocess.run(["git","add","-N","src/transport/io_uring/wall.rs"],cwd=src,check=True)
                (OUT/(label+".patch")).write_text(host.output("git","diff",cwd=src))
            path=(diag if traced else stock)/"transfer.rs"
            meta["executables"][label]=build_one(src,TMP/("target-"+label),path)
    native=SHARED/"oracle"
    assert host.output("git","rev-parse","HEAD",cwd=native/"reference")==host.FROZEN
    assert host.sha(stock/"tent.cpp")=="4d84ec404d73d6ded215509a9a20f57741a34ec1de4106521bfaf891ade34222"
    command=tent_build_command(native,stock.parent,SHARED)
    subprocess.run(command,check=True)
    exe=SHARED/"tent-bench"
    meta["executables"]["tent"]={"path":str(exe),"sha256":host.sha(exe),"source":host.FROZEN,"command":command}
    host.save(OUT/"meta.json",meta)

ORDERS=(("fixed","candidate","fixed_wall","candidate_wall","tent"),("tent","candidate_wall","fixed_wall","candidate","fixed"),("candidate_wall","fixed","tent","fixed_wall","candidate"))

def run():
    m=host.read(OUT/"meta.json")
    for turn,groups in enumerate(ORDERS,1):
        for mode in groups:
            label=f"r{turn}-{mode}"
            host.run_one(OUT,EXT,m,mode,label,100,{"ORBITE_BENCH_TAIL_TRACE":"1"} if mode.endswith("wall") else {},True)
            print(label,flush=True)

if __name__=="__main__":
    import sys
    {"build":build,"run":run}[sys.argv[1]]()
