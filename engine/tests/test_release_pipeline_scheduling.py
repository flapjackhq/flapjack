"""Exercise release publication decisions against the actual workflow graph."""
import fnmatch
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

    def test_release_download_selects_engine_packages_without_build_records(self):
        targets = re.findall(r"^          - target: (\S+)$", self.jobs["build"], re.MULTILINE)
        self.assertEqual(len(targets), 5)
        packages = {"flapjack-" + target for target in targets}
        inventory = packages | {
            "release-predecessors",
            "flapjackhq~flapjack~V4EHK0.dockerbuild",
            "flapjackhq~flapjack~O5MKEX.dockerbuild",
        }
        steps = re.findall(
            r"^      - uses: actions/download-artifact@[^\n]+\n(.*?)(?=^      - |\Z)",
            self.jobs["release"], re.MULTILINE | re.DOTALL,
        )
        self.assertEqual(len(steps), 1)
        pattern = re.search(r"^          pattern: (.+)$", steps[0], re.MULTILINE)
        selected = inventory
        if pattern:
            glob = pattern[1].strip("\"'")
            selected = {name for name in inventory if fnmatch.fnmatchcase(name, glob)}
        self.assertEqual(selected, packages)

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
