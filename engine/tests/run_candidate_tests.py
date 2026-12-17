#!/usr/bin/env python3
"""Keep phase-budget tests out of the concurrent core-test scheduler."""
import argparse
import hashlib
import json
import os
import subprocess
import sys
import time

BOUNDED_FAMILY = "query::executor::bounded_tests::"
TIMING_FAMILY = "query::executor::metrics_tests::"
SLOT_CONTRACT = "writes_are_refused_after_one_client_wait_while_every_slot_stays_busy"
JOURNAL_GUARD = "index::ha_log::tests::failed_journal_persistence_prevents_every_put"


def transport_summary(line, group_name, started):
    # Only the native test warning record belongs here, never arbitrary test
    # output, request URLs or response bodies. The decoded stderr stays visible.
    _, marker, payload = line.partition("HA_LOG_TRANSPORT ")
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if not marker or not path:
        return started
    try:
        event = json.loads(payload)
    except (ValueError, TypeError):
        return started
    if not isinstance(event, dict) or not isinstance(event.get("error"), str):
        return started
    fields = {key: event[key] for key in ("operation", "index_identity", "attempt", "delay_ms", "retrying", "error") if key in event}
    try:
        with open(path, "a", encoding="utf-8") as output:
            if not started:
                output.write(f"\n### HA object-store transport ({group_name})\n\n")
            output.write("    " + json.dumps(fields, sort_keys=True) + "\n")
    except OSError as error:
        print(f"transport summary unavailable: {error.strerror}", file=sys.stderr, flush=True)
        return started
    return True


def group(name, command):
    # Report as each group ends: a timeout kill keeps only what was printed.
    started = time.monotonic()
    returncode = 0
    if command:
        with subprocess.Popen(command, stderr=subprocess.PIPE, text=True, encoding="utf-8", errors="replace") as process:
            summary_started = False
            for line in process.stderr:
                print(line, end="", file=sys.stderr, flush=True)
                summary_started = transport_summary(line, name, summary_started)
            returncode = process.wait()
    print(f"candidate group {name}: {time.monotonic() - started:.1f}s exit {returncode}", flush=True)
    return returncode


def run(executable, shard=None):
    value = os.environ.get("CANDIDATE_MAIN_HALF") or "0"
    if value not in ("0", "1", "2"): raise ValueError("CANDIDATE_MAIN_HALF must be 0, 1 or 2")
    main_half = int(value)
    if main_half and shard is not None: raise ValueError("CANDIDATE_MAIN_HALF cannot combine with a PR shard")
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
    contracts = [name for name in names if name.rsplit("::", 1)[-1] == SLOT_CONTRACT]
    if len(contracts) != 1:
        raise ValueError("core inventory must have exactly one writer-slot deadline contract")
    slot_contract = contracts[0]
    if len(names) != len(set(names)):
        raise ValueError("duplicate core test inventory entry")
    ordinary_command = [executable, "--skip", TIMING_FAMILY, "--skip", JOURNAL_GUARD, "--skip", BOUNDED_FAMILY, "--skip", slot_contract, "--nocapture"]
    if shard is not None or main_half:
        ordinary_names = [name for name in names if name not in (JOURNAL_GUARD, slot_contract)
                          and not name.startswith((TIMING_FAMILY, BOUNDED_FAMILY))]
        if main_half:
            # Match libtest --skip substring semantics, including future names.
            excluded = (TIMING_FAMILY, JOURNAL_GUARD, BOUNDED_FAMILY, slot_contract)
            ordinary_names = [name for name in names if not any(skip in name for skip in excluded)]
            from candidate_main_balance import balanced_halves
            selected = balanced_halves(ordinary_names)[main_half-1]
            if not selected:
                raise ValueError(f"empty main half {main_half}/2: no ordinary tests selected")
            digest = hashlib.sha256("\n".join(sorted(ordinary_names)).encode()).hexdigest()
            print(f"candidate main half {main_half}/2: {len(selected)} of {len(ordinary_names)} tests inventory={digest}", flush=True)
        else:
            selected = [name for name in ordinary_names
                        if int.from_bytes(hashlib.sha256(name.encode()).digest()[:8], "big") % 2 + 1 == shard]
            print(f"candidate ordinary shard {shard}/2: {len(selected)} of {len(ordinary_names)} tests", flush=True)
        # Exact names are OR filters in libtest. Never issue an empty filter set:
        # that would select the whole executable instead of an empty shard.
        ordinary_command = [executable, "--exact", *selected, "--nocapture"] if selected else None
        if shard == 2 or main_half == 2:
            return group("ordinary", ordinary_command)

    # The journal guard has a strict two-second worker deadline and mutates
    # process credentials. Give it an otherwise idle, fresh process before
    # ordinary fixtures, then likewise isolate the microsecond phase budgets.
    # Keep executing every group on assertion failure; the caller's one total
    # timeout still encloses inventory and all five processes.
    journal = group(
        "journal", [executable, JOURNAL_GUARD, "--exact", "--test-threads=1", "--nocapture"]
    )
    # This tests the real 1500ms customer refusal bound, not a proxy for an
    # event we could assert instead. Keep its original limits on an idle core.
    contract = group(
        "contract", [executable, slot_contract, "--exact", "--test-threads=1", "--nocapture"]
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
    return journal or contract or ordinary or bounded or timing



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
