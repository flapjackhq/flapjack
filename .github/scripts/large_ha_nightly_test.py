"""Exercise the real gate's finalization without allocating the 3 GiB fixture."""
import ast
from pathlib import Path
from types import SimpleNamespace
import unittest


ROOT = Path(__file__).resolve().parents[2]
GATE = ROOT / "engine/tests/large_ha_nightly/snapshot_gate.py"


class NightlyVerdictTests(unittest.TestCase):
    def finish(self, result, *, cleanup_error=False, network_failure=False):
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        index, gate = next(
            (i, node) for i, node in reversed(list(enumerate(tree.body)))
            if isinstance(node, ast.Try)
        )
        # This is the actual end-of-process path, with only external resource
        # adapters replaced. A recorded red gate used to exit successfully.
        code = compile(ast.Module(body=gate.finalbody + tree.body[index + 1:],
                                  type_ignores=[]), str(GATE), "exec")
        saved = []

        def close(_engine):
            if cleanup_error:
                raise RuntimeError("controlled owned-engine cleanup failure")

        scope = {
            "safety": False, "result": result, "processes": [],
            "engines": [object()] if cleanup_error else [], "close": close,
            "subprocess": SimpleNamespace(run=lambda *_a, **_k: SimpleNamespace(returncode=int(network_failure)), DEVNULL=-3),
            "shutil": SimpleNamespace(rmtree=lambda _path: None),
            "network": "owned-nightly-test", "work": Path("owned-nightly-test"),
            "save": lambda: saved.append(dict(result)),
            "sys": __import__("sys"),
        }
        try:
            exec(code, scope)
        except SystemExit as error:
            return error.code, result, saved
        return 0, result, saved

    def test_successful_gate_exits_green(self):
        code, _, saved = self.finish({"pass": True, "failures": []})
        self.assertEqual(code, 0)
        self.assertTrue(saved)

    def test_recorded_write_failure_exits_red(self):
        code, result, _ = self.finish({
            "pass": False, "failures": ["failed write or timeout with workers=8"]})
        self.assertNotEqual(code, 0, "a failed gate must fail the hosted step")
        self.assertFalse(result["pass"])

    def test_recorded_hold_failure_exits_red(self):
        code, _, _ = self.finish({
            "pass": False, "failures": ["snapshot hold exceeded2000ms"]})
        self.assertNotEqual(code, 0)

    def test_truthy_nonboolean_verdict_is_not_accepted(self):
        code, _, _ = self.finish({"pass": "false", "failures": []})
        self.assertNotEqual(code, 0)

    def test_owned_cleanup_failure_exits_red(self):
        code, result, _ = self.finish({"pass": True, "failures": []}, cleanup_error=True)
        self.assertNotEqual(code, 0)
        self.assertEqual(result["cleanupErrors"], ["controlled owned-engine cleanup failure"])

    def test_network_cleanup_failure_exits_red(self):
        code, result, _ = self.finish({"pass": True, "failures": []}, network_failure=True)
        self.assertNotEqual(code, 0)
        self.assertIn("owned fixture network cleanup failed", result["cleanupErrors"])

    def test_kernel_oom_evidence_exits_red(self):
        code, result, _ = self.finish({
            "pass": True, "failures": [],
            "engineMemory": [{"kernel": {"peak_memory_bytes": 1500 * 1024**2,
                                           "memory_events": {"oom_kill": 1}}}]})
        self.assertNotEqual(code, 0)
        self.assertFalse(result["pass"])
        self.assertEqual(result["oomKills"], 1)


class PrivateNightlyGuardTests(unittest.TestCase):
    def test_mirrored_jobs_only_run_on_private_main(self):
        import re
        text = (ROOT / ".github/workflows/large-ha-nightly.yml").read_text()
        jobs = text.split("\njobs:\n", 1)[1]
        blocks = re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)", jobs,
                            re.MULTILINE | re.DOTALL)
        self.assertTrue(blocks)
        for name, block in blocks:
            guard = re.search(r"^    if: (.+)$", block, re.MULTILINE)
            self.assertIsNotNone(guard, name)
            expression = ast.parse(guard.group(1).replace("&&", " and ").replace("||", " or "), mode="eval")
            for repository, ref, allowed in [
                ("gridl-dev/flapjack_dev", "refs/heads/main", True),
                ("flapjackhq/flapjack", "refs/heads/main", False),
                ("gridl-dev/flapjack_dev", "refs/heads/feature", False),
                ("gridl-dev/flapjack_dev", "refs/pull/1/merge", False),
            ]:
                github = {"repository": repository, "ref": ref}

                def value(node):
                    if isinstance(node, ast.Constant):
                        return node.value
                    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id == "github":
                        return github[node.attr]
                    if isinstance(node, ast.BoolOp):
                        operands = [value(item) for item in node.values]
                        if isinstance(node.op, ast.And):
                            return all(operands)
                        if isinstance(node.op, ast.Or):
                            return any(operands)
                    if isinstance(node, ast.Compare) and len(node.ops) == 1 and isinstance(node.ops[0], ast.Eq):
                        return value(node.left) == value(node.comparators[0])
                    raise AssertionError("unsupported private workflow guard")

                with self.subTest(job=name, repository=repository, ref=ref):
                    self.assertIs(value(expression.body), allowed)



