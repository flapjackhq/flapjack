import subprocess
import unittest

from cancel_candidate import cancel_closed_candidate, cancel_superseded_candidates


class CancelCandidate(unittest.TestCase):
    repository = "flapjackhq/flapjack"

    def invoke(self, *, state="closed", branch="public-candidate/source", head_repo=None,
               reopened=False, race=False, forbidden=False):
        calls = []
        def gh(*args):
            calls.append(args)
            endpoint = args[-1]
            if "--method" in args:
                if race or forbidden:
                    raise subprocess.CalledProcessError(1, ["gh"])
                return None
            if endpoint.endswith("/pulls/17"):
                return {"state": state, "head": {"ref": branch,
                        "repo": {"full_name": head_repo or self.repository}}}
            if "/pulls?" in endpoint:
                return [{"number": 18}] if reopened else []
            if "/actions/runs/" in endpoint:
                return {"status": "completed" if race else "in_progress"}
            return [{"workflow_runs": [dict(id=i, head_branch=b, event=event, status=status,
                        head_repository={"full_name": self.repository})
                        for i, b, event, status in [
                            (71, branch, "push", "in_progress"),
                            (72, branch, "push", "queued"),
                            (73, branch, "push", "completed"),
                            (74, "main", "push", "in_progress"),
                            (75, branch, "workflow_dispatch", "in_progress")]]}]
        return cancel_closed_candidate(self.repository, 17, gh=gh), calls

    def test_only_live_ci_pushes_of_the_closed_branch_are_cancelled(self):
        cancelled, calls = self.invoke()
        self.assertEqual(cancelled, [71, 72])
        endpoints = [args[-1] for args in calls if "--method" in args]
        self.assertEqual(endpoints, [f"repos/{self.repository}/actions/runs/{n}/cancel" for n in (71, 72)])
        self.assertTrue(any("/workflows/ci.yml/runs?" in args[-1] for args in calls))

    def test_open_fork_and_other_branch_pull_requests_are_untouched(self):
        for options in ({"state": "open"}, {"branch": "main"},
                        {"head_repo": "fork/flapjack"}, {"reopened": True}):
            with self.subTest(options=options):
                cancelled, calls = self.invoke(**options)
                self.assertEqual(cancelled, [])
                self.assertFalse(any("--method" in args for args in calls))

    def test_a_run_completing_during_cancellation_is_benign(self):
        cancelled, _ = self.invoke(race=True)
        self.assertEqual(cancelled, [])

    def test_permission_failure_cannot_be_hidden_as_a_success(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke(forbidden=True)

    def test_foreign_repository_has_no_write_authority(self):
        self.assertEqual(cancel_closed_candidate("other/repo", 17, gh=lambda *args: self.fail("unexpected call")), [])

    def supersede(self, *, new=None, others=(), fail_list=False):
        def candidate(number, **fields):
            return dict(number=number, state="open", draft=False,
                        head={"ref": f"public-candidate/{number}", "repo": {"full_name": self.repository}},
                        base={"ref": "main"}, **fields)
        current = candidate(17)
        current.update(new or {})
        pulls = [current, *others]
        calls = []
        def gh(*args):
            calls.append(args)
            endpoint = args[-1]
            if "--method" in args:
                return None
            if endpoint.endswith("/pulls/17"):
                return current
            if "/pulls?" in endpoint:
                if fail_list:
                    raise subprocess.CalledProcessError(1, ["gh"])
                self.assertIn("--paginate", args)
                self.assertIn("base=main", endpoint)
                return [pulls[:1], pulls[1:]]
            branch = __import__("urllib.parse", fromlist=["parse_qs"]).parse_qs(endpoint.split("?", 1)[1])["branch"][0]
            return [{"workflow_runs": [dict(id=71, head_branch=branch, event="push", status="in_progress",
                                           head_repository={"full_name": self.repository})]}]
        return cancel_superseded_candidates(self.repository, 17, gh=gh), calls, candidate

    def test_new_ready_candidate_cancels_only_older_trusted_candidate_branches(self):
        _, _, candidate = self.supersede()
        older = candidate(16)
        unrelated = candidate(15)
        unrelated["head"]["ref"] = "main"
        fork = candidate(14)
        fork["head"]["repo"]["full_name"] = "fork/flapjack"
        other_base = candidate(13)
        other_base["base"]["ref"] = "experiment"
        cancelled, calls, _ = self.supersede(others=[older, unrelated, fork, other_base])
        self.assertEqual(cancelled, [71])
        self.assertEqual(sum("--method" in args for args in calls), 1)

    def test_stale_draft_closed_foreign_and_wrong_base_events_do_not_cancel(self):
        _, _, candidate = self.supersede()
        older = candidate(16)
        for new in ({"draft": True}, {"state": "closed"}, {"base": {"ref": "other"}},
                    {"head": {"ref": "main", "repo": {"full_name": self.repository}}},
                    {"head": {"ref": "public-candidate/fork", "repo": {"full_name": "fork/repo"}}}):
            with self.subTest(new=new):
                self.assertEqual(self.supersede(new=new, others=[older])[0], [])
        self.assertEqual(self.supersede(others=[older, candidate(18)])[0], [])

    def test_reused_branch_is_not_cancelled_by_new_candidate(self):
        _, _, candidate = self.supersede()
        older = candidate(16)
        older["head"]["ref"] = "public-candidate/17"
        self.assertEqual(self.supersede(others=[older])[0], [])

    def test_candidate_list_failure_is_visible_and_foreign_repository_has_no_authority(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.supersede(fail_list=True)
        self.assertEqual(cancel_superseded_candidates("other/repo", 17, gh=lambda *args: self.fail("unexpected call")), [])


if __name__ == "__main__":
    unittest.main()
