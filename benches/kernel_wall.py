"""Read-only, isolated-runner native CQE-to-observation measurement."""
import fcntl
import json
import os
from pathlib import Path
import pwd
import shutil
import struct
import subprocess

from resident_phases import ROOT, SHARED, TC, TMP, EXT, OUT, checkout, build_one, host
import wall_probe as wall

def save(p,x):host.save(p,x)

def invoke(label,cmd,**opts):
    save(OUT/(label+".command.json"),{"command":list(map(str,cmd)),"boot":Path("/proc/sys/kernel/random/boot_id").read_text().strip()})
    r=subprocess.run(list(map(str,cmd)),cwd=ROOT,env=host.env(),capture_output=True,text=True,timeout=420,**opts)
    (OUT/(label+".stdout")).write_text(r.stdout);(OUT/(label+".stderr")).write_text(r.stderr)
    return r

def extent_map(path):
    stat=path.stat();major=os.major(stat.st_dev);minor=os.minor(stat.st_dev)
    entry=(Path("/sys/dev/block")/f"{major}:{minor}").resolve()
    part=(entry/"partition").exists()
    parent_dev=(entry.parent/"dev").read_text().strip() if part else f"{major}:{minor}"
    sector_base=int((entry/"start").read_text().strip()) if part else 0
    HDR=struct.Struct("<QQIIII");EXTENT=struct.Struct("<QQQQQIIII")
    cap=1024
    buf=bytearray(HDR.size+cap*EXTENT.size)
    HDR.pack_into(buf,0,0,2**64-1,0,0,cap,0)
    with path.open("rb") as f:fcntl.ioctl(f.fileno(),0xC020660B,buf,True)
    count=HDR.unpack_from(buf)[3]
    rec=[]
    for i in range(count):
        log,phys,n,_,_,flags,_,_,_=EXTENT.unpack_from(buf,HDR.size+i*EXTENT.size)
        rec.append(dict(logical=log,physical=phys,length=n,flags=flags))
    return dict(device=f"{major}:{minor}",partition_parent=parent_dev,partition_offset_sectors=sector_base,
                file_offset=4096,file_bytes=host.SIZE,extents=rec,ino=stat.st_ino)

def prep():
    meta=host.read(OUT/"screen-meta.json")
    stock=TMP/"phase-src-screen-caller"/"benches"
    native=next(iter(sorted(Path("/usr/lib/linux-tools").glob("*/perf"),reverse=True)),None)
    native=str(native) if native else shutil.which("perf")
    if not native:return None,"no perf executable"
    options=[]
    for family,names in (("io_uring",("io_uring_submit_req","io_uring_submit_sqe","io_uring_complete")),("block",("block_rq_issue","block_rq_complete"))):
        for name in names:
            p=f"/sys/kernel/tracing/events/{family}/{name}/format"
            if invoke("format-"+name,["sudo","-n","cat",p]).returncode==0:options.append(f"{family}:{name}")
    submit=next((e for e in options if e.startswith("io_uring:io_uring_submit")),None)
    if not submit or "io_uring:io_uring_complete" not in options:return None,"submit/complete tracepoint is unavailable via sudo read-only access"
    events=[submit,"io_uring:io_uring_complete"]
    if {"block:block_rq_issue","block:block_rq_complete"}<=set(options):
        events+=["block:block_rq_issue","block:block_rq_complete"]
    record=["sudo","-n",native,"record","-q","-a","--clockid","mono","-m","256"]
    for e in events:record+=["-e",e]
    if invoke("probe-perf",[*record,"-o",str(TMP/"check.perf"),"--","true"]).returncode:
        return None,"kernel recording probe unavailable"
    src=checkout(None,"kernel-stock-candidate",meta["sources"]["candidate"])
    meta["executables"]["candidate"]=build_one(src,TMP/"target-native-candidate",stock/"transfer.rs")
    diag=TMP/"kernel-caller";diag.mkdir()
    shutil.copy2(stock/"build_caller.py",diag);(diag/"transfer.rs").write_text(wall.caller((stock/"transfer.rs").read_text()))
    for name in ("fixed","candidate"):
        src=checkout(None,"kernel-"+name,meta["sources"][name]);wall.engine(src)
        # A Linux native tid on each event binds the observed CQE and issuer to kernel events.
        # gettid is cached per thread once; all clocks still use CLOCK_MONOTONIC.
        marker=src/"src/transport/io_uring/wall.rs";s=marker.read_text()
        s=s.replace("std::thread::ThreadId","i32").replace("std::thread::current().id()","NATIVE_TID.with(|v| *v)")
        s=s.replace("static EVENTS:",'''thread_local! {
    #[allow(unsafe_code)]
    // SAFETY: gettid takes no parameters, returns this live kernel thread's ID.
    static NATIVE_TID: i32 = unsafe { libc::gettid() };
}
static EVENTS:''')
        marker.write_text(s)
        subprocess.run(["git","add","-N","src/transport/io_uring/wall.rs"],cwd=src,check=True)
        (OUT/(name+"-kernel.patch")).write_text(host.output("git","diff",cwd=src))
        meta["executables"][name+"_probe"]=build_one(src,TMP/("target-kernel-"+name),diag/"transfer.rs")
    meta.update(perf=native,events=events,record=record)
    save(OUT/"kernel-meta.json",meta);return meta,None

