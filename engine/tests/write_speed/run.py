#!/usr/bin/env python3
"""Owned release engine only; delegates wire calls to the locked official SDK."""
import argparse,json,os,shutil,subprocess,sys,tempfile
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'ha_slice1'))
from step1_probe import Engine,_TEST_ADMIN_KEY
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
from search_speed.run import product

def nightly_verdict(output, known):
 from nightly_verdict import evaluate
 result=json.loads((output/'result.json').read_text())
 if not result.get('complete') or result.get('fixture_error'):
  raise ValueError('nightly write measurement incomplete or fixture failed')
 result['nightly_verdict']=evaluate('write',result['row_failures'],known)
 (output/'result.json').write_text(json.dumps(result,indent=2)+'\n')
 print('NIGHTLY VERDICT '+json.dumps(result['nightly_verdict']),flush=True)
 return bool(result['nightly_verdict']['failures'])

def retain_engine_log(source,output,whole=False):
 with source.open('rb') as stream:
  (output/'engine-head.log').write_bytes(stream.read(2_000_000))
  if not whole:
   stream.seek(max(0,source.stat().st_size-1_000_000));(output/'engine.log').write_bytes(stream.read())
 if whole:shutil.copyfile(source,output/'engine.log')

def make_fixtures(root):
 paths={}
 for size,target in [('SMALL',8_000_000),('LARGE',64_000_000),('NIGHTLY',3_000_000_000)]:
  total=count=0;path=root/(size+'.jsonl')
  with path.open('w') as f:
   while total<target:
    row=product(count);row['gateGroup']=count%100;raw=json.dumps(row,ensure_ascii=False,separators=(',',':'));total+=len(raw.encode());f.write(raw+'\n');count+=1
  paths[size]={'path':str(path),'records':count,'json_bytes':total}
 return paths

def main():
 p=argparse.ArgumentParser();p.add_argument('binary',type=Path);p.add_argument('--expected-revision',required=True);p.add_argument('--output',type=Path,required=True);p.add_argument('--sdk-package',type=Path,required=True);p.add_argument('--known-red',type=Path);p.add_argument('--single-small',action='store_true',help='diagnose only the unchanged single-SMALL cell; not a full nightly verdict');a=p.parse_args()
 if a.single_small and a.known_red:p.error('single-SMALL diagnostics cannot issue a nightly verdict')
 sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
 binary=a.binary.resolve();info=json.loads(subprocess.check_output([str(binary),'build-info','--json']));assert info['profile']=='release' and info['revision']==a.expected_revision,info
 a.output.mkdir(parents=True,exist_ok=True)
 with tempfile.TemporaryDirectory(prefix='flapjack-write-speed-') as folder:
  root=Path(folder);paths=make_fixtures(root)
  def start():return Engine(binary,root/'data',{'FLAPJACK_ENV':'development','AWS_EC2_METADATA_DISABLED':'true','AWS_CONFIG_FILE':os.devnull,'AWS_SHARED_CREDENTIALS_FILE':os.devnull,'AWS_ACCESS_KEY_ID':None,'AWS_SECRET_ACCESS_KEY':None,'AWS_SESSION_TOKEN':None})
  engine=start()
  try:
   cfg=root/'config.json';cfg.write_text(json.dumps({'base':engine.base,'key':_TEST_ADMIN_KEY,'sdk':str(a.sdk_package.resolve()),'fixtures':paths,'output':str(a.output.resolve()),'engine':info,'only_single_small':a.single_small}));cfg.chmod(0o600)
   code=subprocess.call(['node',str(Path(__file__).with_name('client.mjs')),str(cfg)])
   return nightly_verdict(a.output,a.known_red) if a.known_red and code in (0,1) else code
  finally:
   engine.close();retain_engine_log(Path(engine.log.name),a.output,whole=a.single_small)
if __name__=='__main__':raise SystemExit(main())
