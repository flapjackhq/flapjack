#!/usr/bin/env python3
"""Keep phase-budget tests out of the concurrent core-test scheduler."""
import argparse
import hashlib
import subprocess
import sys
import time

BOUNDED_FAMILY = "query::executor::bounded_tests::"
TIMING_FAMILY = "query::executor::metrics_tests::"
JOURNAL_GUARD = "index::ha_log::tests::failed_journal_persistence_prevents_every_put"


def group(name, command):
    # Report as each group ends: a timeout kill keeps only what was printed.
    started = time.monotonic()
    returncode = subprocess.run(command).returncode if command else 0
    print(f"candidate group {name}: {time.monotonic() - started:.1f}s exit {returncode}", flush=True)
    return returncode


def run(executable, shard=None):
    if shard not in (None, 1, 2):
        raise ValueError("candidate shard must be 1 or 2")
    inventory = subprocess.run(
        [executable, "--list", "--format", "terse"],
        check=True, capture_output=True, text=True,
    )
    if not any(line.startswith(TIMING_FAMILY) and line.endswith(": test")
               for line in inventory.stdout.splitlines()):
        raise ValueError("core test inventory has no phase-budget family")
    if f"{JOURNAL_GUARD}: test" not in inventory.stdout.splitlines():
        raise ValueError("core test inventory has no journal-persistence guard")
    if not any(line.startswith(BOUNDED_FAMILY) and line.endswith(": test") for line in inventory.stdout.splitlines()):
        raise ValueError("core test inventory has no bounded-executor family")
    names = [line[:-6] for line in inventory.stdout.splitlines() if line.endswith(": test")]
    if len(names) != len(set(names)):
        raise ValueError("duplicate core test inventory entry")
    ordinary_command = [executable, "--skip", TIMING_FAMILY, "--skip", JOURNAL_GUARD, "--skip", BOUNDED_FAMILY, "--nocapture"]
    if shard is not None:
        ordinary_names = [name for name in names if name != JOURNAL_GUARD
                          and not name.startswith((TIMING_FAMILY, BOUNDED_FAMILY))]
        selected = [name for name in ordinary_names
                    if int.from_bytes(hashlib.sha256(name.encode()).digest()[:8], "big") % 2 + 1 == shard]
        print(f"candidate ordinary shard {shard}/2: {len(selected)} of {len(ordinary_names)} tests", flush=True)
        # Exact names are OR filters in libtest. Never issue an empty filter set:
        # that would select the whole executable instead of an empty shard.
        ordinary_command = [executable, "--exact", *selected, "--nocapture"] if selected else None
        if shard == 2:
            return group("ordinary", ordinary_command)

    # The journal guard has a strict two-second worker deadline and mutates
    # process credentials. Give it an otherwise idle, fresh process before
    # ordinary fixtures, then likewise isolate the microsecond phase budgets.
    # Keep executing every group on assertion failure; the caller's one total
    # timeout still encloses inventory and all four processes.
    journal = group(
        "journal", [executable, JOURNAL_GUARD, "--exact", "--test-threads=1", "--nocapture"]
    )
    ordinary = group(
        "ordinary",
        ordinary_command,
    )
    # All real searches read the process-global thread setting. Isolate the
    # bounded pool's controlled admission witnesses from unrelated searches.
    bounded = group("bounded", [executable, BOUNDED_FAMILY, "--test-threads=1", "--nocapture"])
    timing = group(
        "timing", [executable, TIMING_FAMILY, "--test-threads=1", "--nocapture"]
    )
    return journal or ordinary or bounded or timing



if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable")
    parser.add_argument("--shard", type=int, choices=(1, 2), help="split ordinary tests; shard 1 also runs the three isolated groups")
    args = parser.parse_args()
    try:
        sys.exit(run(args.executable, args.shard))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"candidate test setup failed: {error}", file=sys.stderr)
        sys.exit(1)
