#!/usr/bin/env python3
"""Engine HTTP recovery/fault proof, shared by local and explicit real-S3 modes."""
import concurrent.futures
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import math
import os
import re
from pathlib import Path
import secrets
import shutil
import statistics
import socket
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit

from step1_probe import ensure_writer, Engine, api, request
from large import wait_for_published


def snapshot_diagnostic_path(path):
    parsed=urlsplit(path)
    operations=[(key,value) for key,value in parse_qsl(parsed.query,keep_blank_values=True)
                if key in {'uploads','uploadId','partNumber'}]
    return urlunsplit(('', '', parsed.path, urlencode(operations), ''))


class Proxy:
    def __init__(self, store):
        self.store = store
        self.mode = "normal"
        self.takeover_mode = "normal"
        self.puts = []
        self.takeovers = []
        self.before_log_put = None
        self.before_log_get = None
        self.before_log_list = None
        self.truncate_snapshot_downloads = 0
        self.events = []
        self.data_root = None
        self.original = None
        self.late_status = None
        self.read_error = False
        self.closed = False
        self.lock = threading.Lock()
        self.reads = []
        self.connections = 0
        self.close_every = 0
        self.server_closes = 0
        self.snapshot_requests = []
        self.allow_log_through = None
        self.blocked_log_put = threading.Event()
        self.snapshot_reply_reached = threading.Event()
        self.snapshot_reply_release = threading.Event()
        self.snapshot_reply_release.set()
        self.download_reached = threading.Event()
        self.download_release = threading.Event()
        self.download_release.set()
        self.read_reached = threading.Event()
        self.read_release = threading.Event()
        self.read_release.set()
        proxy = self
        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            connection_requests = 0

            def handle(self):
                try:
                    super().handle()
                except (ConnectionResetError, BrokenPipeError):
                    # Fault cases kill engines with idle pooled sockets.
                    pass

            def log_message(self, *args):
                pass

            def do_GET(self):
                self.forward()

            def do_PUT(self):
                self.forward()

            def do_POST(self):
                self.forward()

            def do_DELETE(self):
                self.forward()

            def forward(self):
                self.connection_requests += 1
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                transfer = None
                if "/snapshots/" in self.path:
                    transfer = {"method": self.command, "path": snapshot_diagnostic_path(self.path), "request_bytes": len(body),
                                "if_none_match": self.headers.get("If-None-Match")}
                    with proxy.lock:
                        proxy.snapshot_requests.append(transfer)
                mode = proxy.mode if self.command == "PUT" and ("/log/" in self.path or (proxy.mode == "snapshot_delay" and self.path.split("?",1)[0].endswith(".tar.gz"))) else "normal"
                if self.command == "PUT" and "/log/" in self.path:
                    obj = json.loads(body)
                    if obj["tenant_id"] != "docs":mode="normal"
                    elif obj["record_type"]=="takeover":mode=proxy.takeover_mode
                    try:
                        journal = json.loads((proxy.data_root / obj["tenant_id"] / "ha-log-state.json").read_text())
                        journal_matches = (journal["pending_wire"].encode() == body)
                    except (OSError, ValueError, TypeError):
                        journal_matches = False
                    with proxy.lock:
                        recorded = {"path": self.path, "body": body, "time": time.monotonic(), "conditional": self.headers.get("If-None-Match"), "mode": mode, "journal_matches": journal_matches,
                                    "headers": {k: v for k, v in self.headers.items() if k.lower() in ("if-none-match", "x-amz-server-side-encryption", "x-amz-server-side-encryption-aws-kms-key-id", "content-type")}}
                        if obj["record_type"]=="batch":
                            proxy.puts.append(recorded)
                            proxy.events.append(("PUT", recorded))
                        else:
                            proxy.takeovers.append(recorded)
                    if proxy.before_log_put is not None:
                        proxy.before_log_put(self.path,body)
                    if obj["record_type"]=="batch" and proxy.allow_log_through is not None and obj["slot"] > proxy.allow_log_through:
                        proxy.blocked_log_put.set()
                        self.close_connection = True
                        return
                if self.command=="GET" and "/log/" in self.path and proxy.before_log_get is not None:
                    proxy.before_log_get(self.path)
                query = dict(parse_qsl(urlsplit(self.path).query))
                log_list = self.command == "GET" and query.get("list-type") == "2" and "/log/" in "/" + query.get("prefix", "")
                if log_list and proxy.before_log_list is not None:
                    proxy.before_log_list(self.path)
                if self.command == "GET" and ("/log/" in self.path or log_list) and proxy.read_error:
                    self.send_response(503)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if mode == "late_original" and proxy.original is None:
                    proxy.original = recorded
                    self.close_connection = True
                    return
                if mode == "block_upserts":
                    mode = "interrupt" if any(e["op_type"] == "upsert" for e in obj["entries"]) else "normal"
                if mode == "interrupt":
                    self.close_connection = True
                    return
                try:
                    status, data, headers = proxy.store.request(self.path, self.command, body if self.command in ("PUT", "POST") else None, dict(self.headers))
                    if transfer is not None:
                        transfer.update({"status": status, "response_bytes": len(data)})
                    if self.command == "GET" and self.path.split("?",1)[0].endswith(".tar.gz"):
                        proxy.download_reached.set()
                        proxy.download_release.wait(120)
                    if self.command == "GET" and self.path.split("?",1)[0].endswith(".tar.gz") and proxy.truncate_snapshot_downloads:
                        proxy.truncate_snapshot_downloads -= 1
                        cut = max(1, len(data)//2)
                        self.send_response(status)
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        self.wfile.write(data[:cut])
                        self.wfile.flush()
                        self.close_connection = True
                        if transfer is not None:
                            transfer.update({"response_bytes": cut, "truncated": True})
                        return
                    if self.command == "GET" and "/log/" in self.path:
                        with proxy.lock:
                            proxy.reads.append({"path": self.path, "status": status, "time": time.monotonic()})
                        proxy.read_reached.set()
                        if not proxy.read_release.wait(15):
                            self.close_connection = True
                            return
                    if self.command == "PUT" and self.path.split("?", 1)[0].endswith(".tar.gz"):
                        proxy.snapshot_reply_reached.set()
                        if not proxy.snapshot_reply_release.wait(120):
                            self.close_connection = True
                            return
                    if mode == "precondition_reply":
                        status = 412
                    if mode == "snapshot_delay":
                        time.sleep(1.2)
                    if self.command == "GET" and "/log/" in self.path and status == 404:
                        with proxy.lock:
                            proxy.events.append(("GET404", self.path))
                    if mode == "late_original" and status == 200:
                        original = proxy.original
                        proxy.late_status = proxy.store.request(original["path"], "PUT", original["body"], original["headers"])[0]
                    if mode == "drop_reply":
                        self.close_connection = True
                        return
                    if mode == "timeout_reply":
                        time.sleep(2)
                    self.send_response(status)
                    for k, v in headers.items():
                        if k.lower() not in ("connection", "transfer-encoding", "content-length", "server", "date"):
                            self.send_header(k, v)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    if proxy.close_every and self.connection_requests >= proxy.close_every:
                        with proxy.lock:
                            proxy.server_closes += 1
                        self.close_connection = True
                except Exception:
                    self.close_connection = True
        class Server(ThreadingHTTPServer):
            def get_request(self):
                connection, address = super().get_request()
                connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                with proxy.lock:
                    proxy.connections += 1
                return connection, address
        self.server = Server(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.server.server_port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        if self.closed:
            return
        self.closed = True
        self.read_release.set()
        self.download_release.set()
        self.snapshot_reply_release.set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


class Proof(unittest.TestCase):
    binary = None
    store = None
    measurements = {}
    profile = "debug"
    work_dir = Path("target/ha-work")
    output = Path("target/ha_slice1_evidence")
    live_engines = []
    live_proxies = []

    @classmethod
    def close_all(cls):
        errors = []
        for resource in [*reversed(cls.live_engines), *reversed(cls.live_proxies)]:
            try:
                resource.close()
            except Exception as error:
                errors.append(type(error).__name__)
        cls.live_engines, cls.live_proxies = [], []
        if errors:
            raise RuntimeError("harness cleanup failed: " + ", ".join(errors))

    def setUp(self):
        original_request = self.store.request
        def restore_request():
            if getattr(type(self), 'safety_stop', None) is None:
                self.store.request = original_request
        self.addCleanup(restore_request)
        Path(self.work_dir).mkdir(parents=True, exist_ok=True)
        self.tmp = tempfile.TemporaryDirectory(prefix="ha-http-proof-", dir=self.work_dir)
        self.root = Path(self.tmp.name)
        self.bucket, self.prefix = self.store.case(self._testMethodName + "-" + secrets.token_hex(6))
        self.identities = {"docs": "docs-" + secrets.token_hex(8), "second": "second-" + secrets.token_hex(8)}
        self.engines = []
        self.proxies = []
        self.acks = []
        self.previous_failures = len(self._outcome.result.errors) + len(self._outcome.result.failures)

    def tearDown(self):
        if len(self._outcome.result.errors) + len(self._outcome.result.failures) > self.previous_failures:
            for engine in self.engines:
                if Path(engine.log.name).exists():
                    print(Path(engine.log.name).read_text()[-7000:], file=sys.stderr)
        for engine in reversed(self.engines):
            engine.close()
        for proxy in self.proxies:
            proxy.close()
        evidence = self.output / self._testMethodName
        evidence.mkdir(parents=True, exist_ok=True)
        for log in self.root.glob("*.log"):
            shutil.copyfile(log, evidence / log.name)
        self.tmp.cleanup()

    def engine(self, folder="data", proxy=None, enabled=True, io_timeout=None, extra_env=None, startup_timeout=60, promote=True):
        io_timeout = io_timeout or (30000 if self.store.real_s3 else 3000)
        if proxy:
            proxy.data_root = self.root / folder
        env = {**self.store.env(proxy), "FLAPJACK_HA_S3_LOG": "1" if enabled else "0", "FLAPJACK_S3_BUCKET": self.bucket if enabled else None,
               "FLAPJACK_S3_REGION": self.store.region, "FLAPJACK_HA_S3_PREFIX": self.prefix,
               "FLAPJACK_HA_INDEX_IDENTITIES": json.dumps(self.identities),
               "FLAPJACK_HA_IO_TIMEOUT_MS": str(io_timeout),
               "FLAPJACK_SNAPSHOT_INTERVAL": "0", "FLAPJACK_ENV": "development"}
        env["RUST_LOG"] = "warn,flapjack_http::ha_log=info"
        env["FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC"] = None
        env.update(extra_env or {})
        engine = Engine(self.binary, self.root / folder, env, startup_timeout=startup_timeout)
        self.engines.append(engine)
        self.live_engines.append(engine)
        if env.get("FLAPJACK_HA_S3_LOG")=="1" and promote:
            for tenant in json.loads(env["FLAPJACK_HA_INDEX_IDENTITIES"]):
                ensure_writer(engine,tenant)
        return engine

    def proxy(self):
        proxy = Proxy(self.store)
        self.proxies.append(proxy)
        self.live_proxies.append(proxy)
        return proxy

    def remote(self, key, method="GET", body=None, headers=None):
        return self.store.request(f"/{self.bucket}/{self.prefix}/{key}", method, body, headers)

    def batch(self, engine, docs, tenant="docs"):
        return request(engine.base + f"/1/indexes/{tenant}/batch", "POST", {"requests": [{"action": "addObject", "body": d} for d in docs]})

    def logs(self, tenant="docs", include_takeovers=False):
        result = []
        previous = ""
        source_seq = 0
        promotion=0
        writer=None
        ids = set()
        for slot in range(1, 10000):
            status, raw, _ = self.remote(f"log/{self.identities[tenant]}/{slot:020}")
            if status == 404:
                break
            self.assertEqual(status, 200)
            obj = json.loads(raw)
            self.assertEqual(obj["slot"], slot)
            self.assertEqual(obj["previous_hash"], previous)
            self.assertNotIn(obj["batch_id"], ids, "a batch appeared in two slots")
            ids.add(obj["batch_id"])
            if obj['record_type']=='takeover':
                self.assertEqual(obj['entries'],[])
                self.assertGreater(obj['promotion_number'],promotion)
                self.assertEqual(obj['digest'],hashlib.sha256(b'[]').hexdigest())
                promotion,writer=obj['promotion_number'],obj['writer_id']
            else:
                self.assertEqual(obj['record_type'],'batch')
                self.assertTrue(obj['entries'])
                self.assertEqual(obj['promotion_number'],promotion)
                if promotion:self.assertEqual(obj['writer_id'],writer)
            for entry in obj["entries"]:
                source_seq += 1
                self.assertEqual(entry["seq"], source_seq)
            previous = hashlib.sha256(raw).hexdigest()
            if include_takeovers or obj['record_type']=='batch':result.append(obj)
        return result

    def assert_acks_logged_and_restored(self, engine, acks):
        logs = self.logs()
        entries = [e for o in logs for e in o["entries"]]
        for action, object_id, marker in acks:
            if action == "delete":
                self.assertTrue(any(e["op_type"] == "delete" and e["payload"].get("objectID") == object_id for e in entries), object_id)
                self.assertEqual(request(engine.base + f"/1/indexes/docs/{object_id}")[0], 404)
            else:
                self.assertTrue(any(e["op_type"] == "upsert" and e["payload"].get("body", {}).get("marker") == marker for e in entries), object_id)
                value = api(engine.base, f"/1/indexes/docs/{object_id}")
                self.assertEqual(value["marker"], marker)
        return len(logs), len(entries)

    def assert_retries_are_immutable(self, proxy):
        seen, absent = {}, set()
        for kind, value in proxy.events:
            if kind == "GET404":
                absent.add(value)
                continue
            batch_id = json.loads(value["body"])["batch_id"]
            if batch_id in seen:
                self.assertIn(value["path"], absent, "re-send without an intervening 404")
                self.assertEqual(value["path"], seen[batch_id]["path"])
                self.assertEqual(value["body"], seen[batch_id]["body"])
            self.assertEqual(value["conditional"], "*")
            self.assertTrue(value["journal_matches"])
            seen[batch_id] = value
            absent.discard(value["path"])

    def test_1_continuous_writes_sigkill_disk_loss_snapshot_replay(self):
        engine = self.engine()
        code,raw,_=self.batch(engine, [{"objectID": f"seed-{i}", "marker": f"seed-{i}"} for i in range(16)])
        self.assertEqual(code,200,raw)
        wait_for_published(engine.base,json.loads(raw)["taskID"],timeout=15)
        api(engine.base, "/1/indexes/docs/snapshot", "POST", {})
        stop = threading.Event()
        lock = threading.Lock()
        acks = []
        failures = []
        journal_path = self.root / "http-200.jsonl"
        def writer(worker):
            iteration = 0
            while not stop.is_set():
                object_id = f"worker-{worker}-{iteration}"
                marker = object_id + "-accepted"
                try:
                    if iteration == 0:
                        object_id = f"seed-{worker}"
                        status, body, _ = request(engine.base + f"/1/indexes/docs/{object_id}", "DELETE")
                        records = [("delete", object_id, "")]
                    elif iteration % 3 == 0:
                        status, body, _ = request(engine.base + f"/1/indexes/docs/{object_id}", "PUT", {"marker": marker, "n": iteration})
                        records = [("save", object_id, marker)]
                    elif iteration % 3 == 1:
                        records = [("save", object_id, marker), ("save", object_id + "b", marker + "b")]
                        status, body, _ = self.batch(engine, [{"objectID": oid, "marker": value} for _, oid, value in records])
                    else:
                        status, body, _ = request(engine.base + "/1/indexes/docs", "POST", {"marker": marker})
                        records = [("save", json.loads(body)["objectID"], marker)] if status == 200 else []
                    if status == 200:
                        with lock:
                            acks.extend(records)
                            with journal_path.open("a") as out:
                                out.write(json.dumps({"status": 200, "records": records}) + "\n")
                                out.flush()
                                os.fsync(out.fileno())
                    else:
                        failures.append(status)
                except (OSError, TimeoutError, ValueError) as e:
                    failures.append(type(e).__name__)
                iteration += 1
        threads = [threading.Thread(target=writer, args=(i,)) for i in range(4)]
        for t in threads:
            t.start()
        try:
            deadline = time.monotonic() + 30
            while len(acks) < 24 and time.monotonic() < deadline:
                time.sleep(.02)
            self.assertGreaterEqual(len(acks), 24)
            # Capture another checkpoint with writes in flight, then lose both
            # the process and its entire folder while the writer threads run.
            snap = api(engine.base, "/1/indexes/docs/snapshot", "POST", {})
            while len(acks) < 64 and time.monotonic() < deadline:
                time.sleep(.02)
            self.assertGreaterEqual(len(acks), 64)
            engine.process.kill()
            engine.process.wait()
        finally:
            stop.set()
            for t in threads:
                t.join(timeout=65)
            self.assertFalse(any(t.is_alive() for t in threads))
        disk_acks = [tuple(record) for line in journal_path.read_text().splitlines() for record in json.loads(line)["records"]]
        self.assertEqual(disk_acks, acks)
        status, snapshot, _ = self.remote(snap['key'])
        self.assertEqual(status, 200)
        with tarfile.open(fileobj=io.BytesIO(snapshot), mode="r:gz") as tar:
            def archived(name):
                return tar.extractfile(next(n for n in tar.getnames() if n.removeprefix("./") == name)).read()
            note = json.loads(archived("ha-snapshot.json"))
            # The confirmed replay cursor C may trail captured contents X.
            # Both exact positions still have to match the snapshot response.
            self.assertEqual(int(archived("committed_seq")), snap["contents_seq"])
            self.assertEqual(note["cursor"]["source_seq"], snap["source_seq"])
            self.assertGreaterEqual(snap["contents_seq"], snap["source_seq"])
            self.assertEqual(note["cursor"]["slot"], snap["log_number"])
        shutil.rmtree(self.root / "data")
        restore_start = time.perf_counter()
        restored = self.engine("fresh")
        restore_to_ready_ms = (time.perf_counter() - restore_start) * 1000.0
        restore_line = next(line for line in Path(restored.log.name).read_text().splitlines()
                            if "HA snapshot plus log restore complete" in line and 'tenant="docs"' in line)
        restore_ms = float(re.search(r"restore_elapsed_ms=([0-9.]+)", restore_line).group(1))
        restored_documents = api(restored.base, "/1/indexes/docs/query", "POST", {"query": "", "hitsPerPage": 0})["nbHits"]
        restored_index_bytes = sum(p.stat().st_size for p in (self.root / "fresh/docs").rglob("*") if p.is_file())
        slots, entries = self.assert_acks_logged_and_restored(restored, disk_acks)
        evidence = self.output
        evidence.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(journal_path, evidence / "http-200.jsonl")
        (evidence / "log-objects.json").write_text(json.dumps(self.logs(), indent=2))
        (evidence / "snapshot-checkpoint.json").write_text(json.dumps(note, indent=2))
        self.measurements["crash_restore"] = {"recorded_200_responses": len(journal_path.read_text().splitlines()), "acknowledged_effects": len(disk_acks), "missing": 0, "log_objects": slots, "log_entries": entries, "snapshot_log_number": snap["log_number"], "snapshot_source_seq": snap["source_seq"], "non_200_during_checkpoint_or_kill": len(failures)}
        self.measurements["crash_restore"].update({"restore_elapsed_ms": restore_ms, "restore_to_ready_ms_including_process_startup": restore_to_ready_ms,
            "restored_documents": restored_documents, "restored_index_bytes_including_oplog_and_sidecars": restored_index_bytes, "compressed_snapshot_bytes": len(snapshot),
            "label": self.store.label(self.profile) + "; snapshot plus log restore"})
        (evidence / "restore-timing.log").write_text(restore_line + "\n")

    def test_2_dropped_and_timed_out_upload_replies(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, io_timeout=1500)
        acks = []
        for mode in ("drop_reply", "timeout_reply"):
            proxy.mode = mode
            for i in range(4):
                doc = {"objectID": f"{mode}-{i}", "marker": f"{mode}-{i}"}
                code,raw,_=self.batch(engine,[doc]);self.assertEqual(code,200,raw)
                acks.append(("save", doc["objectID"], doc["marker"]))
        proxy.mode = "normal"
        wait_for_published(engine.base,json.loads(raw)["taskID"],timeout=15)
        slots, _ = self.assert_acks_logged_and_restored(engine, acks)
        self.assertTrue(all(p["conditional"] == "*" for p in proxy.puts))
        self.assertTrue(all(p["journal_matches"] for p in proxy.puts), "PUT preceded its exact durable journal")
        self.assert_retries_are_immutable(proxy)
        engine.process.kill()
        engine.process.wait()
        shutil.rmtree(self.root / "data")
        restored = self.engine("fresh")  # log-only recovery: no snapshot exists
        self.assert_acks_logged_and_restored(restored, acks)
        self.measurements["lost_replies"] = {"recorded_200": len(acks), "objects": slots, "duplicate_batches": 0, "log_only_restore": "passed"}

    def test_3_lost_request_resends_after_same_disk_restart(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, io_timeout=1500)
        proxy.mode = "interrupt"
        status, _, headers = self.batch(engine, [{"objectID": "uncertain", "marker": "uncertain"}])
        self.assertEqual(status, 503)
        self.assertEqual(headers.get("x-flapjack-write-ambiguous"), "true")
        pending = json.loads(json.loads((self.root / "data/docs/ha-log-state.json").read_text())["pending_wire"])
        self.assertEqual(self.logs(), [])
        original = proxy.puts[0]
        self.assertTrue(original["journal_matches"])
        self.assertEqual(self.batch(engine, [{"objectID": "independent", "marker": "independent"}], "second")[0], 200)
        engine.process.kill()
        engine.process.wait()
        restarted = self.engine(proxy=proxy, io_timeout=1500)
        self.assertEqual(self.batch(restarted, [{"objectID": "restart-queued", "marker": "restart-queued"}])[0], 503)
        held = json.loads(json.loads((self.root / "data/docs/ha-log-state.json").read_text())["pending_wire"])
        self.assertEqual(held, pending)
        proxy.mode = "normal"
        code,raw,_=self.batch(restarted,[{"objectID":"after-settle","marker":"after-settle"}])
        self.assertEqual(code,200,raw)
        logs = self.logs()
        self.assertEqual(logs[0]["batch_id"], pending["batch_id"])
        self.assertEqual(sum(o["batch_id"] == pending["batch_id"] for o in logs), 1)
        attempts = [p for p in proxy.puts if json.loads(p["body"])["batch_id"] == pending["batch_id"]]
        self.assertGreaterEqual(len(attempts), 2)
        self.assert_retries_are_immutable(proxy)
        self.assertTrue(all(p["path"] == original["path"] and p["body"] == original["body"] and p["conditional"] == "*" and p["journal_matches"] for p in attempts))
        wait_for_published(restarted.base,json.loads(raw)["taskID"],timeout=15)
        self.assertEqual(api(restarted.base, "/1/indexes/docs/uncertain")["marker"], "uncertain")
        self.assert_acks_logged_and_restored(restarted, [("save", "after-settle", "after-settle")])
        self.measurements["interrupted_upload"] = {"unlogged_200": 0, "503_responses_checked": 2, "same_pending_batch_after_restart": True, "identical_same_slot_attempts": len(attempts), "automatic_recovery_after_transport_returns": True, "independent_index": "200"}

    def test_4_occupied_slot_stops_writer(self):
        engine = self.engine()
        key = f"log/{self.identities['docs']}/{2:020}"
        foreign = b'{"record_type":"takeover","promotion_number":1}'
        self.assertEqual(self.remote(key, "PUT", foreign, {"If-None-Match": "*"})[0], 200)
        self.assertEqual(self.batch(engine, [{"objectID": "fenced", "marker": "fenced"}])[0], 503)
        self.assertEqual(self.batch(engine, [{"objectID": "still-fenced", "marker": "still-fenced"}])[0], 503)
        self.assertEqual(self.remote(key)[1], foreign)
        self.assertEqual(self.remote(key[:-20] + f"{3:020}")[0], 404)
        self.assertEqual(self.batch(engine, [{"objectID": "second", "marker": "second"}], "second")[0], 200)
        self.measurements["occupied_slot"] = "held without overwrite, next slot or 200; other index continues"

    def test_5_local_store_latency(self):
        figures = {}
        for enabled in (False, True):
            engine = self.engine("latency-on" if enabled else "latency-off", enabled=enabled)
            samples = []
            for i in range(55):
                start = time.perf_counter()
                self.assertEqual(self.batch(engine, [{"objectID": f"bench-{i}", "marker": "x" * 128}])[0], 200)
                elapsed = (time.perf_counter() - start) * 1000
                if i >= 5:
                    samples.append(elapsed)
            ordered = sorted(samples)
            figures["flag_on" if enabled else "flag_off"] = {"requests": len(samples), "mean_ms": statistics.mean(samples), "p50_ms": statistics.median(samples), "p95_ms": ordered[math.ceil(.95 * len(samples)) - 1]}
            engine.close()
        figures["label"] = self.store.label(self.profile) + "; sequential singleton HTTP batches; 5 warmups then 50 samples; no front door"
        self.measurements["latency"] = figures

    def test_6_unsupported_mutations_cannot_replace_log_coordinates(self):
        engine = self.engine()
        self.assertEqual(self.batch(engine, [{"objectID": "kept", "marker": "kept"}])[0], 200)
        settings = api(engine.base, "/1/indexes/docs/settings", "PUT", {})
        deadline = time.monotonic() + 10
        while api(engine.base, f"/1/indexes/docs/task/{settings['taskID']}")["status"] != "published":
            self.assertLess(time.monotonic(), deadline, "empty settings task did not publish")
            time.sleep(.02)
        code,raw,_=request(engine.base+'/1/indexes/docs/kept/partial','POST',{'marker':'partial'})
        self.assertEqual(code,200,raw)
        self.assertEqual(api(engine.base,'/1/indexes/docs/kept')['marker'],'partial')
        code,raw,_=request(engine.base+'/1/indexes/docs/clear','POST',{})
        self.assertEqual(code,200,raw)
        self.assertEqual(request(engine.base+'/1/indexes/docs/kept')[0],404)
        self.assertEqual(self.batch(engine,[{'objectID':'kept','marker':'kept'}])[0],200)
        before = self.logs()
        for path, method, body in [
            ("/1/indexes/docs", "DELETE", None),
            ("/1/indexes/docs/import", "POST", b"invalid"),
            ("/1/indexes/docs/settings", "PUT", {"replicas": ["virtual(refused)"]}),
            ("/1/indexes/docs/batch", "POST", {"requests": [{"action": "clear"}]}),
        ]:
            code, raw, _ = request(engine.base + path, method, body)
            self.assertEqual(code,409,path)
            self.assertEqual(json.loads(raw)["message"], "This operation is not available on a high-availability index")
            self.assertNotIn('taskID',json.loads(raw))
        self.assertEqual(self.logs(), before, "refused mutations must not append or replace log rows")
        self.assertEqual(api(engine.base, "/1/indexes/docs/kept")["marker"], "kept")
        self.assertEqual(api(engine.base, "/1/indexes/docs/query", "POST", {"query": "kept"})["nbHits"], 1)
        restored=self.engine('refusal-restored',promote=False)
        self.assertEqual(api(restored.base,'/1/indexes/docs/kept')['marker'],'kept')
        self.assertEqual(api(restored.base,'/1/indexes/docs/query','POST',{'query':'kept'})['nbHits'],1)
        self.assertEqual(self.logs(),before,'fresh-folder read-only restore must not replace log coordinates')
        self.measurements["unsupported_writes"] = "partial and clear logged; fixed refusals preserve exact rows, document and search on primary and fresh restore"

    def test_7_store_create_if_absent_is_repeatable(self):
        key = "conditional-race"
        bodies = [f"candidate-{i}".encode() for i in range(16)]
        def create(body):
            return self.remote(key, "PUT", body, {"If-None-Match": "*"})[0]
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            statuses = list(pool.map(create, bodies))
        self.assertEqual(statuses.count(200), 1, statuses)
        self.assertEqual(statuses.count(412), 15, statuses)
        winner = bodies[statuses.index(200)]
        self.assertEqual(self.remote(key)[1], winner)
        overwrite = self.remote(key, "PUT", b"overwrite-must-not-win", {"If-None-Match": "*"})[0]
        self.assertEqual(overwrite, 412)
        self.assertEqual(self.remote(key)[1], winner)
        self.measurements["conditional_create"] = {"concurrent_put_statuses": statuses, "created": 1, "precondition_failed": 15,
            "subsequent_overwrite_status": overwrite, "original_bytes_unchanged": True, "label": self.store.label(self.profile)}

    def test_8_crash_after_journal_sync_before_first_upload(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, extra_env={"FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC": "docs"})
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(self.batch, engine, [{"objectID": "before-upload", "marker": "before-upload"}])
            deadline = time.monotonic() + 10
            while "HA journal synced; test pause before upload" not in Path(engine.log.name).read_text():
                self.assertLess(time.monotonic(), deadline, "fault-injection seam was not reached")
                time.sleep(.02)
            pending = json.loads(json.loads((self.root / "data/docs/ha-log-state.json").read_text())["pending_wire"])
            self.assertEqual(proxy.puts, [], "engine uploaded before the post-sync crash")
            engine.process.kill()
            engine.process.wait()
            try:
                status = future.result()[0]
                self.assertNotEqual(status, 200)
            except OSError:
                pass
        restarted = self.engine(proxy=proxy)
        code,raw,_=self.batch(restarted,[{"objectID":"after-crash","marker":"after-crash"}])
        self.assertEqual(code,200,raw)
        logs = self.logs()
        self.assertEqual(logs[0]["batch_id"], pending["batch_id"])
        self.assertEqual(logs[0], pending)
        self.assertEqual(json.loads(proxy.puts[0]["body"]), pending)
        wait_for_published(restarted.base,json.loads(raw)["taskID"],timeout=15)
        self.assert_acks_logged_and_restored(restarted, [("save", "before-upload", "before-upload"), ("save", "after-crash", "after-crash")])
        self.measurements["post_journal_crash"] = {"puts_before_crash": 0, "recovered_unchanged_batch_and_slot": True, "duplicate_batches": 0}

    def test_9_original_arrives_after_resend(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy)
        proxy.mode = "late_original"
        code,raw,_=self.batch(engine,[{"objectID":"late-original","marker":"late-original"}])
        self.assertEqual(code,200,raw)
        self.assertEqual(proxy.late_status, 412)
        self.assertEqual(len(proxy.puts), 2)
        self.assertEqual(proxy.puts[0]["path"], proxy.puts[1]["path"])
        self.assertEqual(proxy.puts[0]["body"], proxy.puts[1]["body"])
        self.assertEqual(len(self.logs()), 1)
        self.assert_retries_are_immutable(proxy)
        wait_for_published(engine.base,json.loads(raw)["taskID"],timeout=15)
        self.assert_acks_logged_and_restored(engine, [("save", "late-original", "late-original")])
        self.measurements["late_original_after_resend"] = {"identical_put_attempts": 2, "late_original_status": 412, "log_slots": 1, "duplicate_batches": 0}

    def test_10_failed_read_does_not_authorize_resend(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy)
        proxy.mode = "interrupt"
        proxy.read_error = True
        self.assertEqual(self.batch(engine, [{"objectID": "unreadable", "marker": "unreadable"}])[0], 503)
        # The acknowledgment deadline can expire before a slow local commit.
        # Observe the initial attempt explicitly before counting its retries.
        deadline = time.monotonic() + 10
        while not proxy.puts and time.monotonic() < deadline:
            time.sleep(.02)
        self.assertEqual(len(proxy.puts), 1)
        proxy.mode = "normal"
        proxy.read_error = False
        code,raw,_=self.batch(engine,[{"objectID":"readable","marker":"readable"}])
        self.assertEqual(code,200,raw)
        self.assert_retries_are_immutable(proxy)
        wait_for_published(engine.base,json.loads(raw)["taskID"],timeout=15)
        self.assert_acks_logged_and_restored(engine, [("save", "readable", "readable")])
        self.measurements["failed_read"] = "no resend until a successful GET establishes 404"


if __name__ == "__main__":
    from stores import LocalStore
    Proof.binary = Path(sys.argv[1]).resolve()
    assert sys.argv[2].startswith("http://127.0.0.1:"), "use run.py --store s3 for real S3"
    Proof.store = LocalStore(sys.argv[2], "manual-" + secrets.token_hex(6))
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(Proof)
    try:
        result = unittest.TextTestRunner(verbosity=2).run(suite)
    finally:
        Proof.close_all()
    print(json.dumps(Proof.measurements, indent=2))
    sys.exit(0 if result.wasSuccessful() else 1)
