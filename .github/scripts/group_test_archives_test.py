"""Physical archives must cover every binary and every library hash partition."""
import copy
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import group_test_archives as groups
from group_test_archives import archive_plan, validate_plan, verify_archive


class GroupTestArchives(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.metadata = {"rust-binaries": {}}
        for ordinal, (name, kind) in enumerate([
            ("engine", "lib"), ("http", "lib"),
            ("engine::test_browse_scalability", "test"),
            *[(f"engine::integration_{n}", "test") for n in range(12)],
            ("http::bin/export", "bin"),
        ]):
            path = self.root / str(ordinal)
            path.write_bytes(b"x" * (ordinal + 1))
            self.metadata["rust-binaries"][name] = {
                "binary-id": name, "kind": kind, "binary-path": str(path),
            }

    def test_all_binaries_are_covered_once_and_libraries_keep_all_hash_partitions(self):
        for count in (4, 12):
            with self.subTest(count=count):
                plan = archive_plan(self.metadata, list(range(1, count + 1)))
                validate_plan(plan)
                self.assertEqual([s["shard"] for s in plan["shards"]], list(range(1, count + 1)))
                flattened = [b for g in plan["groups"] for b in g["binaries"]]
                self.assertCountEqual(flattened, self.metadata["rust-binaries"])
                self.assertEqual(len(flattened), len(set(flattened)))
                libraries = plan["groups"][0]["binaries"]
                self.assertCountEqual(libraries, ["engine", "http"])
                rows = [s for s in plan["shards"] if s["slot"] == 0]
                self.assertEqual([s["partition"] for s in rows],
                                 [f"hash:{n}/{len(rows)}" for n in range(1, len(rows) + 1)])
                browse = next(g for g in plan["groups"]
                              if "engine::test_browse_scalability" in g["binaries"])
                self.assertEqual(browse["binaries"], ["engine::test_browse_scalability"])
                heavy = next(s for s in plan["shards"] if s["slot"] == browse["slot"])
                self.assertEqual(heavy["runner"], "ubuntu-latest")
                self.assertEqual(heavy["partition"], "")
                self.assertEqual(sum(s["runner"] == "flapjack-archive-8" for s in plan["shards"]), 0)
                self.assertEqual(sum(s["runner"] == "ubuntu-latest" for s in plan["shards"]), count)
                # A binary with no listed test cases still belongs to the plan.
                self.assertIn("http::bin/export", flattened)

    def test_missing_duplicate_or_injected_binaries_and_partitions_are_refused(self):
        original = archive_plan(self.metadata, list(range(1, 13)))
        mutations = [
            lambda p: p["groups"][1]["binaries"].clear(),
            lambda p: p["groups"][2]["binaries"].append(p["groups"][1]["binaries"][0]),
            lambda p: p["groups"][2]["binaries"].append("unknown"),
            lambda p: p["shards"].pop(),
            lambda p: p["shards"][1].update(partition="hash:1/4"),
            lambda p: p["shards"][0].update(partition="hash:1/12"),
            lambda p: p["shards"][-1].update(partition="hash:1/2"),
            lambda p: p["shards"][-1].update(slot=99),
            lambda p: p["groups"][0]["binaries"].pop(),
            lambda p: p["shards"][0].update(runner="unapproved-runner"),
            lambda p: p["groups"][0].update(slot=False),
            lambda p: p["shards"][0].update(shard=True),
        ]
        for mutate in mutations:
            plan = copy.deepcopy(original)
            mutate(plan)
            with self.subTest(plan=plan), self.assertRaises(ValueError):
                validate_plan(plan)

    def test_archive_inventory_must_match_its_selected_group_exactly(self):
        plan = archive_plan(self.metadata, list(range(1, 13)))
        for shard in plan["shards"]:
            ids = plan["groups"][shard["slot"]]["binaries"]
            actual = {"rust-binaries": {k: self.metadata["rust-binaries"][k] for k in ids}}
            self.assertEqual(verify_archive(plan, shard["shard"], actual), shard)
            wrong = copy.deepcopy(actual)
            wrong["rust-binaries"].pop(ids[0])
            with self.assertRaises(ValueError):
                verify_archive(plan, shard["shard"], wrong)
            wrong = copy.deepcopy(actual)
            wrong["rust-binaries"][ids[0]]["kind"] = "wrong-kind"
            with self.assertRaises(ValueError):
                verify_archive(plan, shard["shard"], wrong)
            wrong = copy.deepcopy(actual)
            wrong["rust-binaries"]["extra"] = self.metadata["rust-binaries"][ids[0]]
            with self.assertRaises(ValueError):
                verify_archive(plan, shard["shard"], wrong)

    def test_invalid_input_refuses_before_archiving(self):
        for partitions in ([], [1, 1], [1, 3], list(range(1, 14)), [True], [1, 2]):
            with self.subTest(partitions=partitions), self.assertRaises(ValueError):
                archive_plan(self.metadata, partitions)
        with self.assertRaises(ValueError):
            archive_plan({"rust-binaries": {}}, list(range(1, 13)))
        self.metadata["rust-binaries"]["engine"]["binary-id"] = "different"
        with self.assertRaises(ValueError):
            archive_plan(self.metadata, list(range(1, 13)))

    def test_crash_fixture_is_isolated_as_one_complete_standard_runner_group(self):
        metadata = copy.deepcopy(self.metadata)
        binary = metadata["rust-binaries"].pop("engine::test_browse_scalability")
        binary["binary-id"] = "server::crash_durability_test"
        metadata["rust-binaries"][binary["binary-id"]] = binary
        plan = archive_plan(metadata, [1, 2, 3, 4])
        groups = [g for g in plan["groups"] if "server::crash_durability_test" in g["binaries"]]
        self.assertEqual(len(groups), 1)
        self.assertEqual(groups[0]["binaries"], ["server::crash_durability_test"])
        row = next(s for s in plan["shards"] if s["slot"] == groups[0]["slot"])
        self.assertEqual(row["runner"], "ubuntu-latest")
        self.assertEqual(row["partition"], "")
        self.assertCountEqual([b for g in plan["groups"] for b in g["binaries"]], metadata["rust-binaries"])

    def test_installed_archive_writeback_settles_before_timed_tests(self):
        target = self.root / "target"
        (target / "debug").mkdir(parents=True)
        files = [target / "debug/flapjack", target / "debug/specimen", self.root / "archive.tar.zst"]
        for file in files:
            file.write_bytes(b"new archive data")
        outside = self.root / "outside"
        outside.write_bytes(b"not part of the installation")
        (target / "outside-link").symlink_to(outside)
        flushed = []
        fsync = os.fsync

        def observe(fd):
            flushed.append(os.fstat(fd).st_ino)
            fsync(fd)

        with mock.patch.object(groups.os, "fsync", side_effect=observe):
            groups.sync_installed_archive(target, files[-1])
        self.assertCountEqual(flushed, [file.stat().st_ino for file in files])
        self.assertNotIn(outside.stat().st_ino, flushed)

    def test_failed_archive_writeback_refuses_before_executing_tests(self):
        plan = archive_plan(self.metadata, [1, 2, 3, 4])
        path = self.root / "group-plan.json"
        path.write_text(json.dumps(plan))
        target = self.root / "target"
        target.mkdir()
        (target / "program").write_bytes(b"new executable")
        (self.root / "archive-0.tar.zst").write_bytes(b"downloaded archive")
        ids = plan["groups"][0]["binaries"]
        metadata = {"rust-binaries": {key: self.metadata["rust-binaries"][key] for key in ids}}
        previous = Path.cwd()
        try:
            os.chdir(self.root)
            with mock.patch.object(groups, "capacity_budget", return_value={"needs_cleanup": False}), \
                 mock.patch.object(groups.subprocess, "check_output", return_value=json.dumps(metadata)), \
                 mock.patch.object(groups.os, "fsync", side_effect=OSError("writeback refused")), \
                 mock.patch.object(groups.subprocess, "run") as execute:
                with self.assertRaisesRegex(OSError, "writeback refused"):
                    groups.run(path, 1, "nextest.toml")
                execute.assert_not_called()
        finally:
            os.chdir(previous)

    @unittest.skipUnless(os.environ.get("GROUP_ARCHIVE_ROUNDTRIP") == "1",
                         "the archive builder runs this after installing nextest")
    def test_strict_child_server_fixture_cannot_overlap_another_test(self):
        project = self.root / "scheduler"
        (project / "src").mkdir(parents=True)
        (project / "tests").mkdir()
        # The complete repository policy names these binaries; nextest rejects
        # unknown binary matchers before execution, even for other profiles.
        for name in ("crash_durability_test", "test_smoke"):
            (project / "tests" / (name + ".rs")).write_text("")
        (project / "Cargo.toml").write_text(
            '[package]\nname="scheduler_specimen"\nversion="0.1.0"\nedition="2021"\n')
        (project / "src/lib.rs").write_text(r'''
#[cfg(test)] mod tests {
    pub(crate) fn activity(critical: bool) {
        let root = std::path::PathBuf::from(std::env::var_os("SCHEDULER_ACTIVITY").unwrap());
        let name = if critical { "critical" } else { "competing" };
        std::fs::write(root.join(name), b"active").unwrap();
        let check = || {
            if critical {
                assert!(!root.join("competing").exists(), "strict child fixture overlaps another test");
            } else {
                assert!(!root.join("critical").exists(), "competing fixture overlaps strict child fixture");
            }
        };
        for _ in 0..20 { check(); std::thread::sleep(std::time::Duration::from_millis(5)); }
        std::fs::remove_file(root.join(name)).unwrap();
    }
    #[test] fn served_search_persists_only_minimized_client_ip() { activity(true); }
    #[test] fn zz_competing_fixture() { activity(false); }
}
#[cfg(test)] mod query { mod executor { mod metrics_tests {
    #[test] fn cold_query_phase_budget_attributes_count_rank_fetch_and_facet() {
        crate::tests::activity(true);
    }
}}}
''')
        config = Path.cwd() / ".config/nextest.toml"
        if not config.exists():
            config = Path.cwd() / "engine/.config/nextest.toml"
        config = config.resolve(strict=True)
        activity = self.root / "activity"
        activity.mkdir()
        env = {**os.environ, "CARGO_TARGET_DIR": str(project / "target"),
               "SCHEDULER_ACTIVITY": str(activity), "CARGO_TERM_COLOR": "never"}
        result = subprocess.run(["cargo", "nextest", "run", "--config-file", str(config),
                                 "-P", "ci", "--test-threads", "2", "--no-fail-fast"],
                                cwd=project, env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertRegex(result.stderr, r"3 tests run: 3 passed")

    @unittest.skipUnless(os.environ.get("GROUP_ARCHIVE_ROUNDTRIP") == "1",
                         "the archive builder runs this after installing nextest")
    def test_real_archives_execute_every_case_once_after_inventory_verification(self):
        root = self.root / "project"
        root.mkdir()
        (root / "src").mkdir()
        (root / "tests").mkdir()
        (root / "Cargo.toml").write_text(
            '[package]\nname="archive_specimen"\nversion="0.1.0"\nedition="2021"\n'
            '[[bin]]\nname="flapjack"\npath="src/main.rs"\ntest=false\n')
        (root / "src/main.rs").write_text('fn main(){println!("fixture=42");}')
        (root / "src/lib.rs").write_text("\n".join(
            f'#[test] fn library_{n}(){{assert_eq!({n}+1,{n+1});}}' for n in range(32)))
        for name in ["test_browse_scalability", *[f"integration_{n}" for n in range(7)]]:
            (root / "tests" / (name + ".rs")).write_text(
                f'#[test] fn {name}(){{assert_eq!(6*7,42);}}')
        config = self.root / "nextest.toml"
        config.write_text('[profile.ci]\ndefault-filter="all()"\n'
                          'archive.include=[{path="debug/flapjack",relative-to="target",on-missing="error"}]\n')
        env = os.environ.copy()
        env["CARGO_TARGET_DIR"] = str(root / "target")
        env["GITHUB_OUTPUT"] = str(self.root / "output")
        env["CARGO_TERM_COLOR"] = "never"
        env.pop("CARGO_PROFILE_TEST_LTO", None)
        script = Path(__file__).with_name("group_test_archives.py").resolve()

        def command(args, cwd=root):
            result = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return result

        command(["cargo", "build", "--offline", "--bin", "flapjack"])
        arguments = ["--config-file", str(config), "--locked", "-P", "ci"]
        metadata = command(["cargo", "nextest", "list", *arguments, "--list-type",
                            "binaries-only", "--message-format", "json"])
        path = self.root / "metadata.json"
        path.write_text(metadata.stdout)
        for count in (4, 12):
            command([sys.executable, str(script), "build", str(path), json.dumps(list(range(1, count + 1))), *arguments])
            plan = json.loads((root / "group-plan.json").read_text())
            env.pop("CARGO_TARGET_DIR", None)
            cases = 0
            for shard in plan["shards"]:
                consumer = self.root / f"consumer-{count}-{shard['shard']}"
                # A fresh folder for every shard exercises path remapping, not reuse
                # of the builder's extracted binaries or accidental local fixtures.
                import shutil
                shutil.copytree(root / "src", consumer / "src")
                shutil.copytree(root / "tests", consumer / "tests")
                shutil.copy2(root / "Cargo.toml", consumer / "Cargo.toml")
                shutil.copy2(root / "group-plan.json", consumer / "group-plan.json")
                name = f"archive-{shard['slot']}.tar.zst"
                shutil.copy2(root / name, consumer / name)
                capacity = command([sys.executable, str(script), "capacity", "group-plan.json",
                                    str(shard["shard"])], cwd=consumer)
                self.assertFalse(json.loads(capacity.stdout)["needs_cleanup"])
                self.assertFalse((consumer / "target").exists(), "capacity is proved before extraction")
                result = command([sys.executable, str(script), "run", "group-plan.json",
                                  str(shard["shard"]), str(config)], cwd=consumer)
                summary = re.search(r"(\d+) tests? run: (\d+) passed", result.stderr)
                self.assertIsNotNone(summary, result.stderr)
                self.assertEqual(summary[1], summary[2])
                cases += int(summary[1])
                self.assertEqual(subprocess.check_output([str(consumer / "target/debug/flapjack")]), b"fixture=42\n")
            self.assertEqual(cases, 40)


if __name__ == "__main__":
    unittest.main()
