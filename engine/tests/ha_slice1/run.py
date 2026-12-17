#!/usr/bin/env python3
"""Default: disposable SeaweedFS. Real S3 is opt-in and never creates a bucket."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import platform
import re
import signal
import subprocess
import sys
import time
import unittest
import uuid

from step1_probe import request
from stores import LocalStore, S3Store

IMAGE = "chrislusf/seaweedfs@sha256:ccad23e18639c8b98cee17e7100b95830a06077b56d8e5b006d6dcf8ec5e94a0"


def pull_local_store_image():
    """Try the pull-through mirror, then Hub; back off only on rate limiting.

    Each registry gets at most three attempts (1s then 2s). Local failures
    stop immediately. Return the successful pinned reference so docker run
    cannot trigger another anonymous Hub pull after a mirror success.
    """
    rate_limited = re.compile(r"\b429\b|toomanyrequests|too many requests", re.IGNORECASE)
    # A registry may also say "permission denied"; require local socket context.
    local_failure = re.compile(
        r"no space left on device|cannot connect to the docker daemon|"
        r"permission denied while trying to connect to the docker daemon|"
        r"dial unix [^\n]*: (?:connect: )?permission denied",
        re.IGNORECASE,
    )
    for image in ('mirror.gcr.io/' + IMAGE, IMAGE):
        for attempt in range(3):
            result = subprocess.run(['docker', 'pull', image], stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, text=True)
            print(result.stdout, end='', flush=True)
            if result.returncode == 0:
                return image
            error = subprocess.CalledProcessError(result.returncode, result.args, output=result.stdout)
            if local_failure.search(result.stdout):
                raise error
            if attempt == 2 or not rate_limited.search(result.stdout):
                break
            time.sleep(attempt + 1)
    raise error


@contextlib.contextmanager
def local_store(run_id, output=None, network=None):
    name = "fj-ha-slice1-" + run_id
    image = pull_local_store_image()
    try:
        subprocess.run(["docker", "run", "-d", "--name", name, "-p", "127.0.0.1::8333",
            *(["--network",network,"--network-alias","ha-local-store"] if network else []),
            "-e", "WEED_S3_SSE_KEY=ha-slice1-local-throwaway-key", image, "server", "-s3", "-dir=/data",
            "-volume.max=1024", "-master.volumeSizeLimitMB=2048", "-master.telemetry=false",
            "-s3.port.iceberg=0", "-s3.port.lance=0", "-ip=127.0.0.1", "-ip.bind=0.0.0.0", "-s3.ip.bind=0.0.0.0"],
            check=True, stdout=subprocess.DEVNULL)
        binding = subprocess.check_output(["docker", "port", name, "8333/tcp"], text=True).strip()
        endpoint = "http://" + binding
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            try:
                request(endpoint + "/ready", "PUT")
                if request(endpoint + "/ready/probe", "PUT", b"ready", {"If-None-Match": "*"})[0] in (200, 412):
                    break
            except OSError:
                pass
            time.sleep(.2)
        else:
            raise RuntimeError("local S3 store did not become ready")
        yield LocalStore(endpoint, "ha-runs/" + run_id)
    finally:
        if output is not None:
            output = Path(output)
            output.mkdir(parents=True, exist_ok=True)
            for command, filename in [(["docker", "logs", name], "local-store.txt"),
                                      (["docker", "inspect", "--format", "{{json .State}}", name], "local-store-state.json")]:
                with (output / filename).open("w") as log:
                    subprocess.run(command, stdout=log, stderr=subprocess.STDOUT)
        subprocess.run(["docker", "rm", "-fv", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def binary_info(binary, require_release=False, *, require_fault_injection=True):
    info = json.loads(subprocess.check_output([str(binary), "build-info", "--json"], text=True))
    if require_release and info["profile"] != "release":
        raise ValueError("this mode requires a release binary")
    if require_fault_injection and "fault-injection" not in info["features"]:
        raise ValueError("build the test binary with --features fault-injection")
    return info


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", help="defaults to release for S3/large, debug for local proof")
    parser.add_argument("--predecessor", help="published release binary; prove HA handoff into the candidate binary")
    parser.add_argument("--rollback-mode", choices=["binary_reactivate_same_data", "restore_pre_upgrade_backup"],
                        default="binary_reactivate_same_data", help="declared predecessor rollback contract")
    parser.add_argument("--fence-first-hop", action="store_true", help="prove the published 1.0.36 fenced forward hop; candidate may be test-profile")
    parser.add_argument("--pipeline", action="store_true", help="opt every HA engine in this local proof into the temporary two-stage path")
    parser.add_argument("--store", choices=["seaweedfs", "s3"], default="seaweedfs")
    parser.add_argument("--large", action="store_true", help="run the large-index workload instead of the fault suite")
    parser.add_argument("--small-records", action="store_true", help="1 KiB documents with a 5,000-write update/delete replay tail")
    parser.add_argument("--tail-writes", type=int)
    parser.add_argument("--documents", type=int)
    parser.add_argument("--document-bytes", type=int, help="serialized bytes per document (default total 1 GiB)")
    parser.add_argument("--peak-memory", choices=["kernel", "sampled"], default="kernel",
                        help="kernel: Linux VmHWM reset; sampled: explicitly labelled 5 ms fallback")
    parser.add_argument("--work-dir", type=Path, default=Path("target/ha-work"), help="filesystem for disposable engine folders")
    parser.add_argument("--output", type=Path, help="evidence directory; must be absent or empty")
    args = parser.parse_args(argv)
    if args.fence_first_hop and not args.predecessor:
        parser.error("fence first hop requires explicit candidate and predecessor binaries")
    if args.predecessor and (not args.binary or args.large or args.small_records or args.pipeline or args.store != "seaweedfs"):
        parser.error("predecessor handoff requires an explicit candidate, local SeaweedFS and normal release binaries")
    args.large = args.large or args.small_records
    args.document_bytes = args.document_bytes if args.document_bytes is not None else (1024 if args.small_records else 65536)
    args.documents = args.documents if args.documents is not None else (1048576 if args.small_records else 16384)
    args.tail_writes = args.tail_writes if args.tail_writes is not None else (5000 if args.small_records else 1)
    if args.tail_writes < 1:
        parser.error("tail writes must be positive")
    return args


def run(argv=None):
    args = parse_args(argv)
    from step1_probe import Engine
    Engine.ha_pipeline_for_tests = args.pipeline
    binary = Path(args.binary or ("target/release/flapjack" if args.large or args.store == "s3" else "target/debug/flapjack")).resolve()
    info = binary_info(binary, (bool(args.predecessor) and not args.fence_first_hop) or args.large or args.store == "s3",
                       require_fault_injection=not args.predecessor)
    predecessor = Path(args.predecessor).resolve() if args.predecessor else None
    predecessor_info = binary_info(predecessor, True, require_fault_injection=False) if predecessor else None
    if args.large and args.peak_memory == "kernel" and sys.platform != "linux":
        raise ValueError("Linux is required for kernel peak memory; use --peak-memory sampled only for labelled local smoke tests")
    if args.store == "s3" and args.large and args.peak_memory != "kernel":
        raise ValueError("real-S3 large runs require Linux kernel peak measurement; sampled fallback is local-only")
    if args.large:
        from large import document
        if args.documents <= 0:
            raise ValueError("document count must be positive")
        document(0, args.document_bytes)
    if args.store == "s3":
        for name in ("HA_TEST_S3_BUCKET", "HA_TEST_S3_REGION", "HA_TEST_S3_PREFIX"):
            if not os.environ.get(name):
                raise ValueError(name + " is required in explicit S3 mode")
    run_id = uuid.uuid4().hex[:16]
    output = (args.output or Path.home() / ".matt/evidence/ha-slice1c-20261127" / run_id).resolve()
    if output.is_relative_to(Path(__file__).resolve().parents[3]):
        raise ValueError("test evidence must be outside the repository")
    if output.exists() and any(output.iterdir()):
        raise ValueError("output directory must be empty to preserve earlier receipts")
    output.mkdir(parents=True, exist_ok=True)
    if args.work_dir:
        args.work_dir.mkdir(parents=True, exist_ok=True)
    with contextlib.ExitStack() as stack:
        if args.store == "s3":
            store = S3Store(run_id)
            stack.callback(store.close)
        else:
            store = stack.enter_context(local_store(run_id, output))
        metadata = {"mode": args.store, "run_id": run_id, "run_prefix": store.run_prefix,
                    "region": store.region, "build_info": info, "platform": platform.platform(),
                    "large_mode": args.large, "pipeline": args.pipeline, "front_door": False,
                    "predecessor_build_info": predecessor_info}
        (output / "run.json").write_text(json.dumps(metadata, indent=2) + "\n")
        print(json.dumps({"output": str(output), "store": args.store, "prefix": store.run_prefix, "profile": info["profile"]}), flush=True)
        if predecessor:
            if args.fence_first_hop:
                from first_hop import run_first_hop
                result = run_first_hop(predecessor, binary, store, output, args.work_dir)
            else:
                from handoff import run_handoff
                result = run_handoff(predecessor, binary, store, output, args.work_dir,
                                     rollback_mode=args.rollback_mode)
            print(json.dumps(result, indent=2))
            return 0
        if args.large:
            from large import run_large
            result = run_large(binary, store, output, args.documents, args.document_bytes, args.peak_memory, args.work_dir, tail_writes=args.tail_writes, small_records=args.small_records)
            print(json.dumps(result, indent=2))
            return 0
        from http_proof import Proof
        Proof.binary, Proof.store, Proof.profile = binary, store, info["profile"]
        Proof.output, Proof.work_dir, Proof.measurements = output, args.work_dir, {}
        Proof.live_engines, Proof.live_proxies = [], []
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(Proof)
        try:
            with (output / "http-tests.txt").open("w") as log:
                result = unittest.TextTestRunner(stream=log, verbosity=2).run(suite)
        finally:
            Proof.close_all()
            print((output / "http-tests.txt").read_text(), file=sys.stderr)
            (output / "measurements.json").write_text(json.dumps(Proof.measurements, indent=2) + "\n")
        print(json.dumps(Proof.measurements, indent=2))
        return 0 if result.wasSuccessful() else 1


def main():
    def terminate(signum, frame):
        raise KeyboardInterrupt("harness terminated")
    signal.signal(signal.SIGTERM, terminate)
    return run()


if __name__ == "__main__":
    sys.exit(main())
