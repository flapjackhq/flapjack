import importlib.util
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path


spec = importlib.util.spec_from_file_location("candidate_ci", Path(__file__).parents[1] / "package/release_candidate_ci.py")
owner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(owner)


class CandidateCI(unittest.TestCase):
    def setUp(self):
        self.target = "a" * 40
        self.head = "b" * 40
        self.tree = "c" * 40
        self.run = dict(databaseId=17, headSha=self.head, headBranch="public-candidate/source",
                        event="push", status="completed", conclusion="success")

    def invoke(self, *, run=None, tree=None, returned_sha=None, error=False):
        calls = []
        def gh(*args):
            calls.append(args)
            if error:
                raise subprocess.CalledProcessError(1, ["gh"])
            if args[0] == "run":
                return [self.run if run is None else run]
            if args[1] == "graphql":
                return {"data": {"repository": {"c0": {"oid": returned_sha or self.head,
                        "tree": {"oid": tree or self.tree}}}}}
            return {"tree": {"sha": self.tree}}
        return owner.successful_candidate("flapjackhq/flapjack", self.target, "ci.yml", gh=gh), calls

    def test_success_requires_both_tree_hashes_to_match(self):
        match, calls = self.invoke()
        self.assertEqual(match, (17, self.head, self.tree))
        self.assertIsNone(self.invoke(tree="d" * 40)[0])
        self.assertIsNone(self.invoke(returned_sha="e" * 40)[0])
        self.assertTrue(any(call[1] == "graphql" for call in calls))

    def test_only_successful_candidate_push_runs_qualify(self):
        for key, value in (("event", "pull_request"), ("event", "workflow_dispatch"),
                           ("headBranch", "main"), ("headBranch", "public-candidate/"),
                           ("status", "in_progress"), ("conclusion", "failure"),
                           ("conclusion", "cancelled"), ("headSha", "main"),
                           ("databaseId", True)):
            with self.subTest(key=key, value=value):
                run = dict(self.run, **{key: value})
                self.assertIsNone(self.invoke(run=run)[0])

    def test_api_failure_cannot_authorize_release(self):
        self.assertIsNone(self.invoke(error=True)[0])

    def test_scope_cannot_expand_to_other_repositories_or_workflows(self):
        def forbidden(*args):
            self.fail("out-of-scope query reached GitHub")
        for repo, workflow in (("owner/repo", "ci.yml"), ("flapjackhq/flapjack", "other.yml")):
            self.assertIsNone(owner.successful_candidate(repo, self.target, workflow, gh=forbidden))

    def run_preflight(self, *, exact=False, ack="", tree=None):
        helper = Path(__file__).parents[1] / "package/release_ci_status_preflight"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            gh = root / "gh"
            exact_run = dict(self.run, headSha=self.target)
            graph = {"data": {"repository": {"c0": {"oid": self.head, "tree": {"oid": tree or self.tree}}}}}
            gh.write_text("#!/usr/bin/env python3\nimport json,os,sys\n"
                          "args=sys.argv[1:]\n"
                          "with open(os.environ['CANDIDATE_CALL_LOG'],'a') as f: f.write(json.dumps(args)+'\\n')\n"
                          f"if '--commit' in args: value={repr([exact_run] if exact else [])}\n"
                          f"elif args[0]=='run': value={repr([self.run])}\n"
                          f"elif args[1]=='graphql': value={repr(graph)}\n"
                          f"else: value={repr({'tree': {'sha': self.tree}})}\n"
                          "print(json.dumps(value))\n")
            gh.chmod(0o755)
            log = root / "calls"
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"],
                       CANDIDATE_CALL_LOG=str(log))
            result = subprocess.run(["bash", str(helper), "flapjackhq/flapjack", self.target, "ci.yml", ack],
                                    env=env, text=True, capture_output=True)
            return result, log.read_text().splitlines()

    def test_preflight_accepts_equivalent_candidate_without_an_exact_run(self):
        result, _ = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("candidate push CI run 17", result.stdout)
        self.assertIn(self.tree, result.stdout)

    def test_preflight_still_refuses_wrong_tree_or_unsupported_acknowledgement(self):
        self.assertEqual(self.run_preflight(tree="d" * 40)[0].returncode, 3)
        self.assertEqual(self.run_preflight(ack="17")[0].returncode, 3)

    def test_exact_success_needs_no_candidate_lookup(self):
        result, calls = self.run_preflight(exact=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 1)


if __name__ == "__main__":
    unittest.main()
