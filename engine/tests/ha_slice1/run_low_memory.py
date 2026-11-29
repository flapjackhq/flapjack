#!/usr/bin/env python3
"""Local Linux cgroup acceptance: no AWS, no memory tuning, no swap."""
import argparse
import json
from pathlib import Path
import subprocess
import uuid
import large
from container_engine import ContainerEngine
from run import local_store

def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output',type=Path,required=True)
    parser.add_argument('--work-dir',type=Path,required=True)
    args=parser.parse_args()
    if args.output.resolve().is_relative_to(Path(__file__).resolve().parents[3]):raise ValueError('evidence must be outside repository')
    args.output.mkdir(parents=True,exist_ok=False);args.work_dir.mkdir(parents=True,exist_ok=True)
    network='fj-ha-slice1c-'+uuid.uuid4().hex[:12]
    subprocess.run(['docker','network','create',network],check=True,stdout=subprocess.DEVNULL)
    ContainerEngine.network=network;ContainerEngine.output=args.output
    large.Engine=ContainerEngine
    result=None
    try:
        with local_store(uuid.uuid4().hex[:16],args.output,network) as store:
            result=large.run_large(Path('/ha-target/release/flapjack'),store,args.output,1048576,1024,'cgroup',args.work_dir,tail_writes=5000,small_records=True,probe_writes=False)
            (args.output/'result.json').write_text(json.dumps(result,indent=2)+'\n')
        return 0
    finally:
        for engine in reversed(ContainerEngine.live):engine.close()
        subprocess.run(['docker','network','rm',network],check=True,stdout=subprocess.DEVNULL)

if __name__=='__main__':raise SystemExit(main())
