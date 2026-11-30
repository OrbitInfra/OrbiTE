"""Install the requested amd64 build dependencies using Ubuntu-signed indexes and verified files."""
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
from urllib.parse import unquote, urlparse

ARCHIVE = 'https://archive.ubuntu.com/ubuntu'
SECURITY = 'https://security.ubuntu.com/ubuntu'
AZURE = 'https://azure.archive.ubuntu.com/ubuntu'
MIRRORS = (AZURE, ARCHIVE, 'https://us.archive.ubuntu.com/ubuntu', SECURITY)
KEYRING = '/usr/share/keyrings/ubuntu-archive-keyring.gpg'

def cmd(args, **opts):
    return subprocess.run(args, check=True, text=True, **opts)
def output(args):
    return cmd(args, stdout=subprocess.PIPE).stdout
def options(root):
    return ['-o', f'Dir::Etc::sourcelist={root}/ubuntu.sources', '-o', f'Dir::Etc::sourceparts={root}/no-extra-sources',
            '-o', f'Dir::State::lists={root}/lists', '-o', f'Dir::Cache::archives={root}/archives',
            '-o','Dir::Cache::pkgcache=', '-o','Dir::Cache::srcpkgcache=',
            '-o', 'Acquire::AllowInsecureRepositories=false', '-o', 'APT::Get::AllowUnauthenticated=false',
            '-o', 'Acquire::Retries=0', '-o', 'Acquire::http::Timeout=8', '-o', 'Acquire::https::Timeout=8',
            '-o', 'APT::Update::Error-Mode=any']
def load_indexes(root, opts):
    for main,security in ((ARCHIVE, SECURITY), (AZURE, AZURE)):
        records=[]
        for uri,suites in [(main,'noble noble-updates'),(security,'noble-security')]:
            records.append(f'Types: deb\nURIs: {uri}\nSuites: {suites}\nComponents: main universe\nArchitectures: amd64\nSigned-By: {KEYRING}\n')
        (root/'ubuntu.sources').write_text('\n'.join(records))
        try:
            cmd(['sudo','-n','timeout','120','apt-get',*opts,'update'])
            return
        except subprocess.CalledProcessError as err:
            print('index update failed',main,security,err.returncode,flush=True)
    raise RuntimeError('no fully authenticated Ubuntu index set')
def metadata(opts, uri, dest, nbytes):
    prefix, sep, rel = unquote(urlparse(uri).path).partition('/pool/')
    if not sep or '..' in Path(rel).parts or not dest.endswith('.deb') or Path(dest).name!=dest:raise ValueError((uri,dest))
    rel='pool/'+rel
    pkg=Path(rel).name.split('_',1)[0]
    if not re.fullmatch('[a-z0-9][a-z0-9+.-]+',pkg):raise ValueError(pkg)
    records=[]
    for stanza in output(['apt-cache',*opts,'show',pkg]).split('\n\n'):
        fields=dict(line.split(': ',1) for line in stanza.splitlines() if ': ' in line and not line.startswith(' '))
        if fields.get('Filename')==rel and int(fields.get('Size','0'))==nbytes:
            records.append((fields.get('SHA256'),fields.get('Version'),fields.get('Architecture')))
    if len(set(records))!=1:raise ValueError('missing/ambiguous signed SHA256 for '+rel)
    sha,ver,arch=records[0]
    if not re.fullmatch('[0-9a-f]{64}',sha or '') or arch not in ('amd64','all'):raise ValueError((pkg,sha,arch))
    return dict(name=pkg,version=ver,arch=arch,deb=dest,path=rel,bytes=nbytes,sha256=sha)
def verified(path,p):
    if not path.is_file() or path.stat().st_size!=p['bytes']:return False
    with path.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()==p['sha256']
def get_package(root,p):
    cache=root/'archives'; final=cache/p['deb'];temp=cache/(p['deb']+'.fetching')
    if verified(final,p):return dict(p,source='verified local archive')
    urls=[url+'/'+p['path'] for url in MIRRORS]+['https://launchpad.net/ubuntu/+archive/primary/+files/'+Path(p['path']).name]
    for url in urls:
        args=['curl','--proto','=https','--proto-redir','=https','--location','--silent','--show-error','--fail','--connect-timeout','4','--max-time','32','--output',str(temp),url]
        if subprocess.run(args).returncode==0 and verified(temp,p):
            temp.replace(final)
            print('verified',p['name'],p['version'],p['bytes'],p['sha256'],url,flush=True)
            return dict(p,source=url)
    raise RuntimeError('none of the Ubuntu mirrors supplied matching '+p['path'])
def main():
    packages=sys.argv[1:]
    if not packages or any(not re.fullmatch('[a-z0-9][a-z0-9+.-]*',p) for p in packages):raise ValueError('expected literal Debian package names')
    if output(['dpkg','--print-architecture']).strip()!='amd64' or 'VERSION_CODENAME=noble' not in Path('/etc/os-release').read_text():raise ValueError('expected GitHub Ubuntu Noble amd64')
    def installed(p):
        query=subprocess.run(['dpkg-query','-W','-f=${Status}',p],capture_output=True,text=True)
        return query.returncode==0 and query.stdout=='install ok installed'
    missing=[p for p in packages if not installed(p)]
    if not missing:
        print('requested prerequisites already installed',flush=True)
        return
    tmp=Path(os.environ['RUNNER_TEMP']);root=Path(tempfile.mkdtemp(prefix='verified-noble-',dir=tmp)); root.chmod(0o755)
    for p in ['lists','archives','archives/partial','no-extra-sources']: (root/p).mkdir(exist_ok=True)
    opts=options(root);load_indexes(root,opts)
    install=['--yes','--no-remove','--no-install-recommends','install',*missing]
    selected=[]
    for line in output(['apt-get',*opts,'--print-uris',*install]).splitlines():
        if line.startswith("'"):
            uri,dest,size,*_=shlex.split(line)
            selected.append(metadata(opts,uri,dest,int(size)))
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as ex:
        files=list(ex.map(lambda p:get_package(root,p),selected))
    if not all(verified(root/'archives'/p['deb'],p) for p in files):raise RuntimeError('cached package changed')
    for p in files:
        # APT percent-escapes epochs when printing a destination but the Debian cache uses a literal colon.
        name=unquote(p['deb'])
        if name!=p['deb'] and not (root/'archives'/name).exists():
            if Path(name).name!=name:raise ValueError(name)
            os.link(root/'archives'/p['deb'],root/'archives'/name)
    out=tmp/'receipts';out.mkdir(exist_ok=True)
    (out/'signed-noble-debs.json').write_text(json.dumps(dict(sources=(root/'ubuntu.sources').read_text(),packages=files),indent=2)+'\n')
    cmd(['sudo','-n','env','DEBIAN_FRONTEND=noninteractive','apt-get',*opts,'--no-download',*install])
    for p in packages:
        if not output(['dpkg-query','-W','-f=${Status}',p]).endswith('install ok installed'):raise ValueError('not installed: '+p)
if __name__=='__main__':main()
