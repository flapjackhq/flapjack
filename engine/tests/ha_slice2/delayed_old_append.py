#!/usr/bin/env python3
"""Local-only acknowledged-write durability across a delayed append/takeover."""

import argparse
import concurrent.futures
import contextlib
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import threading
import unittest
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ha_slice1"))
from run import binary_info, local_store
from step1_probe import Engine, request
from unittest.mock import patch
from proof import Slice2Proof


class _DelayedAppendStore:
    """Hold only this old writer's one immutable append, never its peer's IO."""

    def __init__(self, store, object_id, hold_response):
        self.store = store
        self.object_id = object_id
        self.path = None
        self.wire = None
        self.statuses = []
        self.lock = threading.Lock()
        self.delivery_reached = threading.Event()
        self.delivery_release = threading.Event()
        self.stored = threading.Event()
        self.response_release = threading.Event()
        if not hold_response:
            self.response_release.set()

    @staticmethod
    def wait(gate, description):
        if not gate.wait(10):
            raise TimeoutError("local fixture gate: " + description)

    def request(self, path, method="GET", body=None, headers=None):
        delayed = False
        if method == "PUT" and "/log/" in path:
            obj = json.loads(body)
            delayed = obj["record_type"] == "batch" and any(
                entry["payload"].get("objectID") == self.object_id
                for entry in obj["entries"]
            )
        if delayed:
            with self.lock:
                if self.path is None:
                    self.path, self.wire = path, body
                else:
                    assert (path, body) == (self.path, self.wire), "append retry changed bytes"
            self.delivery_reached.set()
            self.wait(self.delivery_release, "old append delivery")
        elif method == "GET" and path == self.path:
            # An SDK timeout must not bypass the held PUT response by confirming
            # the same bytes with GET before the test releases that response.
            self.wait(self.response_release, "old append reconciliation response")
        response = self.store.request(path, method, body, headers)
        if delayed:
            with self.lock:
                self.statuses.append(response[0])
            if response[0] == 200:
                self.stored.set()
            self.wait(self.response_release, "old append response")
        return response


class _StoppedStartupEngine(Engine):
    """Observe the classified startup exit; do not restart it implicitly."""

    def __init__(self, *args, **kwargs):
        try:
            super().__init__(*args, **kwargs)
        except RuntimeError:
            if self.process.returncode != 75:
                raise
            assert self.base is None, "classified exit must precede listener publication"
            return
        self.close()
        raise AssertionError("newly discovered startup takeover must exit75")


