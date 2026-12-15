import importlib.util
import copy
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


class JobEvidenceFixture:
    def fixture(self, private=False):
        repo = "gridl-dev/flapjack_dev" if private else "flapjackhq/flapjack"
        conclusion = "success" if private else "failure"
        run = dict(id=17, head_sha="a" * 40, head_branch="main", event="push",
                   status="completed", conclusion=conclusion, run_attempt=1,
                   check_suite_id=23, created_at="2026-12-01T00:00:00Z")
        names = ["Public candidate gate"] if private else ["Rust tests (all)", "Dashboard full e2e tests"]
        if not private:names.append("Published 1.0.36 fenced HA first hop")
        checks = [dict(id=i + 1, name=name, head_sha=run["head_sha"],
                       status="completed", conclusion="success" if name == "Published 1.0.36 fenced HA first hop" else conclusion, check_suite={"id": 23},
                       app={"slug": "github-actions"},
                       details_url=f"https://github.com/{repo}/actions/runs/17/job/{100 + i}")
                  for i, name in enumerate(names)]
        return dict(repo=repo, run=run, checks=checks, jobs_error=502, private=private)

    def invoke(self, fixture, private=False):
        root_repo = Path(__file__).parents[2]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            payload, calls = root / "fixture.json", root / "calls.jsonl"
            payload.write_text(json.dumps(fixture))
            gh = root / "gh"
            gh.write_text('''#!/usr/bin/env python3
import json,os,sys
from pathlib import Path
a=sys.argv[1:];f=json.loads(Path(os.environ['JOB_FIXTURE']).read_text())
log=Path(os.environ['JOB_CALLS']);old=log.read_text().splitlines() if log.exists() else []
with log.open('a') as out:out.write(json.dumps(a)+'\\n')
r=f['run'];route=next((x for x in a if x.startswith('repos/')),'')
cli=dict(databaseId=r['id'],headSha=r['head_sha'],event='push',status='completed',
         conclusion='success' if f['private'] else 'failure')
if a[:2]==['run','list']:value=[cli]
elif a[:2]==['run','view']:value=cli
elif '/actions/workflows/' in route:value={'workflow_runs':[r]}
elif route.endswith('/actions/runs/17'):
 value=dict(r)
 value.update(f.get('raw_override',{}))
 if f.get('change_attempt') and any(route in json.loads(line) for line in old):value['run_attempt']=2
elif '/jobs?' in route:
 if f.get('jobs_error'):
  print('gh: HTTP '+str(f['jobs_error'])+': unavailable',file=sys.stderr);sys.exit(1)
 value={'total_count':len(f['jobs']),'jobs':f['jobs']}
 if '--jq' in a:
  print('\\n'.join(j['name'] for j in f['jobs'] if j['conclusion']=='failure'));sys.exit(0)
elif '/check-suites/23/check-runs?' in route:
 if f.get('suite_error'):print('gh: HTTP 502: unavailable',file=sys.stderr);sys.exit(1)
 if f.get('pages'):
  print(json.dumps(f['pages'] if '--slurp' in a else f['pages'][0]));sys.exit(0)
 value={'total_count':len(f['checks']),'check_runs':f['checks']}
else:print('unexpected fixture route',a,file=sys.stderr);sys.exit(99)
print(json.dumps([value] if '--slurp' in a else value))
''')
            gh.chmod(0o755)
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"],
                       JOB_FIXTURE=str(payload), JOB_CALLS=str(calls))
            if private:
                command = ["bash", "-c", 'source "$1"; assert_private_candidate_ci_is_publishable "$2" "$3"',
                           "guard", str(root_repo / "scripts/lib/publish_guard.sh"),
                           fixture["repo"], "a" * 40]
            else:
                command = ["bash", str(root_repo / "engine/package/release_ci_status_preflight"),
                           fixture["repo"], "a" * 40, "ci.yml", "17"]
            result = subprocess.run(command, env=env, text=True, capture_output=True)
            return result, [json.loads(line) for line in calls.read_text().splitlines()]

