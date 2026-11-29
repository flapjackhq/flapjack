"""Exercise release publication decisions against the actual workflow graph."""
import importlib.util
from pathlib import Path
import re
from types import SimpleNamespace
import unittest


ROOT = Path(__file__).parents[2]
spec = importlib.util.spec_from_file_location("tier_contract", Path(__file__).with_name("test_ci_test_tiers.py"))
parser = importlib.util.module_from_spec(spec)
spec.loader.exec_module(parser)


class DockerScheduling(unittest.TestCase):
    def setUp(self):
        self.jobs = parser._jobs_from_workflow((ROOT / ".github/workflows/release.yml").read_text())

    def test_candidate_images_start_when_their_own_preflights_succeed(self):
        self.assertEqual(parser._job_needs(self.jobs["docker_prepare"]), {
            "validate_release_version", "ghcr_publish_preflight", "release_ci_status_preflight",
        })

    def test_stable_tags_require_release_even_when_candidate_images_are_ready(self):
        job = self.jobs["docker_promote_stable"]
        self.assertIn("release", parser._job_needs(job))
        match = re.search(r"^    if: \$\{\{ (.+) \}\}$", job, re.MULTILINE)
        self.assertIsNotNone(match)
        expression = match[1].replace("&&", " and ").replace("||", " or ")
        for release in ("success", "failure", "cancelled", "skipped"):
            for image in ("success", "failure", "cancelled", "skipped"):
                needs = SimpleNamespace(release=SimpleNamespace(result=release),
                                        docker_manifest_verify=SimpleNamespace(result=image))
                actual = eval(expression, {"__builtins__": {}}, {"always": lambda: True, "needs": needs})
                with self.subTest(release=release, image=image):
                    self.assertEqual(bool(actual), release == image == "success")


if __name__ == "__main__":
    unittest.main()
