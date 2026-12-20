"""Fixed native Slack release worker. Private stdin-free invocation: home + plan UUID.
No arbitrary commands, URLs, host operations, model calls, or state rollback.
"""
import contextlib, hashlib, hmac, http.client, io, json, ntpath, os, platform, shutil, sqlite3, ssl, subprocess, sys, tarfile, time, urllib.request, uuid, zipfile
from pathlib import Path, PurePosixPath
REPO='microsoft/amplifier-acp-slack'
CRITICAL={'stopping','swapping','verifying','rolling_back','recovery_required'}
MAX_ARCHIVE=384*1024*1024
MANAGER_OWNER='slack-native-manager/1'
MANAGER_SCHEMA='com.microsoft.amplifier.slack-native-status/1'

class ManagedUnknown(RuntimeError):
    """An owned manager operation was not confirmed; never fall back or replay."""

def native_path_matches(value,expected):
    if not isinstance(value,str):return False
    expected=str(expected)
    if os.name!='nt':return value==expected
    # Rust canonical paths retain the extended prefix; pathlib may remove it.
    # Normalize only that spelling and Windows case/separators, not parent
    # traversal, links, short names, or an arbitrary different installation.
    def spelling(path):
        if path.startswith('\\\\?\\UNC\\'):path='\\\\'+path[8:]
        elif path.startswith('\\\\?\\'):path=path[4:]
        return ntpath.normcase(path)
    return spelling(value)==spelling(expected)

def _windows_path(path):
    value=os.path.abspath(path)
    if value.startswith('\\\\?\\'):return value
    return '\\\\?\\UNC\\'+value[2:] if value.startswith('\\\\') else '\\\\?\\'+value

@contextlib.contextmanager
def _windows_handle(path,access):
    import ctypes as c
    from ctypes import wintypes as w
    kernel=c.WinDLL('kernel32',use_last_error=True)
    kernel.CreateFileW.argtypes=[w.LPCWSTR,w.DWORD,w.DWORD,w.LPVOID,w.DWORD,w.DWORD,w.HANDLE]
    kernel.CreateFileW.restype=w.HANDLE
    kernel.CloseHandle.argtypes=[w.HANDLE];kernel.CloseHandle.restype=w.BOOL
    # Readers retain their exact opened snapshot while a new journal is published.
    handle=kernel.CreateFileW(_windows_path(path),access,0x7,None,3,0x80,None)
    if handle==c.c_void_p(-1).value:raise c.WinError(c.get_last_error())
    try:yield kernel,handle
    finally:kernel.CloseHandle(handle)

def read(path):
    if os.name!='nt':return json.loads(path.read_text())
    import ctypes as c
    from ctypes import wintypes as w
    with _windows_handle(path,0x80000000) as (kernel,handle):
        kernel.ReadFile.argtypes=[w.HANDLE,w.LPVOID,w.DWORD,c.POINTER(w.DWORD),w.LPVOID]
        kernel.ReadFile.restype=w.BOOL
        buffer=c.create_string_buffer(65536);count=w.DWORD();chunks=[]
        while True:
            if not kernel.ReadFile(handle,buffer,len(buffer),c.byref(count),None):raise c.WinError(c.get_last_error())
            if not count.value:break
            chunks.append(buffer.raw[:count.value])
        return json.loads(b''.join(chunks))

def _publish_json(source,target):
    if os.name!='nt':return durable_replace(source,target)
    import ctypes as c
    from ctypes import wintypes as w
    # Windows 11: FileRenameInfoEx (22), REPLACE_IF_EXISTS | POSIX_SEMANTICS.
    # Unlike MoveFileExW, this permits delete-sharing readers without a missing-
    # file window. It does not override a reader that denies delete sharing.
    # https://learn.microsoft.com/windows/win32/api/winbase/ns-winbase-file_rename_info
    # https://learn.microsoft.com/openspecs/windows_protocols/ms-fscc/4217551b-d2c0-42cb-9dc1-69a716cf6d0c
    name=_windows_path(target).encode('utf-16-le')
    class Rename(c.Structure):
        # Keep an explicit UTF-16 terminator, independent of structure padding.
        _fields_=[('Flags',w.DWORD),('RootDirectory',w.HANDLE),('FileNameLength',w.DWORD),('FileName',c.c_ubyte*(len(name)+2))]
    info=Rename();info.Flags=0x1|0x2;info.FileNameLength=len(name);info.FileName[:len(name)]=name
    with _windows_handle(source,0xC0010000) as (kernel,handle):
        kernel.SetFileInformationByHandle.argtypes=[w.HANDLE,c.c_int,w.LPVOID,w.DWORD]
        kernel.SetFileInformationByHandle.restype=w.BOOL
        kernel.FlushFileBuffers.argtypes=[w.HANDLE];kernel.FlushFileBuffers.restype=w.BOOL
        if not kernel.SetFileInformationByHandle(handle,22,c.byref(info),c.sizeof(info)):raise c.WinError(c.get_last_error())
        if not kernel.FlushFileBuffers(handle):raise c.WinError(c.get_last_error())
