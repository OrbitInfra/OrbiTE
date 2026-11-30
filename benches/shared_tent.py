"""Two matched caller-only TENT/OrbiTE public fixtures, anchored, AB/BA."""
from pathlib import Path
import difflib, hashlib, json, os, pwd, re, shutil, subprocess, sys
import shared_fixture as base
from resident_phases import ROOT, SHARED, TC, TMP, OUT, host
from run import tent_build_command
from block_path import require
TENT_CALLER='4d84ec404d73d6ded215509a9a20f57741a34ec1de4106521bfaf891ade34222'
def derived(s):
    s=base.wall.replace(s,'#include <fcntl.h>','#include <fcntl.h>\n#include <sys/stat.h>')
    s=base.wall.replace(s,'reset_fd=open(path.c_str(), O_CREAT|O_EXCL|O_RDWR|O_CLOEXEC, 0600);\n            check(reset_fd>=0 && posix_fallocate(reset_fd, 0, extent+2*page)==0, "file preallocation failed");','''reset_fd=open(path.c_str(), O_RDWR|O_CLOEXEC);
            struct stat st{};
            check(reset_fd>=0 && fstat(reset_fd,&st)==0 && static_cast<size_t>(st.st_size)==extent+2*page, "shared fixture stat failed");
            const auto expected=std::to_string(st.st_dev)+","+std::to_string(st.st_ino)+","+std::to_string(st.st_size);
            const auto* actual=std::getenv("SHARED_FIXTURE");
            check(actual && expected==actual,"shared fixture identity mismatch");
            std::cerr << "SHARED_FIXTURE " << expected << '\\n';''')
    before='        if(i>=warmup) { times.push_back(elapsed); cpus.push_back(cost); }'
    return base.wall.replace(s,before,'''        if(file && i==0) {
            struct stat fixture{};
            check(fstat(reset_fd,&fixture)==0,"fixture stat");
            int native_fds=0;
            for(const auto& f:std::filesystem::directory_iterator("/proc/self/fd")) {
                const auto name=f.path().filename().string(); char* end=nullptr;
                const long fd=std::strtol(name.c_str(),&end,10);
                if(!end || *end || fd<0 || fd>INT32_MAX) continue;
                struct stat native{};const int flags=fcntl(static_cast<int>(fd),F_GETFL);
                if(flags>=0 && (flags&O_DIRECT) && fstat(static_cast<int>(fd),&native)==0 &&
                    native.st_dev==fixture.st_dev && native.st_ino==fixture.st_ino) ++native_fds;
            }
            std::cerr << "FROZEN_TENT_DIRECT_FDS " << native_fds << '\\n';
        }
'''+before)
def build():
    base.SOURCES={'single':'7dc2fa16e407c6e84d06760d8f9b708f4e3422a5'};base.build()
    target=SHARED/'oracle'; cxx=TMP/'tent-caller';(cxx/'benches').mkdir(parents=True)
    src=TMP/'phase-src-caller/benches/tent.cpp';require(host.sha(src)==TENT_CALLER,'wrong frozen reference caller')
    old=src.read_text();now=derived(old);cf=cxx/'benches/tent.cpp';cf.write_text(now)
    (OUT/'tent-caller.patch').write_text(''.join(difflib.unified_diff(old.splitlines(True),now.splitlines(True))))
    library=target/'tent-build/mooncake-transfer-engine/tent/src/libtent_shared.so'
    require(host.output('git','rev-parse','HEAD',cwd=target/'reference')==host.FROZEN,'wrong TENT revision')
    cmd=tent_build_command(target,cxx,SHARED);subprocess.run(cmd,check=True)
    state=json.loads((OUT/'build.json').read_text())
    for kind in ('plain','traced'):
        state['tent-'+kind]=dict(path=str(SHARED/'tent-bench'),sha256=host.sha(SHARED/'tent-bench'),library_sha256=host.sha(library),commit=host.FROZEN,caller_sha256=host.sha(cf),command=cmd)
    base.emit(OUT/'build.json',state)
