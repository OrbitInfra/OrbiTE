"""Drive one matched host without timing probes or host configuration changes."""
import argparse
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess

import readv2_hosted as host

GROUPS = ("fixed", "parent", "tent", "candidate", "warm64")
TOOLS = ("1.85.0", "stable")
def read(p):return json.loads(p.read_text())
def save(p,x):p.write_text(json.dumps(x,indent=2,allow_nan=False)+"\n")
def paths(tc):
    base=Path(os.environ["RUNNER_TEMP"])
    tmp=base/("readv2-"+tc)
    return tmp,base/"probe-ext4"/tc,tmp/"receipts"
def git(cwd,*cmd):return subprocess.check_output(["git",*map(str,cmd)],cwd=cwd,text=True).strip()

def timings(root,tc,tier):
    tmp,ext,out=paths(tc);n={"screen":20,"formal":100}[tier]
    meta=read(out/"meta.json")
    assert meta["boot_id"]==Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    for g in GROUPS: assert host.sha(Path(meta["executables"][g]["path"]))==meta["executables"][g]["sha256"]
    all_trials={g:[] for g in GROUPS}
    for t,ordered in enumerate((GROUPS,GROUPS[::-1],GROUPS[2:]+GROUPS[:2]),1):
        for pos,g in enumerate(ordered):
            name=f"{tier}-{g}-{t}"
            r,trace=host.run_one(out,ext,meta,g,name,n,{},True)
            assert not any(tag in trace for tag in host.TRACE_TAGS)
            tm=(out/(name+".time")).read_text().split()
            assert len(tm)==5 and int(tm[0])>0 and int(tm[1])>0
            times=r["samples_ns"]
            vals={"goodput_GiB_s":len(times)*host.SIZE*1e9/sum(times)/2**30,
                  "p99_ms":sorted(times)[math.ceil(.99*n)-1]/1e6,
                  "cpu_ns_per_byte":sum(r["cpu_ns"])/(n*host.SIZE),
                  "peak_rss_MiB":int(tm[0])/1024}
            all_trials[g].append(vals)
            save(out/(name+".json"),dict(trial=t,position=pos,group=g,metrics=vals))
            print(tc,name,vals,flush=True)
    m={g:{k:median(v[k] for v in all_trials[g]) for k in host.LIMITS} for g in GROUPS}
    result={}
    for c in ("parent","candidate"):
        gates={k:host.compare_to(m[c],m[k]) for k in ("fixed","tent")}
        failed={k:[d for d,v in rows.items() if not v["passed"]] for k,rows in gates.items()}
        drop=m["warm64"]["peak_rss_MiB"]-m[c]["peak_rss_MiB"]
        result[c]=dict(vs_references=gates,failed=failed,drop_MiB=drop,passed=not any(failed.values()) and drop>=32)
    save(out/(tier+".json"),dict(tier=tier,compiler=tc,samples_per_process=n,boot=meta["boot_id"],medians=m,results=result))

def decide(root):
    result=[read(paths(tc)[2]/"screen.json") for tc in TOOLS]
    controls=[read(paths(tc)[2]/"control-failures.json") for tc in TOOLS]
    assert result[0]["boot"]==result[1]["boot"]
    old_failed=any("cpu_ns_per_byte" in f for f in result[0]["results"]["parent"]["failed"].values())
    candidate=all(r["results"]["candidate"]["passed"] for r in result)
    proceed=old_failed and candidate and not any(controls)
    verdict=dict(reproduced_on_1_85=old_failed,candidate_passed_both=candidate,control_failures=controls,formal=proceed,boot=result[0]["boot"])
    for tc in TOOLS:save(paths(tc)[2]/"decision.json",verdict)
    print(json.dumps(verdict))
    with open(os.environ["GITHUB_OUTPUT"],"a") as f:print("formal="+str(proceed).lower(),file=f)

def main():
    a=argparse.ArgumentParser();a.add_argument("action",choices=("screen","formal","decide","controls"));args=a.parse_args()
    root=Path(__file__).resolve().parents[1]
    if args.action=="decide":
        return decide(root)
    tc=os.environ["JOB_TOOLCHAIN"];assert tc in TOOLS
    if args.action=="controls":
        tmp,ext,out=paths(tc); plan=read(root/"benches/readv2_plan.json")
        refs=read(root/"benches/exact_control_sources.json")
        for name,rev in refs.items():
            path=tmp/(name+"-controls")
            git(root,"worktree","add","--quiet","--detach",path,rev)
            assert git(path,"rev-parse","HEAD")==rev and not git(path,"status","--porcelain")
            delta=git(root,"diff","--name-only",plan[name],rev).splitlines()
            assert (not delta and rev == plan[name]) or (delta and all(f.startswith(("tests/","src/transport/io_uring/")) for f in delta))
            (out/(name+"-test-only.patch")).write_text(git(root,"diff",plan[name],rev)+"\n")
        save(out/"control-sources.json",refs)
        host.controls(root,tmp,ext,out,plan,tc)
        return
    timings(root,tc,args.action)
if __name__=="__main__": main()
