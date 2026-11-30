"""Pin a preallocated ext4 inode across a crossed single-READV diagnostic."""
from pathlib import Path
from statistics import median
import difflib, gzip, hashlib, json, os, pwd, re, shutil, subprocess, sys
from resident_phases import ROOT, SHARED, TC, TMP, OUT, checkout, build_one, host, STOCK
import wall_probe as wall
from kernel_wall import extent_map
from kernel_join import sectors, merged
from block_path import require

SOURCES = dict(parent='c602192a95be2f2393f4e2df02af9134ab093966', candidate='e218289a6b1b0b975d0847c01b612d0c788f6e6e', fixed='12d1e83964a596d9b578e9d2879b5cd78e776da6')
ORDERS = [('fixed','parent','candidate'), ('candidate','parent','fixed'), ('parent','fixed','candidate')]
SHARE = SHARED / 'shared-inode-results'
FILE = SHARED / 'shared-inode.payload'
SIZE = 64 << 20

def emit(path, value):
    path.write_text(json.dumps(value, indent=2)+'\n')

def caller(s):
    start = s.index('    use std::os::fd::AsRawFd;')
    last = s.index('    Ok(file)',start)
    return s[:start]+'''    use std::os::unix::fs::MetadataExt;
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let metadata = file.metadata()?;
    let identity = format!("{},{},{}", metadata.dev(), metadata.ino(), metadata.len());
    if metadata.len() != length as u64 || std::env::var("SHARED_FIXTURE").ok().as_deref() != Some(identity.as_str()) {
        return Err(std::io::Error::other("shared fixture identity mismatch").into());
    }
    eprintln!("SHARED_FIXTURE {identity}");
'''+s[last:]

def probe(src):
    d=src/'src/transport/io_uring'
    p=d/'mod.rs'; s=wall.replace(p.read_text(),'mod ring;', 'mod ring;\nmod wall;')
    p.write_text(wall.replace(s,'pub(crate) fn close(&self) -> Result<()> {','pub(crate) fn close(&self) -> Result<()> {\n        wall::flush();'))
    (d/'wall.rs').write_text(wall.MARKER.replace('std::thread::ThreadId','i32').replace('std::thread::current().id()', 'TID.with(|n| *n)').replace('static EVENTS:', 'thread_local! { #[allow(unsafe_code)] static TID: i32 = unsafe { libc::gettid() }; }\nstatic EVENTS:'))
    p=d/'ring.rs'; s=p.read_text()
    s=wall.replace(s,'        // SAFETY: count covers only published SQEs','        super::wall::mark("enter", 0, count as i32);\n        // SAFETY: count covers only published SQEs')
    s=wall.replace(s,'        unsafe { self.submitter().enter::<libc::sigset_t>(count, 0, 0, None) }', '        let r = unsafe { self.submitter().enter::<libc::sigset_t>(count, 0, 0, None) };\n        super::wall::mark("entered", 0, r.as_ref().map_or(-1, |n| *n as i32));\n        r')
    s=wall.replace(s,'.map(|cqe| (cqe.user_data(), cqe.result()))','.map(|cqe| { super::wall::mark("cqe", cqe.user_data(), cqe.result()); (cqe.user_data(), cqe.result()) })')
    p.write_text(wall.replace(s,'return Ok((cqe.user_data(), cqe.result()));','super::wall::mark("cqe", cqe.user_data(), cqe.result());\n                return Ok((cqe.user_data(), cqe.result()));'))
    p=d/'task.rs'
    p.write_text(wall.replace(p.read_text(),'    let fd = types::Fd(file.as_raw_fd());','    super::wall::mark("geometry", iov.len() as u64, iov[0].iov_len as i32);\n    let fd = types::Fd(file.as_raw_fd());'))

def build(local=False):
    TMP.mkdir(exist_ok=True,parents=True); OUT.mkdir(exist_ok=True); SHARE.mkdir(exist_ok=True)
    stock=checkout(None,'caller',host.CALLER)/'benches'; original=(stock/'transfer.rs').read_text()
    require(host.sha(stock/'transfer.rs')==STOCK,'frozen caller SHA')
    diag=TMP/'derived-caller';diag.mkdir();shutil.copy2(stock/'build_caller.py',diag)
    code=caller(original); (diag/'transfer.rs').write_text(code)
    (OUT/'fixture-caller.patch').write_text(''.join(difflib.unified_diff(original.splitlines(True),code.splitlines(True))))
    manifest={}
    for name,rev in SOURCES.items():
        for enabled in [False,True]:
            label=name+('-traced' if enabled else '-plain')
            src=checkout(None,label,rev)
            if enabled:
                probe(src)
                subprocess.run(['git','add','-N','src/transport/io_uring/wall.rs'],cwd=src,check=True)
                (OUT/(label+'.patch')).write_bytes(subprocess.check_output(['git','diff'],cwd=src))
            if not local:manifest[label]=build_one(src,TMP/('target-'+label),diag/'transfer.rs')
    emit(OUT/'build.json',manifest)

def snap():
    row=extent_map(FILE)
    row['size']=FILE.stat().st_size;row['raw_dev']=FILE.stat().st_dev
    require(row['size']==SIZE+8192 and sum(b-a for a,b in merged(sectors(row)))*512==SIZE,'invalid coverage')
    return row