def digest(path):
    with path.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()
def sync_file(path):
    with path.open('r+b') as stream:os.fsync(stream.fileno())
def durable_replace(source,target):
    if os.name=='nt':
        import ctypes
        from ctypes import wintypes
        move=ctypes.WinDLL('kernel32',use_last_error=True).MoveFileExW
        move.argtypes=[wintypes.LPCWSTR,wintypes.LPCWSTR,wintypes.DWORD];move.restype=wintypes.BOOL
        if not move(str(source),str(target),0x1|0x8):raise ctypes.WinError(ctypes.get_last_error())
    else:
        os.replace(source,target)
        for parent in {source.parent,target.parent}:
            fd=os.open(parent,os.O_RDONLY)
            try:os.fsync(fd)
            finally:os.close(fd)
def sync_tree(root):
    for path in root.rglob('*'):
        if path.is_file():sync_file(path)
    if os.name!='nt':
        for path in [*sorted((p for p in root.rglob('*') if p.is_dir()),reverse=True),root]:
            fd=os.open(path,os.O_RDONLY)
            try:os.fsync(fd)
            finally:os.close(fd)
def write(path,value):
    path.parent.mkdir(mode=0o700,parents=True,exist_ok=True);temp=path.parent/('.write-'+uuid.uuid4().hex)
    with open(temp,'x',opener=lambda p,f:os.open(p,f,0o600)) as f:json.dump(value,f,indent=2);f.flush();os.fsync(f.fileno())
    _publish_json(temp,path)
@contextlib.contextmanager
def locked(path,blocking=True):
    path.parent.mkdir(mode=0o700,parents=True,exist_ok=True)
    with path.open('a+b') as f:
        if os.name=='nt':
            import msvcrt
            f.seek(0,2)
            if f.tell()==0:f.write(b' ');f.flush()
            f.seek(0);msvcrt.locking(f.fileno(),msvcrt.LK_LOCK if blocking else msvcrt.LK_NBLCK,1)
        else:
            import fcntl
            fcntl.flock(f,fcntl.LOCK_EX|(0 if blocking else fcntl.LOCK_NB))
        yield

def fetch(url,limit):
    request=urllib.request.Request(url,headers={'User-Agent':'Constellation-Slack-Updater','Accept':'application/vnd.github+json'})
    with urllib.request.urlopen(request,timeout=90) as response:data=response.read(limit+1)
    if len(data)>limit:raise RuntimeError('release_download_limit')
    return data

def native_target():
    family={'Linux':'unknown-linux-gnu','Darwin':'apple-darwin','Windows':'pc-windows-msvc'}[platform.system()]
    arch={'x86_64':'x86_64','AMD64':'x86_64','arm64':'aarch64','ARM64':'aarch64','aarch64':'aarch64'}[platform.machine()]
    return arch+'-'+family

def payload(archive,destination):
    total=0; names=set()
    def output(name,data,mode):
        nonlocal total
        path=PurePosixPath(name)
        if not path.parts or path.is_absolute() or '..' in path.parts or '\\' in name or ':' in name or name in names:raise RuntimeError('invalid_release_layout')
        names.add(name);total+=len(data)
        if total>1024*1024*1024:raise RuntimeError('release_expansion_limit')
        target=destination/name;target.parent.mkdir(parents=True,exist_ok=True);target.write_bytes(data);target.chmod(mode&0o777)
    if archive.name.endswith('.zip'):
        with zipfile.ZipFile(archive) as source:
            for item in source.infolist():
                if item.is_dir():continue
                mode=item.external_attr>>16
                if mode&0o170000 not in (0,0o100000) or item.file_size>256*1024*1024:raise RuntimeError('invalid_release_layout')
                output(item.filename,source.read(item),mode or 0o644)
    else:
        with tarfile.open(archive) as source:
            for item in source:
                if item.isdir():continue
                if not item.isfile() or item.size>256*1024*1024:raise RuntimeError('invalid_release_layout')
                output(item.name,source.extractfile(item).read(),item.mode)

def validate_runtime(resources):
    manifest=read(resources/'native-bundle.json')
    if manifest.get('component')!='acp-slack-adapter' or manifest.get('target')!=native_target():raise RuntimeError('wrong_release_platform')
    files=manifest.get('python_files',{})
    if not 1<=len(files)<=20000:raise RuntimeError('invalid_runtime_inventory')
    for name,expected in files.items():
        p=PurePosixPath(name)
        if p.is_absolute() or '..' in p.parts or '\\' in name or ':' in name:raise RuntimeError('invalid_runtime_inventory')
        item=resources/'runtime/python'/name
        if not item.is_file() or item.is_symlink() or digest(item)!=expected:raise RuntimeError('private_runtime_mismatch')
    return manifest

