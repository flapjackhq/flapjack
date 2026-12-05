#!/usr/bin/env python3
"""Select one immutable hosted seed, then invoke the existing measured driver."""
import argparse
import json
import os
from pathlib import Path
import subprocess

REPOSITORY='gridl-dev/flapjack_dev'
WORKFLOW='.github/workflows/large-ha-nightly.yml'


def name(scenario,profile):
    if scenario not in ('replace','vectors'):raise ValueError('unknown seed scenario')
    if profile not in ('T','L'):raise ValueError('unknown production fixture profile')
    return 'large-ha-product-seed-v2-'+scenario+'-'+profile


def select(artifacts,producer,scenario,operation,run_id,profile):
    name(scenario,profile)
    if operation=='prepare-seed':
        if artifacts:raise ValueError('named immutable seed already exists; reuse it')
        return {}
    if operation!='gate':raise ValueError('unknown seed operation')
    if run_id:
        if not run_id.isdecimal() or int(run_id)<=0:raise ValueError('expected positive seed run ID')
        artifacts=[a for a in artifacts if a['workflow_run']['id']==int(run_id)]
    if len(artifacts)!=1:raise ValueError('expected one named seed artifact; prepare it once or select its run ID')
    artifact=artifacts[0]
    if artifact['name']!=name(scenario,profile) or artifact.get('expired') is not False:raise ValueError('seed artifact expired or misnamed')
    if (not producer or producer['id']!=artifact['workflow_run']['id'] or producer.get('path')!=WORKFLOW
            or producer.get('head_branch')!='main' or producer.get('event')!='workflow_dispatch'
            or producer.get('status')!='completed' or producer.get('conclusion')!='success'
            or producer.get('head_repository',{}).get('full_name')!=REPOSITORY):
        raise ValueError('seed must come from a successful private-main fixture run')
    return {'artifact-id':artifact['id'],'run-id':producer['id'],'producer-sha':producer['head_sha']}


def command(binary,fixture,output,scenario,operation,memory,profile):
    name(scenario,profile)
    if operation not in ('gate','prepare-seed') or memory!=3400:raise ValueError('unknown gate operation or cap')
    return ['timeout','--kill-after=30s','10800s','python3','engine/tests/large_ha_nightly/snapshot_gate.py',str(binary),
            '--scenario',scenario,'--fixture',profile,'--isolate','--captures','20','--memory-mib',str(memory),
            '--output',str(output),'--prepare-seed' if operation=='prepare-seed' else '--seed-fixture',str(fixture)]


def api(path):
    return json.loads(subprocess.check_output(['gh','api','repos/'+REPOSITORY+'/'+path]))


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action',choices=['select','run'])
    parser.add_argument('--scenario',required=True,choices=['replace','vectors'])
    parser.add_argument('--operation',choices=['prepare-seed','gate'],default='gate')
    parser.add_argument('--seed-run-id',default='')
    parser.add_argument('--memory-mib',type=int,choices=[3400],default=3400)
    parser.add_argument('--fixture-profile',required=True,choices=['T','L'])
    parser.add_argument('--binary',type=Path)
    parser.add_argument('--fixture',type=Path)
    parser.add_argument('--output',type=Path)
    args=parser.parse_args()
    if args.action=='select':
        listing=api('actions/artifacts?name='+name(args.scenario,args.fixture_profile)+'&per_page=100')
        if listing['total_count']>100:raise ValueError('incomplete seed lookup')
        artifacts=listing['artifacts']
        candidates=[a for a in artifacts if not args.seed_run_id or str(a['workflow_run']['id'])==args.seed_run_id]
        producer=api('actions/runs/'+str(candidates[0]['workflow_run']['id'])) if len(candidates)==1 and args.operation=='gate' else None
        result=select(artifacts,producer,args.scenario,args.operation,args.seed_run_id,args.fixture_profile)
        result['artifact-name']=name(args.scenario,args.fixture_profile)
        with open(os.environ['GITHUB_OUTPUT'],'a') as output:
            for key,value in result.items():output.write(key+'='+str(value)+'\n')
        print(json.dumps(result,sort_keys=True))
        return 0
    if not all((args.binary,args.fixture,args.output)):raise ValueError('gate paths required')
    return subprocess.call(command(args.binary,args.fixture,args.output,args.scenario,args.operation,args.memory_mib,args.fixture_profile))

if __name__=='__main__':raise SystemExit(main())
