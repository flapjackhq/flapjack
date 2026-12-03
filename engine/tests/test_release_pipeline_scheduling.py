"""Exercise release publication decisions against the actual workflow graph."""
import fnmatch
import importlib.util
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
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
        self.assertEqual(set(targets), {"x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"})
        packages = {"flapjack-" + target for target in targets}
        inventory = packages | {
            "flapjack-x86_64-apple-darwin",
            "flapjack-aarch64-apple-darwin",
            "flapjack-x86_64-pc-windows-msvc",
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

    def test_desktop_runner_delays_and_failures_cannot_block_linux_publication(self):
        def ancestors(job):
            direct = parser._job_needs(self.jobs[job])
            return direct | {ancestor for name in direct for ancestor in ancestors(name)}

        required = ancestors("release")
        self.assertTrue({"build", "engine_compatibility_gate", "ghcr_publish_preflight",
                         "release_ci_status_preflight"} <= required)
        for job in required:
            self.assertNotRegex(self.jobs[job], r"os: (macos|windows)-")

    def test_each_desktop_package_attaches_after_its_own_build_and_release(self):
        for name, target in (("macos_intel", "x86_64-apple-darwin"),
                             ("macos_arm", "aarch64-apple-darwin"),
                             ("windows", "x86_64-pc-windows-msvc")):
            with self.subTest(target=target):
                build, attach = self.jobs["build_" + name], self.jobs["attach_" + name]
                self.assertEqual(parser._job_needs(build), {"validate_release_version", "release_predecessors"})
                self.assertIn("- target: " + target, build)
                self.assertIn("steps: *release_build_steps", build)
                self.assertEqual(parser._job_needs(attach), {"release", "build_" + name})
                self.assertNotIn("always()", attach)
                self.assertIn("runs-on: ubuntu-latest", attach)

    def test_late_assets_share_the_build_and_preserve_release_metadata(self):
        self.assertIn("steps: &release_build_steps", self.jobs["build"])
        owner = self.jobs["attach_macos_intel"]
        self.assertIn("steps: &attach_release_steps", owner)
        for name in ("macos_arm", "windows"):
            self.assertIn("steps: *attach_release_steps", self.jobs["attach_" + name])
        self.assertIn('git rev-parse "FETCH_HEAD^{commit}"', owner)
        self.assertIn('"$GITHUB_SHA"', owner)
        self.assertLess(owner.index("Verify existing release source"), owner.index("gh release upload"))
        self.assertNotIn("action-gh-release", owner, "late attachment must not patch release metadata/latest selection")
        self.assertIn("name: flapjack-${{ env.TARGET }}", owner)

    def test_late_attachment_uploads_only_its_target_assets(self):
        owner = self.jobs["attach_macos_intel"]
        upload = owner.split("      - name: Attach desktop assets\n", 1)[1]
        script = re.search(r"        run: \|\n((?:          .*\n)+)", upload)[1]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "gh").write_text('#!/bin/bash\nprintf "%s\\n" "$@" > "$ARG_LOG"\n')
            (root / "gh").chmod(0o755)
            target = "x86_64-apple-darwin"
            assets = sorted("flapjack-" + target + suffix for suffix in (".tar.gz", ".tar.gz.sha256", ".manifest.json", ".build.json"))
            for name in assets + ["flapjack-x86_64-pc-windows-msvc.zip"]:
                (root / name).touch()
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"], ARG_LOG=str(root / "args"),
                       TARGET=target, VERSION="1.2.3", GITHUB_REPOSITORY="owner/repo")
            subprocess.run(["bash", "-c", textwrap.dedent(script)], cwd=root, env=env, check=True)
            self.assertEqual((root / "args").read_text().splitlines(),
                             ["release", "upload", "v1.2.3", "--repo", "owner/repo", "--clobber"] + assets)

    def test_late_attachment_refuses_a_missing_or_different_tag(self):
        owner = self.jobs["attach_macos_intel"]
        script = re.search(r"        run: \|\n((?:          .*\n)+)", owner)[1]
        with tempfile.TemporaryDirectory() as directory:
            git = Path(directory) / "git"
            git.write_text('#!/bin/bash\nif [[ "$1" == fetch ]]; then exit "$FETCH_STATUS"; fi\nprintf "%s\\n" "$TAG_SOURCE"\n')
            git.chmod(0o755)
            for fetch_status, source, accepted in ((0, "exact", True), (0, "other", False), (1, "exact", False)):
                with self.subTest(fetch_status=fetch_status, source=source):
                    env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"],
                               FETCH_STATUS=str(fetch_status), TAG_SOURCE=source, GITHUB_SHA="exact", VERSION="1.2.3")
                    result = subprocess.run(["bash", "-c", textwrap.dedent(script)], env=env, capture_output=True)
                    self.assertEqual(result.returncode == 0, accepted, result.stderr)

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