class Worker:
    def __init__(self,home,identifier):
        self.home=home.resolve();self.id=str(uuid.UUID(identifier));self.root=self.home/'native-updates';self.folder=self.root/self.id;self.file=self.folder/'plan.json';self.job=read(self.file);self.config=read(self.home/'adapter.json');self.binary=self.home/'bin'/('acp-slack-adapter.exe' if os.name=='nt' else 'acp-slack-adapter')
        self.guard_ownership()
        if self.job['id']!=self.id or read(self.root/'active.json')['id']!=self.id:raise RuntimeError('invalid_plan')
    def guard_ownership(self):
        cfg=read(self.home/'adapter.json');marker=read(self.home/'native-installation.json')
        wt=cfg['server'].get('web_transport')
        bind=cfg['server'].get('bind','127.0.0.1')
        native_loopback=cfg['server'].get('auth_mode')=='local_password' and bind=='127.0.0.1' and wt in ('local_http','https')
        if not native_loopback or marker.get('id')!=cfg['id'] or marker.get('update_owner')!='installation':raise RuntimeError('native_owner_required')
        if (self.home/'saved-connections.json').exists() or (self.home/'updates/registered-service.json').exists():raise RuntimeError('externally_managed_update')
        owner=marker.get('manager_owner')
        if owner is not None and owner!=MANAGER_OWNER:raise RuntimeError('native_manager_owner_unknown')
        managed=owner==MANAGER_OWNER
        if hasattr(self,'managed') and self.managed!=managed:raise RuntimeError('native_manager_owner_changed')
        self.managed=managed
    def save(self,state=None,**values):
        if state:self.job['state']=state
        self.job.update(values,updated_at=int(time.time()*1000));write(self.file,self.job)
    def api(self,path,body=None):
        config=read(self.home/'adapter.json');origin=config['server']['public_url'];port=config['server']['port']
        wt=config['server'].get('web_transport')
        token=(self.home/'secrets/control-token').read_text().strip()
        if wt=='https':
            if origin!='https://127.0.0.1:'+str(port):raise RuntimeError('invalid_local_origin')
            ca=self.home/'tls/root-ca.crt'
            if not ca.is_file():raise RuntimeError('missing_local_ca')
            ctx=ssl.create_default_context(cafile=str(ca))
            connection=http.client.HTTPSConnection('127.0.0.1',port,timeout=6,context=ctx)
            try:
                connection.request('POST' if body is not None else 'GET','/api/v1/'+path,body=None if body is None else json.dumps(body),headers={'Authorization':'Bearer '+token,'Content-Type':'application/json'})
                response=connection.getresponse();value=json.loads(response.read(2*1024*1024+1))
                if response.status!=200:raise RuntimeError('local_operation_refused')
                return value
            finally:connection.close()
        if origin!='http://127.0.0.1:'+str(port):raise RuntimeError('invalid_local_origin')
        nonce=os.urandom(32).hex();connection=http.client.HTTPConnection('127.0.0.1',port,timeout=6)
        try:
            connection.request('GET','/api/v1/local-proof?nonce='+nonce);response=connection.getresponse();proof=json.loads(response.read(4097))
            expected=hmac.new(token.encode(),f"acp-slack-adapter.local-proof/1\n{config['id']}\n{origin}\n{nonce}".encode(),hashlib.sha256).hexdigest()
            if response.status!=200 or proof.get('schema')!=1 or proof.get('id')!=config['id'] or proof.get('origin')!=origin or proof.get('nonce')!=nonce or not hmac.compare_digest(proof.get('proof',''),expected):raise RuntimeError('local_listener_mismatch')
            # http.client would reconnect automatically after Connection: close; forbid that.
            if connection.sock is None or response.will_close:raise RuntimeError('local_proof_connection_closed')
            connection.request('POST' if body is not None else 'GET','/api/v1/'+path,body=None if body is None else json.dumps(body),headers={'Authorization':'Bearer '+token,'Content-Type':'application/json'})
            response=connection.getresponse();value=json.loads(response.read(2*1024*1024+1))
            if response.status!=200:raise RuntimeError('local_operation_refused')
            return value
        finally:connection.close()
    def gate(self):write(self.home/'updates/drain.json',{'plan_id':self.id,'expires_at':int(time.time()*1000)+120000})
    def manager_call(self,action,args,deadline):
        remaining=deadline-time.monotonic()
        if remaining<=0:raise ManagedUnknown('native_manager_budget_exhausted')
        command=[str(self.binary),'--home',str(self.home),action,*args]
        options={'stdin':subprocess.DEVNULL,'capture_output':True,'text':True,'encoding':'utf-8','timeout':remaining}
        if os.name=='nt':options['creationflags']=subprocess.CREATE_NO_WINDOW
        try:
            reply=subprocess.run(command,**options)
            if reply.returncode!=0 or len(reply.stdout.encode('utf-8'))>2*1024*1024:raise ValueError('unconfirmed_manager_response')
            value=json.loads(reply.stdout)
            if not isinstance(value,dict):raise ValueError('unconfirmed_manager_response')
            return value
        except (OSError,subprocess.SubprocessError,ValueError) as error:
            raise ManagedUnknown('native_manager_response_unknown') from error
    def managed_ready(self,value,request,generation=None):
        process=value.get('process_identity')
        observed_request=value.get('request')
        autostart=value.get('autostart')
        restart_on_failure=value.get('restart_on_failure',False)
        if (value.get('schema')!=MANAGER_SCHEMA or value.get('id')!=self.config['id']
            or not native_path_matches(value.get('home'),self.home) or not native_path_matches(value.get('executable'),self.binary)
            or value.get('state')!='ready' or value.get('request_current') is not True
            or value.get('profile_matches') is not True or value.get('launch_observed') is not True
            or type(autostart) is not bool or type(restart_on_failure) is not bool
            or (restart_on_failure and not autostart)
            or not isinstance(observed_request,dict) or observed_request.get('request_id')!=request
            or not isinstance(value.get('service'),dict) or not value['service']
            or not isinstance(process,dict) or type(process.get('pid')) is not int or process['pid']<=0
            or len(process)<2 or value.get('pid')!=process['pid']
            or generation is not None and process!=generation):
            raise ManagedUnknown('native_manager_generation_unconfirmed')
        return process
    def managed_current_launch(self):
        root=self.home/'native-manager'
        try:
            pointer=read(root/'active.json');identifier=pointer['request_id']
            if str(uuid.UUID(identifier))!=identifier:raise ValueError('invalid_native_request')
            request=read(root/'requests'/(identifier+'.json'));binding=request['binding']
            autostart=binding['profile'].get('autostart')
            restart_on_failure=binding['profile'].get('restart_on_failure',False)
            if (request['request_id']!=identifier or binding['id']!=self.config['id']
                or not native_path_matches(binding['home'],self.home) or not native_path_matches(binding['profile']['executable'],self.binary)
                or not native_path_matches(binding['profile']['cwd'],self.home)
                or not isinstance(binding['profile']['args'],list) or len(binding['profile']['args'])!=3
                or binding['profile']['args'][0]!='--home' or binding['profile']['args'][2]!='native-serve'
                or not native_path_matches(binding['profile']['args'][1],self.home)
                or type(autostart) is not bool or type(restart_on_failure) is not bool
                or (restart_on_failure and not autostart)):raise ValueError('native_profile_changed')
            try:witness=read(root/'requests'/(identifier+'.launched.json'))
            except FileNotFoundError:witness=None
            process=None
            if witness is not None:
                process=witness['process']
                if (witness['request_id']!=identifier or witness['binding']!=binding
                    or not isinstance(process,dict) or type(process.get('pid')) is not int
                    or process['pid']<=0 or len(process)<2):raise ValueError('native_generation_changed')
            if read(root/'active.json')!=pointer or read(root/'requests'/(identifier+'.json'))!=request:
                raise ValueError('native_request_changed')
            return {'start_request_id':identifier,'process_identity':process,'service':binding['service']}
        except (OSError,ValueError,KeyError,TypeError) as error:
            raise ManagedUnknown('native_manager_launch_unconfirmed') from error
    def managed_stopped(self,value,intent,*,status=False):
        control=value.get('control')
        current=(value.get('request_current') is True and value.get('profile_matches') is True
                 and isinstance(value.get('request'),dict) and value['request'].get('request_id')==intent['start_request_id']) if status else value.get('control_current') is True
        autostart=value.get('autostart')
        restart_on_failure=value.get('restart_on_failure',False)
        if (value.get('schema')!=MANAGER_SCHEMA or value.get('id')!=self.config['id']
            or not native_path_matches(value.get('home'),self.home) or not native_path_matches(value.get('executable'),self.binary)
            or value.get('state')!='inactive' or not current
            or type(autostart) is not bool or type(restart_on_failure) is not bool
            or (restart_on_failure and not autostart)
            or value.get('service')!=intent['service'] or not isinstance(control,dict)
            or control.get('request_id')!=intent['request_id'] or control.get('action')!='stop'
            or control.get('phase')!='inactive' or control.get('start_request_id')!=intent['start_request_id']
            or control.get('update_plan')!=self.id or control.get('process_absent') is not True
            or 'process_identity' not in control or control['process_identity']!=intent['process_identity']
            or control.get('observation')!='exact_profile_inactive_and_service_lock_available'):
            raise ManagedUnknown('native_manager_stop_unconfirmed')
        return control
    def managed_stop(self):
        self.guard_ownership()
        if self.job['state'] not in {'stopping','rolling_back'}:raise ManagedUnknown('native_manager_stop_phase_invalid')
        deadline=time.monotonic()+60
        captured=self.managed_current_launch();prior=self.job.get('manager_stop')
        if prior:
            if prior.get('dispatch')!='confirmed':raise ManagedUnknown('native_manager_stop_already_unconfirmed')
            if prior.get('start_request_id')==captured['start_request_id']:
                if any(prior.get(key)!=captured[key] for key in captured):raise ManagedUnknown('native_manager_stop_generation_changed')
                # A prior confirmed stop of this same launch may be observed;
                # it is never dispatched again, including during recovery.
                observed=self.manager_call('native-status',[],deadline)
                self.managed_stopped(observed,prior,status=True)
                return
        intent={'request_id':str(uuid.uuid4()),'dispatch':'intent',
                'config_sha256':digest(self.home/'adapter.json'),**captured}
        self.save(manager_stop=intent)
        try:
            result=self.manager_call('native-stop',['--request-id',intent['request_id'],'--update-plan',self.id],deadline)
            control=self.managed_stopped(result,intent)
        except ManagedUnknown as error:
            try:self.save(manager_stop={**intent,'dispatch':'unknown'})
            except Exception:raise error
            raise
        try:self.save(manager_stop={**intent,'dispatch':'confirmed','control':control})
        except Exception as error:raise ManagedUnknown('native_manager_stop_journal_unknown') from error
    def check(self):
        self.save('checking')
        release=json.loads(fetch('https://api.github.com/repos/'+REPO+'/releases/latest',2*1024*1024))
        if release.get('draft') or release.get('prerelease') or not release.get('tag_name','').startswith('v'):raise RuntimeError('published_release_unavailable')
        version=release['tag_name'][1:]
        if len(version)>64 or any(c not in '0123456789.' for c in version):raise RuntimeError('invalid_release_version')
        filename='acp-slack-adapter-'+version+'-'+native_target()+('.zip' if os.name=='nt' or sys.platform=='darwin' else '.tar.gz')
        assets={a['name']:a for a in release['assets']}
        def asset(name,maximum):
            record=assets.get(name,{})
            if not record.get('browser_download_url','').startswith('https://github.com/'+REPO+'/releases/download/'+release['tag_name']+'/') or record.get('size',maximum+1)>maximum:raise RuntimeError('release_asset_missing')
            data=fetch(record['browser_download_url'],maximum)
            if record.get('digest')!='sha256:'+hashlib.sha256(data).hexdigest():raise RuntimeError('release_asset_digest_mismatch')
            return data
        metadata=json.loads(asset(filename+'.json',128*1024));archive=self.folder/filename;archive.write_bytes(asset(filename,MAX_ARCHIVE))
        if metadata.get('target')!=native_target() or metadata.get('version')!=version or metadata.get('sha256')!=digest(archive):raise RuntimeError('release_metadata_mismatch')
        candidate=self.folder/'candidate'
        if candidate.exists():raise RuntimeError('candidate_already_exists')
        candidate.mkdir();payload(archive,candidate)
        entry=PurePosixPath(metadata['entry'])
        if entry.is_absolute() or '..' in entry.parts:raise RuntimeError('invalid_release_entry')
        binary=candidate/str(entry)
        if not binary.is_file() or digest(binary)!=metadata['binary_sha256']:raise RuntimeError('release_binary_mismatch')
        resources=binary.parent.parent/'Resources' if sys.platform=='darwin' else binary.parent
        validate_runtime(resources)
        version_options={'creationflags':subprocess.CREATE_NO_WINDOW} if os.name=='nt' else {}
        result=subprocess.run([str(binary),'--version'],capture_output=True,text=True,timeout=15,**version_options)
        if result.returncode or result.stdout.strip()!='acp-slack-adapter '+version:raise RuntimeError('candidate_version_mismatch')
        self.save('ready',version=version,tag=release['tag_name'],release_id=release['id'],release_url=release['html_url'],archive_sha256=digest(archive),entry=metadata['entry'],binary_sha256=metadata['binary_sha256'],installed_sha256=digest(self.binary),config_sha256=digest(self.home/'adapter.json'),up_to_date=digest(self.binary)==metadata['binary_sha256'])
    def stop(self):
        if self.managed:
            return self.managed_stop()
        handle=None
        if os.name=='nt':
            # Hold the actual authenticated service process before requesting exit.
            # Its lock can release before Windows unloads its executable/DLLs.
            import ctypes as c
            from ctypes import wintypes as w
            pid=self.api('status').get('addresses',{}).get('pid')
            if not isinstance(pid,int) or not 0<pid<2**32:raise RuntimeError('service_process_unknown')
            kernel=c.WinDLL('kernel32',use_last_error=True)
            kernel.OpenProcess.argtypes=[w.DWORD,w.BOOL,w.DWORD];kernel.OpenProcess.restype=w.HANDLE
            kernel.WaitForSingleObject.argtypes=[w.HANDLE,w.DWORD];kernel.WaitForSingleObject.restype=w.DWORD
            kernel.CloseHandle.argtypes=[w.HANDLE]
            handle=kernel.OpenProcess(0x100000,False,pid)
            if not handle:raise RuntimeError('service_process_unknown')
        try:
            self.api('desktop/update-stop',{'plan_id':self.id})
            if handle and kernel.WaitForSingleObject(handle,20000)!=0:raise RuntimeError('service_did_not_exit')
            deadline=time.monotonic()+20
            while time.monotonic()<deadline:
                try:
                    with locked(self.home/'service.lock',False):return
                except OSError:time.sleep(.1)
            raise RuntimeError('service_did_not_stop')
        finally:
            if handle:kernel.CloseHandle(handle)
    def start(self):
        self.guard_ownership()
        mode={'verifying':'candidate','rolling_back':'rollback'}.get(self.job['state'])
        if mode is None:raise RuntimeError('replacement_launch_phase_invalid')
        nonce=str(uuid.uuid4());expected=self.job['binary_sha256' if mode=='candidate' else 'previous_sha256']
        if digest(self.binary)!=expected:raise RuntimeError('replacement_launch_bytes_changed')
        launch={'nonce':nonce,'mode':mode,'binary_sha256':expected}
        if self.managed:
            prior=self.job.get('launch')
            if isinstance(prior,dict) and prior.get('mode')==mode and prior.get('manager_request_id'):
                raise ManagedUnknown('native_manager_start_already_recorded')
            request=str(uuid.uuid4());launch.update(manager_request_id=request,manager_dispatch='intent')
            self.save(launch=launch)
            # Manager dispatch and subsequent health share the existing 60-second
            # replacement window. No second child or alternate startup path.
            self.managed_deadline=time.monotonic()+60
            try:
                value=self.manager_call('native-start',['--request-id',request,'--update-plan',self.id,'--update-launch',nonce],self.managed_deadline)
                process=self.managed_ready(value,request)
            except ManagedUnknown as error:
                try:self.save(launch={**launch,'manager_dispatch':'unknown'})
                except Exception:raise error
                raise
            self.started_pid=process['pid'];self.started_generation=process
            try:self.save(launch={**launch,'manager_dispatch':'confirmed','process_identity':process,'service':value.get('service')})
            except Exception as error:raise ManagedUnknown('native_manager_start_journal_unknown') from error
            return
        self.save(launch=launch)
        env={**os.environ,'ACP_SLACK_UPDATE_PLAN':self.id,'ACP_SLACK_UPDATE_LAUNCH':nonce}
        kwargs={'stdin':subprocess.DEVNULL,'stdout':subprocess.DEVNULL,'stderr':subprocess.DEVNULL,'env':env}
        if os.name=='nt':kwargs['creationflags']=subprocess.CREATE_NO_WINDOW|subprocess.CREATE_NEW_PROCESS_GROUP
        else:kwargs['start_new_session']=True
        self.started_process=subprocess.Popen([str(self.binary),'--home',str(self.home),'serve'],**kwargs)
        self.started_pid=self.started_process.pid
    def health(self,expected):
        deadline=self.managed_deadline if self.managed else time.monotonic()+60
        version_timeout=min(15,deadline-time.monotonic()) if self.managed else 15
        if version_timeout<=0:raise ManagedUnknown('native_manager_budget_exhausted')
        version_options={'creationflags':subprocess.CREATE_NO_WINDOW} if os.name=='nt' else {}
        expected_version=subprocess.check_output([str(self.binary),'--version'],text=True,timeout=version_timeout,**version_options).strip().split()[-1]
        if not self.managed:deadline=time.monotonic()+60
        while time.monotonic()<deadline:
            self.gate()
            try:
                if self.managed:
                    value=self.manager_call('native-status',[],deadline)
                    self.managed_ready(value,self.job['launch']['manager_request_id'],self.started_generation)
                    if value.get('service')!=self.job['launch']['service']:raise ManagedUnknown('native_manager_profile_changed')
                    if deadline-time.monotonic()<6:raise ManagedUnknown('native_manager_budget_exhausted')
                result=self.api('status');runtime=result.get('runtime',{});socket=result.get('state',{}).get('slack_connection',{})
                if digest(self.binary)==expected and result['id']==self.config['id'] and result.get('version')==expected_version and result.get('addresses',{}).get('pid')==self.started_pid and (not self.config['enabled'] or runtime.get('state')=='running' and (socket if isinstance(socket,str) else socket.get('state'))=='connected'):return
            except ManagedUnknown:raise
            except Exception:pass
            time.sleep(.3)
        raise RuntimeError('candidate_health_failed')
    def protected(self):
        paths=[self.home/'adapter.json',self.home/'native-installation.json']
        paths+=list((self.home/'secrets').rglob('*'))
        return {str(p.relative_to(self.home)):digest(p) for p in paths if p.is_file() and p.name!='owner.lock'}
    def replace(self,binary,runtime):
        next_binary=self.binary.with_suffix('.native-next');shutil.copyfile(binary,next_binary);next_binary.chmod(0o755);sync_file(next_binary);durable_replace(next_binary,self.binary)
        runtime_next=self.home/'runtime.native-next'
        if runtime_next.exists():shutil.rmtree(runtime_next)
        shutil.copytree(runtime,runtime_next);sync_tree(runtime_next)
        runtime_old=self.home/'runtime.native-old'
        if runtime_old.exists():shutil.rmtree(runtime_old)
        if (self.home/'runtime').exists():durable_replace(self.home/'runtime',runtime_old)
        durable_replace(runtime_next,self.home/'runtime')
    def rollback(self,reason):
        # Supersede a candidate whose Popen may have completed before its worker
        # died. The service validates this journal under service.lock before state.
        self.save('rolling_back',reason=reason,launch=None);self.gate()
        try:self.stop()
        except ManagedUnknown:raise
        except (OSError,RuntimeError):
            if self.managed:raise ManagedUnknown('native_manager_stop_unconfirmed')
            # Our candidate may own the lock before its API is listening. Reconcile
            # that same known child briefly; never terminate or replace an unknown process.
            child=getattr(self,'started_process',None)
            deadline=time.monotonic()+20
            while child is not None and child.poll() is None and time.monotonic()<deadline:
                try:self.stop()
                except (OSError,RuntimeError):pass
                if child.poll() is None:time.sleep(.1)
            if child is not None and child.poll() is None:
                raise RuntimeError('candidate_stop_unresolved')
            # A free lock before the known child starts is not proof it stopped.
            with locked(self.home/'service.lock',False):pass
        backup=self.folder/'backup'
        if digest(backup/'binary')!=self.job['previous_sha256']:raise RuntimeError('rollback_digest_mismatch')
        with locked(self.home/'service.lock',False):
            self.replace(backup/'binary',backup/'runtime')
        self.start();self.health(self.job['previous_sha256'])
        if (backup/'release.json').exists():write(self.home/'release.json',read(backup/'release.json'))
        self.save('rolled_back',reason=reason)
    def apply(self):
        self.guard_ownership()
        backup=self.folder/'backup'
        if self.job.get('action')=='rollback':
            if self.job.get('critical_recovery'):
                self.rollback('interrupted_update_recovered');return
            self.save('draining');self.gate()
            if not self.api('desktop/update-readiness')['idle']:
                self.save('deferred',reason='work_or_delivery_not_settled');return
            with locked(self.home/'updates/admission.lock',False):
                self.guard_ownership()
                if not self.api('desktop/update-readiness')['idle']:
                    self.save('deferred',reason='work_or_delivery_not_settled');return
                self.rollback('owner_requested')
            return
        if self.job.get('up_to_date') and digest(self.binary)==self.job.get('binary_sha256'):
            self.save('succeeded',changed=False,completed_at=int(time.time()*1000));return
        if self.job['state'] in CRITICAL:self.rollback('interrupted_update_recovered');return
        if digest(self.binary)!=self.job['installed_sha256'] or digest(self.home/'adapter.json')!=self.job['config_sha256']:raise RuntimeError('installation_changed')
        candidate=self.folder/'candidate'/self.job['entry'];resources=candidate.parent.parent/'Resources' if sys.platform=='darwin' else candidate.parent
        if digest(candidate)!=self.job['binary_sha256']:raise RuntimeError('candidate_changed')
        manifest=validate_runtime(resources)
        self.save('draining');self.gate()
        if not self.api('desktop/update-readiness')['idle']:self.save('deferred',reason='work_or_delivery_not_settled');return
        with locked(self.home/'updates/admission.lock',False):
            self.guard_ownership()
            if not self.api('desktop/update-readiness')['idle']:self.save('deferred',reason='work_or_delivery_not_settled');return
            backup.mkdir(mode=0o700,exist_ok=True);shutil.copyfile(self.binary,backup/'binary');(backup/'binary').chmod(0o755);shutil.copytree(self.home/'runtime',backup/'runtime',dirs_exist_ok=True)
            if (self.home/'release.json').exists():shutil.copyfile(self.home/'release.json',backup/'release.json')
            sync_tree(backup)
            self.save(previous_sha256=digest(backup/'binary'))
            self.save('stopping');self.stop()
            # Keep this guard through every filesystem replacement. Reopening the
            # app cannot start an old process between stop and atomic swap.
            with locked(self.home/'service.lock',False):
                self.guard_ownership()
                if digest(self.home/'adapter.json')!=self.job['config_sha256']:raise RuntimeError('configuration_changed')
                with contextlib.closing(sqlite3.connect(self.home/'state.sqlite3')) as db,contextlib.closing(sqlite3.connect(backup/'state.sqlite3')) as out:db.backup(out)
                protected=self.protected();write(backup/'protected.json',protected)
                staged_runtime=self.folder/'runtime-candidate';shutil.copytree(resources/'runtime',staged_runtime,dirs_exist_ok=True);write(staged_runtime/'native-bundle.json',manifest)
                self.save('swapping');self.replace(candidate,staged_runtime);self.save('verifying')
            self.start();self.health(self.job['binary_sha256'])
            if self.protected()!=protected:raise RuntimeError('protected_state_changed')
            release=read(backup/'release.json') if (backup/'release.json').exists() else {};release.update(version=self.job['version'],sha256=self.job['binary_sha256'],release_url=self.job['release_url'],updated_at=int(time.time()*1000));write(self.home/'release.json',release)
            self.save('succeeded',completed_at=int(time.time()*1000))
    def execute(self):
        try:
            if self.job['action']=='check':self.check()
            else:self.apply()
        except ManagedUnknown:
            # The manager may have accepted the effect. Preserve its durable
            # request and this update; a free lock is not an exit/rollback proof.
            self.save('recovery_required',reason='native_manager_operation_unknown')
        except Exception:
            if self.job.get('state') in CRITICAL and (self.folder/'backup/binary').exists():
                try:self.rollback('candidate_failed_verification')
                except Exception:self.save('recovery_required',reason='automatic_rollback_incomplete')
            else:self.save('failed',reason='update_could_not_complete')
        finally:
            gate=self.home/'updates/drain.json'
            if self.job.get('state') not in CRITICAL and gate.exists() and read(gate).get('plan_id')==self.id:gate.unlink()

