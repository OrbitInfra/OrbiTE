"""Join one checked, serial, 64 MiB file READ to one native submit, CQE and userspace observation."""
from bisect import bisect_left,bisect_right
from collections import defaultdict
from pathlib import Path
import json,re
from analyze_io_tail import LINE,SUBMITS
SIZE=64<<20

def need(ok,why):
    if not ok:raise ValueError(why)

def pointer(text,field):
    m=re.search(r"\b"+field+r"\s*(?:[=:]\s*)?((?:0x)?[a-fA-F0-9]+)(?=,|\s|$)",text)
    need(m is not None,"missing "+field+" in "+text)
    return int(m[1],16)
def val(text,field):
    m=re.search(r"\b"+field+r"\s*(?:[=:]\s*)?(-?(?:0x[0-9a-fA-F]+|[0-9]+))(?=,|\s|$)",text)
    need(m is not None,"missing "+field+" in "+text);return int(m[1],0)

def event_list(s):
    records=[]
    for line in s.splitlines():
        if not line.strip() or line.startswith("#"):continue
        m=LINE.fullmatch(line);need(m is not None,"unknown perf line "+line[:150]);_,pid,tid,sec,frac,event,body=m.groups()
        records.append((int(sec)*10**9+int(frac.ljust(9,"0")),int(pid),int(tid),event,body))
    return sorted(set(records)), len(records)-len(set(records))

def sectors(mapping):
    if not mapping.get("extents"):raise ValueError("incomplete FIEMAP")
    need(mapping["extents"][-1]["flags"]&1,"no last FIEMAP record")
    lo=mapping["file_offset"];hi=lo+SIZE;logical=lo;out=[]
    for e in sorted(mapping["extents"],key=lambda v:v["logical"]):
        begin=max(lo,e["logical"]);end=min(hi,e["logical"]+e["length"])
        if begin>=end:continue
        need(e["flags"]&~1==0 and begin==logical,"shared, uninitialized, hole, or ambiguous FIEMAP extent")
        physical=e["physical"]+begin-e["logical"];need(physical%512==0 and (end-begin)%512==0,"unaligned extent")
        out.append((physical//512,(physical+end-begin)//512));logical=end
    need(logical==hi,"incomplete sector coverage")
    return out

def merged(ranges):
    out=[]
    for a,b in sorted(ranges):
        need(a<b,"zero block interval")
        if out and a==out[-1][1]:out[-1]=(out[-1][0],b)
        else:
            need(not out or a>out[-1][1],"duplicate/overlapping sector coverage");out.append((a,b))
    return out

# Standard block_rq_issue/complete print form, requires one precise device, interval and op.
BLOCK=re.compile(r"(\d+,\d+)\s+(\S+)\s+.*?\(\)\s+(\d+)\s+\+\s+(\d+)\s+.*")
def driver(events,pid,tid,layout):
    want=sectors(layout)
    for dev,offset in ((layout["device"],0),(layout["partition_parent"],layout["partition_offset_sectors"])):
        dev=dev.replace(":",",");ranges=[];issues={};dones={}
        for t,proc,thread,event,body in events:
            if event not in ("block:block_rq_issue","block:block_rq_complete"):continue
            m=BLOCK.fullmatch(body)
            if not m:raise ValueError("unrecognized kernel block format")
            if m[1]!=dev or m[2] not in ("R","RS"):continue
            key=(int(m[3]),int(m[3])+int(m[4]))
            if event.endswith("issue"):
                if proc==pid and thread==tid:
                    if key in issues:raise ValueError("ambiguous block issuer")
                    issues[key]=t;ranges.append(key)
            else:dones.setdefault(key,[]).append(t)
        if not issues:continue
        expected=merged([(a+offset,b+offset) for a,b in want])
        if merged(ranges)!=expected:continue
        need(all(len(dones.get(k,[]))==1 and dones[k][0]>=t for k,t in issues.items()),"missing or repeated block completion")
        return dict(device=dev,sectors=sum(b-a for a,b in ranges),blocks=len(ranges),first_issue=min(issues.values()),last_complete=max(dones[k][0] for k in issues))
    raise ValueError("no unique issuing worker/device with exact file sectors/bytes")

def join(out,label,n):
    row=json.loads((out/(label+".stdout")).read_text());need(len(row["samples_ns"])==n and row["verified"] and row["direct_io"] and row["physical_owners"]==1 and row["payload_bytes"]==SIZE,"public route")
    app=(out/(label+".stderr")).read_text();events,dupes=event_list((out/(label+"-events.stdout")).read_text())
    times=[e[0] for e in events];win={};marks=defaultdict(list)
    for line in app.splitlines():
        v=line.split()
        if line.startswith("ORBITE_SAMPLE "):
            _,i,begin,end,pid=map(str,v);i=int(i);need(i not in win,"duplicate api sample");win[i]=(int(begin),int(end),int(pid))
        if line.startswith("READ_WALL "):
            _,name,t,tag,bytes_,tid=v
            marks[name].append((int(t),int(tag),int(bytes_),int(tid)))
    need(list(win)==list(range(n+3)),"missing sample windows")
    for name in ("enter","cqe","entered"):need(len(marks[name])==len(win),name+" count")
    layout=json.loads((out/(label+".fiemap.json")).read_text());rows=[]
    for i,(begin,end,pid) in win.items():
        enter=marks["enter"][i];seen=marks["cqe"][i];after=marks["entered"][i]
        need(begin<enter[0]<=after[0]<=seen[0]<end and enter[2]==after[2]==1 and seen[1:3]==(0,SIZE),"one checked userspace enter and CQE")
        within=events[bisect_left(times,begin):bisect_right(times,end)]
        subs=[e for e in within if e[3] in SUBMITS and e[1]==pid];need(len(subs)==1,"native submit multiplicity");sq,=subs
        need(sq[2]==enter[3] and enter[0]<=sq[0]<=after[0],"submit native TID or enter window")
        need(re.search(r'\bopcode\s*(?:[=:]\s*)?(?:READV|1)\b',sq[4]),"not native READV")
        ident=lambda e:(pointer(e[4],"ring"),pointer(e[4],"req"),val(e[4],"user_data"))
        key=ident(sq);need(key[0]!=0 and key[1]!=0 and key[2]==0,"insufficient native identity")
        cqs=[e for e in within if e[3]=="io_uring:io_uring_complete" and ident(e)==key]
        need(len(cqs)==1,"native CQE multiplicity");k,=cqs
        need(val(k[4],"(?:res|result)")==SIZE and sq[0]<=k[0]<=seen[0],"native byte length or ordered clock mismatch")
        rr=dict(iteration=i,measured=i>=3,pid=pid,submit_tid=sq[2],cqe_native_tid=k[2],reap_tid=seen[3],
                ring=key[0],req=key[1],user_data=key[2],result=SIZE,window=[begin,end],
                submit=sq[0],complete=k[0],reap=seen[0],kernel_submit_to_complete_ns=k[0]-sq[0],kernel_complete_to_reap_ns=seen[0]-k[0],perf_exact_duplicates=dupes)
        if i>=3:rr["wall_ns"]=row["samples_ns"][i-3];rr["cpu_ns"]=row["cpu_ns"][i-3]
        try:rr["block"]=driver(within[bisect_left([e[0] for e in within],sq[0]):bisect_right([e[0] for e in within],k[0])],pid,sq[2],layout)
        except ValueError as err:rr["block_unavailable"]=str(err)
        rows.append(rr)
    return rows
