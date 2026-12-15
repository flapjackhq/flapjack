import unittest

from private_gate import gate_succeeds


class PrivateGate(unittest.TestCase):
    def test_pr_gate_rejects_unobserved_ha_and_rust_results(self):
        incomplete = {name: {"result": "success"} for name in ("paths", "candidate", "clippy")}
        self.assertFalse(gate_succeeds(incomplete, "true"))

    def results(self, **changes):
        return {name: {"result": changes.get(name, "success")}
                for name in ("paths", "candidate", "core", "clippy", "ha-build", "ha", "rust-all", "fenced-first-hop")}

    def test_all_required_jobs_must_succeed(self):
        self.assertTrue(gate_succeeds(self.results(), "true"))
        for job in self.results():
            for state in ("failure", "cancelled", "skipped", ""):
                with self.subTest(job=job, state=state):
                    self.assertFalse(gate_succeeds(self.results(**{job: state}), "true"))

    def test_docs_skip_is_explicit_and_cannot_hide_failure(self):
        self.assertTrue(gate_succeeds(self.results(clippy="skipped", core="skipped", **{
            "ha-build": "skipped", "ha": "skipped", "rust-all": "skipped", "fenced-first-hop":"skipped"}), "false"))
        for job in self.results():
            for state in ("failure", "cancelled"):
                self.assertFalse(gate_succeeds(self.results(**{job: state}), "false"))
        for value in ("", "unknown", None):
            self.assertFalse(gate_succeeds(self.results(clippy="skipped"), value))

    def test_only_explicit_queue_and_main_events_allow_heavy_suite_skips(self):
        skipped = {"ha": "skipped", "rust-all": "skipped"}
        self.assertTrue(gate_succeeds(self.results(**skipped), "true", "merge_group"))
        self.assertFalse(gate_succeeds(self.results(**dict(skipped, **{"fenced-first-hop":"skipped"})), "true", "push"))
        for event in ("pull_request", "workflow_dispatch", "unknown"):
            self.assertFalse(gate_succeeds(self.results(**skipped), "true", event))

    def test_main_push_requires_observed_protocol_success(self):
        self.assertTrue(gate_succeeds(self.results(**{"rust-all": "skipped"}), "true", "push"))
        for state in ("skipped", "failure", "cancelled"):
            self.assertFalse(gate_succeeds(self.results(ha=state, **{"rust-all": "skipped"}), "true", "push"))

        self.assertTrue(gate_succeeds(self.results(**{"rust-all":"skipped", "fenced-first-hop":"skipped"}), "true", "push"))
        for state in ("skipped", "failure", "cancelled"):
            self.assertFalse(gate_succeeds(self.results(ha=state, **{"rust-all":"skipped", "fenced-first-hop":"skipped"}), "true", "push"))
        for state in ("failure", "cancelled", ""):
            self.assertFalse(gate_succeeds(self.results(**{"rust-all":"skipped", "fenced-first-hop":state}), "true", "push"))

    def test_queue_no_longer_accepts_skipped_shared_first_hop_builder(self):
        self.assertFalse(gate_succeeds(self.results(**{'ha-build':'skipped','ha':'skipped','rust-all':'skipped'}),'true','merge_group'))

    def test_nightly_measurements_are_not_private_prerequisites(self):
        self.assertTrue(gate_succeeds(self.results(), "true"))
        self.assertFalse(gate_succeeds(dict(self.results(), **{'search-speed': {'result': 'success'}}), "true"))

    def test_missing_or_unexpected_jobs_cannot_disappear(self):
        for missing in self.results():
            jobs = self.results()
            del jobs[missing]
            self.assertFalse(gate_succeeds(jobs, "true"))
        self.assertFalse(gate_succeeds(dict(self.results(), hidden={"result": "success"}), "true"))


if __name__ == "__main__":
    unittest.main()