def managed_job(home,identifier,request):
    root=home/'native-updates';folder=root/identifier
    job=read(folder/'plan.json');dispatch=read(folder/('worker-dispatch-'+request+'.json'))
    if (read(root/'active.json').get('id')!=identifier or job.get('id')!=identifier
        or job.get('request_id')!=request or dispatch.get('plan_id')!=identifier
        or dispatch.get('request_id')!=request or dispatch.get('phase') not in {'start_intent','accepted','unknown'}):
        raise RuntimeError('managed_worker_request_changed')
    return job

def create_worker_receipt(path,value):
    # An entered receipt is a one-shot fence, including after partial failure.
    # A duplicate launch must not replace it or replay the request's effects.
    with open(path,'x',opener=lambda p,f:os.open(p,f,0o600)) as target:
        json.dump(value,target,indent=2);target.flush();os.fsync(target.fileno())
    if os.name!='nt':
        descriptor=os.open(path.parent,os.O_RDONLY)
        try:os.fsync(descriptor)
        finally:os.close(descriptor)

def run_managed_worker(home,identifier,request):
    if str(uuid.UUID(request))!=request:raise RuntimeError('invalid_managed_worker_request')
    job=managed_job(home,identifier,request)
    if job.get('state') not in {'queued','checking','draining',*CRITICAL}:return
    worker=Worker(home,identifier)
    if not worker.managed:raise RuntimeError('managed_worker_owner_required')
    folder=worker.folder;entered=folder/('worker-entered-'+request+'.json')
    receipt={'schema':1,'plan_id':identifier,'request_id':request,'pid':os.getpid()}
    try:create_worker_receipt(entered,receipt)
    except FileExistsError:return
    if managed_job(home,identifier,request)!=job:raise RuntimeError('managed_worker_request_changed')
    worker.execute()
    # Completion records durable terminal state, never exit or outcome proof
    # inferred from a released lock. Exceptions/unknowns leave only entered.
    final=managed_job(home,identifier,request)
    if final.get('state') not in {'ready','deferred','succeeded','rolled_back','failed'}:return
    create_worker_receipt(folder/('worker-finished-'+request+'.json'),{**receipt,'state':final['state']})

def main():
    os.umask(0o077);home=Path(sys.argv[1]);identifier=str(uuid.UUID(sys.argv[2]));root=home/'native-updates'
    with locked(root/'worker.lock',True):
        if len(sys.argv)==4:
            run_managed_worker(home,identifier,sys.argv[3]);return
        if len(sys.argv)!=3:raise RuntimeError('invalid_worker_arguments')
        if read(home/'native-installation.json').get('manager_owner') is not None:
            raise RuntimeError('managed_worker_request_required')
        # A delayed child from an acknowledged interrupted request must not run it again.
        if read(root/identifier/'plan.json').get('state') not in {'queued','checking','draining',*CRITICAL}:return
        try:Worker(home,identifier).execute()
        except Exception:
            file=root/identifier/'plan.json';job=read(file);job.update(state='recovery_required' if job.get('state') in CRITICAL else 'failed',reason='installation_update_unavailable');write(file,job)
if __name__=='__main__':main()
