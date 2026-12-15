"""Exercise the packaging feature check used by the real HA candidate lane."""
import json
import hashlib
import os
import tempfile
from pathlib import Path
import subprocess
import unittest

HELPER = Path(__file__).resolve().parents[1] / "package/build_release_artifact"


class FeatureCheck(unittest.TestCase):
    def test_release_and_fault_candidate_use_same_closed_packaging_check(self):
        release = [
            "analytics", "axum-support", "decompound", "fence_control_settle",
            "memory-stats", "openapi", "s3-snapshots", "vector-search",
        ]
        cases = [
            (release, False, True),
            (sorted(release + ["fault-injection"]), True, True),
            ([f for f in release if f != "fence_control_settle"], False, False),
            (sorted(release + ["unexpected"]), False, False),
            (sorted(release + ["fault-injection"]), False, False),
            (release, True, False),
        ]
        for features, fault, succeeds in cases:
            with self.subTest(features=features, fault=fault):
                args = ["bash", str(HELPER), "--check-build-features", "public-all",
                        "x86_64-unknown-linux-musl"]
                if fault:
                    args.append("--fault-test")
                result = subprocess.run(
                    args, input=json.dumps({"features": features}), text=True,
                    capture_output=True, check=False,
                )
                self.assertEqual(result.returncode == 0, succeeds, result.stderr)

    def test_normal_manifest_stage_checks_features_without_another_interpreter(self):
        source = HELPER.read_text()
        start = source.index('python3 - "$MANIFEST_PATH" "$ARCHIVE_PATH" "$CHECKSUM_PATH"')
        end = source.index("\nPY\n", start) + 4
        stage = source[start:end]
        features = ["analytics", "axum-support", "decompound", "fence_control_settle",
                    "memory-stats", "openapi", "s3-snapshots", "vector-search"]
        for actual, succeeds in [(features, True), ([f for f in features if f != "fence_control_settle"], False)]:
            with self.subTest(features=actual), tempfile.TemporaryDirectory(prefix="flapjack-feature-stage-") as tmp:
                root = Path(tmp)
                archive = root / "flapjack-x86_64-unknown-linux-musl.tar.gz"
                archive.write_bytes(b"hermetic packaging-stage fixture")
                digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                checksum = root / (archive.name + ".sha256")
                checksum.write_text(f"{digest}  {archive.name}\n")
                target = "x86_64-unknown-linux-musl"
                sha = "a" * 40
                manifest = root / "manifest.json"
                manifest.write_text(json.dumps({
                    "schemaVersion": 2,
                    "artifact": {"target": target, "profile": "release", "file": archive.name, "sha256": digest},
                    "build": {"target": target, "profile": "release", "revision": sha,
                              "revisionKnown": True, "dirty": False, "dirtyKnown": True, "features": actual},
                    "compatibility": {"target": target},
                }))
                probe = root / "extra-interpreter"
                script = 'check_build_features() { printf called > "$FEATURE_STAGE_PROBE"; cat >/dev/null; }\n' + stage
                env = {**os.environ, "MANIFEST_PATH": str(manifest), "ARCHIVE_PATH": str(archive),
                       "CHECKSUM_PATH": str(checksum), "TARGET": target, "SOURCE_SHA": sha,
                       "EXPECTED_CORE_FEATURES": ",".join(features), "FEATURE_STAGE_PROBE": str(probe)}
                result = subprocess.run(["bash", "-euo", "pipefail", "-c", script], env=env,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, succeeds, result.stderr)
                if not succeeds:
                    self.assertIn("manifest build features differ from the closed profile", result.stderr)
                self.assertFalse(probe.exists(), "normal packaging must check features in its existing Python stage")


if __name__ == "__main__":
    unittest.main()
