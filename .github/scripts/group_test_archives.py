"""Transport disjoint executable groups without filtering out any test cases."""
import json
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import time
from rust_partitions import partition_plan

RUNTIME_RESERVE_BYTES = 8 * 1024**3


def archive_digest(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def archive_footprint(path):
    # Read the actual tar, rather than guessing expansion from compressed size.
    # Drain padding in bounded chunks and always reap the owned decompressor.
    process = subprocess.Popen(["zstd", "-q", "-d", "-c", str(path)],
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
            unpacked = sum(member.size for member in archive if member.isfile())
        while process.stdout.read(1024 * 1024):
            pass
        _, error = process.communicate()
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, process.args, stderr=error)
    except BaseException:
        process.kill()
        process.communicate()
        raise
    return {"unpacked_bytes": unpacked, "archive_bytes": Path(path).stat().st_size,
            "sha256": archive_digest(path)}


def capacity_budget(plan, shard, archive, free_bytes):
    validate_plan(plan)
    row = next(s for s in plan["shards"] if s["shard"] == shard)
    footprint = plan["groups"][row["slot"]].get("footprint")
    if (not isinstance(footprint, dict)
            or any(type(footprint.get(key)) is not int or footprint[key] < 0
                   for key in ("unpacked_bytes", "archive_bytes"))
            or not isinstance(footprint.get("sha256"), str)
            or not re.fullmatch(r"[a-f0-9]{64}", footprint["sha256"])):
        raise ValueError("archive capacity manifest is missing or invalid")
    if (Path(archive).stat().st_size != footprint["archive_bytes"]
            or archive_digest(archive) != footprint["sha256"]):
        raise ValueError("downloaded archive does not match the measured capacity manifest")
    required = footprint["unpacked_bytes"] + RUNTIME_RESERVE_BYTES
    return {"free_bytes": free_bytes, "required_bytes": required,
            "unpacked_bytes": footprint["unpacked_bytes"], "reserve_bytes": RUNTIME_RESERVE_BYTES,
            "needs_cleanup": free_bytes < required}


def archive_plan(metadata, partitions):
    partition_plan(json.dumps(partitions))
    count = len(partitions)
    if not 3 <= count <= 12:
        raise ValueError("grouped archives require between 3 and 12 shards")
    binaries = metadata["rust-binaries"]
    if not binaries or any(key != binary["binary-id"] for key, binary in binaries.items()):
        raise ValueError("binary identities must be complete and exact")
    libraries = sorted(key for key, binary in binaries.items() if binary["kind"] == "lib")
    integration = sorted(set(binaries) - set(libraries))
    library_count = count // 3
    group_count = count - library_count
    if not libraries or len(integration) < group_count:
        raise ValueError("not enough executables for nonempty complete groups")
    groups = [{"slot": 0, "binaries": libraries}]
    heavy = [key for key in integration if key.endswith(
        ("::test_browse_scalability", "::crash_durability_test"))]
    remaining = sorted(set(integration) - set(heavy),
                       key=lambda key: (-Path(binaries[key]["binary-path"]).stat().st_size, key))
    if heavy:
        groups.append({"slot": 1, "binaries": heavy})
    first = len(groups)
    groups.extend({"slot": n, "binaries": []} for n in range(first, group_count + 1))
    sizes = {g["slot"]: 0 for g in groups[first:]}
    for key in remaining:
        slot = min(sizes, key=lambda n: (sizes[n], n))
        groups[slot]["binaries"].append(key)
        sizes[slot] += Path(binaries[key]["binary-path"]).stat().st_size
    shards = [{"shard": n, "slot": 0, "partition": f"hash:{n}/{library_count}",
               "runner": "ubuntu-latest"} for n in range(1, library_count + 1)]
    first_shard = len(shards)
    shards.extend({"shard": first_shard + offset, "slot": g["slot"], "partition": "",
                   "runner": "ubuntu-latest"}
                  for offset, g in enumerate(groups[1:], 1))
    plan = {"inventory": {key: binary["kind"] for key, binary in binaries.items()},
            "groups": groups, "shards": shards}
    validate_plan(plan)
    return plan


def validate_plan(plan):
    groups, shards, inventory = plan["groups"], plan["shards"], plan["inventory"]
    if (not inventory or not groups or not shards or len(shards) > 12 or len(groups) > 9
            or any(type(g["slot"]) is not int for g in groups)
            or any(type(s["shard"]) is not int for s in shards)
            or [g["slot"] for g in groups] != list(range(len(groups)))
            or [s["shard"] for s in shards] != list(range(1, len(shards) + 1))):
        raise ValueError("archive and shard identities must be complete and bounded")
    flat = [key for group in groups for key in group["binaries"]]
    if (any(not g["binaries"] for g in groups) or len(flat) != len(set(flat))
            or set(flat) != set(inventory)
            or set(groups[0]["binaries"]) != {k for k, kind in inventory.items() if kind == "lib"}):
        raise ValueError("every binary must belong to exactly one nonempty archive")
    if any(type(s["slot"]) is not int or not 0 <= s["slot"] < len(groups)
           or s["runner"] not in ("ubuntu-latest", "flapjack-archive-8") for s in shards):
        raise ValueError("invalid shard archive or runner")
    for group in groups:
        rows = [s for s in shards if s["slot"] == group["slot"]]
        if group["slot"] == 0:
            expected = [f"hash:{n}/{len(rows)}" for n in range(1, len(rows) + 1)]
            if not rows or [s["partition"] for s in rows] != expected:
                raise ValueError("library hash partitions must cover exactly 1 through N")
        elif len(rows) != 1 or rows[0]["partition"] != "":
            raise ValueError("integration executables must run once without a case filter")


def verify_archive(plan, shard, metadata):
    validate_plan(plan)
    rows = [s for s in plan["shards"] if s["shard"] == shard]
    if len(rows) != 1:
        raise ValueError("shard is not in the complete plan")
    row = rows[0]
    expected = set(plan["groups"][row["slot"]]["binaries"])
    actual = metadata["rust-binaries"]
    if (set(actual) != expected or any(binary["binary-id"] != key
            or binary["kind"] != plan["inventory"][key] for key, binary in actual.items())):
        raise ValueError("downloaded archive inventory does not match its complete group")
    return row


def build(metadata_path, partitions, cargo_arguments):
    plan = archive_plan(json.loads(Path(metadata_path).read_text()), json.loads(partitions))
    for group in plan["groups"]:
        # Exact IDs, not substring matches. Refuse filter metacharacters before
        # invoking nextest; Cargo IDs currently use this restricted alphabet.
        if any(not re.fullmatch(r"[A-Za-z0-9_.:/-]+", key) for key in group["binaries"]):
            raise ValueError("binary identity cannot be represented by an exact filter")
        expression = " | ".join(f"binary_id(={key})" for key in group["binaries"])
        subprocess.run(["cargo", "nextest", "archive", *cargo_arguments,
                        "-E", expression, "--archive-file", f"archive-{group['slot']}.tar.zst"], check=True)
        group["footprint"] = archive_footprint(Path(f"archive-{group['slot']}.tar.zst"))
        print(json.dumps({"slot": group["slot"], "binaries": len(group["binaries"]),
                          **group["footprint"]}), flush=True)
    Path("group-plan.json").write_text(json.dumps(plan, sort_keys=True))
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        output.write("groups=" + json.dumps(plan["shards"], separators=(",", ":")) + "\n")


def sync_installed_archive(target, archive):
    """Finish owned fixture writes before starting tests with I/O deadlines."""
    target = Path(target).resolve(strict=True)
    archive = Path(archive)
    if archive.is_symlink() or not archive.is_file():
        raise ValueError("downloaded archive must be a regular file")
    files = [archive, *(path for path in sorted(target.rglob("*"))
                         if not path.is_symlink() and path.is_file())]
    started = time.monotonic()
    size = 0
    for path in files:
        # Never follow an extracted link outside this owned installation. A
        # failed flush refuses setup instead of spending a test's deadline on
        # dirty executable/archive pages left by download and extraction.
        descriptor = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
        try:
            size += os.fstat(descriptor).st_size
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
    return {"files": len(files), "bytes": size,
            "seconds": time.monotonic() - started}


def run(plan_path, shard, config):
    plan = json.loads(Path(plan_path).read_text())
    validate_plan(plan)
    row = next(s for s in plan["shards"] if s["shard"] == shard)
    budget = capacity_budget(plan, shard, Path(f"archive-{row['slot']}.tar.zst"),
                             shutil.disk_usage(Path.cwd()).free)
    if budget["needs_cleanup"]:
        raise ValueError("insufficient disk capacity before archive extraction")
    # Extract once, then run only after proving which executables arrived.
    metadata = subprocess.check_output([
        "cargo", "nextest", "list", "--config-file", config, "-P", "ci",
        "--archive-file", f"archive-{row['slot']}.tar.zst", "--workspace-remap", str(Path.cwd()),
        "--extract-to", str(Path.cwd()), "--list-type", "binaries-only", "--message-format", "json"], text=True)
    verify_archive(plan, shard, json.loads(metadata))
    print(json.dumps({"archive_writeback": sync_installed_archive(
        Path("target"), Path(f"archive-{row['slot']}.tar.zst"))}), flush=True)
    arguments = ["cargo", "nextest", "run", "--config-file", config, "-P", "ci", "--no-fail-fast",
                 "--binaries-metadata", "target/nextest/binaries-metadata.json",
                 "--cargo-metadata", "target/nextest/cargo-metadata.json",
                 "--target-dir-remap", str(Path("target").resolve()), "--workspace-remap", str(Path.cwd())]
    if row["partition"]:
        arguments.extend(["--partition", row["partition"]])
    subprocess.run(arguments, check=True)


if __name__ == "__main__":
    if sys.argv[1] == "build":
        build(sys.argv[2], sys.argv[3], sys.argv[4:])
    elif sys.argv[1] == "run":
        run(sys.argv[2], int(sys.argv[3]), sys.argv[4])
    elif sys.argv[1] == "capacity":
        plan = json.loads(Path(sys.argv[2]).read_text())
        shard = int(sys.argv[3])
        validate_plan(plan)
        row = next(s for s in plan["shards"] if s["shard"] == shard)
        budget = capacity_budget(plan, shard, Path(f"archive-{row['slot']}.tar.zst"),
                                 shutil.disk_usage(Path.cwd()).free)
        print(json.dumps(budget, sort_keys=True))
        sys.exit(3 if budget["needs_cleanup"] else 0)
    else:
        raise ValueError("expected build, capacity or run")