class RestoredEngineControlTests(unittest.TestCase):
    def test_restored_engines_use_selected_build_on_the_same_archive(self):
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        start = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "start")
        for native in [False, True]:
            with self.subTest(native=native), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                calls = []

                class FakeEngine:
                    def __init__(self, binary, _folder, _configuration, **_options):
                        self.base = "http://owned.invalid"
                        calls.append((binary, getattr(type(self), "target_volume", None)))

                primary = root / "new/release/flapjack"
                restored = root / "old/release/flapjack"
                output = root / "output"
                output.mkdir()
                scope = {
                    "A": SimpleNamespace(output=output, binary=primary, restored_binary=restored,
                                         native_smoke=native, scenario="replace", follower_control_seconds=900),
                    "Engine": FakeEngine, "ContainerEngine": FakeEngine, "work": root / "data",
                    "env": {}, "engines": [], "network": "owned-control",
                    "request": lambda *_a, **_k: (202, b"{}", {}),
                    "state": lambda _e: {"state": "following", "end_confirmed_at_ms": 1},
                    "until": lambda predicate, *_a: self.assertTrue(predicate()),
                    "identity": {}, "bucket": "owned", "prefix": "owned/",
                    "store": SimpleNamespace(region="owned"),
                }
                exec(compile(ast.Module(body=[start], type_ignores=[]), str(GATE), "exec"), scope)
                scope["start"]("primary")
                scope["start"]("first-follower")
                scope["start"]("normal-follower-2")
                self.assertEqual([call[0] for call in calls], [primary, restored, restored])
                if not native:
                    self.assertEqual([call[1] for call in calls], [str(primary.parents[1]), str(restored.parents[1]), str(restored.parents[1])])

    def test_mixed_source_cannot_be_used_for_qualification(self):
        import subprocess
        import sys
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "must-not-create"
            call = subprocess.run([sys.executable, str(GATE), "missing-primary", "--output", str(output),
                                   "--scenario", "replace", "--restored-binary", "missing-old"],
                                  capture_output=True, text=True)
            self.assertNotEqual(call.returncode, 0)
            self.assertIn("requires the non-qualifying", call.stderr)
            self.assertFalse(output.exists())

    def test_artifact_identity_records_each_actual_binary(self):
        import hashlib
        import json
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "artifact_identity")
        calls = []
        def probe(command, **_options):
            calls.append(command)
            return json.dumps({"profile": "release", "revision": str(command[6])})
        scope = {"A": SimpleNamespace(native_smoke=False), "json": json, "hashlib": hashlib,
                 "ContainerEngine": SimpleNamespace(image="owned-runtime"),
                 "subprocess": SimpleNamespace(check_output=probe)}
        exec(compile(ast.Module(body=[function], type_ignores=[]), str(GATE), "exec"), scope)
        with tempfile.TemporaryDirectory() as directory:
            for name, contents in [("new", b"new-build"), ("old", b"old-build")]:
                binary = Path(directory).resolve() / name / "release/flapjack"
                binary.parent.mkdir(parents=True)
                binary.write_bytes(contents)
                result = scope["artifact_identity"](binary)
                self.assertEqual(result["artifactSha256"], hashlib.sha256(contents).hexdigest())
                self.assertIn(str(binary.parents[1]) + ":/ha-target:ro", calls[-1])

    def test_docker_refuses_a_path_other_than_the_executable_it_launches(self):
        import hashlib
        import json
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "artifact_identity")
        calls = []
        scope = {"A": SimpleNamespace(native_smoke=False), "json": json, "hashlib": hashlib,
                 "ContainerEngine": SimpleNamespace(image="owned-runtime"),
                 "subprocess": SimpleNamespace(check_output=lambda *_a, **_k: calls.append(True) or '{"profile":"release"}')}
        exec(compile(ast.Module(body=[function], type_ignores=[]), str(GATE), "exec"), scope)
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory).resolve() / "release/flapjack-pre236"
            binary.parent.mkdir()
            binary.write_bytes(b"selected-but-not-executed")
            (binary.parent / "flapjack").write_bytes(b"wrong-neighbor")
            with self.assertRaisesRegex(ValueError, "release/flapjack"):
                scope["artifact_identity"](binary)
            self.assertEqual(calls, [], "reject before starting the wrong neighboring binary")