class ReleaseJobMetadata(JobEvidenceFixture, unittest.TestCase):
    def test_first_attempt_suite_evidence_keeps_release_preflight_working(self):
        result, calls = self.invoke(self.fixture())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(any('filter=all' in arg for call in calls for arg in call))
        self.assertIn("Rust tests (all)", result.stdout)
        self.assertIn("Dashboard full e2e tests", result.stdout)

    def test_suite_fallback_rejects_wrong_identity(self):
        for field, value in (("head_sha", "b" * 40), ("check_suite", {"id": 24}),
                             ("app", {"slug": "other-app"}),
                             ("details_url", "https://github.com/other/repo/actions/runs/17/job/100"),
                             ("details_url", "https://github.com/flapjackhq/flapjack/actions/runs/18/job/100"),
                             ("status", "in_progress"), ("conclusion", None)):
            with self.subTest(field=field, value=value):
                f = self.fixture(); f["checks"][0][field] = value
                self.assertNotEqual(self.invoke(f)[0].returncode, 0)

    def test_reruns_and_concurrent_attempt_changes_cannot_use_suite_fallback(self):
        for change in ("rerun", "change_attempt"):
            f = self.fixture()
            if change == "rerun": f["run"]["run_attempt"] = 2
            else: f["change_attempt"] = True
            with self.subTest(change=change):
                self.assertNotEqual(self.invoke(f)[0].returncode, 0)

    def test_unavailable_suite_and_permission_denial_remain_refusals(self):
        for change in ("suite_error", "permission_denied"):
            f = self.fixture()
            if change == "suite_error": f["suite_error"] = True
            else: f["jobs_error"] = 403
            with self.subTest(change=change):
                self.assertNotEqual(self.invoke(f)[0].returncode, 0)

    def test_fallback_rechecks_the_actual_run_instead_of_trusting_the_listing(self):
        for field, value in (("id", 18), ("head_sha", "b" * 40),
                             ("event", "workflow_dispatch"), ("status", "in_progress"),
                             ("conclusion", "success"), ("check_suite_id", True)):
            f = self.fixture(); f["raw_override"] = {field: value}
            with self.subTest(field=field):
                self.assertNotEqual(self.invoke(f)[0].returncode, 0)

    def test_duplicate_checks_or_incomplete_suite_are_not_proof(self):
        f = self.fixture(); duplicate = copy.deepcopy(f["checks"][0])
        duplicate["details_url"] = duplicate["details_url"].replace("job/100", "job/102")
        f["checks"].append(duplicate)
        self.assertNotEqual(self.invoke(f)[0].returncode, 0)
        f = self.fixture(); f["pages"] = [{"total_count": len(f["checks"])+1, "check_runs": f["checks"]}]
        self.assertNotEqual(self.invoke(f)[0].returncode, 0)

    def test_primary_job_read_still_needs_no_suite_lookup(self):
        f = self.fixture(); f["jobs_error"] = None
        f["jobs"] = [{"name": name, "status": "completed", "conclusion": "failure"}
                     for name in ("Rust tests (all)", "Dashboard full e2e tests")]
        f["jobs"].append(dict(name="Published 1.0.36 fenced HA first hop",status="completed",conclusion="success"))
        result, calls = self.invoke(f)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any('/check-suites/' in arg for call in calls for arg in call))

    def test_all_suite_pages_are_read_before_reporting_failed_jobs(self):
        f = self.fixture()
        f["pages"] = [{"total_count": 3, "check_runs": f["checks"][:1]},
                      {"total_count": 3, "check_runs": f["checks"][1:]}]
        result, _ = self.invoke(f)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Rust tests (all)", result.stdout)
        self.assertIn("Dashboard full e2e tests", result.stdout)

    def test_failure_acknowledgement_needs_successful_hop_in_both_metadata_routes(self):
        for primary in (False,True):
            for verdict in ('failure','missing'):
                f=self.fixture()
                if primary:
                    f['jobs_error']=None
                    f['jobs']=[{key:row[key] for key in ('name','status','conclusion')} for row in f['checks']]
                rows=f['jobs'] if primary else f['checks']
                if verdict=='missing':rows.pop()
                else:rows[-1]['conclusion']='failure'
                with self.subTest(primary=primary,verdict=verdict):
                    result,_=self.invoke(f)
                    self.assertEqual(result.returncode,3,result.stderr)
                    self.assertIn('cannot bypass',result.stderr)


if __name__ == "__main__":
    unittest.main()
