"""Linux acceptance engine: hard cgroup limit, supervisor survives engine OOM."""
import json
from pathlib import Path
import subprocess
import shutil
import time
import uuid
from memory_samples import MemorySamples
from step1_probe import request, _TEST_ADMIN_KEY, register_engine_auth, release_engine_auth

class ContainerProcess:
    def __init__(self, engine): self.engine=engine;self.pid=0
    def poll(self):
        path=self.engine.status
        return int(path.read_text()) if path.exists() and path.read_text().strip() else None
    def signal(self, signal):
        subprocess.run(['docker','exec',self.engine.name,'sh','-c',f'kill -{signal} "$(cat /ha-run/{self.engine.pidfile.name})"'],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    def kill(self): self.signal('KILL')
    def terminate(self): self.signal('TERM')
    def wait(self, timeout=None):
        deadline=time.monotonic()+(timeout or 60)
        while self.poll() is None:
            if time.monotonic()>deadline:raise subprocess.TimeoutExpired('container engine',timeout)
            time.sleep(.1)
        return self.poll()

class CgroupWindow:
    def __init__(self,engine):self.engine=engine
    def __enter__(self):return self
    def __exit__(self,*args):self.values=self.engine.capture_memory(self.engine.phase)
    def result(self):return self.values

class ContainerEngine:
    image='flapjack-large-ha-nightly:local'
    target_volume='fj-ha-slice1c-target'
    network=None
    output=None
    memory_limit='1500m'
    cpu_limit=None
    data_volume=False
    reuse_volume=None
    live=[]
    def __init__(self,binary,folder,env,startup_timeout=3600,phase=None):
        self.binary,self.folder,self.env=binary,Path(folder),dict(env)
        self.phase=phase or ('restore' if self.folder.name=='fresh' else 'ingest')
        self.closed=False
        self.output=type(self).output
        self.name='fj-ha-slice1c-engine-'+uuid.uuid4().hex[:12]
        self.folder.parent.mkdir(parents=True,exist_ok=True)
        suffix=uuid.uuid4().hex[:8]
        self.status=self.folder.parent/('.'+suffix+'.status')
        self.pidfile=self.folder.parent/('.'+suffix+'.pid')
        logfile=Path(str(folder)+'.log');n=1
        while logfile.exists(): n+=1;logfile=Path(str(folder)+f'.{n}.log')
        self.log=logfile.open('wb')
        self.process=ContainerProcess(self)
        environment={k:v for k,v in env.items() if v is not None}
        environment['FLAPJACK_S3_ENDPOINT']='http://ha-local-store:8333'
        environment.setdefault('FLAPJACK_LOG_FORMAT','text')
        # Container bind is reachable only through the host's loopback publish.
        environment['FLAPJACK_ADMIN_KEY']=_TEST_ADMIN_KEY
        # Keep PID 1 alive after OOM/SIGKILL so memory.peak/events remain readable.
        self.volume_name=None
        data_root='/ha-run'
        if self.data_volume:
            self.volume_name=self.reuse_volume or self.name+'-data'
            if self.reuse_volume is None:
                subprocess.run(['docker','volume','create',self.volume_name],check=True,stdout=subprocess.DEVNULL)
            self.folder.mkdir(exist_ok=True)
            data_root='/ha-data'
        command=f'/ha-target/release/flapjack --bind-addr 0.0.0.0:7700 --data-dir {data_root}/{self.folder.name} > /ha-run/{logfile.name} 2>&1 & engine=$!; echo "$engine" > /ha-run/{self.pidfile.name}; wait "$engine"; echo "$?" > /ha-run/{self.status.name}; while :; do sleep 3600; done'
        arguments=['docker','run','-d','--name',self.name,'--memory='+self.memory_limit,'--memory-swap='+self.memory_limit,
            '--network',self.network,'-p','127.0.0.1::7700','-v',str(self.folder.parent)+':/ha-run',
            '-v',self.target_volume+':/ha-target:ro']
        if self.cpu_limit is not None:arguments+=['--cpus='+str(self.cpu_limit)]
        if self.volume_name:arguments+=['-v',self.volume_name+':/ha-data']
        for key,value in environment.items():arguments+=['-e',key+'='+str(value)]
        arguments += ['--entrypoint','bash',self.image,'-c',command]
        try:subprocess.run(arguments,check=True,stdout=subprocess.DEVNULL)
        except BaseException:
            if self.volume_name:subprocess.run(['docker','volume','rm',self.volume_name],check=True,stdout=subprocess.DEVNULL)
            self.log.close();raise
        self.live.append(self)
        self.memory_samples=MemorySamples(self)
        binding=subprocess.check_output(['docker','port',self.name,'7700/tcp'],text=True).strip()
        self.base='http://'+binding
        self._auth_headers=register_engine_auth(self.base)
        try:
            deadline=time.monotonic()+startup_timeout
            while time.monotonic()<deadline:
                if self.process.poll() is not None:raise RuntimeError('container engine exited: '+str(self.process.poll()))
                try:
                    if request(self.base+'/health',timeout=1)[0]==200:
                        if self.phase=='restore':self.capture_memory('restore')
                        return
                except OSError:pass
                time.sleep(.1)
            raise RuntimeError('container engine startup timeout')
        except BaseException:
            self.close();raise
    def capture_memory(self,label):
        raw=subprocess.check_output(['docker','exec',self.name,'sh','-c',
            'cat /sys/fs/cgroup/memory.peak; cat /sys/fs/cgroup/memory.events; cat /sys/fs/cgroup/memory.max; cat /sys/fs/cgroup/memory.swap.max; cat /sys/fs/cgroup/cpu.max'],text=True).splitlines()
        (self.output/(label+'-cgroup-raw.txt')).write_text('\n'.join(raw)+'\n')
        values={'phase':self.phase,'peak_memory_bytes':int(raw[0]),'memory_events':{},'method':'cgroup_v2_memory.peak at phase boundary; cumulative since container start; same engine for ingest and snapshot','exact_kernel_high_water':True,'memory_max':int(raw[-3]),'memory_swap_max':int(raw[-2]),'cpu_max':raw[-1]}
        for line in raw[1:-3]:
            key,value=line.split();values['memory_events'][key]=int(value)
        values['shapeErrors']=[]
        if self.memory_limit.endswith('m') and values['memory_max'] != int(self.memory_limit[:-1])*1024**2:
            values['shapeErrors'].append('kernel memory cap differs from the measured shape')
        if self.cpu_limit is not None:
            quota,period=values['cpu_max'].split()
            if quota=='max' or int(quota)/int(period)!=float(self.cpu_limit):
                values['shapeErrors'].append('kernel CPU cap differs from the measured shape')
        values['sampled']=self.memory_samples.summary()
        (self.output/(label+'-cgroup.json')).write_text(json.dumps(values,indent=2)+'\n')
        if values['shapeErrors']:raise RuntimeError('; '.join(values['shapeErrors']))
        return values
    def memory_window(self):return CgroupWindow(self)
    def start_snapshot_phase(self):
        self.capture_memory('ingest')
        self.phase='snapshot'
        return self
    def close(self):
        if self.closed:return
        try:
            self.memory_samples.close()
            self.capture_memory(self.phase+'-final')
        finally:
            try:
                if self.process.poll() is None:
                    self.process.terminate()
                    try:self.process.wait(20)
                    except subprocess.TimeoutExpired:self.process.kill();self.process.wait(10)
            finally:
                try:
                    subprocess.run(['docker','rm','-fv',self.name],check=True,stdout=subprocess.DEVNULL)
                    if self.volume_name and not getattr(self,'keep_volume',False):subprocess.run(['docker','volume','rm',self.volume_name],check=True,stdout=subprocess.DEVNULL)
                    self.closed=True
                finally:
                    self.log.close()
                    release_engine_auth(self.base,self._auth_headers)
                    shutil.copyfile(self.log.name,self.output/(self.phase+"-"+Path(self.log.name).name))
