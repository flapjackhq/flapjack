#!/usr/bin/env python3
"""Opt-in reader-first format gate probe against a disposable local engine."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent / "ha_slice1"))
from step1_probe import Engine, api

MARKER = ".flapjack-required-format.json"
ENV = {
    "FLAPJACK_ENV": "development",
    "FLAPJACK_SNAPSHOT_INTERVAL_SECS": "0",
    "FLAPJACK_ANALYTICS_ENABLED": "false",
}


def snapshot(root):
    result = {}
    for path in sorted(root.rglob("*")):
        name = str(path.relative_to(root))
        if path.is_symlink():
            result[name] = ("symlink", str(path.readlink()))
        elif path.is_dir():
            result[name] = ("directory",)
        else:
            result[name] = ("file", hashlib.sha256(path.read_bytes()).hexdigest())
    return result


def prove_legacy(binary, folder):
    engine = Engine(binary, folder, ENV)
    try:
        api(
            engine.base,
            "/1/indexes/legacy/batch",
            "POST",
            {
                "requests": [
                    {
                        "action": "addObject",
                        "body": {"objectID": "one", "_geoloc": {"lat": 0, "lng": 0}},
                    }
                ]
            },
        )
        reply = api(
            engine.base,
            "/1/indexes/legacy/query",
            "POST",
            {"query": "", "aroundLatLng": "0,0", "aroundRadius": "all"},
        )
        assert reply["nbHits"] == 1 and reply["hits"][0]["objectID"] == "one"
    finally:
        engine.close()


def reset_key(binary, folder):
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("FLAPJACK_")
    }
    return subprocess.run(
        [str(binary), "--data-dir", str(folder), "reset-admin-key"],
        capture_output=True,
        timeout=10,
        env={**env, **ENV},
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    args.evidence.mkdir(parents=True, exist_ok=False)
    binary = args.binary.resolve()
    seed = args.evidence / "legacy"
    prove_legacy(binary, seed)
    # Empty requirement is compatible. No product writer emits even this marker.
    empty = args.evidence / "empty-required"
    shutil.copytree(seed, empty)
    (empty / MARKER).write_text('{"version":1,"requiredFeatures":[]}')
    prove_legacy(binary, empty)
    # Offline reset supports admin-only legacy stores without encrypted search
    # material. Prove that control first, so another reset refusal cannot mask
    # a missing format gate. All key output stays captured, never in receipts.
    offline = args.evidence / "offline-seed"
    shutil.copytree(seed, offline)
    keys_path = offline / "keys.json"
    keys = json.loads(keys_path.read_text())
    keys["keys"] = [
        key for key in keys["keys"] if key["description"] == "Admin API Key"
    ]
    keys_path.write_text(json.dumps(keys))
    (offline / "key_material.json").unlink()
    reset_control = args.evidence / "offline-reset-control"
    shutil.copytree(offline, reset_control)
    reset = reset_key(binary, reset_control)
    assert reset.returncode == 0 and reset.stdout, (
        "legacy offline-reset control must succeed"
    )
    fixtures = {
        "future-geo": json.dumps(
            {"version": 1, "requiredFeatures": ["geo_lossless_v1"]}
        ),
        "future-resume": json.dumps(
            {"version": 1, "requiredFeatures": ["import_resume_upsert_v1"]}
        ),
        "future-version": '{"version":2,"requiredFeatures":[]}',
        "unknown-field": '{"version":1,"requiredFeatures":[],"optional":true}',
        "malformed": "{",
        "oversize": '{"version":1,"requiredFeatures":[]}' + " " * 65536,
        "symlink": None,
        "directory": None,
    }
    results = []
    for label, raw in fixtures.items():
        folder = args.evidence / label
        shutil.copytree(offline, folder)
        retired = folder / ".retired_indexes" / "gate-proof"
        retired.mkdir(parents=True)
        (retired / "keep.txt").write_text(
            "startup cleanup must not touch unsupported data"
        )
        marker = folder / MARKER
        if label == "directory":
            marker.mkdir()
        elif label == "symlink":
            outside = args.evidence / "outside-format.json"
            outside.write_text('{"version":1,"requiredFeatures":["geo_lossless_v1"]}')
            marker.symlink_to(outside)
        else:
            marker.write_text(raw)
        before = snapshot(folder)
        reset = reset_key(binary, folder)
        reset_refused = reset.returncode != 0
        reset_diagnostic = b"unsupported engine data format" in reset.stderr
        reset_unchanged = snapshot(folder) == before
        refused = False
        expected_error = False
        try:
            engine = Engine(binary, folder, ENV)
        except RuntimeError as error:
            refused = True
            expected_error = "unsupported engine data format" in str(error)
        else:
            engine.close()
        unchanged = snapshot(folder) == before
        row = {
            "case": label,
            "resetRefused": reset_refused,
            "resetFormatDiagnostic": reset_diagnostic,
            "resetBytesAndNamesUnchanged": reset_unchanged,
            "refusedBeforeServing": refused,
            "formatDiagnostic": expected_error,
            "bytesAndNamesUnchanged": unchanged,
        }
        results.append(row)
        print(json.dumps(row), flush=True)
    receipt = {
        "binarySha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "legacyReadWrite": True,
        "legacyOfflineReset": True,
        "emptyRequirementsReadWrite": True,
        "cases": results,
    }
    (args.evidence / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    assert all(
        all(
            row[k]
            for k in (
                "resetRefused",
                "resetFormatDiagnostic",
                "resetBytesAndNamesUnchanged",
                "refusedBeforeServing",
                "formatDiagnostic",
                "bytesAndNamesUnchanged",
            )
        )
        for row in results
    ), "unsupported format must refuse before any startup mutation"


if __name__ == "__main__":
    main()
