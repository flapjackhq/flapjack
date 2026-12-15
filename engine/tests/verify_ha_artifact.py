#!/usr/bin/env python3
"""Bind shared server bytes and executed identity to their CI source."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess


def check_artifact(directory, source, record=False, *, server=False):
    if not re.fullmatch(r"[0-9a-f]{40}", source):
        raise ValueError("invalid expected source")
    binary = directory / "flapjack"
    if binary.is_symlink() or not binary.is_file():
        raise ValueError("fault engine must be a regular file")
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    path = directory / "manifest.json"
    saved = None
    if not record:
        saved = json.loads(path.read_text())
        if (not isinstance(saved, dict) or saved.get("source") != source
                or saved.get("sha256") != digest):
            raise ValueError("fault engine bytes or source differ from artifact manifest")
        descriptor = os.open(binary, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
    info = json.loads(subprocess.check_output([str(binary), "build-info", "--json"], timeout=10))
    required = {"vector-search"} if server else {"fault-injection", "vector-search"}
    if (info.get("revisionKnown") is not True or info.get("revision") != source
            or not required.issubset(info.get("features", []))):
        raise ValueError("fault engine source or required hooks differ")
    manifest = {"source": source, "sha256": digest, "buildInfo": info}
    if record:
        path.write_text(json.dumps(manifest, sort_keys=True) + "\n")
    elif saved != manifest:
        raise ValueError("fault engine bytes or executed identity differ from artifact manifest")
    return manifest


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("source")
    parser.add_argument("--record", action="store_true")
    parser.add_argument("--server", action="store_true", help="normal client server; require vectors, not fault hooks")
    args = parser.parse_args()
    check_artifact(args.directory, args.source, args.record, server=args.server)
