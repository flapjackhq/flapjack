"""No new log protocol: reconcile an uncommitted task on the next writer."""

import json
import os
import signal
import time

from step1_probe import api, request


class SecondCopyAnswerCases:
    def second_copy_wait_gate(self, gate):
        deadline = time.monotonic() + 10
        while not gate.with_suffix(".reached").exists():
            self.assertLess(
                time.monotonic(), deadline, "pre-append checkpoint not reached"
            )
            time.sleep(0.01)

    def second_copy_task_pending(self, engine, number, *, known_rejections):
        code, raw, _ = request(engine.base + f"/1/indexes/docs/task/{number}")
        self.assertEqual(code, 200, raw)
        expected = {"status": "notPublished", "pendingTask": True}
        body = json.loads(raw)
        if known_rejections:
            expected["rejectedCount"] = 0
            self.assertIs(type(body.get("rejectedCount")), int)
        self.assertEqual(body, expected)

    def second_copy_task_absent(self, engine, number):
        # Use the index route: the memory-only global route cannot prove absence.
        code, raw, _ = request(engine.base + f"/1/indexes/docs/task/{number}")
        self.assertEqual(code, 404, raw)
        self.assertEqual(json.loads(raw)["status"], 404)
        self.assertNotIn("pendingTask", json.loads(raw))

    def second_copy_seed(self):
        writer = self.engine()
        code, raw, _ = self.batch(
            writer, [{"objectID": "seed", "brand": "oak", "marker": "kept"}]
        )
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)["taskID"])
        expected = self.metadata_view(writer)
        writer.close()
        follower = self.engine("second-copy", promote=False)
        self.wait_metadata_matches(follower, expected)
        return follower, expected

    def second_copy_kill_issuer(self, writer):
        writer.process.kill()
        self.assertEqual(writer.process.wait(timeout=10), -signal.SIGKILL)
        writer.close()

    def test_ha_second_copy_settings_refusal_404_then_identical_retry(self):
        if os.name != "posix":
            self.skipTest("native writer lock requires POSIX flock")
        import fcntl

        follower, expected = self.second_copy_seed()
        gate = self.root / "second-copy-settings-handoff"
        writer = self.engine(
            extra_env={
                "FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS": "1000",
                "FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE": str(gate),
            }
        )
        before_rows = self.committed_rows()
        before_logs = self.logs()
        body = {"attributesForFaceting": ["brand"]}
        with (self.root / "data/docs/.tantivy-writer.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            try:
                # HTTP returns the client task before the real queued rebuild
                # attempts its native writer lock. The payload itself is valid.
                pending = self.metadata_call(writer, "PUT", "settings", body)
                number = pending["taskID"]
                self.assertIs(type(number), int)
                self.second_copy_wait_gate(gate)
                self.second_copy_task_pending(writer, number, known_rejections=True)
                self.second_copy_task_pending(follower, number, known_rejections=False)
            finally:
                gate.with_suffix(".release").touch()
            deadline = time.monotonic() + 15
            while True:
                code, raw, _ = request(writer.base + f"/1/indexes/docs/task/{number}")
                if code == 400:
                    self.assert_failed_task(code, raw)
                    break
                self.assertEqual(code, 200, raw)
                self.assertEqual(
                    json.loads(raw), {"status": "notPublished", "pendingTask": True, "rejectedCount": 0}
                )
                self.assertLess(
                    time.monotonic(),
                    deadline,
                    "background settings work did not refuse",
                )
                time.sleep(0.02)
            self.assertEqual(self.committed_rows(), before_rows)
            self.assertEqual(
                self.logs(), before_logs, "refused settings wrote a remote row"
            )
            self.assertEqual(self.metadata_view(writer), expected)
            self.second_copy_task_pending(follower, number, known_rejections=False)
            self.second_copy_kill_issuer(writer)
        self.assertEqual(self.promote(follower, 2)[0], 200)
        self.second_copy_task_absent(follower, number)
        self.assertEqual(self.metadata_view(follower), expected)
        retry = self.metadata_call(follower, "PUT", "settings", body)
        self.assertNotEqual(retry["taskID"], number)
        self.wait_settings_published(follower, retry["taskID"])
        self.assertFalse(
            api(follower.base, f"/1/indexes/docs/task/{retry['taskID']}")["pendingTask"]
        )
        self.assertEqual(
            sum(
                row["op_type"] == "settings"
                for obj in self.logs()
                for row in obj["entries"]
            ),
            1,
        )
        actual = self.metadata_view(follower)
        self.assertEqual(actual["settings"]["attributesForFaceting"], ["brand"])
        self.assertEqual(actual["documents"], expected["documents"])
        self.assertEqual(actual["facets"], {"brand": {"oak": 1}})
        self.assertEqual(actual["rules"], expected["rules"])
        self.assertEqual(actual["synonyms"], expected["synonyms"])
        # The old task never becomes published or failed on the promoted copy.
        self.second_copy_task_absent(follower, number)

    def test_ha_second_copy_ambiguous_document_404_then_identical_retry(self):
        follower, expected = self.second_copy_seed()
        gate = self.root / "second-copy-document-before-append"
        writer = self.engine(
            extra_env={
                "FLAPJACK_HA_ACK_TIMEOUT_MS": "500",
                "FLAPJACK_HA_TEST_DOCUMENT_GATE": str(gate),
            }
        )
        before_rows = self.committed_rows()
        before_logs = self.logs()
        documents = [
            {"objectID": "retry-on-next-writer", "brand": "pine", "marker": "once"}
        ]
        # This is an upsert with a stable ID. No insert-only importer, increment
        # or unrelated batch is silently replayed by this retry policy.
        code, raw, headers = self.batch(writer, documents)
        self.assertEqual(code, 503, raw)
        self.assertEqual(
            {k.lower(): v for k, v in headers.items()}.get(
                "x-flapjack-write-ambiguous"
            ),
            "true",
        )
        number = json.loads(raw)["taskID"]
        self.assertIs(type(number), int)
        self.second_copy_wait_gate(gate)
        self.second_copy_task_pending(writer, number, known_rejections=True)
        self.second_copy_task_pending(follower, number, known_rejections=False)
        self.assertEqual(self.committed_rows(), before_rows)
        self.assertEqual(
            self.logs(), before_logs, "held request entered the remote log"
        )
        self.assertEqual(self.metadata_view(follower), expected)
        # Kill while the gate is held, so this admitted task never appends.
        # close() would release work through graceful shutdown and is not used.
        self.second_copy_kill_issuer(writer)
        self.assertEqual(self.promote(follower, 2)[0], 200)
        self.second_copy_task_absent(follower, number)
        self.assertEqual(self.metadata_view(follower), expected)
        code, raw, _ = self.batch(follower, documents)
        self.assertEqual(code, 200, raw)
        retry = json.loads(raw)["taskID"]
        self.assertNotEqual(retry, number)
        self.wait_settings_published(follower, retry)
        self.assertFalse(
            api(follower.base, f"/1/indexes/docs/task/{retry}")["pendingTask"]
        )
        self.assertEqual(
            sum(
                row["payload"].get("objectID") == documents[0]["objectID"]
                for obj in self.logs()
                for row in obj["entries"]
            ),
            1,
        )
        actual = self.metadata_view(follower)
        self.assertEqual(actual["settings"], expected["settings"])
        self.assertEqual(actual["rules"], expected["rules"])
        self.assertEqual(actual["synonyms"], expected["synonyms"])
        self.assertEqual(
            actual["documents"],
            {
                **expected["documents"],
                documents[0]["objectID"]: documents[0],
            },
        )
        self.second_copy_task_absent(follower, number)
