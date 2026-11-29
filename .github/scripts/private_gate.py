"""Fail closed over every prerequisite of the protected private candidate gate."""
import json
import os
import sys


def gate_succeeds(jobs, rust_needed):
    if set(jobs) != {"paths", "candidate", "clippy"} or rust_needed not in {"true", "false"}:
        return False
    return all(
        details.get("result") == "success"
        or (name == "clippy" and rust_needed == "false" and details.get("result") == "skipped")
        for name, details in jobs.items()
    )


if __name__ == "__main__":
    jobs = json.loads(os.environ["NEEDS_JSON"])
    if not gate_succeeds(jobs, os.environ["RUST_NEEDED"]):
        print("Private candidate gate refused:", {name: job.get("result") for name, job in jobs.items()})
        sys.exit(1)
    print("Private candidate gate passed")