def perf_run(label,events,args,local_out):
    perf=next(iter(sorted(Path('/usr/lib/linux-tools').glob('*/perf'),reverse=True)),None) or shutil.which('perf')
    require(perf,'perf unavailable')
    dp=SHARED/(label+'.perf');cmd=['sudo','-n',str(perf),'record','-q','-a','--clockid','mono','-m','512']
    for ev in events:
        cmd+=['-e',ev]
        if ev.startswith('block:'):cmd+=['--filter','rwbs ~ "R*"']
    cmd+=['-o',dp,'--','runuser','-u',pwd.getpwuid(os.getuid()).pw_name,'--',*args]
    emit(local_out/(label+'.command.json'),list(map(str,cmd)))
    p=subprocess.run(cmd,text=True,capture_output=True,timeout=400)
    (local_out/(label+'.stdout')).write_text(p.stdout);(local_out/(label+'.stderr')).write_text(p.stderr);p.check_returncode()
    with (local_out/(label+'.perf.gz')).open('wb') as f:
        subprocess.run(['sudo','-n','gzip','-2','-c',dp],stdout=f,check=True)
    command=['sudo','-n',str(perf),'script','--ns','--show-lost-events','-i',dp,'-F','comm,pid,tid,cpu,time,event,trace']
    with (local_out/(label+'-events.stderr')).open('wb') as er,gzip.open(local_out/(label+'-events.stdout.gz'),'wb',compresslevel=2) as out:
        with subprocess.Popen(command,stdout=subprocess.PIPE,stderr=er) as proc:
            for line in proc.stdout:
                require(b'PERF_RECORD_LOST' not in line,'events lost');out.write(line)
            require(proc.wait()==0,'perf script failed')
    subprocess.run(['sudo','-n','rm','--',dp],check=True)
    return p

def mode(tc,kind,trial,role,original,submit):
    folder=SHARE/tc;folder.mkdir(exist_ok=True)
    label=f'{trial}-{kind}-{role}'
    binary=json.loads((SHARED/('readv2-'+tc)/'receipts/build.json').read_text())[role+'-'+kind]
    require(host.sha(Path(binary['path']))==binary['sha256'],'engine mismatch')
    before=snap();require(before==original,'pre-read FIEMAP changed')
    identity=','.join(str(before[k]) for k in ('raw_dev','ino','size'))
    args=['env','SHARED_FIXTURE='+identity,*(['ORBITE_BENCH_TAIL_TRACE=1'] if kind=='traced' else []),binary['path'],'io_uring','read',str(SIZE),'1','contiguous','3','100','2',str(FILE)]
    if kind=='traced':
        p=perf_run(label,[submit,'io_uring:io_uring_complete','block:block_rq_issue','block:block_rq_complete'],args,folder)
    else:
        emit(folder/(label+'.command.json'),args)
        p=subprocess.run(args,capture_output=True,text=True,timeout=400)
        (folder/(label+'.stdout')).write_text(p.stdout);(folder/(label+'.stderr')).write_text(p.stderr);p.check_returncode()
    after=snap();require(after==before and ('SHARED_FIXTURE '+identity) in p.stderr,'fixture changed')
    host.checked(json.loads(p.stdout),100,label)
    if kind=='traced':
        geometry=re.findall(r'^READ_WALL geometry [0-9]+ ([0-9]+) ([0-9]+) ',p.stderr,re.M)
        expected=(1024,SIZE//1024) if role=='candidate' else (1,SIZE)
        require(geometry==[(str(expected[0]),str(expected[1]))]*103,'unexpected READV geometry: '+str(geometry[:2]))
    emit(folder/(label+'.fiemap.json'),after)
    print(label,json.loads(p.stdout)['samples_ns'][-1],flush=True)

def run():
    SHARE.mkdir(exist_ok=True)
    require(host.output('findmnt','-n','-o','FSTYPE','-T',SHARED)=='ext4' and os.uname().machine=='x86_64','x86 ext4 required')
    (SHARE/'lsblk.json').write_text(host.output('lsblk','-O','-J'))
    (SHARE/'boot.txt').write_text(Path('/proc/sys/kernel/random/boot_id').read_text()+str(os.uname())+'\n'+host.output('findmnt','-T',SHARED))
    submit='io_uring:io_uring_submit_req'
    if subprocess.run(['sudo','-n','test','-e','/sys/kernel/tracing/events/io_uring/io_uring_submit_req/format']).returncode:submit='io_uring:io_uring_submit_sqe'
    with FILE.open('xb') as anchor:
        os.posix_fallocate(anchor.fileno(),0,SIZE+8192)
        for i in range(64):anchor.write(bytes([i])* (1<<20))
        anchor.write(bytes(8192));anchor.flush();os.fdatasync(anchor.fileno())
        original=snap();emit(SHARE/'anchor-fiemap.json',original)
        def calibration(phase):
            args=['dd','if='+str(FILE),'of=/dev/null','bs=1M','iflag=direct,skip_bytes,count_bytes','skip=4096','count='+str(SIZE),'status=none']
            perf_run(phase,['block:block_bio_remap','block:block_rq_issue','block:block_rq_complete'],args,SHARE)
        calibration('calibration-pre')
        for trial,order in enumerate(ORDERS,1):
            for tc in (('1.85.0','stable') if trial%2 else ('stable','1.85.0')):
                for kind in (('plain','traced') if (trial%2)==(tc=='stable') else ('traced','plain')):
                    for role in order: mode(tc,kind,trial,role,original,submit)
        calibration('calibration-post')
        require(os.fstat(anchor.fileno()).st_ino==original['ino'] and snap()==original,'anchor identity or geometry changed')
        emit(SHARE/'end-fiemap.json',snap())
if __name__=='__main__':
    if sys.argv[1] in ('build','patch'):build(sys.argv[1]=='patch')
    elif sys.argv[1]=='run':run()
