"""The negative-control gate must identify the failing comparator check."""

import unittest
from geo_scan_oracle import CONTROL_CHECKS, require_control_failure, acceleration_evidence


class ControlGate(unittest.TestCase):
    def test_a_missed_mutation_fails(self):
        with self.assertRaisesRegex(AssertionError, "negative control missed"):
            require_control_failure("wrong-count", lambda: None)

    def test_an_unrelated_assertion_fails(self):
        def unrelated():
            raise AssertionError(("query", "ordered ids"))

        with self.assertRaisesRegex(AssertionError, "unexpected control failure"):
            require_control_failure("wrong-count", unrelated)

    def test_each_expected_check_is_required(self):
        for control, check in CONTROL_CHECKS.items():
            with self.subTest(control=control):

                def expected():
                    raise AssertionError(("query", check, "actual", "expected"))

                self.assertEqual(require_control_failure(control, expected), check)


class EnabledPathGate(unittest.TestCase):
    def test_success_requires_audited_segments_used_by_the_probe(self):
        segment = "a" * 32
        audit = f"geo coverage audit completed segment={segment} certified=true bytes=64"
        used = f"geo certified path used segment={segment}"
        self.assertEqual(acceleration_evidence(audit, used)["usedSegments"], [segment])

    def test_scan_only_and_unbound_proofs_are_rejected(self):
        a, b = "a" * 32, "b" * 32
        audit = f"geo coverage audit completed segment={a} certified=true bytes=64"
        used = f"geo certified path used segment={a}"
        for logs in [("", ""), (audit, ""), ("", used),
                     (audit.replace("true", "false"), used),
                     (audit, used.replace(a, b))]:
            with self.subTest(logs=logs), self.assertRaisesRegex(AssertionError, "certified-path use"):
                acceleration_evidence(*logs)

    def test_color_does_not_discard_real_evidence(self):
        segment = "c" * 32
        audit = f"geo coverage audit completed segment=\x1b[32m{segment}\x1b[0m certified=true"
        used = f"geo certified path used segment={segment}"
        self.assertEqual(acceleration_evidence(audit, used)["usedSegments"], [segment])


if __name__ == "__main__":
    unittest.main()
