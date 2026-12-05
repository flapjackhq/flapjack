#!/usr/bin/env python3
"""Baseline v1.0.21 feasibility probe; local S3 only, no cloud resources."""
import concurrent.futures
import io
import json
import os
import re
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import urllib.parse


# Disposable admin fixture, scoped to engine loopback origins only.
_TEST_ADMIN_KEY = "ha-protocol-test-only-admin-key-0000000000000000"
_ENGINE_HEADERS = {}


def request(url, method="GET", body=None, headers=None, timeout=60):
    if isinstance(body, (dict, list)):
        body = json.dumps(body).encode()
    parsed=urllib.parse.urlsplit(url)
    origin=urllib.parse.urlunsplit((parsed.scheme,parsed.netloc,"","",""))
    hdr = {"Content-Type": "application/json", **_ENGINE_HEADERS.get(origin,{}), **(headers or {})}
    try:
        with urllib.request.urlopen(urllib.request.Request(url, data=body, method=method, headers=hdr), timeout=timeout) as r:
            return r.status, r.read(), dict(r.headers)
    except urllib.error.HTTPError as e:
        return e.code, e.read(), dict(e.headers)


def request_snapshot(url, body=None, timeout=60):
    deadline = time.monotonic() + 60
    while True:
        result = request(url, "POST", body, timeout=timeout)
        if result[0] not in (409, 503) or time.monotonic() >= deadline:
            return result
        time.sleep(.1)


def api(base, path, method="GET", body=None):
    if method == "POST" and path.split('?', 1)[0].endswith('/snapshot'):
        status, data, _ = request_snapshot(base + path, body)
    else:
        status, data, _ = request(base + path, method, body)
    assert status == 200, (path, status, data[:1000])
    return json.loads(data)


def register_engine_auth(base, enabled=True):
    headers={"X-Algolia-Application-Id":"flapjack","X-Algolia-API-Key":_TEST_ADMIN_KEY} if enabled else {}
    _ENGINE_HEADERS[base]=headers
    return headers


def release_engine_auth(base, headers):
    if _ENGINE_HEADERS.get(base) is headers:_ENGINE_HEADERS.pop(base,None)


