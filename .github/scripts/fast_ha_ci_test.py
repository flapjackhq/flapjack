"""Protect the single-build handoff and complete PR protocol-test graph."""
from pathlib import Path
import unittest
import os
import signal
import subprocess
import tempfile
import json
import sys
from private_candidate_parity_test import parser, ROOT


class FastHaCI(unittest.TestCase):
    def setUp(self):
        self.text = (ROOT / ".github/workflows/private-ci.yml").read_text()
        self.jobs = parser._jobs_from_workflow(self.text)

    def test_one_fault_build_is_shared_by_parallel_consumers(self):
        self.assertIn("ha-build", set(self.jobs), "protocol tests need a shared artifact builder")
        build, tests = self.jobs["ha-build"], self.jobs["ha"]
        self.assertEqual(self.text.count("Build fault-test engine"), 1)
        self.assertIn("actions/upload-artifact@", build)
        self.assertIn("ha-fault-engine", build)
        self.assertIn("actions/download-artifact@", tests)
        self.assertIn("ha-fault-engine", tests)
        self.assertIn("ha-build", parser._job_needs(tests))
        self.assertIn("matrix.shard", tests)
        self.assertIn("--shard", tests)
        self.assertNotIn("cargo build", tests)
        self.assertIn("--no-fail-fast", self.jobs["rust-all"] if "--no-fail-fast" in self.jobs["rust-all"] else (ROOT / ".github/workflows/rust-tests.yml").read_text())

    def test_geo_and_format_gates_run_on_private_and_shared_ci(self):
        shared = parser._jobs_from_workflow((ROOT / '.github/workflows/ci.yml').read_text())
        for job, condition, binary in (
            (self.jobs['ha'], '        if: matrix.shard == 1', '$HA_TEST_BINARY'),
            (shared['build-server'], None, 'engine/target/debug/flapjack'),
        ):
            start = job.index('      - name: Geo oracle and format refusal gates\n')
            end = job.index('\n      - ', start + 1)
            step = job[start:end]
            self.assertEqual([line for line in step.splitlines() if line.strip().startswith('if:')],
                             [] if condition is None else [condition])
            argument = '"$HA_TEST_BINARY"' if binary.startswith('$') else binary
            runs = [line.strip() for line in step.splitlines() if line.strip().startswith('run:')]
            self.assertEqual(runs, ['run: python3 engine/tests/run_geo_test_gates.py --binary ' + argument + ' --evidence "$RUNNER_TEMP/geo-test-gates"'])
            self.assertIn('path: ${{ runner.temp }}/geo-test-gates/**/receipt.json', job)

    def test_main_push_runs_protocol_cases_using_the_shared_artifact(self):
        def enabled(job, event, needed="true", repo="gridl-dev/flapjack_dev"):
            condition = next(line.strip()[4:] for line in job.splitlines()
                             if line.strip().startswith("if:"))
            expression = condition.replace("github.repository", repr(repo)).replace(
                "github.event_name", repr(event)).replace(
                "needs.paths.outputs.rust-needed", repr(needed))
            return eval(expression.replace("&&", " and ").replace("||", " or "), {"__builtins__": {}})
        for name in ("ha-build", "ha"):
            for event in ("pull_request", "workflow_dispatch", "push"):
                self.assertTrue(enabled(self.jobs[name], event), (name, event))
            self.assertFalse(enabled(self.jobs[name], "push", needed="false"))
            self.assertFalse(enabled(self.jobs[name], "push", repo="another/repo"))
        self.assertFalse(enabled(self.jobs["ha"], "merge_group"))
        if "fenced-first-hop" in self.jobs:
            self.assertTrue(enabled(self.jobs["ha-build"], "merge_group"), "the fenced queue hop needs its builder")
        upload = self.jobs["ha-build"].split("actions/upload-artifact@", 1)[1]
        self.assertNotIn("if:", upload, "main's protocol consumers also need the binary")

    def test_protected_gate_waits_for_every_pr_test_family(self):
        self.assertTrue({"ha-build", "ha", "rust-all"}.issubset(parser._job_needs(self.jobs["check"])))

    def test_protocol_inputs_are_checked_on_every_consumer(self):
        self.assertIn("verify_ha_artifact.py", self.jobs["ha"])
        self.assertIn("github.sha", self.jobs["ha"])

    def test_every_protocol_partition_is_wired_without_filtering_or_cancellation(self):
        tests = self.jobs["ha"]
        self.assertIn("shard: [1, 2, 3, 4, 5, 6, 7, 8]", tests)
        self.assertIn('--shard "${{ matrix.shard }}/8"', tests)
        self.assertIn("fail-fast: false", tests)
        self.assertNotIn("--tests", tests)

    def test_private_vector_partitions_default_to_standard_runners_and_bind_the_group_plan(self):
        workflow = (ROOT / ".github/workflows/rust-tests.yml").read_text()
        jobs = parser._jobs_from_workflow(workflow)
        self.assertIn("runs-on: ${{ matrix.runner || 'ubuntu-latest' }}", jobs["test"])
        self.assertIn("include: ${{ fromJSON(needs.build.outputs.groups || '[]') }}", jobs["test"])
        self.assertIn("group-binaries: true", self.jobs["rust-all"])
        self.assertIn("[1,2,3,4,5,6,7,8,9,10,11,12]", self.jobs["rust-all"])
        self.assertIn("shard: ${{ fromJSON(needs.build.outputs.partitions) }}", jobs["test"])
        self.assertIn('hash:${SHARD}/${SHARD_COUNT}', jobs["test"])
        self.assertIn("SHARD_COUNT: ${{ needs.build.outputs.partition-count }}", jobs["test"])
        self.assertIn("python3 .github/scripts/rust_partitions.py", jobs["build"])

    def test_split_task_protocol_shard_gets_bounded_capacity_without_runner_waves(self):
        self.assertIn("runs-on: ubuntu-latest", self.jobs["ha"])
        self.assertNotIn("flapjack-archive-8", self.jobs["ha"])
        self.assertIn("runs-on: ubuntu-latest", self.jobs["ha-build"])
        self.assertIn("CARGO_BUILD_JOBS: 2", self.jobs["ha-build"])

    def test_vector_archive_is_compact_and_disk_cleanup_overlaps_download(self):
        workflow = (ROOT / ".github/workflows/rust-tests.yml").read_text()
        jobs = parser._jobs_from_workflow(workflow)
        self.assertIn("prepare_test_binaries.py", jobs["build"])
        self.assertIn("--list-type binaries-only", jobs["build"])
        tests = jobs["test"]
        self.assertIn("nohup bash", tests)
        self.assertLess(tests.index("Free disk space"), tests.index("actions/download-artifact@"))
        self.assertLess(tests.index("actions/download-artifact@"), tests.index("Require completed disk cleanup"))
        self.assertLess(tests.index("Require completed disk cleanup"), tests.index("Install audit tools"))

    def test_archive_roundtrip_gets_valid_jobs_despite_empty_lane_default(self):
        workflow = (ROOT / ".github/workflows/rust-tests.yml").read_text()
        block = parser._jobs_from_workflow(workflow)["build"]
        start = block.index("      - name: Prove grouped archives preserve executable and case coverage")
        end = block.index("\n      - ", start + 1)
        command = block[start:end].split("        run: ", 1)[1].strip()
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "python3"
            probe.write_text("#!" + sys.executable + "\nimport os,json,sys\n"
                'print(json.dumps({"jobs":os.environ.get("CARGO_BUILD_JOBS"),'
                '"proof":os.environ.get("GROUP_ARCHIVE_ROUNDTRIP"),"args":sys.argv[1:]}))\n')
            probe.chmod(0o755)
            env = {**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"],
                   "RUNNER_TEMP": tmp, "CARGO_BUILD_JOBS": ""}
            result = subprocess.run(["bash", "-e", "-c", command], env=env,
                                    capture_output=True, text=True, check=True)
            actual = json.loads(result.stdout)
            self.assertEqual(actual["jobs"], "2", "Cargo rejects the lane's empty build-job default")
            self.assertEqual(actual["proof"], "1")
            self.assertEqual(actual["args"], [str(Path(tmp) / "group_test_archives_test.py")])

    def test_measured_capacity_skips_unnecessary_cleanup_and_refuses_bad_inputs(self):
        workflow = (ROOT / ".github/workflows/rust-tests.yml").read_text()
        block = parser._jobs_from_workflow(workflow)["test"]
        start = block.index("      - name: Ensure capacity for the selected executable group")
        end = block.index("\n      - ", start + 1)
        command = "\n".join(line[10:] for line in block[start:end].split("        run: |\n", 1)[1].splitlines())
        original = "sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc /opt/hostedtoolcache"
        self.assertIn(original, command)
        safe = command.replace(original, 'touch "$RUNNER_TEMP/cleanup-ran"').replace("sudo apt-get clean", "true").replace("df -h .", "true")
        self.assertNotIn("sudo ", safe)
        for responses in ([0], [3, 0], [3, 3], [1]):
            with self.subTest(responses=responses), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                probe = root / "python3"
                probe.write_text("#!" + sys.executable + "\nimport os,json,sys\nfrom pathlib import Path\n"
                    'root=Path(os.environ["RUNNER_TEMP"]);p=root/"calls"\n'
                    'assert sys.argv[1:]==[str(root/"group_test_archives.py"),"capacity","group-plan.json","1"]\n'
                    'n=int(p.read_text()) if p.exists() else 0;p.write_text(str(n+1))\n'
                    'sys.exit(json.loads(os.environ["CAPACITY_RESPONSES"])[n])\n')
                probe.chmod(0o755)
                env = {**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"],
                       "RUNNER_TEMP": tmp, "SHARD": "1", "CAPACITY_RESPONSES": json.dumps(responses)}
                result = subprocess.run(["bash", "-e", "-c", safe], env=env, capture_output=True)
                self.assertEqual(result.returncode == 0, responses[-1] == 0)
                self.assertEqual((root / "cleanup-ran").exists(), responses[0] == 3)
                self.assertEqual(int((root / "calls").read_text()), len(responses))

    def test_background_cleanup_is_joined_and_failure_cannot_be_hidden(self):
        workflow = (ROOT / ".github/workflows/rust-tests.yml").read_text()
        block = parser._jobs_from_workflow(workflow)["test"]
        def run_block(name):
            start = block.index("      - name: " + name)
            end = block.find("\n      - ", start + 1)
            step = block[start:] if end < 0 else block[start:end]
            lines = step.splitlines()
            first = lines.index("        run: |") + 1
            return "\n".join(line[10:] for line in lines[first:])
        cleanup = run_block("Free disk space")
        join = run_block("Require completed disk cleanup")
        original = "sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc /opt/hostedtoolcache"
        self.assertIn(original, cleanup)
        for succeeds in (True, False):
            with self.subTest(succeeds=succeeds), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "to-remove").mkdir()
                action = 'rm -rf "$RUNNER_TEMP/to-remove"' if succeeds else "false"
                gated = 'until test -f "$RUNNER_TEMP/release"; do sleep 0.01; done; ' + action
                safe = cleanup.replace(original, gated).replace("sudo apt-get clean", "true").replace("df -h .", "true")
                self.assertNotIn("sudo ", safe, "never run host cleanup in this test")
                env = {**os.environ, "RUNNER_TEMP": tmp}
                process = subprocess.Popen(["bash", "-e", "-c", safe], env=env,
                    cwd=tmp, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
                joined = False
                try:
                    process.communicate(timeout=2)
                    self.assertEqual(process.returncode, 0)
                    self.assertFalse((root / "disk-cleanup.status").exists(), "cleanup must still be independent of the completed start step")
                    (root / "release").touch()
                    result = subprocess.run(["bash", "-e", "-c", join], env=env, cwd=tmp,
                        capture_output=True, timeout=5)
                    joined = (root / "disk-cleanup.status").exists()
                    self.assertTrue(joined)
                    self.assertEqual(result.returncode == 0, succeeds)
                    self.assertEqual((root / "disk-cleanup.status").read_text().strip(), "0" if succeeds else "1")
                    self.assertEqual((root / "to-remove").exists(), not succeeds)
                finally:
                    if not joined:
                        try:
                            os.killpg(process.pid, signal.SIGTERM)
                        except ProcessLookupError:
                            pass

    def test_shared_debug_engine_keeps_its_dashboard_runtime_fixture(self):
        self.assertIn("mkdir -p engine/dashboard/dist/assets", self.jobs["ha"])
        self.assertIn("engine/dashboard/dist/index.html", self.jobs["ha"])


if __name__ == "__main__":
    unittest.main()
