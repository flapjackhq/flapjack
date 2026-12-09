"""Bounded snapshot gate on disposable native Linux storage; no AWS calls."""
import argparse, contextlib, concurrent.futures, datetime, gzip, hashlib, ipaddress, json, math, os, shutil, statistics, subprocess, sys, tempfile, time, uuid
from pathlib import Path
H=Path(__file__).resolve().parent;ROOT=H.parents[2]
sys.path.insert(0,str(ROOT/'engine/tests/ha_slice1'))
from run import local_store, binary_info
from step1_probe import Engine, api, request
from capped_engine import ContainerEngine
from hosts import three_hosts
from seed_fixture import retain_seed, restore_seed
from memory_samples import summarize_window
from phase_timing import PhaseTimings
P=argparse.ArgumentParser();P.add_argument('binary',type=Path);P.add_argument('--output',type=Path,required=True);P.add_argument('--smoke',action='store_true');P.add_argument('--native-smoke',action='store_true');P.add_argument('--captures',type=int,default=20);P.add_argument('--follower-control-seconds',type=int,default=0);P.add_argument('--restored-binary',type=Path);P.add_argument('--memory-mib',type=int,choices=[1500,3400],default=3400);P.add_argument('--isolate',action='store_true');P.add_argument('--scenario',choices=['vectors','replace'],required=True);P.add_argument('--fixture',choices=['T','L'],default='T');F=P.add_mutually_exclusive_group();F.add_argument('--prepare-seed',type=Path);F.add_argument('--seed-fixture',type=Path);A=P.parse_args()
if not (A.smoke or A.prepare_seed or A.seed_fixture):raise ValueError('select the fixed --seed-fixture for every measured run')
if A.prepare_seed and (A.smoke or A.follower_control_seconds or A.restored_binary):raise ValueError('product seed preparation is a separate full-size fixture build')
if A.prepare_seed and A.prepare_seed.exists():raise ValueError('fixed seed already exists; use --seed-fixture')
if A.prepare_seed and A.prepare_seed.resolve().is_relative_to(A.output.resolve()):raise ValueError('retain the fixed seed outside the evidence output')
if A.native_smoke and not A.smoke:raise ValueError('uncapped host process is smoke-only')
if A.restored_binary and not A.follower_control_seconds:raise ValueError('--restored-binary requires the non-qualifying --follower-control-seconds diagnostic')
A.output.mkdir(exist_ok=False,parents=True)
timings=PhaseTimings(A.output/'phase-timings.jsonl')
@timings.track
def artifact_identity(binary):
 binary=binary.resolve()
 if A.native_smoke:info=binary_info(binary,require_release=True)
 else:
  if binary.name!='flapjack' or binary.parent.name!='release':raise ValueError('Docker artifact must resolve to release/flapjack, the executable mounted and launched')
  info=json.loads(subprocess.check_output(['docker','run','--rm','--network','none','-v',str(binary.parents[1])+':/ha-target:ro','--entrypoint','/ha-target/release/flapjack',ContainerEngine.image,'build-info','--json'],text=True))
  if info['profile']!='release':raise ValueError('gate requires a release artifact')
 with binary.open('rb') as artifact:digest=hashlib.file_digest(artifact,'sha256').hexdigest() if hasattr(hashlib,'file_digest') else hashlib.sha256(artifact.read()).hexdigest()
 return {'source':info,'artifactSha256':digest}
primary_artifact=artifact_identity(A.binary)
restored_artifact=artifact_identity(A.restored_binary) if A.restored_binary else primary_artifact
result={'scenario':A.scenario,'fixture':A.fixture,'smoke':A.smoke,'qualification':not(A.smoke or A.follower_control_seconds or A.prepare_seed or A.memory_mib!=3400),'capturesPerRolePerShape':A.captures,**primary_artifact,'memoryCapMiB':None if A.native_smoke else A.memory_mib,'cpuLimit':None if A.native_smoke else 2,'storage':'host smoke only' if A.native_smoke else 'native Docker ext4; local disk-backed SeaweedFS','phases':[],'takeovers':[],'failures':[],'phaseTimingsFile':'phase-timings.jsonl'}
if A.restored_binary:result['restoredArtifact']=restored_artifact