def ensure_writer(engine, tenant="docs"):
    state=api(engine.base,"/internal/ha/status?tenant_id="+tenant)
    if state['role']=='follower':
        number=state.get('promotion_intent') or (state['promotion_number']+1)
        body={'tenant_id':tenant,'promotion_number':number}
        deadline=time.monotonic()+15
        while True:
            status,raw,_=request(engine.base+"/internal/ha/promote","POST",body)
            if status==200:return json.loads(raw)
            # An uncertain promotion is explicitly retried with the SAME number.
            # This setup retry precedes any timed promotion/backlog experiment.
            assert status==503 and time.monotonic()<deadline, ("/internal/ha/promote",status,raw[:1000])
            time.sleep(.02)
    return state


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Engine:
    ha_pipeline_for_tests = False

    def __init__(self, binary, folder, env, startup_timeout=60, auth=True):
        # Replay may precede bind by minutes. A preselected free port can be
        # occupied by another test in that interval; discover this child's
        # actual port only after its existing post-bind startup banner.
        self.base = None
        log_path = Path(str(folder) + ".log")
        number = 1
        while log_path.exists():
            number += 1
            log_path = Path(str(folder) + f".{number}.log")
        self.log = log_path.open("wb")
        # A test must not inherit a deployment's peers, TLS, notification,
        # data-folder or snapshot-key configuration. Only bucket encryption
        # headers are deliberately inherited; all other engine knobs are explicit.
        child_env = {name: value for name, value in os.environ.items() if not name.startswith("FLAPJACK_")}
        for name in ("FLAPJACK_S3_SSE", "FLAPJACK_S3_SSE_KMS_KEY_ID"):
            if name in os.environ:
                child_env[name] = os.environ[name]
        child_env.update(env)
        if self.ha_pipeline_for_tests and child_env.get("FLAPJACK_HA_S3_LOG") == "1":
            child_env.setdefault("FLAPJACK_HA_PIPELINE", "1")
        child_env.setdefault("FLAPJACK_LOG_FORMAT", "text")
        self._auth_headers = None
        if auth:child_env["FLAPJACK_ADMIN_KEY"]=_TEST_ADMIN_KEY
        child_env = {name: value for name, value in child_env.items() if value is not None}
        self.process = subprocess.Popen([str(binary), *([] if auth else ["--no-auth"]), "--bind-addr", "127.0.0.1:0", "--data-dir", str(folder)], env=child_env, stdout=self.log, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + startup_timeout
            while time.monotonic() < deadline:
                if self.process.poll() is not None:
                    raise RuntimeError(Path(self.log.name).read_text()[-6000:])
                if self.base is None:
                    banner = re.sub(r"\x1b\[[0-9;]*m", "", Path(self.log.name).read_text(errors="replace"))
                    local = re.search(r"\bLocal:\s+(http://127\.0\.0\.1:[1-9]\d*)\b", banner)
                    if local:
                        self.base = local.group(1)
                        self._auth_headers = register_engine_auth(self.base, auth)
                if self.base is not None:
                    try:
                        if request(self.base + "/health", timeout=1)[0] == 200:
                            return
                    except OSError:
                        pass
                time.sleep(.1)
            raise RuntimeError("engine startup timed out")
        except BaseException:
            self.close()
            raise

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        self.log.close()
        if self.base is not None:
            release_engine_auth(self.base, self._auth_headers)


def run(binary, store):
    bucket = "ha-probe-" + secrets.token_hex(5)
    root = store + "/" + bucket
    assert request(root, "PUT")[0] == 200
    def conditional(i):
        return request(root + "/conditional", "PUT", str(i).encode(), {"If-None-Match": "*"})[0]
    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        statuses = list(pool.map(conditional, range(16)))
    assert statuses.count(200) == 1 and statuses.count(412) == 15, statuses
    env = {"FLAPJACK_S3_BUCKET": bucket, "FLAPJACK_S3_REGION": "us-east-1", "FLAPJACK_S3_ENDPOINT": store, "AWS_ACCESS_KEY_ID": "local-test", "AWS_SECRET_ACCESS_KEY": "local-test", "FLAPJACK_SNAPSHOT_INTERVAL": "0", "FLAPJACK_ENV": "development"}
    engines = []
    work = Path("target/ha-work").resolve()
    work.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="ha-step1-", dir=work) as tmp:
        try:
            a = Engine(binary, Path(tmp) / "a", env)
            engines.append(a)
            def batch(base, actions):
                return api(base, "/1/indexes/ha_probe/batch", "POST", {"requests": actions})
            batch(a.base, [{"action": "addObject", "body": {"objectID": str(i), "name": f"alpha {i}", "n": i, "nested": {"v": i}, "tags": ["red", "blue"]}} for i in range(8)])
            snap = api(a.base, "/1/indexes/ha_probe/snapshot", "POST", {})
            status, data, _ = request(root + "/" + snap["key"])
            assert status == 200
            with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
                names = tar.getnames()
                committed = next(n for n in names if n.removeprefix("./") == "committed_seq")
                seq = int(tar.extractfile(committed).read())
            assert seq == api(a.base, "/internal/ops?tenant_id=ha_probe&since_seq=0")["current_seq"]
            batch(a.base, [{"action": "updateObject", "body": {"objectID": "1", "name": "beta updated", "n": 900}}, {"action": "deleteObject", "body": {"objectID": "2"}}, {"action": "addObject", "body": {"objectID": "new", "name": "alpha new", "n": 10}}])
            tail = api(a.base, f"/internal/ops?tenant_id=ha_probe&since_seq={seq}")["ops"]
            assert tail and tail[0]["seq"] == seq + 1
            def contents(base):
                return api(base, "/1/indexes/ha_probe/objects", "POST", {"requests": [{"indexName": "ha_probe", "objectID": i} for i in [str(i) for i in range(8)] + ["new"]]})
            expected = contents(a.base)
            search_expected = api(a.base, "/1/indexes/ha_probe/query", "POST", {"query": "alpha", "hitsPerPage": 100})
            # A fresh process and fresh directory exercise the existing S3 startup restore.
            b = Engine(binary, Path(tmp) / "b", env)
            engines.append(b)
            api(b.base, "/internal/replicate", "POST", {"tenant_id": "ha_probe", "ops": tail})
            assert contents(b.base) == expected
            api(b.base, "/internal/replicate", "POST", {"tenant_id": "ha_probe", "ops": tail})
            assert contents(b.base) == expected, "duplicate replay changed records"
            search_restored = api(b.base, "/1/indexes/ha_probe/query", "POST", {"query": "alpha", "hitsPerPage": 100})
            for field in ("hits", "nbHits"):
                assert search_restored[field] == search_expected[field], field
            # An incompressible specimen makes the whole-buffer snapshot path measurable.
            for start in range(0, 256, 32):
                docs = [{"action": "addObject", "body": {"objectID": f"large-{i}", "blob": secrets.token_hex(24576)}} for i in range(start, start + 32)]
                api(a.base, "/1/indexes/large/batch", "POST", {"requests": docs})
            rss_before = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(a.process.pid)]))
            t = time.perf_counter()
            large = api(a.base, "/1/indexes/large/snapshot", "POST", {})
            elapsed = time.perf_counter() - t
            rss_after = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(a.process.pid)]))
            result = {"base": "v1.0.21 / 2ccd4e541ab464fbf75aa106d3473d5274f16efb", "conditional_put": {"created": statuses.count(200), "precondition_failed": statuses.count(412)}, "snapshot_committed_seq": seq, "replayed_entries": len(tail), "exact_records_and_search": True, "duplicate_replay": "unchanged", "large_snapshot": {"source_payload_bytes": 256 * 49152, "snapshot_bytes": large["size_bytes"], "seconds": elapsed, "rss_before_kib": rss_before, "rss_after_kib": rss_after}}
            return result
        except BaseException:
            for engine in engines:
                print(Path(engine.log.name).read_text()[-10000:], file=sys.stderr)
            raise
        finally:
            for engine in reversed(engines):
                engine.close()


if __name__ == "__main__":
    print(json.dumps(run(Path(sys.argv[1]).resolve(), sys.argv[2]), indent=2))