def run():
    require(os.uname().machine=='x86_64' and host.output('findmnt','-n','-o','FSTYPE','-T',SHARED)=='ext4','x86 native ext4 required')
    folder=base.SHARE;folder.mkdir(exist_ok=True)
    (folder/'lsblk.json').write_text(host.output('lsblk','-O','-J'))
    (folder/'boot.txt').write_text(Path('/proc/sys/kernel/random/boot_id').read_text()+str(os.uname())+'\n'+host.output('findmnt','-T',SHARED))
    submit='io_uring:io_uring_submit_req' if subprocess.run(['sudo','-n','test','-e','/sys/kernel/tracing/events/io_uring/io_uring_submit_req/format']).returncode==0 else 'io_uring:io_uring_submit_sqe'
    events=[submit,'io_uring:io_uring_complete','block:block_rq_issue','block:block_rq_complete','iomap:iomap_dio_rw_begin','iomap:iomap_dio_complete']
    f=base.FILE;size=base.SIZE
    with f.open('xb') as anchor:
        os.posix_fallocate(anchor.fileno(),0,size+8192)
        for i in range(64):anchor.write(bytes([i])*(1<<20))
        anchor.write(bytes(8192));anchor.flush();os.fdatasync(anchor.fileno())
        o=base.snap();base.emit(folder/'anchor-fiemap.json',o)
        meta=json.loads((OUT/'build.json').read_text())
        def calibration(when):
            base.perf_run('calibration-'+when,['block:block_bio_remap','block:block_rq_issue','block:block_rq_complete'],['dd','if='+str(f),'of=/dev/null','bs=1M','iflag=direct,skip_bytes,count_bytes','skip=4096','count='+str(size),'status=none'],folder)
        calibration('pre')
        for trial,order in [(1,['tent','single']),(2,['single','tent'])]:
            for kind in (['plain','traced'] if trial==1 else ['traced','plain']):
                for name in order:
                    require(base.snap()==o,'FIEMAP before changed');identity=','.join(str(o[k]) for k in ('raw_dev','ino','size'))
                    lab=f'{trial}-{kind}-{name}';bin=meta[name+'-'+kind]
                    require(host.sha(Path(bin['path']))==bin['sha256'],'binary mismatch')
                    args=['env','SHARED_FIXTURE='+identity,'MC_RPC_CLIENT_IO_THREADS=2','MC_TE_RPC_CLIENT_IO_THREADS=2',*(['ORBITE_BENCH_TAIL_TRACE=1'] if kind=='traced' else []),bin['path'],'io_uring','read',str(size),'1','contiguous','3','100','2',str(f)]
                    if kind=='traced':p=base.perf_run(lab,events,args,folder)
                    else:
                        base.emit(folder/(lab+'.command.json'),args)
                        p=subprocess.run(args,capture_output=True,text=True,timeout=400);(folder/(lab+'.stdout')).write_text(p.stdout);(folder/(lab+'.stderr')).write_text(p.stderr);p.check_returncode()
                    require(base.snap()==o and 'SHARED_FIXTURE '+identity in p.stderr,'FIEMAP or source fd changed')
                    host.checked(json.loads(p.stdout),100,name)
                    if name=='tent':require(re.search(r'^FROZEN_TENT_DIRECT_FDS [1-9][0-9]*$',p.stderr,re.M),'native TENT descriptor has no O_DIRECT receipt')
                    base.emit(folder/(lab+'.fiemap.json'),base.snap())
                    print(lab,flush=True)
        calibration('post')
        require(base.snap()==o and os.fstat(anchor.fileno()).st_ino==o['ino'],'anchor identity changed');base.emit(folder/'end-fiemap.json',base.snap())
if __name__=='__main__':
    if sys.argv[1]=='build':build()
    else:run()
