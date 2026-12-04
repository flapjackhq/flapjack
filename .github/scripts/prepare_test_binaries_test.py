"""Archived test programs must still run, and manifests cannot escape target/."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from prepare_test_binaries import prepare_binaries

class PrepareBinaries(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.target = self.root / "target"
        self.binary = self.target / "debug/deps/specimen"
        self.binary.parent.mkdir(parents=True)
        source = self.root / "specimen.c"
        source.write_text('#include <stdio.h>\nstatic int twice(int n){return n*2;}\nint main(void){printf("value=%d\\n",twice(21));return 0;}\n')
        subprocess.run(["cc", "-g", str(source), "-o", str(self.binary)], check=True)
        self.fixture = self.target / "debug/flapjack"
        shutil.copy2(self.binary, self.fixture)
        self.metadata = {"rust-build-meta": {"target-directory": str(self.target), "non-test-binaries": {
            "fixture": [{"kind": "bin-exe", "path": "debug/flapjack"}]}},
            "rust-binaries": {"specimen": {"binary-path": str(self.binary)}}}

    def test_stripping_keeps_program_output_exit_status_and_every_binary(self):
        before = subprocess.check_output([str(self.binary)])
        size = self.binary.stat().st_size + self.fixture.stat().st_size
        result = prepare_binaries(self.metadata, self.target)
        self.assertEqual(result["binaries"], 2, "the fixture is deduplicated, not omitted")
        self.assertEqual(result["before_bytes"], size)
        self.assertLess(result["after_bytes"], size)
        for binary in (self.binary, self.fixture):
            self.assertEqual(subprocess.check_output([str(binary)]), before)
        self.assertEqual(before, b"value=42\n")

    def test_outside_path_is_refused_before_any_binary_changes(self):
        outside = self.root / "outside"
        shutil.copy2(self.binary, outside)
        self.metadata["rust-binaries"]["escape"] = {"binary-path": str(outside)}
        before = {p: hashlib.sha256(p.read_bytes()).digest() for p in (self.binary, outside)}
        with self.assertRaises(ValueError):
            prepare_binaries(self.metadata, self.target)
        for path, digest in before.items():
            self.assertEqual(hashlib.sha256(path.read_bytes()).digest(), digest)

    def test_wrong_target_empty_inventory_and_missing_fixture_are_refused(self):
        with self.assertRaises(ValueError):
            prepare_binaries(self.metadata, self.root)
        self.metadata["rust-binaries"] = {}
        with self.assertRaises(ValueError):
            prepare_binaries(self.metadata, self.target)
        self.metadata["rust-binaries"] = {"specimen": {"binary-path": str(self.binary)}}
        self.fixture.unlink()
        with self.assertRaises(ValueError):
            prepare_binaries(self.metadata, self.target)

if __name__ == "__main__":
    unittest.main()
