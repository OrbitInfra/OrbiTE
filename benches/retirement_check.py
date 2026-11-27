"""Run native receipt checks on four previously measured implementations."""
from pathlib import Path
import json,re,os,subprocess
root=Path.cwd();tc=os.environ['JOB_TOOLCHAIN'];tmp=Path(os.environ['RUNNER_TEMP']);ext=tmp/'probe-ext4';out=tmp/'receipts'
plan=json.loads((root/'benches/retirement_inputs.json').read_text())
def git(*a,cwd=root):return subprocess.check_output(['git',*map(str,a)],cwd=cwd,text=True).strip()
def put(p,v):p.write_text(json.dumps(v,indent=2)+'\n')
def get(*a):return subprocess.check_output(a,text=True).strip()
meta={'head':git('rev-parse','HEAD'),'host':os.uname().nodename,'boot':Path('/proc/sys/kernel/random/boot_id').read_text().strip(),'compiler':get('rustc','+'+tc,'-Vv'),'mount':get('findmnt','-n','-o','FSTYPE,SOURCE,TARGET,OPTIONS','-T',str(ext)),'builds':{}}
assert meta['mount'].split()[0]=='ext4';overall={}
for label,info in plan.items():
    dest=tmp/('retirement-code-'+label);git('worktree','add','--detach',dest,info['sha'])
    old,cur=info['original'],info['sha'];changes=git('diff','--name-only',old,cur).splitlines()
    assert changes and all(f.startswith('tests/') for f in changes),(label,changes)
    gate=out/label;gate.mkdir();sources={k:[git('rev-parse',rev+':'+k) for rev in (old,cur)] for k in ['src','Cargo.toml','Cargo.lock','build.rs','benches/transfer.rs']}
    assert all(a==b for a,b in sources.values())
    meta['builds'][label]=dict(original=old,source=cur,blobs=sources,changed_files=changes)
    put(out/'meta.json',meta);overall[label]={}
    for test in info['tests']:
        full=test['full'];name=test['name']
        cfg={'ORBITE_EXT4_DIR':str(ext),'ORBITE_TMPFS_DIR':'/dev/shm','ORBITE_REQUIRE_IO_URING':'1','CARGO_TARGET_DIR':str(tmp/('retirement-target-'+label)),**test['env']}
        cmd=['cargo','+'+tc,'test','--release','--locked','--features','io-uring','--lib','--','--exact',full,'--nocapture','--test-threads=1']
        q=subprocess.run(cmd,cwd=dest,env=os.environ|cfg,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
        (gate/(name+'.log')).write_text(q.stdout);put(gate/(name+'.json'),dict(command=cmd,env=cfg,returncode=q.returncode))
        matches=bool('test '+full+' ... ' in q.stdout and 'test result: ok. 1 passed; 0 failed; 0 ignored;' in q.stdout and 'test result: FAILED' not in q.stdout and all(re.search(x,q.stdout,re.M) for x in test['patterns']))
        overall[label][name]=(q.returncode==0 and matches);print(label,name,'PASS' if overall[label][name] else 'FAIL',flush=True);put(out/'summary.json',overall)
if not all(all(v.values()) for v in overall.values()):raise SystemExit('one or more required controls failed')
