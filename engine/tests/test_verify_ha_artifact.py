"""A consumer may execute only the exact fault-engine artifact from its source."""
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from verify_ha_artifact import check_artifact


class HaArtifact(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.source = "a" * 40
        self.info = {"revision": self.source, "revisionKnown": True,
                     "features": ["fault-injection", "vector-search"], "profile": "debug"}
        self.binary()

    def binary(self):
        p = self.root / "flapjack"
        p.write_text("#!/bin/sh\nprintf '%s\\n' '" + json.dumps(self.info) + "'\n")
        p.chmod(0o755)

    def test_record_and_recheck_the_same_runtime_identity(self):
        check_artifact(self.root, self.source, record=True)
        check_artifact(self.root, self.source)

    def test_plain_server_mode_keeps_exact_source_bytes_and_vector_requirement(self):
        self.info['features'] = ['vector-search', 'fence_control_settle']
        self.binary()
        with self.assertRaises(ValueError):
            check_artifact(self.root, self.source, record=True)
        check_artifact(self.root, self.source, record=True, server=True)
        check_artifact(self.root, self.source, server=True)
        for key, value in (('revision', 'b' * 40), ('revisionKnown', False), ('features', [])):
            with self.subTest(field=key):
                before = self.info[key]
                self.info[key] = value
                self.binary()
                with self.assertRaises(ValueError):
                    check_artifact(self.root, self.source, record=True, server=True)
                self.info[key] = before
        self.binary()
        check_artifact(self.root, self.source, record=True, server=True)
        marker = self.root / 'must-not-execute'
        (self.root / 'flapjack').write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 1\n")
        with self.assertRaises(ValueError):
            check_artifact(self.root, self.source, server=True)
        self.assertFalse(marker.exists())

    def test_wrong_source_and_missing_fault_hooks_are_refused(self):
        for key, value in (("revision", "b" * 40), ("revisionKnown", False),
                           ("features", ["vector-search"]),
                           ("features", ["fault-injection"])):
            with self.subTest(field=key):
                before = self.info[key]
                self.info[key] = value
                self.binary()
                with self.assertRaises(ValueError):
                    check_artifact(self.root, self.source, record=True)
                self.info[key] = before

    def test_tampered_binary_or_manifest_is_refused(self):
        check_artifact(self.root, self.source, record=True)
        with (self.root / "flapjack").open("a") as f:
            f.write("# unexpected bytes\n")
        with self.assertRaises(ValueError):
            check_artifact(self.root, self.source)
        check_artifact(self.root, self.source, record=True)
        (self.root / "manifest.json").write_text("{}")
        with self.assertRaises(ValueError):
            check_artifact(self.root, self.source)

    def test_tampered_artifact_is_refused_before_execution(self):
        check_artifact(self.root, self.source, record=True)
        marker = self.root / "must-not-execute"
        binary = self.root / "flapjack"
        binary.write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 1\n")
        with self.assertRaises(ValueError):
            check_artifact(self.root, self.source)
        self.assertFalse(marker.exists())

    def test_consumer_finishes_binary_writeback_and_closes_its_descriptor(self):
        check_artifact(self.root, self.source, record=True)
        descriptors = []
        original = os.fsync
        def flush(descriptor):
            self.assertEqual(os.fstat(descriptor).st_ino, (self.root / "flapjack").stat().st_ino)
            descriptors.append(descriptor)
            original(descriptor)
        with patch("os.fsync", side_effect=flush):
            check_artifact(self.root, self.source)
        self.assertEqual(len(descriptors), 1)
        with self.assertRaises(OSError):
            os.fstat(descriptors[0])

    def test_writeback_failure_refuses_before_execution_and_closes_descriptor(self):
        check_artifact(self.root, self.source, record=True)
        descriptors = []
        def refuse(descriptor):
            descriptors.append(descriptor)
            raise OSError("binary writeback refused")
        with patch("os.fsync", side_effect=refuse), \
             patch("verify_ha_artifact.subprocess.check_output", return_value=json.dumps(self.info).encode()) as execute:
            with self.assertRaisesRegex(OSError, "binary writeback refused"):
                check_artifact(self.root, self.source)
        execute.assert_not_called()
        with self.assertRaises(OSError):
            os.fstat(descriptors[0])

    def test_linked_binary_is_refused_before_execution(self):
        outside = self.root / "outside"
        (self.root / "flapjack").rename(outside)
        (self.root / "flapjack").symlink_to(outside)
        with patch("verify_ha_artifact.subprocess.check_output", return_value=json.dumps(self.info).encode()) as execute:
            with self.assertRaisesRegex(ValueError, "regular file"):
                check_artifact(self.root, self.source, record=True)
        execute.assert_not_called()


if __name__ == "__main__":
    unittest.main()
