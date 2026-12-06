"""Every known row/failure prefix must remain measured and red until removed."""
import json
from pathlib import Path

def evaluate(gate, rows, path):
 known=json.loads(Path(path).read_text())[gate]
 for name,owner in known.items():
  if not isinstance(owner,dict) or not owner.get('owner') or not owner.get('reference'):raise ValueError('known-red row needs an owner and reference: '+name)
  kinds=owner.get('failure_kinds')
  if not isinstance(kinds,list) or not kinds or any(not isinstance(k,str) or not k for k in kinds) or len(kinds)!=len(set(kinds)):raise ValueError('known-red row needs unique failure kinds: '+name)
 missing=set(known)-set(rows)
 if missing:raise ValueError('known-red rows unmeasured: '+', '.join(sorted(missing)))
 new=[];fixed=[];expected=[]
 for row,errors in rows.items():
  prefixes=known.get(row,{}).get('failure_kinds',[])
  for error in errors:
   if error.startswith('unmeasured:') or not any(error.startswith(prefix) for prefix in prefixes):new.append(row+': '+error)
 for row,owner in known.items():
  unmeasured=any(error.startswith('unmeasured:') for error in rows[row])
  for prefix in owner['failure_kinds']:
   key=row+': '+prefix
   if any(not error.startswith('unmeasured:') and error.startswith(prefix) for error in rows[row]):expected.append(key)
   elif not unmeasured:fixed.append(key)
 return {'red':sorted(row for row,errors in rows.items() if errors),'total':len(rows),'expected_red':sorted(expected),'unexpected_red':sorted(new),'unexpected_green':sorted(fixed),'failures':['unlisted red failure: '+name for name in sorted(new)]+['listed failure is green; remove it from known-red: '+name for name in sorted(fixed)]}
