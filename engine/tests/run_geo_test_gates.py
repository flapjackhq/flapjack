#!/usr/bin/env python3
"""Run the same geo comparator and format refusal gates on each CI binary."""

import argparse
import json
import os
import signal
from pathlib import Path
import subprocess
import sys

from geo_scan_oracle import CONTROL_CHECKS


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    args = parser.parse_args()
    args.evidence.mkdir(parents=True, exist_ok=False)
    root = Path(__file__).resolve().parent
    subprocess.run(
        [sys.executable, str(root / "test_geo_test_gates.py")], check=True, timeout=30
    )
    cases = [("geo", "geo_scan_oracle.py", [])]
    cases += [
        (name, "geo_scan_oracle.py", ["--negative-control", name])
        for name in CONTROL_CHECKS
    ]
    cases.append(("format", "format_gate_probe.py", []))
    results = []
    for name, script, extra in cases:
        process = subprocess.Popen(
            [
                sys.executable,
                str(root / script),
                "--binary",
                str(args.binary.resolve()),
                "--evidence",
                str(args.evidence.resolve() / name),
                *extra,
            ],
            start_new_session=True,
        )
        try:
            code = process.wait(timeout=180)
        except subprocess.TimeoutExpired:
            # The owned group includes the script's disposable engine. A timed
            # out script must not leave that child behind on a shared host.
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            code = 124
        results.append({"case": name, "exitCode": code})
        (args.evidence / "receipt.json").write_text(
            json.dumps(results, indent=2) + "\n"
        )
        if code:
            raise SystemExit(code)


if __name__ == "__main__":
    main()
