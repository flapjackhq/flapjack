import unittest

from private_gate import gate_succeeds


class PrivateGate(unittest.TestCase):
    def results(self, **changes):
        return {name: {"result": changes.get(name, "success")}
                for name in ("paths", "candidate", "clippy")}

    def test_all_required_jobs_must_succeed(self):
        self.assertTrue(gate_succeeds(self.results(), "true"))
        for job in self.results():
            for state in ("failure", "cancelled", "skipped", ""):
                with self.subTest(job=job, state=state):
                    self.assertFalse(gate_succeeds(self.results(**{job: state}), "true"))

    def test_docs_skip_is_explicit_and_cannot_hide_failure(self):
        self.assertTrue(gate_succeeds(self.results(clippy="skipped"), "false"))
        for job in self.results():
            for state in ("failure", "cancelled"):
                self.assertFalse(gate_succeeds(self.results(**{job: state}), "false"))
        for value in ("", "unknown", None):
            self.assertFalse(gate_succeeds(self.results(clippy="skipped"), value))

    def test_missing_or_unexpected_jobs_cannot_disappear(self):
        for missing in self.results():
            jobs = self.results()
            del jobs[missing]
            self.assertFalse(gate_succeeds(jobs, "true"))
        self.assertFalse(gate_succeeds(dict(self.results(), hidden={"result": "success"}), "true"))


if __name__ == "__main__":
    unittest.main()
