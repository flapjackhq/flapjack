#!/usr/bin/env python3
"""Local-only narrow startup restart proof; no existing proof is changed."""

import argparse
import concurrent.futures
import contextlib
import json
from pathlib import Path
import subprocess
import sys
import threading
import unittest
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ha_slice1"))
from run import binary_info, local_store
from step1_probe import Engine, request
from proof import Slice2Proof
from delayed_old_append import _DelayedAppendStore


class SupervisorEngine(Engine):
    def __init__(self, *args, **kwargs):
        self.restart_exits = []
        for attempt in range(2):
            try:
                super().__init__(*args, **kwargs)
                return
            except RuntimeError:
                code = self.process.returncode
                self.restart_exits.append(code)
                if code != 75 or attempt:
                    raise
                # The supervisor observes a durable held tree before retrying;
                # no listener/banner was published by the classified exit.
                folder = Path(args[1])
                assert (folder / ".ha-rebuild-docs.json").exists()
                assert "→  Local:" not in Path(self.log.name).read_text()
        raise AssertionError("supervisor restart bound exhausted")


class StartupExitProof(Slice2Proof):
    def test_startup_discovery_exit_supervised_and_unmanaged(self):
        # Exact ack set is the actual successful public HTTP bodies, as in485.
        # The unmanaged child stays stopped with its durable HOLD. Only the
        # supervisor stand-in retries classified75; there is no engine retry.
        base = self.prefix
        self.measurements["delayed_old_append"] = []
        for supervised in (False, True):
            self.prefix = base + ("/supervised" if supervised else "/unmanaged")
            self.run_startup_case(
                "classic-old-slot-wins-"
                + ("supervised" if supervised else "unmanaged"),
                False,
                "old-slot-wins",
                supervised,
            )

    def run_startup_case(self, label, pipeline, mode, supervised):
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
        candidate = self.engine(
            new_folder, proxy=candidate_proxy, promote=False, extra_env=env
        )
        claim_reached, claim_release = threading.Event(), threading.Event()
        claims = []

        def hold_claim(path, wire):
            obj = json.loads(wire)
            if (
                obj["tenant_id"] == "docs"
                and obj["record_type"] == "takeover"
                and obj["promotion_number"] == 2
            ):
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
                    old.base + "/1/indexes/docs/batch",
                    "POST",
                    {"requests": [{"action": "addObject", "body": document}]},
                    timeout=0.2 if mode == "uncertain-response" else 60,
                )
                return {"objectID": delayed_id, "status": code, "body": raw.decode()}
            except TimeoutError:
                return {"objectID": delayed_id, "transportTimeout": True}

        scenario = {
            "case": label,
            "pipeline": pipeline,
            "mode": mode,
            "phase": "contested-append",
            "acknowledged": acknowledged,
            "observedPublicWrites": observed,
        }
        self.measurements["delayed_old_append"].append(scenario)
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            pending = pool.submit(old_request)
            try:
                self.assertTrue(
                    delayed.delivery_reached.wait(5),
                    "old append did not reach delivery gate",
                )
                promote = pool.submit(
                    request,
                    candidate.base + "/internal/ha/promote",
                    "POST",
                    {"tenant_id": "docs", "promotion_number": 2},
                    timeout=15,
                )
                self.assertTrue(
                    claim_reached.wait(5),
                    "takeover did not contend for old append's slot",
                )
                if mode != "new-slot-wins":
                    delayed.delivery_release.set()
                    self.assertTrue(
                        delayed.stored.wait(5), "old conditional append did not win"
                    )
                claim_release.set()
                code, raw, _ = promote.result(timeout=15)
                self.assertEqual(code, 200, raw)
                contested = json.loads(delayed.wire)
                slot = contested["slot"]
                remote_code, remote_wire, _ = self.remote(
                    f"log/{self.identities['docs']}/{slot:020}"
                )
                self.assertEqual(remote_code, 200)
                winner = json.loads(remote_wire)
                self.assertEqual(
                    winner["record_type"],
                    "takeover" if mode == "new-slot-wins" else "batch",
                )
                if mode != "new-slot-wins":
                    self.assertEqual(remote_wire, delayed.wire)
                self.assertEqual(
                    self.status(candidate)["takeover_slot"],
                    slot if mode == "new-slot-wins" else slot + 1,
                )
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
                scenario.update(
                    {
                        "contestedSlot": slot,
                        "winner": winner,
                        "claimSlots": [obj["slot"] for obj in claims],
                        "oldAppendStatuses": delayed.statuses,
                        "observedPublicWrites": observed,
                        "acknowledged": acknowledged,
                        "sourceLog": self.logs(include_takeovers=True),
                    }
                )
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
            self.assertFalse(
                scenario["rebuildMarkersBeforeCrash"]["old"],
                "this named case must exercise discovery during first activation",
            )
        for engine in (old, candidate):
            engine.process.kill()
            engine.process.wait(timeout=5)
        self.assertFalse(scenario["rebuildMarkersBeforeCrash"]["old"])
        self.assertEqual(len(acknowledged), 7)
        scenario["supervised"] = supervised
        resumed_new = self.engine(new_folder, promote=False, extra_env=env)
        scenario["newReplay"] = self.assert_acknowledged_documents(
            resumed_new, acknowledged
        )
        if supervised:
            from unittest.mock import patch

            with patch("http_proof.Engine", SupervisorEngine):
                resumed_old = self.engine(old_folder, promote=False, extra_env=env)
            scenario["exitCodes"] = resumed_old.restart_exits
            self.assertEqual(resumed_old.restart_exits, [75])
            scenario["oldState"] = self.status(resumed_old)
            self.assertEqual(scenario["oldState"]["role"], "follower")
            self.assertIs(scenario["oldState"]["writable"], False)
            self.assertFalse(
                (self.root / old_folder / ".ha-rebuild-docs.json").exists()
            )
            scenario["oldReplay"] = self.assert_acknowledged_documents(
                resumed_old, acknowledged
            )
            self.assertEqual(len(scenario["oldReplay"]), 7)
            resumed_old.close()
        else:
            # Allocate explicitly so the failed constructor's owned child and
            # exact exit code remain observable without changing shared Engine.
            child = Engine.__new__(Engine)
            child_env = {
                **self.store.env(),
                "FLAPJACK_HA_S3_LOG": "1",
                "FLAPJACK_S3_BUCKET": self.bucket,
                "FLAPJACK_S3_REGION": self.store.region,
                "FLAPJACK_HA_S3_PREFIX": self.prefix,
                "FLAPJACK_HA_INDEX_IDENTITIES": json.dumps(self.identities),
                "FLAPJACK_HA_IO_TIMEOUT_MS": "3000",
                "FLAPJACK_SNAPSHOT_INTERVAL": "0",
                "FLAPJACK_ENV": "development",
                **env,
            }
            try:
                Engine.__init__(child, self.binary, self.root / old_folder, child_env)
            except RuntimeError:
                pass
            else:
                child.close()
                self.fail(
                    "startup takeover discovery opened a listener instead of classified exit75"
                )
            self.assertEqual(child.process.returncode, 75)
            self.assertTrue((self.root / old_folder / ".ha-rebuild-docs.json").exists())
            self.assertNotIn("→  Local:", Path(child.log.name).read_text())
            scenario["exitCodes"] = [child.process.returncode]
            scenario["unmanagedDurableHold"] = True
        scenario["phase"] = "green"
        resumed_new.close()
        old_proxy.close()
        candidate_proxy.close()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("binary", type=Path)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--work-dir", type=Path, required=True)
    a = p.parse_args()
    a.output.mkdir(parents=True, exist_ok=False)
    a.work_dir.mkdir(parents=True, exist_ok=True)
    info = binary_info(a.binary.resolve())
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    assert info["dirty"] is False and info["dirtyKnown"] is True
    (a.output / "run.json").write_text(
        json.dumps({"head": head, "buildInfo": info}, indent=2) + "\n"
    )
    cls = StartupExitProof
    cls.binary = a.binary.resolve()
    cls.output = a.output.resolve()
    cls.work_dir = a.work_dir.resolve()
    cls.profile = info["profile"]
    cls.measurements = {}
    cls.live_engines = []
    cls.live_proxies = []
    cls.preserved_cases = []
    cls.safety_stop = None
    with contextlib.ExitStack() as stack:
        cls.store = stack.enter_context(local_store(uuid.uuid4().hex[:16], a.output))
        try:
            with (a.output / "tests.txt").open("w") as log:
                result = unittest.TextTestRunner(
                    stream=log, verbosity=2, failfast=True
                ).run(
                    unittest.TestSuite(
                        [cls("test_startup_discovery_exit_supervised_and_unmanaged")]
                    )
                )
        finally:
            cls.close_all()
            for case in cls.preserved_cases:
                case.tmp.cleanup()
            (a.output / "measurements.json").write_text(
                json.dumps(cls.measurements, indent=2) + "\n"
            )
    print((a.output / "tests.txt").read_text())
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
