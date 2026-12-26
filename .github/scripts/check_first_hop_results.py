"""A zero harness exit is insufficient: all complete case receipts must pass."""
import json
from pathlib import Path
import sys


def verify(directory):
    for name in ('acknowledged-prefix', 'unconfirmed-suffix', 'new-follower-planned', 'new-follower-crash'):
        path = directory / (name + '.json')
        if path.is_symlink() or not path.is_file():
            raise ValueError('missing first-hop result: ' + name)
        value = json.loads(path.read_text())
        if not isinstance(value, dict) or value.get('passed') is not True or value.get('phase') != 'complete':
            raise ValueError('first-hop case did not complete successfully: ' + name)


if __name__ == '__main__':
    verify(Path(sys.argv[1]))
    print('All fenced and new-follower first-hop cases completed and passed')