class ActiveSegmentByteTests(unittest.TestCase):
    extensions = ("idx", "pos", "fast", "fieldnorm", "term", "store")

    def fixture(self, root, segment, size, *, deletes=None, opstamp=1):
        import json
        for extension in self.extensions:
            (root / f"{segment}.{extension}").write_bytes(b"x" * size)
        if deletes:
            (root / f"{segment}.{deletes['opstamp']}.del").write_bytes(b"deleted")
        (root / "meta.json").write_text(json.dumps({"segments":[{
            "segment_id":segment,"max_doc":3,"deletes":deletes}],"opstamp":opstamp}))

    def observe(self, root):
        import contextlib
        import io
        import json
        import re
        import runpy
        import sys
        from unittest.mock import patch
        helper = ROOT / "engine/tests/large_ha_nightly/active_bytes.py"
        out = io.StringIO()
        with patch.object(sys,"argv",["active_bytes",str(root)]), contextlib.redirect_stdout(out):
            if helper.exists():
                runpy.run_path(str(helper),run_name="__main__")
            else:
                source=(ROOT / "engine/tests/large_ha_nightly/gate_client.mjs").read_text()
                match=re.search(r"'python3','-c',(\"(?:[^\"\\]|\\.)*\")",source)
                self.assertIsNotNone(match,"exercise the current embedded observer")
                exec(json.loads(match.group(1)),{})
        return int(out.getvalue().strip())

    def test_live_byte_observation_restarts_only_after_metadata_changes(self):
        import tempfile
        from unittest.mock import patch
        old="a"*32;new="b"*32
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);self.fixture(root,old,11)
            original=Path.stat;swapped=False
            def stat(path,*args,**kwargs):
                nonlocal swapped
                result=original(path,*args,**kwargs)
                if path.name==old+".term" and not swapped:
                    swapped=True
                    self.fixture(root,new,23,deletes={"opstamp":42,"num_deleted_docs":1},opstamp=2)
                    for extension in self.extensions:(root/f"{old}.{extension}").unlink()
                return result
            with patch.object(Path,"stat",stat):
                self.assertEqual(self.observe(root),6*23+len(b"deleted"))
            self.assertTrue(swapped)

    def test_stable_missing_referenced_file_is_an_error(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);segment="a"*32;self.fixture(root,segment,11)
            missing=root/f"{segment}.term";missing.unlink()
            with self.assertRaises(FileNotFoundError) as error:self.observe(root)
            self.assertEqual(Path(error.exception.filename),missing)

    def test_unreferenced_and_temporary_files_do_not_inflate_active_bytes(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);segment="a"*32;self.fixture(root,segment,11)
            (root/f"{segment}.temporary").write_bytes(b"x"*1000)
            (root/("b"*32+".idx")).write_bytes(b"x"*1000)
            self.assertEqual(self.observe(root),6*11)

    def test_missing_published_delete_component_is_an_error(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);segment="a"*32
            self.fixture(root,segment,11,deletes={"opstamp":42,"num_deleted_docs":1})
            missing=root/f"{segment}.42.del";missing.unlink()
            with self.assertRaises(FileNotFoundError) as error:self.observe(root)
            self.assertEqual(Path(error.exception.filename),missing)

    def test_continuously_changing_metadata_never_returns_a_mixed_size(self):
        import json
        import tempfile
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);self.fixture(root,"a"*32,11)
            original=Path.read_bytes;reads=0
            def read(path):
                nonlocal reads
                data=original(path)
                if path.name=="meta.json":
                    reads+=1;meta=json.loads(data);meta["opstamp"]=reads;data=json.dumps(meta).encode()
                return data
            with patch.object(Path,"read_bytes",read),self.assertRaisesRegex(RuntimeError,"kept changing"):
                self.observe(root)
            self.assertEqual(reads,64,"exactly32bounded attempts, with no guessed byte count")


if __name__ == "__main__":
    unittest.main()