engines=[];processes=[];safety=False
network='snapshot-gate-'+uuid.uuid4().hex[:12]
work=Path(tempfile.mkdtemp(prefix='snapshot-gate-',dir=ROOT/'engine/target'))
result.update(fixtureNetwork=network,fixtureRunDirectory=str(work))
def save(): (A.output/'result.json').write_text(json.dumps(result,indent=2)+'\n')
def state(e):return api(e.base,'/internal/ha/status?tenant_id=docs')
def until(predicate,seconds,label):
 with timings.phase(label):
  end=time.monotonic()+seconds
  while not predicate():
   if any(e.process.poll() is not None for e in engines if not getattr(e,'closed',False)):raise RuntimeError('engine exited during '+label)
   if time.monotonic()>=end:raise TimeoutError(label)
   time.sleep(.05)
def published(e,task):until(lambda:api(e.base,f'/1/indexes/docs/task/{task}')['status']=='published',180,'task publication')
@timings.track
def sdk(mode,e,label,**extra):
 folder=work/label;folder.mkdir();out=A.output/label;out.mkdir()
 front=contexts.enter_context(three_hosts(e.base,folder))
 cfg={'mode':mode,'fixture':A.fixture,'hosts':front,'workers':1,'records':records,'vectors':A.scenario=='vectors','result':str(out/'sdk.json'),'stop':str(folder/'stop'),**extra}
 if hasattr(e,'name'):cfg.update(container=e.name,containerIndexDir='/ha-data/'+e.folder.name+'/docs')
 path=folder/'config.json';path.write_text(json.dumps(cfg));log=(out/'sdk.log').open('w')
 p=subprocess.Popen(['node',str(H/'gate_client.mjs'),str(path)],stdin=subprocess.DEVNULL,stdout=log,stderr=subprocess.STDOUT);processes.append((p,log,cfg))
 return p,cfg,out
@timings.track
def finish(job,seconds=180):
 p,cfg,out=job
 p.wait(timeout=seconds)
 if p.returncode:raise RuntimeError('SDK '+out.name+' exited '+str(p.returncode))
 return json.loads((out/'sdk.json').read_text())
@timings.track
def end_traffic(job):
 Path(job[1]['stop']).touch();return finish(job)
def peak(e,label):
 if not A.native_smoke:return e.capture_memory(label)
 return {'uncappedSmoke':True}
@timings.track
def close(e):
 if getattr(e,'closed',False):return
 if A.native_smoke:e.close();e.closed=True
 else:
  try:result.setdefault('engineMemory',[]).append({'label':e.folder.name,'kernel':peak(e,e.phase+'-final')})
  finally:e.close()
def production_defaults(e):
 keys=('FLAPJACK_MAX_RECORD_BYTES','FLAPJACK_WRITE_QUEUE_MIN_MERGE_SEGMENTS','FLAPJACK_WRITE_QUEUE_MAX_DOCS_BEFORE_MERGE','FLAPJACK_MEMORY_LIMIT_MB')
 if any(e.env.get(key) is not None for key in keys):raise ValueError('product fixture requires default record/merge controls and cgroup memory detection')
 if not A.native_smoke:
  check='for key in '+ ' '.join(keys)+'; do if printenv "$key" >/dev/null; then exit 1; fi; done'
  if subprocess.run(['docker','exec',e.name,'sh','-c',check],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL).returncode:raise ValueError('container overrides product defaults')
 return {'recordLimitOverride':False,'mergeOverride':False}
