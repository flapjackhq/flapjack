#!/usr/bin/env python3
"""One measured nightly line; unavailable inputs remain explicitly unmeasured."""
import argparse
from datetime import datetime,timezone
import json,math,os,re
from pathlib import Path

def finite(value):
 if type(value) not in (int,float) or not math.isfinite(value) or value<0:raise ValueError('invalid timing')
 return value

def collect(search_path,write_path,commit):
 result={'schema_version':1,'date':datetime.now(timezone.utc).date().isoformat(),'engine_commit':commit or None,'engine_version':None,'search':{'red':None,'total':None},'write':{'red':None,'total':None},'slowest_3gb_search_p95_ms':None,'longest_write_delay_s':None,'write_delay_definition':'maximum observed 1 Hz operation successful-answer gap, steady refusal duration and scheduled-start lateness; open refusals are lower bounds, not inferred lock durations','errors':[]}
 if not commit:
  result.update(complete=False);result['errors'].append('engine build unavailable');return result
 identity=None
 for kind,path in [('search',search_path),('write',write_path)]:
  try:
   data=json.loads(Path(path).read_text());engine=data['engine']
   if engine['revision']!=commit or engine.get('profile')!='release':raise ValueError('selected release identity differs')
   this=(engine['revision'],engine['version'],engine['workspaceDigest'],engine.get('features',[]))
   if identity is not None and this!=identity:raise ValueError('search and write builds differ')
   if kind=='search':
    rows=data['row_failures']
    expected={name+'@'+{'LARGE':'64MB','NIGHTLY':'3GB'}[size] for name,sizes in data['table'].items() for size in sizes if size!='SMALL'}
    if not rows or set(rows)!=expected:raise ValueError('unowned or missing search row')
    timings=[];unmeasured=set()
    for name,sizes in data['table'].items():
     for size,cell in sizes.items():
      if cell.get('measured') is False:
       if not data.get('measurement_error') or not 0<=cell['samples']<30 or cell['wall_p95_ms'] is not None:raise ValueError('invalid terminal search measurement')
       for after,before in [('LARGE','SMALL'),('NIGHTLY','LARGE')]:
        if after in sizes and size in (before,after):unmeasured.add(name+'@'+{'LARGE':'64MB','NIGHTLY':'3GB'}[after])
      elif size=='NIGHTLY':timings.append(finite(cell['wall_p95_ms']))
    for row in unmeasured:
     if not any(error.startswith('unmeasured:') for error in rows[row]):raise ValueError('unmeasured search row must be red')
    timing=None if any(sizes['NIGHTLY'].get('measured') is False for sizes in data['table'].values()) else max(timings)
   else:
    if not data.get('complete') or data.get('fixture_error'):raise ValueError('write measurement incomplete')
    rows=data['row_failures']
    if not rows or len(rows)!=len(data['rows']):raise ValueError('write row count differs')
    gaps=[finite(row['availability']['write']['longest_success_gap_ms'])/1000 for row in data['rows'] if 'availability' in row]
    if not gaps:raise ValueError('write availability not measured')
    delays=[finite(row.get(key,0))/1000 for row in data['rows'] for key in ['longest_refusal_ms','longest_late_ms']]
    timing=max(gaps+delays)
   if not all(isinstance(errors,list) and all(isinstance(e,str) for e in errors) for errors in rows.values()):raise ValueError('invalid row failures')
   identity=this;result['engine_version']=engine['version'];result[kind]={'red':sum(bool(errors) for errors in rows.values()),'total':len(rows)}
   if kind=='search' and unmeasured:result[kind]['unmeasured']=len(unmeasured)
   result['slowest_3gb_search_p95_ms' if kind=='search' else 'longest_write_delay_s']=timing
  except (OSError,ValueError,KeyError,TypeError) as error:result['errors'].append(kind+': '+str(error))
 result['complete']=not result['errors']
 return result

def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('--search',type=Path,required=True);p.add_argument('--write',type=Path,required=True);p.add_argument('--engine-commit',required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args()
 if a.engine_commit and not re.fullmatch('[0-9a-f]{40}',a.engine_commit):p.error('expected full engine commit')
 result=collect(a.search,a.write,a.engine_commit);line=json.dumps(result,separators=(',',':'))+'\n';a.output.parent.mkdir(parents=True,exist_ok=True);a.output.write_text(line);print(line,end='')
 if os.environ.get('GITHUB_STEP_SUMMARY'):
  with open(os.environ['GITHUB_STEP_SUMMARY'],'a') as out:out.write(line)
 return not result['complete']
if __name__=='__main__':raise SystemExit(main())
