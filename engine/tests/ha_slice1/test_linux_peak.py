#!/usr/bin/env python3
"""Exercise the actual Linux kernel counter using an allocation freed in-window."""
import json
import subprocess
import sys
from memory import PeakMemory


def run():
    child = subprocess.Popen([sys.executable, "-c", '''
import gc, sys
print("ready", flush=True)
sys.stdin.readline()
data = bytearray(32 * 1024 * 1024)
for position in range(0, len(data), 4096):
    data[position] = 1
del data
gc.collect()
print("freed", flush=True)
sys.stdin.readline()
'''], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    try:
        assert child.stdout.readline().strip() == "ready"
        with PeakMemory(child.pid) as peak:
            child.stdin.write("allocate\n")
            child.stdin.flush()
            assert child.stdout.readline().strip() == "freed"
            after_free = peak._status_bytes("VmRSS")
        result = peak.result()
        assert result["peak_growth_bytes"] > 28 * 1024 ** 2, result
        assert result["peak_rss_bytes"] > after_free + 16 * 1024 ** 2, result
        result["rss_after_free_bytes"] = after_free
        result["freed_transient_allocation_captured"] = True
        return result
    finally:
        child.kill()
        child.wait()


if __name__ == "__main__":
    print(json.dumps(run(), indent=2))
