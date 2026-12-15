"""Fail closed over every prerequisite of the protected private candidate gate."""
import json
import os
import sys


def gate_succeeds(jobs, rust_needed, event="pull_request"):
    if (set(jobs) != {"paths", "candidate", "core", "clippy", "ha-build", "ha", "rust-all", "fenced-first-hop"}
            or rust_needed not in {"true", "false"}
            or event not in {"pull_request", "workflow_dispatch", "merge_group", "push"}):
        return False
    skipped = set()
    if rust_needed == "false":
        skipped.update({"core", "clippy", "ha-build", "ha", "rust-all", "fenced-first-hop"})
    elif event == "merge_group":
        skipped.update({"ha", "rust-all"})
    elif event == "push":
        skipped.update({"rust-all", "fenced-first-hop"})
    return all(
        details.get("result") == "success"
        or (name in skipped and details.get("result") == "skipped")
        for name, details in jobs.items()
    )


if __name__ == "__main__":
    jobs = json.loads(os.environ["NEEDS_JSON"])
    if not gate_succeeds(jobs, os.environ["RUST_NEEDED"], os.environ["EVENT_NAME"]):
        print("Private candidate gate refused:", {name: job.get("result") for name, job in jobs.items()})
        sys.exit(1)
    print("Private candidate gate passed")