class DelayedOldAppendAcrossTakeoverAndRestart(Slice2Proof):
    def test_delayed_old_append_across_takeover_and_restart(self):
        # The acknowledged set is EXACTLY the unique objectID -> complete body
        # of singleton customer writes whose actual public HTTP request returned
        # 2xx: the seed writes, the new writer's writes, and the delayed old write
        # ONLY if its caller received success. A timeout or 503 is not an ack,
        # even if that append is stored. No update/delete supersedes these IDs.
        # Every member must appear on the restarted new writer and on the old
        # copy after its named rebuild restart. Its first-discovered takeover
        # must exit75 before serving, retaining a durable HOLD on disk.
        base_prefix = self.prefix
        self.measurements["delayed_old_append"] = []
        for pipeline in (False, True):
            for mode in ("old-slot-wins", "new-slot-wins", "uncertain-response"):
                with self.subTest(pipeline=pipeline, mode=mode):
                    label = f"{'pipeline' if pipeline else 'classic'}-{mode}"
                    self.prefix = base_prefix + "/" + label
                    self.run_delayed_case(label, pipeline, mode)

    def run_delayed_case(self, label, pipeline, mode):
        old_proxy, candidate_proxy = self.proxy(), self.proxy()
        delayed_id = label + "-delayed"
        delayed = _DelayedAppendStore(self.store, delayed_id, mode != "new-slot-wins")
        old_proxy.store = delayed
        env = {"FLAPJACK_HA_PIPELINE": "1" if pipeline else "0"}
        old_folder, new_folder = label + "-old", label + "-new"
        old = self.engine(old_folder, proxy=old_proxy, extra_env=env)
        acknowledged = {}
        observed = []

        def write_success(engine, object_id):
            document = {"objectID": object_id, "marker": "kept-" + object_id}
            code, raw, _ = self.batch(engine, [document])
            observed.append({"objectID": object_id, "status": code})
            if 200 <= code < 300:
                acknowledged[object_id] = document
            self.assertTrue(200 <= code < 300, raw)
            return json.loads(raw)["taskID"]

        for number in range(3):
            seed_task = write_success(old, f"{label}-seed-{number}")
        self.wait_settings_published(old, seed_task)
        self.assert_acknowledged_documents(old, acknowledged)
        candidate = self.engine(new_folder, proxy=candidate_proxy, promote=False, extra_env=env)
        claim_reached, claim_release = threading.Event(), threading.Event()
        claims = []

        def hold_claim(path, wire):
            obj = json.loads(wire)
            if obj["tenant_id"] == "docs" and obj["record_type"] == "takeover" and obj["promotion_number"] == 2:
                claims.append(obj)
                if not claim_reached.is_set():
                    self.assertEqual(obj["slot"], json.loads(delayed.wire)["slot"])
                    claim_reached.set()
                # Hold retries too, so an SDK timeout cannot win the race early.
                if obj["slot"] == claims[0]["slot"]:
                    delayed.wait(claim_release, "contested takeover create")

        candidate_proxy.before_log_put = hold_claim
        document = {"objectID": delayed_id, "marker": "kept-" + delayed_id}

        def old_request():
            try:
                code, raw, _ = request(
                    old.base + "/1/indexes/docs/batch", "POST",
                    {"requests": [{"action": "addObject", "body": document}]},
                    timeout=0.2 if mode == "uncertain-response" else 60,
                )
                return {"objectID": delayed_id, "status": code, "body": raw.decode()}
            except TimeoutError:
                return {"objectID": delayed_id, "transportTimeout": True}

        scenario = {"case": label, "pipeline": pipeline, "mode": mode, "phase": "contested-append",
            "acknowledged": acknowledged, "observedPublicWrites": observed}
        self.measurements["delayed_old_append"].append(scenario)
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            pending = pool.submit(old_request)
            try:
                self.assertTrue(delayed.delivery_reached.wait(5), "old append did not reach delivery gate")
                promote = pool.submit(
                    request, candidate.base + "/internal/ha/promote", "POST",
                    {"tenant_id": "docs", "promotion_number": 2}, timeout=15,
                )
                self.assertTrue(claim_reached.wait(5), "takeover did not contend for old append's slot")
                if mode != "new-slot-wins":
                    delayed.delivery_release.set()
                    self.assertTrue(delayed.stored.wait(5), "old conditional append did not win")
                claim_release.set()
                code, raw, _ = promote.result(timeout=15)
                self.assertEqual(code, 200, raw)
                contested = json.loads(delayed.wire)
                slot = contested["slot"]
                remote_code, remote_wire, _ = self.remote(f"log/{self.identities['docs']}/{slot:020}")
                self.assertEqual(remote_code, 200)
                winner = json.loads(remote_wire)
                self.assertEqual(winner["record_type"], "takeover" if mode == "new-slot-wins" else "batch")
                if mode != "new-slot-wins":
                    self.assertEqual(remote_wire, delayed.wire)
                self.assertEqual(self.status(candidate)["takeover_slot"], slot if mode == "new-slot-wins" else slot + 1)
                # New successes happen before releasing the old delivery/reply.
                for number in range(3):
                    write_success(candidate, f"{label}-new-{number}")
                if mode == "uncertain-response":
                    # Obtain the caller's actual answer/timeout before releasing
                    # the transport. Check coverage AFTER checking durability.
                    pending.result(timeout=5)
                delayed.delivery_release.set()
                delayed.response_release.set()
                answer = pending.result(timeout=15)
                observed.append(answer)
                if 200 <= answer.get("status", 0) < 300:
                    acknowledged[delayed_id] = document
                scenario.update({"contestedSlot": slot, "winner": winner,
                    "claimSlots": [obj["slot"] for obj in claims], "oldAppendStatuses": delayed.statuses,
                    "observedPublicWrites": observed, "acknowledged": acknowledged,
                    "sourceLog": self.logs(include_takeovers=True)})
            finally:
                claim_release.set()
                delayed.delivery_release.set()
                delayed.response_release.set()
                candidate_proxy.before_log_put = None
        scenario["rebuildMarkersBeforeCrash"] = {
            role: (self.root / folder / ".ha-rebuild-docs.json").exists()
            for role, folder in (("old", old_folder), ("new", new_folder))
        }
        if label == "classic-old-slot-wins":
            self.assertEqual(len(acknowledged), 7)
            self.assertFalse(scenario["rebuildMarkersBeforeCrash"]["old"],
                "this named case must exercise discovery during first activation")
        for engine in (old, candidate):
            engine.process.kill()
            engine.process.wait(timeout=5)
        scenario["restarted"] = {}
        resumed = {}
        for role, folder in (("old", old_folder), ("new", new_folder)):
            startup_exit = role == "old" and not scenario["rebuildMarkersBeforeCrash"]["old"]
            if startup_exit:
                with patch("http_proof.Engine", _StoppedStartupEngine):
                    resumed[role] = self.engine(folder, promote=False, extra_env=env)
                state = {"startupExit": resumed[role].process.returncode}
            else:
                resumed[role] = self.engine(folder, promote=False, extra_env=env)
                state = self.status(resumed[role])
            scenario["restarted"][role] = {
                "state": state,
                "rebuildMarker": (self.root / folder / ".ha-rebuild-docs.json").exists(),
            }
        # Restart BOTH before either search. Record the new writer's replay
        # result even if the superseded copy is held on its first restart.
        scenario["phase"] = "post-first-restart-new-search"
        scenario["restarted"]["new"]["search"] = self.assert_acknowledged_documents(
            resumed["new"], acknowledged)
        state = scenario["restarted"]["old"]["state"]
        if not scenario["rebuildMarkersBeforeCrash"]["old"]:
            scenario["phase"] = "assert-first-restart-old-stopped-hold"
            self.assertEqual(state["startupExit"], 75, state)
            self.assertIsNone(resumed["old"].base, "stopped copy must expose no listener")
            self.assertTrue(scenario["restarted"]["old"]["rebuildMarker"])
            self.assertNotIn("→  Local:", Path(resumed["old"].log.name).read_text())
        else:
            # A lost conditional PUT can fence before the crash. That existing
            # marker is quarantined on FIRST startup, unlike late discovery.
            self.assertEqual(state["role"], "follower", state)
            self.assertFalse(scenario["restarted"]["old"]["rebuildMarker"])
            scenario["restarted"]["old"]["search"] = self.assert_acknowledged_documents(
                resumed["old"], acknowledged)
        scenario["phase"] = "named-second-restart-old-copy-rebuild"
        resumed["old"].close()
        try:
            resumed["old"] = self.engine(old_folder, promote=False, extra_env=env)
            scenario["oldSecondRestart"] = {"state": self.status(resumed["old"]),
                "rebuildMarker": (self.root / old_folder / ".ha-rebuild-docs.json").exists(),
                "quarantines": [p.name for p in (self.root / ("." + old_folder + "-ha-quarantine")).glob("docs-*")]}
            self.assertEqual(scenario["oldSecondRestart"]["state"]["role"], "follower")
            self.assertFalse(scenario["oldSecondRestart"]["rebuildMarker"])
            self.assertTrue(scenario["oldSecondRestart"]["quarantines"])
            scenario["oldSecondRestart"]["search"] = self.assert_acknowledged_documents(
                resumed["old"], acknowledged)
        except Exception as error:
            scenario["phase"] = "TAKEOVER REBUILD FAILS"
            scenario["rebuildFailure"] = str(error)
            raise
        for engine in resumed.values():
            engine.close()
        # Never stop on an unexpected successful answer before checking that
        # answer's record: that would hide the precise acknowledged-loss fault.
        # An old append that won its slot may legitimately receive either a
        # success or an uncertain refusal after a takeover; record what happened.
        if mode == "new-slot-wins":
            self.assertIn(412, delayed.statuses)
        elif mode == "uncertain-response":
            self.assertTrue(answer.get("transportTimeout"), answer)
            self.assertNotIn(delayed_id, acknowledged)
        scenario["phase"] = "green"
        old_proxy.close()
        candidate_proxy.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--reference-sha", "--main-sha", dest="main_sha", required=True,
        help="clean product-source reference: main locally, verified checkout in CI")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    args = parser.parse_args()
    repository = Path(__file__).resolve().parents[3]
    for path in (args.output, args.work_dir):
        if path.resolve().is_relative_to(repository):
            raise ValueError("evidence and temporary data must be outside the worktree")
    subprocess.run(["git", "merge-base", "--is-ancestor", args.main_sha, "HEAD"], cwd=repository, check=True)
    product_paths = ["engine/src", "engine/vendor", "engine/flapjack-http", "engine/flapjack-server",
        "engine/Cargo.toml", "engine/Cargo.lock", "engine/build.rs", "engine/.cargo", ".cargo"]
    subprocess.run(["git", "diff", "--exit-code", args.main_sha, "HEAD", "--", *product_paths],
        cwd=repository, check=True)
    if subprocess.check_output(["git", "status", "--porcelain"], cwd=repository, text=True).strip():
        raise ValueError("clean committed test-only tree required")
    args.output.mkdir(parents=True, exist_ok=False)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    info = binary_info(args.binary.resolve())
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repository, text=True).strip()
    assert info["dirty"] is False and info["dirtyKnown"] is True, info
    # Python-only fixture repairs do not alter this binary. Prove both source
    # trees match the named main instead of rebuilding identical engine code.
    subprocess.run(["git", "merge-base", "--is-ancestor", args.main_sha, info["revision"]],
        cwd=repository, check=True)
    subprocess.run(["git", "diff", "--exit-code", args.main_sha, info["revision"], "--", *product_paths],
        cwd=repository, check=True)
    with args.binary.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    (args.output / "run.json").write_text(json.dumps({"productReferenceSha": args.main_sha,
        "testOnlyHead": head, "binaryBuildHead": info["revision"], "buildInfo": info,
        "binarySha256": digest, "store": "local-only"}, indent=2) + "\n")
    cls = DelayedOldAppendAcrossTakeoverAndRestart
    cls.binary, cls.output, cls.work_dir = args.binary.resolve(), args.output.resolve(), args.work_dir.resolve()
    cls.profile, cls.measurements = info["profile"], {}
    cls.live_engines, cls.live_proxies, cls.preserved_cases = [], [], []
    cls.safety_stop = None
    with contextlib.ExitStack() as stack:
        cls.store = stack.enter_context(local_store(uuid.uuid4().hex[:16], args.output))
        try:
            with (args.output / "tests.txt").open("w") as log:
                result = unittest.TextTestRunner(stream=log, verbosity=2, failfast=True).run(unittest.TestSuite([
                    cls("test_delayed_old_append_across_takeover_and_restart")]))
        finally:
            # Preserve complete failed state before closing only this test's
            # processes; unlike the general harness, this local runner never
            # waits forever after a safety stop.
            for number, case in enumerate(cls.preserved_cases):
                shutil.copytree(case.root, args.output / f"accepted-write-lost-{number}")
            cls.close_all()
            for case in cls.preserved_cases:
                case.tmp.cleanup()
            (args.output / "measurements.json").write_text(json.dumps(cls.measurements, indent=2) + "\n")
        print((args.output / "tests.txt").read_text())
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
