"""Known-red rows must stay measured and red until their owner removes them."""
import json
from pathlib import Path

def evaluate(gate, rows, path):
    known = json.loads(Path(path).read_text())[gate]
    for name, owner in known.items():
        if not isinstance(owner, dict) or not owner.get('owner') or not owner.get('reference'):
            raise ValueError('known-red row needs an owner and reference: '+name)
    missing = set(known)-set(rows)
    if missing:
        raise ValueError('known-red rows unmeasured: '+', '.join(sorted(missing)))
    red = sorted(name for name, errors in rows.items() if errors)
    new = sorted(set(red)-set(known))
    fixed = sorted(set(known)-set(red))
    return {'red': red, 'total': len(rows), 'expected_red': sorted(set(red)&set(known)),
            'unexpected_red': new, 'unexpected_green': fixed,
            'failures': ['unlisted red row: '+name for name in new] +
                        ['listed row is green; remove it from known-red: '+name for name in fixed]}
