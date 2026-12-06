"""Stock-client import waits at the real per-index task-retention boundary."""
import argparse,json,os,subprocess,sys,tempfile
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'ha_slice1'))
from step1_probe import Engine,_TEST_ADMIN_KEY

def classify(rows):
 if [r['records'] for r in rows]!=[1000,1001]:raise ValueError('both import boundaries must be measured')
 result={}
 for r in rows:
  n=r['records']
  if r['batches']!=n or r['verified']!=n:raise ValueError('incomplete import or acknowledged-record readback')
  errors=[] if r['status']==200 else ['first task 404'] if r['status']==404 and r['wait_batch']==1 else ['client status '+str(r['status'])]
  result['import-'+str(n)]=errors
 return result

def main():
 p=argparse.ArgumentParser();p.add_argument('binary',type=Path);p.add_argument('--revision',required=True);p.add_argument('--sdk',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args()
 info=json.loads(subprocess.check_output([str(a.binary.resolve()),'build-info','--json']));assert info['profile']=='release' and info['revision']==a.revision
 a.output.mkdir(parents=True,exist_ok=True)
 with tempfile.TemporaryDirectory(prefix='flapjack-client-retention-') as tmp:
  root=Path(tmp);e=Engine(a.binary.resolve(),root/'data',{'FLAPJACK_ENV':'development','FLAPJACK_SNAPSHOT_INTERVAL':'0','AWS_EC2_METADATA_DISABLED':'true','AWS_CONFIG_FILE':os.devnull,'AWS_SHARED_CREDENTIALS_FILE':os.devnull,'AWS_ACCESS_KEY_ID':None,'AWS_SECRET_ACCESS_KEY':None,'AWS_SESSION_TOKEN':None})
  try:
   cfg=root/'config.json';cfg.write_text(json.dumps({'base':e.base,'key':_TEST_ADMIN_KEY,'sdk':str(a.sdk.resolve()),'output':str((a.output/'result.json').resolve()),'engine':info}));cfg.chmod(0o600)
   subprocess.run(['node',str(Path(__file__).with_name('client.mjs')),str(cfg)],check=True)
   result=json.loads((a.output/'result.json').read_text());result['row_failures']=classify(result['rows'])
   sys.path.insert(0,str(Path(__file__).resolve().parents[1]));from nightly_verdict import evaluate
   result['nightly_verdict']=evaluate('client_retention',result['row_failures'],Path(__file__).resolve().parents[1]/'nightly_known_red.json')
   (a.output/'result.json').write_text(json.dumps(result,indent=2)+'\n');print('IMPORT RETENTION '+json.dumps(result['nightly_verdict']),flush=True)
   return bool(result['nightly_verdict']['failures'])
  finally:e.close();(a.output/'engine.log').write_bytes(Path(e.log.name).read_bytes()[-1000000:])
if __name__=='__main__':raise SystemExit(main())
