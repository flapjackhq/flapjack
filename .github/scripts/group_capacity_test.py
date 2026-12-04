"""Use measured archive capacity, and refuse tampered or undersized inputs."""
import copy
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from group_test_archives import archive_plan, archive_footprint, capacity_budget, RUNTIME_RESERVE_BYTES


class GroupCapacity(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        tar = self.root / "payload.tar"
        self.payload = b"the allocated fixture bytes\n" * 100
        with tarfile.open(tar, "w") as output:
            member = tarfile.TarInfo("target/debug/specimen")
            member.size = len(self.payload)
            output.addfile(member, io.BytesIO(self.payload))
        self.archive = self.root / "archive-0.tar.zst"
        subprocess.run(["zstd", "-q", str(tar), "-o", str(self.archive)], check=True)
        metadata = {"rust-binaries": {}}
        for name, kind in (("specimen", "lib"), ("specimen::one", "test"), ("specimen::two", "test")):
            metadata["rust-binaries"][name] = {
                "binary-id": name, "kind": kind, "binary-path": str(self.archive)}
        self.plan = archive_plan(metadata, [1, 2, 3])
        self.plan["groups"][0]["footprint"] = archive_footprint(self.archive)

    def test_measured_tar_bytes_and_digest_drive_the_exact_capacity_boundary(self):
        footprint = self.plan["groups"][0]["footprint"]
        self.assertEqual(footprint["unpacked_bytes"], len(self.payload))
        self.assertEqual(footprint["sha256"], hashlib.sha256(self.archive.read_bytes()).hexdigest())
        self.assertEqual(footprint["archive_bytes"], self.archive.stat().st_size)
        required = len(self.payload) + RUNTIME_RESERVE_BYTES
        self.assertGreaterEqual(RUNTIME_RESERVE_BYTES, 8 * 1024**3)
        self.assertFalse(capacity_budget(self.plan, 1, self.archive, required)["needs_cleanup"])
        self.assertTrue(capacity_budget(self.plan, 1, self.archive, required - 1)["needs_cleanup"])
        self.assertEqual(capacity_budget(self.plan, 1, self.archive, required)["required_bytes"], required)

    def test_tampered_manifest_or_archive_is_refused_before_cleanup(self):
        for field, value in (("unpacked_bytes", -1), ("unpacked_bytes", True),
                             ("unpacked_bytes", 1.5), ("archive_bytes", -1),
                             ("archive_bytes", 100000), ("sha256", "0" * 64),
                             ("sha256", "not-a-digest")):
            plan = copy.deepcopy(self.plan)
            plan["groups"][0]["footprint"][field] = value
            with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                capacity_budget(plan, 1, self.archive, 10**12)
        plan = copy.deepcopy(self.plan)
        del plan["groups"][0]["footprint"]
        with self.assertRaises(ValueError):
            capacity_budget(plan, 1, self.archive, 10**12)
        self.archive.write_bytes(self.archive.read_bytes() + b"changed")
        with self.assertRaises(ValueError):
            capacity_budget(self.plan, 1, self.archive, 10**12)

    def test_invalid_compressed_tar_is_not_accepted_as_a_zero_size_archive(self):
        self.archive.write_bytes(b"not a compressed tar")
        with self.assertRaises((ValueError, tarfile.TarError, subprocess.CalledProcessError)):
            archive_footprint(self.archive)


if __name__ == "__main__":
    unittest.main()
