"""Local-only retirement proofs for uncertain remote upload outcomes."""
import argparse
import concurrent.futures
import contextlib
import http.client
import json
from pathlib import Path
import sys
import threading
import time
import unittest
import uuid
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ha_slice1"))
from http_proof import Proof
from metadata_cases import MetadataCases
from run import binary_info, local_store
from step1_probe import request


class RetirementBarrierCases:
    GRACE_SECONDS = 2

    def barrier_engine(self, *args, extra_env=None, **kwargs):
        return self.engine(*args, extra_env={
            "FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS": str(self.GRACE_SECONDS),
            **(extra_env or {})}, **kwargs)

    def published_seed(self, engine):
        code, raw, _ = self.batch(engine, [{"objectID": "seed", "marker": "published"}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(engine, json.loads(raw)["taskID"])

    def barriers(self, kind):
        records = []
        for path in (self.root / "data").glob(kind + "*.json"):
            value = json.loads(path.read_text())
            if value.get("identity") == self.identities["docs"]:
                records.append(value)
        return records

    def assert_retirement_completes(self, engine, observation):
        started = time.monotonic()
        deadline = started + 15  # Same completion bound as the original probe.
        before_ms = time.time_ns() // 1_000_000
        def retire():
            code, raw, _ = request(engine.base + "/internal/ha/indexes", "DELETE", {
                "tenant_id": "docs", "identity": self.identities["docs"], "retire": True})
            body = json.loads(raw)
            observation.setdefault("retire_replies", []).append(code)
            observation.update(retire_status=code, retire_body=body,
                retire_elapsed_seconds=time.monotonic() - started,
                folder_retained=(self.root / "data/docs").exists())
            self.measurements[self._testMethodName] = observation
            return code, body
        code, body = retire()
        if observation.get("fault") == "none":
            self.assertEqual(code, 200, body)
        else:
            self.assertEqual(code, 503, body)
            self.assertTrue((self.root / "data/docs").exists())
            stamped = self.barriers(".ha-log-put-") + self.barriers(".ha-snapshot-upload-")
            self.assertTrue(stamped, "uncertain attempts must remain through their grace")
            after_ms = time.time_ns() // 1_000_000
            for marker in stamped:
                self.assertIn("ended_at_ms", marker, "first retirement must start the grace")
                self.assertGreaterEqual(marker["ended_at_ms"], before_ms)
                self.assertLessEqual(marker["ended_at_ms"], after_ms)
            code, body = retire()
            self.assertEqual(code, 503, body)
            self.assertEqual(self.barriers(".ha-log-put-") + self.barriers(".ha-snapshot-upload-"),
                             stamped, "a pre-grace retry must not reset any attempt")
            until_ms = max(m["ended_at_ms"] for m in stamped) + self.GRACE_SECONDS * 1000
            time.sleep(max(0, (until_ms - time.time_ns() // 1_000_000) / 1000) + .01)
            self.assertLess(time.monotonic(), deadline, "grace consumed the completion deadline")
            code, body = retire()
            self.assertEqual(code, 200, body)
            observation["first_retire_started_grace_ms"] = [m["ended_at_ms"] for m in stamped]
        self.assertFalse((self.root / "data/docs").exists(), body)
        self.assertFalse(self.barriers(".ha-log-put-"))
        self.assertFalse(self.barriers(".ha-snapshot-upload-"))

    def test_clean_control_retirement_completes(self):
        engine = self.barrier_engine()
        self.published_seed(engine)
        self.assertFalse(self.barriers(".ha-snapshot-upload-"))
        self.assertFalse(self.barriers(".ha-log-put-"))
        self.assert_retirement_completes(engine, {"fault": "none"})

    def test_failed_snapshot_upload_does_not_prevent_retirement(self):
        proxy = self.proxy()
        engine = self.barrier_engine(proxy=proxy)
        self.published_seed(engine)
        original = self.store.request
        attempts = []

        def refuse_archive(path, method="GET", body=None, headers=None):
            if method == "PUT" and urlsplit(path).path.endswith(".tar.gz"):
                attempts.append((path, self.barriers(".ha-snapshot-upload-")))
                return 403, b"<Error><Code>AccessDenied</Code></Error>", {"Content-Type": "application/xml"}
            return original(path, method, body, headers)

        self.store.request = refuse_archive
        try:
            code, raw, _ = request(engine.base + "/1/indexes/docs/snapshot", "POST", {})
            self.assertGreaterEqual(code, 400, raw)
            self.assertTrue(attempts, "snapshot must reach the controlled refusal")
            self.assertTrue(all(markers for _, markers in attempts),
                            "snapshot must persist its marker before each remote attempt")
            barriers = self.barriers(".ha-snapshot-upload-")
            self.assert_retirement_completes(engine, {
                "snapshot_status": code, "storage_replies": [403] * len(attempts),
                "barriers_at_remote_attempt": [markers for _, markers in attempts],
                "barriers_before_retirement": barriers})
        finally:
            self.store.request = original

    def test_killed_snapshot_upload_does_not_prevent_retirement_after_restart(self):
        proxy = self.proxy()
        engine = self.barrier_engine(proxy=proxy)
        self.published_seed(engine)
        original = self.store.request
        entered, release, finished = threading.Event(), threading.Event(), threading.Event()
        observed = {}

        def hold_archive(path, method="GET", body=None, headers=None):
            if method == "PUT" and urlsplit(path).path.endswith(".tar.gz"):
                entered.set()
                if not release.wait(30):
                    raise TimeoutError("controlled archive upload was not released")
                result = original(path, method, body, headers)
                observed["late_archive_status"] = result[0]
                finished.set()
                return result
            return original(path, method, body, headers)

        self.store.request = hold_archive
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                snapshot = pool.submit(request, engine.base + "/1/indexes/docs/snapshot", "POST", {})
                try:
                    self.assertTrue(entered.wait(15), "snapshot never reached the upload")
                    before = self.barriers(".ha-snapshot-upload-")
                    self.assertTrue(before)
                    engine.process.kill()
                    engine.process.wait(timeout=10)
                finally:
                    release.set()
                self.assertTrue(finished.wait(10), "controlled remote upload did not finish")
                with self.assertRaises((OSError, http.client.HTTPException)):
                    snapshot.result(timeout=10)
            self.store.request = original
            restarted = self.barrier_engine("data", proxy=proxy, promote=False)
            after = self.barriers(".ha-snapshot-upload-")
            self.assertEqual(observed["late_archive_status"], 200)
            self.assert_retirement_completes(restarted, {
                **observed, "same_disk_restart": True, "barriers_before_kill": before,
                "restart_preserved_markers": after == before, "barriers_before_retirement": after})
        finally:
            release.set()
            self.store.request = original

    def test_settled_timed_out_log_put_does_not_prevent_retirement(self):
        proxy = self.proxy()
        engine = self.barrier_engine(proxy=proxy, io_timeout=1000,
                             extra_env={"FLAPJACK_WRITE_QUEUE_BATCH_SIZE": "1"})
        self.published_seed(engine)
        original = self.store.request
        entered, release, finished = threading.Event(), threading.Event(), threading.Event()
        lock = threading.Lock()
        attempts = []
        first = {}

        def hold_first_batch(path, method="GET", body=None, headers=None):
            held = False
            if method == "PUT" and "/log/" in path and json.loads(body).get("record_type") == "batch":
                with lock:
                    attempts.append((urlsplit(path).path, bytes(body)))
                    if not first:
                        first["path"] = path
                        first["barriers_before_put"] = self.barriers(".ha-log-put-")
                        held = True
            if held:
                entered.set()
                if not release.wait(30):
                    raise TimeoutError("controlled log PUT was not released")
                result = original(path, method, body, headers)
                first["late_status"] = result[0]
                finished.set()
                return result
            return original(path, method, body, headers)

        self.store.request = hold_first_batch
        try:
            code, raw, _ = self.batch(engine, [{"objectID": "after-timeout", "marker": "published"}])
            self.assertTrue(entered.is_set(), "request must encounter the controlled upload")
            self.assertTrue(first["barriers_before_put"], "log marker must precede its remote attempt")
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(engine, json.loads(raw)["taskID"])
            self.assertGreaterEqual(len(attempts), 2, "success must come from a resend")
            self.assertEqual(len({path for path, _ in attempts}), 1, "batch changed slots")
            self.assertEqual(len({body for _, body in attempts}), 1, "batch changed bytes")
            release.set()
            self.assertTrue(finished.wait(10), "original upload did not finish")
            self.assertEqual(first["late_status"], 412)
            barriers = self.barriers(".ha-log-put-")
            self.store.request = original
            self.assert_retirement_completes(engine, {
                "write_status": code, "write_published": True,
                "same_slot_attempts": len(attempts), "late_original_status": first["late_status"],
                "barriers_at_remote_attempt": first["barriers_before_put"],
                "barriers_before_retirement": barriers})
        finally:
            release.set()
            self.store.request = original


PROBES = ["test_clean_control_retirement_completes",
          "test_failed_snapshot_upload_does_not_prevent_retirement",
          "test_killed_snapshot_upload_does_not_prevent_retirement_after_restart",
          "test_settled_timed_out_log_put_does_not_prevent_retirement"]


class RetirementBarrierProbe(RetirementBarrierCases, MetadataCases, Proof):
    pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    args = parser.parse_args()
    if args.output.resolve().is_relative_to(Path(__file__).resolve().parents[3]):
        parser.error("evidence must be outside the repository")
    args.output.mkdir(parents=True, exist_ok=False)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    info = binary_info(args.binary.resolve())
    cls = RetirementBarrierProbe
    cls.binary, cls.profile = args.binary.resolve(), info["profile"]
    cls.output, cls.work_dir, cls.measurements = args.output.resolve(), args.work_dir.resolve(), {}
    cls.live_engines, cls.live_proxies = [], []
    with contextlib.ExitStack() as stack:
        run_id = uuid.uuid4().hex[:16]
        cls.store = stack.enter_context(local_store(run_id, args.output))
        (args.output / "run.json").write_text(json.dumps({"mode": "local SeaweedFS", "run_id": run_id,
            "tests": PROBES, "build_info": info}, indent=2) + "\n")
        try:
            with (args.output / "tests.txt").open("w") as log:
                result = unittest.TextTestRunner(stream=log, verbosity=2).run(
                    unittest.TestSuite(cls(name) for name in PROBES))
        finally:
            cls.close_all()
            (args.output / "measurements.json").write_text(json.dumps(cls.measurements, indent=2) + "\n")
            (args.output / "build-info.json").write_text(json.dumps(info, indent=2) + "\n")
            print((args.output / "tests.txt").read_text())
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
