#!/usr/bin/env python3
"""Keep phase-budget tests out of the concurrent core-test scheduler."""
import subprocess
import sys

TIMING_FAMILY = "query::executor::metrics_tests::"
JOURNAL_GUARD = "index::ha_log::tests::failed_journal_persistence_prevents_every_put"


def run(executable):
    inventory = subprocess.run(
        [executable, "--list", "--format", "terse"],
        check=True, capture_output=True, text=True,
    )
    if not any(line.startswith(TIMING_FAMILY) and line.endswith(": test")
               for line in inventory.stdout.splitlines()):
        raise ValueError("core test inventory has no phase-budget family")
    if f"{JOURNAL_GUARD}: test" not in inventory.stdout.splitlines():
        raise ValueError("core test inventory has no journal-persistence guard")
    # The journal guard has a strict two-second worker deadline and mutates
    # process credentials. Give it an otherwise idle, fresh process before
    # ordinary fixtures, then likewise isolate the microsecond phase budgets.
    # Keep executing every group on assertion failure; the caller's one total
    # timeout still encloses inventory and all three processes.
    journal = subprocess.run(
        [executable, JOURNAL_GUARD, "--exact", "--test-threads=1", "--nocapture"]
    )
    ordinary = subprocess.run(
        [executable, "--skip", TIMING_FAMILY, "--skip", JOURNAL_GUARD, "--nocapture"]
    )
    timing = subprocess.run(
        [executable, TIMING_FAMILY, "--test-threads=1", "--nocapture"]
    )
    return journal.returncode or ordinary.returncode or timing.returncode



if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: run_candidate_tests.py <core-test-executable>")
    try:
        sys.exit(run(sys.argv[1]))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"candidate test setup failed: {error}", file=sys.stderr)
        sys.exit(1)