def main():
    import kernel_join
    meta,reason=prep()
    if reason:
        save(OUT/"kernel-outcome.json",{"state":"unavailable","reason":reason});return
    modes=(("fixed","candidate","candidate_probe","fixed_probe"),("fixed_probe","candidate_probe","candidate","fixed"),("candidate","fixed_probe","fixed","candidate_probe"))
    sets=[];state="verified"
    for r,modeset in enumerate(modes,1):
        for name in modeset:
            label=f"k{r}-{name}"
            if not name.endswith("_probe"):
                host.run_one(OUT,EXT,meta,name,label,100,{},True);continue
            file=EXT/label;data=TMP/(label+".perf");exe=meta["executables"][name]["path"]
            # perf alone needs tracepoint access. The benchmark runs with the original unprivileged UID.
            user=pwd.getpwuid(os.getuid()).pw_name
            payload=["runuser","-u",user,"--","env","ORBITE_BENCH_TAIL_TRACE=1",exe,"io_uring","read",str(host.SIZE),"1","contiguous","3","100","2",str(file)]
            result=invoke(label,[*meta["record"],"-o",data,"--",*payload])
            if result.returncode:
                save(OUT/"kernel-outcome.json",{"state":"unavailable","reason":label+" failed during perf recording","completed":sets});return
            host.checked(json.loads(result.stdout),100,name)
            try:save(OUT/(label+".fiemap.json"),extent_map(file))
            except OSError as err:save(OUT/(label+".fiemap.json"),{"unavailable":str(err)})
            file.unlink()
            decoded=invoke(label+"-events",["sudo","-n",meta["perf"],"script","--show-lost-events","--ns","-i",data,"-F","comm,pid,tid,cpu,time,event,trace"])
            if decoded.returncode or "lost" in (decoded.stderr+result.stderr).lower() or "PERF_RECORD_LOST" in decoded.stdout:
                save(OUT/"kernel-outcome.json",{"state":"unavailable","reason":label+" lost events or inaccessible decoder","completed":sets});return
            # Keep the system-wide read-only per-event evidence in text form, including the exact kernel formats.
            try:
                joined=kernel_join.join(OUT,label,100)
            except (AssertionError,ValueError,KeyError) as err:
                save(OUT/"kernel-outcome.json",{"state":"unavailable","reason":label+" "+repr(err),"completed":sets});return
            sets.append(label);save(OUT/(label+".joined.json"),joined)
            print(label,"matched",len(joined),"scalar CQEs",flush=True)
    save(OUT/"kernel-outcome.json",{"state":state,"completed":sets})
if __name__=="__main__":main()