@timings.track
def start(label,rate_writer=None):
 binary=(A.restored_binary if label!='primary' and A.restored_binary else A.binary).resolve()
 out=A.output/label;out.mkdir();folder=work/label
 def construct(configuration,reuse=None):
  if A.native_smoke:
   e=Engine(binary,folder,configuration,startup_timeout=1800);e.folder=folder;e.closed=False
  else:
   K=ContainerEngine;K.target_volume=str(binary.parents[1]);K.network=network;K.output=out;K.memory_limit=str(A.memory_mib)+'m';K.cpu_limit=2;K.data_volume=True;K.reuse_volume=reuse
   try:e=K(binary,folder,configuration,startup_timeout=1800);e.output=out
   finally:K.reuse_volume=None
  engines.append(e);e.production_defaults=production_defaults(e);return e
 configuration=env
 e=construct(configuration)
 code,raw,_=request(e.base+'/internal/ha/indexes','POST',{'tenant_id':'docs','identity':identity,'bucket':bucket,'region':store.region,'prefix':prefix,'snapshots':label=='primary' and not (A.follower_control_seconds or A.prepare_seed)})
 if code!=202:raise RuntimeError('registration '+str(code)+raw.decode()[:200])
 began=time.monotonic();registration={'label':label,'seconds':None,'lastState':None,'progress':[],'startedUtc':datetime.datetime.now(datetime.timezone.utc).isoformat()};result.setdefault('registrations',[]).append(registration)
 def registered():
  current=state(e);registration['lastState']=current
  ready=current['state']=='following' and current['end_confirmed_at_ms'] is not None
  elapsed=time.monotonic()-began
  if current.get('source_seq',0)>0:
   if 'firstNonzeroSourceSeconds' not in registration:
    registration['firstNonzeroSourceSeconds']=elapsed;registration['sourceAtFirstNonzero']=current['source_seq']
   progress=registration['progress']
   if not progress or elapsed-progress[-1]['elapsedSeconds']>=1 or ready:
    position={'utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'elapsedSeconds':elapsed,'followerSourceSeq':current['source_seq'],'writerSourceSeq':None}
    if rate_writer is not None:
     try:
      # A diagnostic read must not hold up the registration predicate or alter
      # the official client's transport settings.
      status,raw,_=request(rate_writer.base+'/internal/ha/status?tenant_id=docs',timeout=.25)
      if status!=200:raise ValueError('writer observation refused')
      position['writerSourceSeq']=json.loads(raw)['source_seq']
     except (OSError,KeyError,ValueError) as error:position['writerStatusError']=type(error).__name__
    progress.append(position)
  return ready
 try:until(registered,1800,'registration')
 finally:registration['seconds']=time.monotonic()-began;registration['endedUtc']=datetime.datetime.now(datetime.timezone.utc).isoformat();save()
 if label=='primary' and A.scenario=='vectors' and not A.seed_fixture:
  # Same offline configured-index fixture as replace_vector_cases.vector_setup:
  # HA embedder configuration is intentionally refused over HTTP. No records
  # exist yet; retain this owned local volume across the fixture restart.
  promote(e,1);volume=getattr(e,'volume_name',None);e.keep_volume=True;close(e)
  patch="import json,pathlib,sys;p=pathlib.Path(sys.argv[1]);v=json.loads(p.read_text()) if p.exists() else {};v['embedders']={'default':{'source':'userProvided','dimensions':3}};p.write_text(json.dumps(v))"
  if A.native_smoke:
   subprocess.run(['python3','-c',patch,str(folder/'docs/settings.json')],check=True)
  else:
   subprocess.run(['docker','run','--rm','--network','none','-v',volume+':/ha-data','--entrypoint','python3',ContainerEngine.image,'-c',patch,'/ha-data/'+label+'/docs/settings.json'],check=True)
  e=construct(configuration,volume)
  until(lambda:state(e)['state'] in ('writer','following') and state(e)['end_confirmed_at_ms'] is not None,1800,'configured fixture restart')
 return e
@timings.track
def promote(e,number):
 began=time.monotonic();deadline=began+120
 while True:
  code,raw,_=request(e.base+'/internal/ha/promote','POST',{'tenant_id':'docs','promotion_number':number})
  if code==200 and json.loads(raw).get('role')=='writer':return (time.monotonic()-began)*1000
  if code==200 and state(e)['writable']:return (time.monotonic()-began)*1000
  if code!=503 or time.monotonic()>=deadline:raise RuntimeError('promotion '+str(code)+raw.decode()[:300])
  time.sleep(.05)
@timings.track
def snapshot(e):
 began=time.monotonic();code,raw,_=request(e.base+'/1/indexes/docs/snapshot','POST',{},timeout=1800)
 return {'status':code,'elapsedMs':(time.monotonic()-began)*1000,'body':json.loads(raw)}
@timings.track
def stable_follower(writer,label):
 f=start(label,rate_writer=writer);target=state(writer)['source_seq'];until(lambda:state(f)['source_seq']>=target,1800,'follower catchup');return f
def record_registration_rates():
 def instant(value):return datetime.datetime.fromisoformat(value.replace('Z','+00:00'))
 for registration in result.get('registrations',[]):
  # Native source sequence counts canonical operations, unlike coalesced replay
  # WriteOps or S3 objects. Only compare post-restore samples in the same window.
  progress=[row for row in registration['progress'] if row['writerSourceSeq'] is not None]
  if len(progress)<2:
   registration['rateMeasurement']='no timed source-position interval';continue
  first,last=progress[0],progress[-1];seconds=last['elapsedSeconds']-first['elapsedSeconds']
  if seconds<=0:continue
  began,ended=instant(first['utc']),instant(last['utc'])
  try:
   acks=[]
   for _process,_log,cfg in processes:
    if cfg['mode']!='overwrite':continue
    data=json.loads(Path(cfg['result']).read_text())
    acks.extend(ack for ack in data['acks'] if began<=instant(ack['completedUtc'])<=ended)
   follower=last['followerSourceSeq']-first['followerSourceSeq'];writer=last['writerSourceSeq']-first['writerSourceSeq']
   if follower<0 or writer<0:raise ValueError('source sequence regressed')
   registration.update(rateWindowSeconds=seconds,rateWindowStartedUtc=first['utc'],rateWindowEndedUtc=last['utc'],followerSourceOperations=follower,followerSourceOperationsPerSecond=follower/seconds,writerSourceOperationsPerSecond=writer/seconds,writerBatchesAcknowledged=len(acks),writerBatchesPerSecond=len(acks)/seconds,writerAcknowledgedOperationsPerSecond=sum(ack['count'] for ack in acks)/seconds)
   # The controlled workload saves32records/request. Do not label a metadata
   # operation or a differently sized request as an original client batch.
   sizes={ack['count'] for ack in acks}
   if sizes=={32} and follower%32==0 and writer%32==0:
    registration['followerBatchesPerSecond']=follower/32/seconds;registration['followerRateUnit']='32-record batch equivalents'
  except (OSError,ValueError,KeyError) as error:registration['rateMeasurementError']=type(error).__name__
def summarize(data):
 times=sorted(row['elapsedMs'] for row in data['acks']);return {'calls':len(times),'p50Ms':statistics.median(times) if times else None,'p99Ms':times[max(0,math.ceil(.99*len(times))-1)] if times else None,'maxMs':max(times) if times else None,'failedCalls':len(data['errors']),'timeoutFrames':sum(bool(row.get('isTimedOut')) for row in data['frames']),'http500s':sum(row.get('status')==500 for row in data['errors']+data['frames']),'memoryPressureRefusals':sum(row.get('status')==503 and 'memory_pressure' in row.get('responseContent','') for row in data['frames'])}
@timings.track
def disk_shape(e):
 # Reuse the coherent published-generation selector; an old .del file with
 # the same segment ID must not inflate the hard seed's active byte count.
 code="import json,pathlib,sys;namespace={'__name__':'gate_active_bytes'};exec("+repr((H/'active_bytes.py').read_text())+",namespace);p=pathlib.Path(sys.argv[1])\nfor _ in range(32):\n before=(p/'meta.json').read_bytes();size=namespace['active_bytes'](p)\n if (p/'meta.json').read_bytes()==before:\n  print(json.dumps({'segments':len(json.loads(before)['segments']),'selectedBytes':size,'committedSeq':(p/'committed_seq').read_text().strip()if(p/'committed_seq').exists()else'0','docstoreBlockBytes':json.loads(before).get('index_settings',{}).get('docstore_blocksize')}));break\nelse:raise RuntimeError('Tantivy metadata kept changing during shape observation')"
 args=['python3','-c',code,str(e.folder/'docs')]if A.native_smoke else['docker','exec',e.name,'python3','-c',code,'/ha-data/'+e.folder.name+'/docs']
 return json.loads(subprocess.check_output(args,text=True))
@timings.track
def vector_inventory(e):
 code="import json,pathlib,sys;p=pathlib.Path(sys.argv[1]);v=json.loads((p/'id_map.json').read_text());print(json.dumps({'dimensions':v['dimensions'],'mapped':len(v['id_map']['doc_to_key']),'indexBytes':(p/'index.usearch').stat().st_size}))"
 if A.native_smoke:args=['python3','-c',code,str(e.folder/'docs/vectors')]
 else:args=['docker','exec',e.name,'python3','-c',code,'/ha-data/'+e.folder.name+'/docs/vectors']
 value=json.loads(subprocess.check_output(args,text=True))
 if value['dimensions']!=3 or value['mapped']!=records or value['indexBytes']==0:raise AssertionError('vector fixture did not index every configured manual vector')
 return value

@timings.track
def verify(e,label,ids):
 data=finish(sdk('verify',e,label,expectedIDs=sorted(ids)),1800)
 if data['wrong']:
  global safety;safety=True;result['safetyStop']={'condition':'acknowledged write lost','copy':label,'firstIDs':data['wrong'][:20]};save();print('SAFETY STOP acknowledged write lost; fixtures preserved',flush=True)
  while True:time.sleep(60)
 if data['checked']!=len(ids) or data['recordCount']!=len(ids):raise AssertionError('record verification count differs from expected IDs')
 return {'checked':data['checked'],'recordCount':data['recordCount'],'wrong':len(data['wrong'])}
@timings.track
def readback(e,ids):
 if A.native_smoke:return verify(e,'verify-follower',ids)
 before=e.memory_samples.sample()
 try:return verify(e,'verify-follower',ids)
 finally:
  try:
   after=e.memory_samples.sample()
   rows=[json.loads(line) for line in (Path(e.output)/'memory-samples.jsonl').read_text().splitlines()]
   stamp=lambda value:datetime.datetime.fromisoformat(value.replace('Z','+00:00'))
   rows=[row for row in rows if stamp(before['utc'])<=stamp(row['utc'])<=stamp(after['utc'])]
   result['readBack']={'engine':e.folder.name,'docstoreBlockBytes':disk_shape(e)['docstoreBlockBytes'],**summarize_window([before,*rows,after])}
   if result['readBack']['mergesObserved']:result['failures'].append('read-back check had concurrent merge work')
  except Exception as error:
   result['readBack']={'measurementError':type(error).__name__};result['failures'].append('read-back memory measurement missing')
  save()
records=64 if A.smoke else (16448 if A.follower_control_seconds else 0)
try:
 with timings.phase('fixture network startup'):
  # Default Docker address pools are occupied by unrelated worktrees. Use a
  # small explicitly selected non-overlapping fixture subnet; never prune theirs.
  names=subprocess.check_output(['docker','network','ls','-q'],text=True).split()
  inventory=json.loads(subprocess.check_output(['docker','network','inspect',*names],text=True))
  used=[ipaddress.ip_network(c['Subnet']) for n in inventory for c in (n.get('IPAM',{}).get('Config') or []) if c.get('Subnet')]
  subnet=next(ipaddress.ip_network('10.254.'+str(octet)+'.0/28') for octet in range(240,255) if not any(n.version==4 and n.overlaps(ipaddress.ip_network('10.254.'+str(octet)+'.0/28')) for n in used))
  subprocess.run(['docker','network','create','--subnet',str(subnet),network],check=True,stdout=subprocess.DEVNULL)
 with timings.exit_stack() as contexts:
  with timings.phase('local object store startup'):
   store=contexts.enter_context(local_store(network,network=network))
  fixture_metadata=None
  if A.seed_fixture:
   with timings.phase('restore immutable seed'):
    fixture_metadata,fixture_sha=restore_seed(A.seed_fixture,store,A.scenario,A.fixture);result['seedFixture']={'fixtureSha256':fixture_sha,**fixture_metadata}
  bucket,prefix=store.case('gate');identity=fixture_metadata['identity'] if fixture_metadata else 'gate-'+uuid.uuid4().hex
  promotion_offset=fixture_metadata['promotionNumber'] if fixture_metadata else 0
  env={**store.env(),'FLAPJACK_S3_BUCKET':bucket,'FLAPJACK_S3_REGION':store.region,'FLAPJACK_HA_S3_LOG':'1','FLAPJACK_HA_PIPELINE':os.environ.get('FLAPJACK_HA_PIPELINE','0'),'FLAPJACK_HA_S3_PREFIX':prefix,'FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS':'1800000','FLAPJACK_ENV':'development','RUST_LOG':'warn,flapjack::index::ha_log::snapshot_capture=info','FLAPJACK_LOG_FORMAT':'json'}
  result['pipelineEnabled']=env['FLAPJACK_HA_PIPELINE']=='1'
  if A.native_smoke:
   (work/'archive-gate.release').touch();env['FLAPJACK_HA_TEST_SNAPSHOT_ARCHIVE_GATE']=str(work/'archive-gate')
  writer=start('primary');promote(writer,1+promotion_offset)
  if fixture_metadata:
   records=fixture_metadata['records'];ids=set(fixture_metadata['expectedIDs']);result['seed']=fixture_metadata['seed'];result['seedDiskShape']=fixture_metadata['diskShape'];result['restoredSeedDiskShape']=disk_shape(writer);save()
  else:
   configured=finish(sdk('configure',writer,'configure'));result['configuredSettings']=configured['settings']
   seed=finish(sdk('seed',writer,'seed',targetBytes=0 if A.smoke or A.follower_control_seconds else 3*1024**3),7200);records=seed['records'];result['seed']=summarize(seed);result['seed'].update(records=records,activeBytes=seed['activeBytes'],seedingSeconds=seed['seedingSeconds'],recordJsonBytes=seed['recordJsonBytes']);result['seedDiskShape']=disk_shape(writer);save()
   ids={i for row in seed['acks'] for i in range(row['start'],row['start']+row['count'])}
  if A.scenario=='vectors':result['seedVectors']=vector_inventory(writer)
  first=snapshot(writer);result['initialAttempts']=[first];initial_deadline=time.monotonic()+1800
  while first['status'] in (409,503) and time.monotonic()<initial_deadline:
   time.sleep(.1);first=snapshot(writer);result['initialAttempts'].append(first)
  result['initialSnapshot']=first
  if first['status']!=200:raise RuntimeError('initial snapshot failed')
  if A.prepare_seed:
   if result['seed']['failedCalls']:raise RuntimeError('cannot retain a seed with failed writes')
   result['seedVerified']=verify(writer,'verify-seed',ids)
   metadata={'scenario':A.scenario,'fixture':A.fixture,'productionDefaults':writer.production_defaults,'recordJsonBytes':seed['recordJsonBytes'],'settings':result['configuredSettings'],'records':records,'expectedIDs':sorted(ids),'identity':identity,'promotionNumber':state(writer)['promotion_number'],'seed':result['seed'],'diskShape':result['seedDiskShape'],'snapshotSourceSeq':first['body']['source_seq'],'snapshotKey':prefix+'/'+first['body']['key'],'source':primary_artifact}
   close(writer)
   result['seedFixture']=retain_seed(A.prepare_seed,store,metadata);result['pass']=True;save()
  else:
   follower=stable_follower(writer,'first-follower')
   # Five quiet takeovers on the same populated logical index. A fenced old
   # writer is rebuilt in a fresh local volume, as today's native lifecycle requires.
   for number in range(2,7):
    elapsed=promote(follower,number+promotion_offset);result['takeovers'].append(elapsed);old=writer;writer=follower;close(old);follower=stable_follower(writer,'normal-follower-'+str(number));save()
   if A.scenario=='replace':
    code,raw,_=request(writer.base+'/internal/ha/replace','POST',{'tenant_id':'docs','id':'0123456789abcdef0123456789abcdef','part':0,'records':[{'objectID':'pending-replace','marker':'not visible until commit'}]})
    if code!=200:raise RuntimeError('replace part '+str(code)+raw.decode()[:300])
    if 'taskID' in json.loads(raw):published(writer,json.loads(raw)['taskID'])
   if A.follower_control_seconds:
    # Isolate the reported restore/follow OOM from snapshot scheduling. Both
    # builds use the same 3 GiB seed, restored writer and following replica.
    result['restoredDiskShape']={'writer':disk_shape(writer),'follower':disk_shape(follower)}
    result['control']={'seconds':A.follower_control_seconds,'snapshotsDuringTraffic':False,'writersAlive':1,'followersAlive':1}
    job=sdk('overwrite',writer,'follower-control',workers=1)
    began=time.monotonic()
    try:until(lambda:time.monotonic()-began>=A.follower_control_seconds,A.follower_control_seconds+180,'restored follower traffic')
    finally:
     Path(job[1]['stop']).touch()
     try:
      job[0].wait(120)
      traffic=json.loads((job[2]/'sdk.json').read_text());result['control']['writes']=summarize(traffic)
      ids.update(i for row in traffic['acks']for i in range(row['start'],row['start']+row['count']))
     except Exception as error:result['control']['sdkError']=str(error)
     result['control']['elapsedMs']=(time.monotonic()-began)*1000;save()
    target=state(writer)['source_seq'];until(lambda:state(follower)['source_seq']>=target,1800,'control follower catchup')
    result['copies']={'writer':verify(writer,'verify-writer',ids),'follower':readback(follower,ids)}
    result['pass']=True;save()
   else:
    for workers in (1,8):
     with timings.phase('snapshot workload',workers=workers):
      if A.isolate:close(follower)
      baseline_job=sdk('overwrite',writer,'baseline-'+str(workers),workers=workers)
      baseline_start=time.monotonic();until(lambda:time.monotonic()-baseline_start>= (1 if A.smoke else 60),180,'baseline')
      base=end_traffic(baseline_job);baseline=summarize(base)
      if baseline['failedCalls'] or baseline['timeoutFrames']:result['failures'].append('baseline failure or timeout workers='+str(workers))
      active=sdk('overwrite',writer,'snapshots-'+str(workers),workers=workers)
      phase={'workers':workers,'baseline':baseline,'captures':[]};result['phases'].append(phase)
      try:
       for role in ('writer','follower'):
        if role=='follower' and A.isolate:follower=stable_follower(writer,'measured-follower-'+str(workers))
        e=writer if role=='writer' else follower
        completed=0;attempts=0;busy=0;role_started=time.monotonic()
        while completed<A.captures:
         shot=snapshot(e);shot['role']=role;phase['captures'].append(shot);attempts+=shot['status']!=409;busy+=shot['status']==409;completed+=shot['status']==200;save()
         print(json.dumps({'workers':workers,'role':role,'completed':completed,'attempts':attempts,'status':shot['status']}),flush=True)
         if shot['status'] not in (200,409,503) or attempts>A.captures*2 or time.monotonic()-role_started>7200:raise RuntimeError('snapshot gate could not complete')
         if shot['status']!=200:time.sleep(.1)
      finally:
       traffic=end_traffic(active);phase['writes']=summarize(traffic)
       for data in (base,traffic):ids.update(i for row in data['acks'] for i in range(row['start'],row['start']+row['count']))
      good=[shot['body'] for shot in phase['captures'] if shot['status']==200]
      phase['holdMedianMs']=statistics.median(s['write_quiesce_ms'] for s in good);phase['holdWorstMs']=max(s['write_quiesce_ms'] for s in good)
      phase['giveUpsByRole']={role:sum(s['status']==503 for s in phase['captures'] if s['role']==role)/max(1,sum(s['status']!=409 for s in phase['captures'] if s['role']==role)) for role in ('writer','follower')}
      phase['busyRetries']=sum(s['status']==409 for s in phase['captures'])
      phase['giveUpFraction']=max(phase['giveUpsByRole'].values())
      if phase['writes']['failedCalls'] or phase['writes']['timeoutFrames']:result['failures'].append('failed write or timeout with workers='+str(workers))
      if phase['writes']['maxMs']>baseline['maxMs']+2000:result['failures'].append('write exceeds baseline worst+2000ms with workers='+str(workers))
      if phase['giveUpFraction']>.1:result['failures'].append('more than one in ten captures gave up')
      if phase['holdWorstMs']>2000:result['failures'].append('snapshot hold exceeded2000ms')
      save()
    # Compare the same caught-up state as the five normal takeover controls.
    with timings.phase('final takeover catchup'):
     target=state(writer)['source_seq'];until(lambda:state(follower)['source_seq']>=target,1800,'untimed takeover catchup')
    # Time a genuine promotion while this follower's owned snapshot is active.
    with timings.phase('mid-snapshot takeover'):
     with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
      if A.native_smoke:
       (work/'archive-gate.release').unlink(missing_ok=True);(work/'archive-gate.reached').unlink(missing_ok=True)
      pending=pool.submit(snapshot,follower)
      # Linux data is read through the container, not the empty host bind folder.
      def staged():
       if A.native_smoke:return bool(list(follower.folder.glob('.tmp-ha-export-tree-*')))
       return subprocess.run(['docker','exec',follower.name,'sh','-c','test -n "$(ls -d /ha-data/'+follower.folder.name+'/.tmp-ha-export-tree-* 2>/dev/null)"'],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL).returncode==0
      try:
       until(staged,30,'follower snapshot stage')
       if pending.done():raise RuntimeError('follower snapshot ended before measured takeover')
       elapsed=promote(follower,7+promotion_offset)
      finally:
       if A.native_smoke:(work/'archive-gate.release').touch()
      result['midSnapshotTakeoverMs']=elapsed;result['midSnapshotResponse']=pending.result(timeout=1800)
    if elapsed>statistics.median(result['takeovers'])+2000:result['failures'].append('mid-snapshot takeover exceeds median normal+2000ms')
    close(writer);writer=follower;follower=stable_follower(writer,'final-follower')
    result['copies']={'writer':verify(writer,'verify-writer',ids),'follower':readback(follower,ids)}
    result['memory']={'writer':peak(writer,'gate-writer'),'follower':peak(follower,'gate-follower')}
    if A.scenario=='vectors':result['finalVectors']={'writer':vector_inventory(writer),'follower':vector_inventory(follower)}
    if result['seed']['failedCalls'] or (not A.seed_fixture and result['seed']['timeoutFrames']):result['failures'].append('seed failure or timeout')
    result['pass']=not result['failures'];save()
except BaseException as error:
 result['error']=str(error);result['pass']=False;save();raise
finally:
 if safety:
  print('SAFETY STOP: retained own resources; see result.json',flush=True)
  while True:time.sleep(60)
 with timings.phase('cleanup'):
  for p,log,cfg in processes:
   if p.poll() is None:
    Path(cfg['stop']).touch()
    try:p.wait(120)
    except subprocess.TimeoutExpired:p.terminate();p.wait(15)
   log.close()
  for e in reversed(engines):
   try:close(e)
   except Exception as error:result.setdefault('cleanupErrors',[]).append(str(error))
  cleaned=subprocess.run(['docker','network','rm',network],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
  if cleaned.returncode:result.setdefault('cleanupErrors',[]).append('owned fixture network cleanup failed')
  if result.get('registrations'):record_registration_rates()
  if any(not getattr(e,'closed',False)for e in engines) or cleaned.returncode:result['cleanupPreservedWork']=str(work)
  else:shutil.rmtree(work)
  if result.get('engineMemory'):
   result['peakEngineBytes']=max(row['kernel']['peak_memory_bytes'] for row in result['engineMemory'])
   result['oomKills']=sum(row['kernel']['memory_events'].get('oom_kill',0) for row in result['engineMemory'])
   result['anonymousPeaksByEngine']={row['label']:row['kernel'].get('sampled',{}) for row in result['engineMemory']}
   if any(not row['kernel'].get('sampled',{}).get('samples') for row in result['engineMemory']):result['failures'].append('anonymous memory sampling missing')
   if result['oomKills']:result['pass']=False;result['failures'].append('engine OOM kill')
  save()

# Hosted steps must honor the measured verdict, including cleanup failures.
if result.get('pass') is not True or result.get('failures') or result.get('cleanupErrors'):
 raise SystemExit(1)
