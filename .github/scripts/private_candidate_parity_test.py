"""Exercise the candidate workflow's real routing and protected gate decisions."""
import importlib.util
import copy
import shutil
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import textwrap
import unittest


ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "tier_contract", ROOT / "engine/tests/test_ci_test_tiers.py"
)
parser = importlib.util.module_from_spec(spec)
spec.loader.exec_module(parser)


class CandidateParity(unittest.TestCase):
    def setUp(self):
        self.ci = (ROOT / ".github/workflows/ci.yml").read_text()
        self.jobs = parser._jobs_from_workflow(self.ci)
        self.receipts = tempfile.TemporaryDirectory(); self.addCleanup(self.receipts.cleanup)
        for half in (1, 2):
            target = Path(self.receipts.name)/"rust-fast-ok"/f"rust-fast-ok-{half}"; target.mkdir(parents=True); (target/"rust-toolchain.toml").touch()

    def test_citation_oracle_selects_the_existing_mode_for_each_repository(self):
        step = re.search(
            r"^      - name: Public-ledger citation oracle\n(.*?)(?=^      - |\Z)",
            self.jobs["release-contracts"], re.MULTILINE | re.DOTALL,
        )
        self.assertIsNotNone(step)
        self.assertNotRegex(step[1], r"(?m)^        if:", "oracle must not be silently skipped")
        commands = re.findall(r"^        run: (.+)$", step[1], re.MULTILINE)
        self.assertEqual(len(commands), 1)
        expression = re.search(r"\$\{\{ (.+?) \}\}", commands[0])
        self.assertIsNotNone(expression)
        for repository, expected in [("flapjackhq/flapjack", "mirror"),
                                     ("gridl-dev/flapjack_dev", "dev-predictive")]:
            with self.subTest(repository=repository):
                condition = expression[1].replace("github.repository", repr(repository))
                mode = eval(condition.replace("&&", " and ").replace("||", " or "), {"__builtins__": {}})
                command = commands[0].replace(expression[0], mode)
                self.assertEqual(shlex.split(command), [
                    "bash", "engine/tests/validate_public_ledger_citations.sh", "--mode", expected,
                ])

    def route(self, repository, event, ref, private_main=False):
        body = re.search(
            r"^        run: \|\n((?:          .*\n|\n)+)",
            self.jobs["check-repo"], re.MULTILINE,
        )
        self.assertIsNotNone(body)
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            env = dict(os.environ, ACTUAL_REPOSITORY=repository, ACTUAL_EVENT=event,
                       ACTUAL_REF=ref, PRIVATE_MAIN=str(private_main).lower(), GITHUB_OUTPUT=str(output))
            subprocess.run(["bash", "-e", "-c", textwrap.dedent(body[1])],
                           env=env, check=True, capture_output=True, text=True)
            values = dict(line.split("=", 1) for line in output.read_text().splitlines())
            self.assertEqual(len(values), 1)
            return next(iter(values.values())) == "true"

    def public_gate(self, event, results, rust_needed="true"):
        block = self.jobs["public-candidate-gate"]
        body = re.search(r"          python3 - <<'PY'\n(.*?)^          PY$",
                         block, re.MULTILINE | re.DOTALL)
        self.assertIsNotNone(body)
        repository, name, ref, private_main = event
        env = dict(os.environ, ACTUAL_REPOSITORY=repository, ACTUAL_EVENT=name,
                   ACTUAL_REF=ref, PRIVATE_MAIN=str(private_main).lower(), NEEDS_JSON=json.dumps(results), RUST_NEEDED=rust_needed)
        return subprocess.run([sys.executable, "-c", textwrap.dedent(body[1])],
                              env=env, cwd=self.receipts.name, capture_output=True, text=True).returncode == 0

    def test_private_halves_need_success_receipts(self):
        upload = self.jobs["rust-tests-fast"].rsplit("      - ", 1)[1]
        condition = re.search(r"^if: (.+)$", upload, re.MULTILINE)[1]
        for success, half in ((False, 1), (False, 2), (True, 0), (True, 1), (True, 2)):
            expression = condition.replace("success()", str(success)).replace("always()", "True").replace("matrix.half", str(half)).replace("&&", " and ")
            self.assertEqual(eval(expression, {"__builtins__": {}}), success and half in (1, 2))
        context = ("gridl-dev/flapjack_dev", "push", "refs/heads/main", True)
        results = {name: {"result": "success"} for name in parser._job_needs(self.jobs["public-candidate-gate"])}
        for half in (1, 2):
            receipt = Path(self.receipts.name)/"rust-fast-ok"/f"rust-fast-ok-{half}"/"rust-toolchain.toml"
            receipt.unlink(); self.assertFalse(self.public_gate(context, results)); receipt.touch()

    def test_only_trusted_public_pushes_and_private_main_calls_run_candidate_jobs(self):
        for repository, event, ref, private_main, expected in [
            ("flapjackhq/flapjack", "push", "refs/heads/main", False, True),
            ("flapjackhq/flapjack", "push", "refs/heads/public-candidate/test", False, True),
            ("gridl-dev/flapjack_dev", "push", "refs/heads/main", True, True),
            ("gridl-dev/flapjack_dev", "push", "refs/heads/main", False, False),
            ("gridl-dev/flapjack_dev", "merge_group", "refs/heads/gh-readonly-queue/main/pr-1", True, False),
            ("gridl-dev/flapjack_dev", "pull_request", "refs/pull/1/merge", True, False),
            ("gridl-dev/flapjack_dev", "push", "refs/heads/other", True, False),
            ("flapjackhq/flapjack", "workflow_dispatch", "refs/heads/main", False, False),
            ("flapjackhq/flapjack", "push", "refs/heads/untrusted", False, False),
            ("elsewhere/fork", "push", "refs/heads/main", True, False),
        ]:
            with self.subTest(repository=repository, event=event, ref=ref, private_main=private_main):
                self.assertEqual(self.route(repository, event, ref, private_main), expected)

    def test_both_candidate_contexts_require_every_job_in_the_shared_graph(self):
        results = {name: {"result": "success"}
                   for name in parser._job_needs(self.jobs["public-candidate-gate"])}
        contexts = [
            ("flapjackhq/flapjack", "push", "refs/heads/public-candidate/test", False),
            ("gridl-dev/flapjack_dev", "push", "refs/heads/main", True),
        ]
        for context in contexts:
            with self.subTest(context=context):
                self.assertTrue(self.public_gate(context, results))
                for name in results:
                    for status in ["failure", "cancelled", "skipped"]:
                        changed = dict(results, **{name: {"result": status}})
                        self.assertFalse(self.public_gate(context, changed), (context, name, status))
                docs = dict(results, **{name: {"result": "skipped"}
                                       for name in ["rust-tests-fast", "rust-tests-all"]})
                self.assertTrue(self.public_gate(context, docs, "false"))

    def test_publisher_requires_latest_exact_main_ci_and_its_complete_aggregate(self):
        fixture = (ROOT / "scripts/tests/publish_public_candidate_test.sh").read_text()
        writer = "write_fake_gh() {" + fixture.split("write_fake_gh() {", 1)[1].split("\nwrite_debbie_wrapper()", 1)[0]
        source = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        script = 'set -e\n' + writer + '\nwrite_fake_gh "$FAKE_GH"\nsource "$GUARD_LIB"\nassert_private_candidate_ci_is_publishable gridl-dev/flapjack_dev "$SOURCE_SHA"\n'
        for mode in ["success", "missing", "failure", "cancelled", "running", "stale", "wrong-event",
                     "missing-gate", "skipped-gate", "newer-red", "unavailable", "rerun-gate"]:
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                env = dict(os.environ, GH_CI_MODE=mode, FIXTURE_DEV=str(ROOT), TOML_PYTHON=sys.executable,
                           FAKE_GH=directory+"/gh", GUARD_LIB=str(ROOT/"scripts/lib/publish_guard.sh"),
                           SOURCE_SHA=source, GH_LOG=directory+"/log", GH_STATE=directory+"/effect",
                           PATH=directory+os.pathsep+os.environ["PATH"])
                result = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0 if mode == "success" else 3, result.stderr)
                self.assertFalse((Path(directory)/"effect").exists(), "CI preflight is read-only")
        publisher = (ROOT/"scripts/publish_public_candidate.sh").read_text()
        self.assertLess(publisher.index('assert_private_candidate_ci_is_publishable "$DEV_REPO_SLUG" "$DEV_SHA"'),
                        publisher.index('work_root="$(mktemp'))

    def test_size_measurements_are_nightly_not_pull_request_prerequisites(self):
        private = parser._jobs_from_workflow((ROOT / '.github/workflows/private-ci.yml').read_text())
        self.assertNotIn('search-speed', private)
        nightly = parser._jobs_from_workflow((ROOT / '.github/workflows/large-ha-nightly.yml').read_text())
        self.assertIn('--known-red engine/tests/nightly_known_red.json', nightly['search'])

    def test_main_push_and_queue_reuse_the_existing_build_for_the_fenced_hop(self):
        self.assertIn("workflow_call", parser._workflow_events(self.ci))
        private = parser._jobs_from_workflow((ROOT / ".github/workflows/private-ci.yml").read_text())
        called = private.get("mirror-candidate", "")
        self.assertIn("uses: ./.github/workflows/ci.yml", called)
        self.assertIn("private-main: true", called)
        for name in ["ALGOLIA_APP_ID", "ALGOLIA_ADMIN_KEY"]:
            self.assertIn(name + ": ${{ secrets." + name + " }}", called)
        self.assertEqual(parser._job_needs(private["check"]), {"paths", "candidate", "core", "clippy", "ha-build", "ha", "rust-all", "fenced-first-hop"})
        def runs(block, repository, event, ref):
            condition = re.search(r"^    if: (.+)$", block, re.MULTILINE)
            self.assertIsNotNone(condition)
            expression = condition[1].replace("&&", " and ").replace("||", " or ")
            for actual, value in [("github.repository", "repository"), ("github.event_name", "event"),
                                  ("github.ref", "ref"), ("needs.paths.outputs.rust-needed", "'true'")]:
                expression = expression.replace(actual, value)
            return eval(expression, {"__builtins__": {}}, locals())
        for event, ref, expected in [("push", "refs/heads/main", True),
                                     ("pull_request", "refs/pull/1/merge", False),
                                     ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1", False)]:
            self.assertEqual(runs(called, "gridl-dev/flapjack_dev", event, ref), expected)
            # The shared main graph owns both archives; PRs retain their existing suite.
            self.assertEqual(runs(private["rust-all"], "gridl-dev/flapjack_dev", event, ref), event == "pull_request")
            self.assertEqual(runs(private["fenced-first-hop"], "gridl-dev/flapjack_dev", event, ref), event != "push")
            self.assertTrue(runs(private["ha-build"], "gridl-dev/flapjack_dev", event, ref))
        for name in parser._job_needs(self.jobs["public-candidate-gate"]):
            self.assertNotRegex(self.jobs[name], r"(?m)^      \S+: write$", name)



job_fixture_spec = importlib.util.spec_from_file_location(
    "release_job_fixture", ROOT / "engine/tests/test_release_candidate_ci.py")
job_fixtures = importlib.util.module_from_spec(job_fixture_spec)
job_fixture_spec.loader.exec_module(job_fixtures)


class PrivateReleaseJobMetadata(job_fixtures.JobEvidenceFixture, unittest.TestCase):
    def test_first_attempt_suite_evidence_proves_the_private_aggregate(self):
        result, calls = self.invoke(self.fixture(private=True), private=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(any('filter=all' in arg for call in calls for arg in call))

    def test_private_aggregate_must_be_unique_completed_and_successful(self):
        for field, value in (("name", "Not the aggregate"), ("status", "in_progress"),
                             ("conclusion", "failure")):
            f = self.fixture(private=True); f["checks"][0][field] = value
            with self.subTest(field=field):
                self.assertNotEqual(self.invoke(f, private=True)[0].returncode, 0)
        f = self.fixture(private=True); duplicate = copy.deepcopy(f["checks"][0]); duplicate["id"] = 2
        duplicate["details_url"] = duplicate["details_url"].replace("job/100", "job/101")
        f["checks"].append(duplicate)
        self.assertNotEqual(self.invoke(f, private=True)[0].returncode, 0)

    def test_private_fallback_rechecks_branch_and_success(self):
        for field, value in (("head_branch", "other"), ("conclusion", "failure")):
            f = self.fixture(private=True); f["raw_override"] = {field: value}
            with self.subTest(field=field):
                self.assertNotEqual(self.invoke(f, private=True)[0].returncode, 0)

    def test_reruns_still_use_their_successful_attempt_specific_jobs(self):
        f = self.fixture(private=True); f["run"]["run_attempt"] = 2; f["jobs_error"] = None
        f["jobs"] = [{"name": "Public candidate gate", "status": "completed", "conclusion": "success"}]
        result, calls = self.invoke(f, private=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any('/attempts/2/jobs?' in arg for call in calls for arg in call))
        self.assertFalse(any('/check-suites/' in arg for call in calls for arg in call))

    def test_shared_controls_need_only_the_public_projection(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); (root / "engine/tests").mkdir(parents=True)
            (root / "engine/package").mkdir()
            for name in ("release_candidate_ci.py", "release_ci_status_preflight", "release_job_evidence.py"):
                shutil.copy2(ROOT / "engine/package" / name, root / "engine/package" / name)
            test = root / "engine/tests/test_release_candidate_ci.py"
            shutil.copy2(ROOT / "engine/tests/test_release_candidate_ci.py", test)
            self.assertFalse((root / "scripts").exists())
            result = subprocess.run([sys.executable, str(test), "ReleaseJobMetadata"],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

if __name__ == "__main__":
    unittest.main()
