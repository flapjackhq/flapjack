"""Validate and publish one complete nextest hash-partition plan."""
import json
import os
from pathlib import Path


def partition_plan(value):
    parts = json.loads(value)
    if (not isinstance(parts, list) or not parts
            or any(type(part) is not int for part in parts)
            or parts != list(range(1, len(parts) + 1))):
        raise ValueError("Rust partitions must be exactly 1 through the partition count")
    return {"partitions": parts, "count": len(parts)}


if __name__ == "__main__":
    plan = partition_plan(os.environ["RUST_TEST_PARTITIONS"])
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        output.write("partitions=" + json.dumps(plan["partitions"], separators=(",", ":")) + "\n")
        output.write("count=" + str(plan["count"]) + "\n")
