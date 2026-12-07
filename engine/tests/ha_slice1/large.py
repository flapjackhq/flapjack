"""Bounded-memory synthetic workload generation and snapshot/restore measurement."""
import json
import os
from pathlib import Path
import random
import re
import secrets
import shutil
import tempfile
import threading
import math
import time

from memory import PeakMemory
from step1_probe import Engine, api, request, request_snapshot, ensure_writer

VOCABULARY = tuple(f"word{i:04x}" for i in range(4096))


def document(number, size):
    # Bounded words avoid a single giant token or an unrealistically constant
    # compressible blob. The same seed regenerates each full accepted document.
    doc = {"objectID": f"large-{number:09}", "marker": f"large-{number:09}", "payload": ""}
    overhead = len(json.dumps(doc).encode())
    if size < overhead + 16:
        raise ValueError("document byte size is too small")
    count = size - overhead
    rng = random.Random(number)
    doc["payload"] = " ".join(rng.choices(VOCABULARY, k=count // 9 + 2))[:count]
    assert len(json.dumps(doc).encode()) == size
    return doc


def wait_for_published(base, task, tenant="docs", timeout=120):
    deadline = time.monotonic() + timeout
    while api(base, f"/1/indexes/{tenant}/task/{task}")['status'] != 'published':
        if time.monotonic() >= deadline:
            raise RuntimeError(f"task {task} did not publish before the dependent read")
        time.sleep(.02)


def confirmed_batch(base, body, refusals):
    # Existing segment backpressure can temporarily pause a large ingest. Retry
    # the identical IDs/payload, counting it accepted only after a confirmed 200.
    # This is deliberately absent from latency/batch-deadline measurements.
    deadline = time.monotonic() + 120
    while True:
        status, data, headers = request(base + "/1/indexes/docs/batch", "POST", body, timeout=180)
        if status == 200:
            wait_for_published(base, json.loads(data)['taskID'])
            return
        lowered={k.lower():v for k,v in headers.items()}
        kind = "ambiguous_ack" if lowered.get("x-flapjack-write-ambiguous")=="true" else ("index_paused" if b"Index is temporarily unavailable" in data else "other_503")
        refusals.append({"kind":kind,"status": status, "message": data[:300].decode(errors="replace"), "time": time.monotonic()})
        if status != 503 or kind == "other_503" or time.monotonic() >= deadline:
            raise RuntimeError(f"large batch returned {status}: {data[:300]!r}")
        time.sleep(1)


def loaded_write_latency(base, size, observations):
    samples = []
    successes = 0
    deadline = time.monotonic()+120
    while successes < 120:
        started = time.perf_counter()
        status, data, _ = request(base + "/1/indexes/docs/batch", "POST", {"requests": [{"action": "addObject", "body": document(0, size)}]})
        elapsed = (time.perf_counter()-started)*1000
        observations.append({"status": status, "elapsed_ms": elapsed})
        if status == 200:
            # Publication wait is deliberately outside response-latency samples.
            wait_for_published(base, json.loads(data)['taskID'])
            if successes >= 20:
                samples.append(elapsed)
            successes += 1
            deadline = time.monotonic()+120
        elif status == 503 and time.monotonic() < deadline:
            time.sleep(1)
        else:
            raise RuntimeError(f"loaded singleton returned {status}: {data[:300]!r}")
    samples.sort()
    result = {key:samples[math.ceil(fraction*len(samples))-1] for key,fraction in
              [("p50_ms",.5),("p95_ms",.95),("p99_ms",.99),("max_ms",1)]}
    result.update({"samples":100,"warmups":20,"batch_size":1,
                   "refused_requests":sum(row["status"]==503 for row in observations),
                   "label":"successful single-attempt latency; 503 attempts recorded separately; no backoff in percentiles"})
    return result


def restore_metrics(engine, tenant="docs"):
    line = next(line for line in Path(engine.log.name).read_text().splitlines()
                if "HA snapshot plus log restore complete" in line and f'tenant="{tenant}"' in line)
    fields = ["restore_elapsed_ms", "snapshot_download_ms", "snapshot_install_ms", "log_replay_ms", "publish_ms", "replayed_objects", "replayed_entries", "snapshot_bytes"]
    result = {field: float(re.search(r"\b" + field + r"=([0-9.]+)", line).group(1)) for field in fields}
    for field in ["replayed_objects", "replayed_entries", "snapshot_bytes"]:
        result[field] = int(result[field])
    return result, line


def run_large(binary, store, output, count=16384, size=65536, peak_method="kernel", work_dir=None, tail_writes=1, small_records=False, probe_writes=True):
    if count <= 0 or size <= 0:
        raise ValueError("document count and size must be positive")
    # Validate the schema/size before starting a process or creating remote data.
    document(0, size)
    work_dir = Path(work_dir or "target/ha-work").resolve()
    work_dir.mkdir(parents=True, exist_ok=True)
    bucket, prefix = store.case("large-" + secrets.token_hex(8))
    identities = {"docs": "large-" + secrets.token_hex(10)}
    env = {**store.env(), "FLAPJACK_S3_BUCKET": bucket, "FLAPJACK_S3_REGION": store.region,
           "FLAPJACK_HA_S3_LOG": "1", "FLAPJACK_HA_S3_PREFIX": prefix,
           "FLAPJACK_HA_INDEX_IDENTITIES": json.dumps(identities),
           "FLAPJACK_WRITE_QUEUE_BATCH_SIZE": "1", "FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS": "1800000", "FLAPJACK_REQUEST_TIMEOUT_SECS": "3600",
           "FLAPJACK_MAX_RECORD_BYTES": str(max(102400, size + 1024)), "FLAPJACK_SNAPSHOT_INTERVAL": "0",
           "FLAPJACK_MAX_BODY_MB": str(max(10, (size * 2 + 1024 ** 2 - 1) // 1024 ** 2)),
           "FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC": None, "FLAPJACK_ENV": "development",
           "RUST_LOG": "warn,flapjack_http::ha_log=info"}
    output.mkdir(parents=True, exist_ok=True)
    engines = []
    with tempfile.TemporaryDirectory(prefix="ha-large-", dir=work_dir) as tmp:
        root = Path(tmp)
        try:
            engine = Engine(binary, root / "data", env, startup_timeout=3600)
            engines.append(engine)
            ensure_writer(engine)
            # Fail early if the requested peak counter cannot be reset/read.
            with (engine.memory_window() if peak_method=="cgroup" else PeakMemory(engine.process.pid, peak_method)):
                pass
            receipts = output / "large-http-200.jsonl"
            accepted = 0
            refusals = []
            ingest_started = time.perf_counter()
            # Keep each request near 2 MiB and hold only one request in memory.
            batch_size = max(1, min(2048, 2 * 1024 * 1024 // size))
            with receipts.open("w") as journal:
                for start in range(0, count, batch_size):
                    docs = [document(i, size) for i in range(start, min(count, start + batch_size))]
                    confirmed_batch(engine.base, {"requests": [{"action": "addObject", "body": doc} for doc in docs]}, refusals)
                    accepted += len(docs)
                    journal.write(json.dumps({"status": 200, "start": start, "documents": len(docs)}) + "\n")
                    journal.flush()
                    os.fsync(journal.fileno())
                    if start % (batch_size * 32) == 0:
                        print(f"large ingest: {accepted}/{count} documents", flush=True)
            ingest_seconds = time.perf_counter() - ingest_started
            ingest_refusal_counts={kind:sum(row["kind"]==kind for row in refusals) for kind in ("ambiguous_ack","index_paused","other_503")}
            (output / "ingest-measurements.json").write_text(json.dumps({"ingest_seconds":ingest_seconds,"accepted_documents":accepted,"source_bytes":count*size,"refusal_counts":ingest_refusal_counts},indent=2)+"\n")
            if hasattr(engine, "start_snapshot_phase"):
                engine=engine.start_snapshot_phase()
                engines.append(engine)
            index_bytes_before_snapshot = sum(p.stat().st_size for p in (root / "data/docs").rglob("*") if p.is_file())
            loaded_observations = []
            loaded_latency = loaded_write_latency(engine.base, size, loaded_observations)
            (output / "loaded-write-latency.json").write_text(json.dumps(loaded_latency,indent=2)+"\n")
            print("large snapshot: export/upload and peak-memory window started", flush=True)
            stopped = threading.Event()
            observations = []
            def probe_loop():
                while not stopped.is_set():
                    started = time.monotonic()
                    try:
                        status, raw, _ = request(engine.base + "/1/indexes/docs/batch", "POST", {"requests": [{"action":"addObject","body":document(0,size)}]})
                        task = json.loads(raw)['taskID'] if status == 200 else None
                    except OSError:
                        status, task = "transport-error", None
                    observations.append({"started":started,"finished":time.monotonic(),"status":status,"task_id":task})
                    stopped.wait(.02)
            probe = threading.Thread(target=probe_loop)
            if probe_writes: probe.start()
            try:
                with (engine.memory_window() if peak_method=="cgroup" else PeakMemory(engine.process.pid, peak_method)) as peak:
                    snapshot_start = time.perf_counter()
                    status, payload, _ = request_snapshot(engine.base + "/1/indexes/docs/snapshot", {}, timeout=3600)
                    snapshot_http_ms = (time.perf_counter() - snapshot_start) * 1000
            finally:
                stopped.set()
                if probe_writes: probe.join(timeout=65)
                if probe_writes and probe.is_alive():
                    raise RuntimeError("snapshot write probe failed to stop")
                tasks = [row['task_id'] for row in observations if row['status'] == 200]
                if tasks:
                    wait_for_published(engine.base, tasks[-1])
                (output / "snapshot-write-probes.json").write_text(json.dumps(observations, indent=2)+"\n")
            (output / "snapshot-attempt.json").write_text(json.dumps({"status":status,"http_ms":snapshot_http_ms,"memory":peak.result()},indent=2)+"\n")
            if status != 200:
                raise RuntimeError(f"large snapshot returned {status}: {payload[:300]!r}")
            first_write_start=time.perf_counter()
            first_status,first_body,first_headers=request(engine.base+"/1/indexes/docs/batch","POST",{"requests":[{"action":"addObject","body":document(0,size)}]},timeout=180)
            first_write_ms=(time.perf_counter()-first_write_start)*1000
            (output / "first-write-after-snapshot.json").write_text(json.dumps({"status":first_status,"elapsed_ms":first_write_ms,"snapshot_probes_enabled":probe_writes},indent=2)+"\n")
            if first_status==503:
                # The timed first attempt is retained separately. Its identical
                # retry can establish confirmation before the rest of the proof.
                confirmed_batch(engine.base,{"requests":[{"action":"addObject","body":document(0,size)}]},refusals)
            elif first_status!=200:
                raise RuntimeError(f"first post-snapshot write returned {first_status}")
            else:
                wait_for_published(engine.base, json.loads(first_body)['taskID'])
            snapshot = json.loads(payload)
            (output / "snapshot.json").write_text(json.dumps(snapshot,indent=2)+"\n")
            # A real nonempty tail distinguishes replay from snapshot-only recovery.
            overrides = {}
            cycle = min(count, 1000)
            def updated(number, turn):
                value = document(count + turn, size)
                value["objectID"] = f"large-{number:09}"
                return value
            if small_records:
                with (output / "tail-http-200.jsonl").open("w") as tail_journal:
                    tail_batch = min(batch_size, cycle)
                    for start in range(0, tail_writes, tail_batch):
                        operations = []
                        for turn in range(start, min(tail_writes, start+tail_batch)):
                            number = turn % cycle
                            deleted = (turn // cycle + number) % 3 == 0
                            overrides[number] = None if deleted else turn
                            operations.append({"action":"deleteObject" if deleted else "addObject",
                                "body":{"objectID":f"large-{number:09}"} if deleted else updated(number,turn)})
                        confirmed_batch(engine.base, {"requests": operations}, refusals)
                        tail_journal.write(json.dumps({"status":200,"start":start,"writes":len(operations)})+"\n")
                        tail_journal.flush()
                        os.fsync(tail_journal.fileno())
                expected_count = count - sum(value is None for value in overrides.values())
            else:
                tail = {"objectID": "tail-after-snapshot", "marker": "tail-after-snapshot", "payload": "tail"}
                task = api(engine.base, "/1/indexes/docs/tail-after-snapshot", "PUT", tail)['taskID']
                wait_for_published(engine.base, task)
                expected_count = count+1
            primary_count = api(engine.base, "/1/indexes/docs/query", "POST", {"query":"","hitsPerPage":0})["nbHits"]
            (output / "primary-final-count.json").write_text(json.dumps({"actual":primary_count,"expected":expected_count})+"\n")
            if primary_count != expected_count:
                raise AssertionError(("primary count differs",primary_count,expected_count))
            if small_records:
                numbers = sorted(overrides)
                for start in range(0,len(numbers),batch_size):
                    chunk = numbers[start:start+batch_size]
                    values = api(engine.base,"/1/indexes/docs/objects","POST",{"requests":[
                        {"indexName":"docs","objectID":f"large-{number:09}"} for number in chunk]})["results"]
                    if len(values) != len(chunk):
                        raise AssertionError("primary tail response incomplete")
                    for number,actual in zip(chunk,values):
                        expected = None if overrides[number] is None else updated(number,overrides[number])
                        if expected is None:
                            if actual is not None: raise AssertionError(f"primary delete failed: {number}")
                        elif actual is None or actual.get("marker") != expected["marker"] or actual.get("payload") != expected["payload"]:
                            raise AssertionError(f"primary update failed: {number}")
            pause = root / "data/docs/write_backpressure_pause.json"
            if pause.exists():
                shutil.copyfile(pause, output / "primary-backpressure-observation.json")
            engine.process.kill()
            engine.process.wait()
            shutil.rmtree(root / "data")
            print("large restore: fresh-folder download/install/replay started", flush=True)
            started = time.perf_counter()
            restored = Engine(binary, root / "fresh", env, startup_timeout=3600)
            engines.append(restored)
            ready_ms = (time.perf_counter() - started) * 1000
            metrics, restore_line = restore_metrics(restored)
            if metrics["snapshot_bytes"] != snapshot["size_bytes"] or metrics["replayed_entries"] < 1:
                raise AssertionError("restore did not use the measured snapshot plus a nonempty log tail")
            actual_count = api(restored.base, "/1/indexes/docs/query", "POST", {"query": "", "hitsPerPage": 0})["nbHits"]
            if actual_count != expected_count:
                raise AssertionError((actual_count, expected_count))
            # Compare every accepted payload without materializing the index in RAM.
            for start in range(0, count, batch_size):
                indexes = range(start, min(count, start + batch_size))
                values = api(restored.base, "/1/indexes/docs/objects", "POST", {"requests": [
                    {"indexName": "docs", "objectID": f"large-{i:09}"} for i in indexes]})["results"]
                for i, actual in zip(indexes, values):
                    if i in overrides and overrides[i] is None:
                        if actual is not None:
                            raise AssertionError(f"deleted document resurrected: {i}")
                        continue
                    expected = updated(i, overrides[i]) if i in overrides else document(i, size)
                    if actual is None or actual.get("marker") != expected["marker"] or actual.get("payload") != expected["payload"]:
                        raise AssertionError(f"restored document differs: {i}")
                if len(values) != len(indexes):
                    raise AssertionError("restored batch is incomplete")
            if not small_records and api(restored.base, "/1/indexes/docs/tail-after-snapshot")["marker"] != tail["marker"]:
                raise AssertionError("tail replay missing")
            result = {"label": store.label("release"), "bucket": bucket, "prefix": prefix,
                "documents": count, "document_bytes": size, "source_document_bytes": count * size,
                "ingest_seconds": ingest_seconds, "ingest_refusal_counts":ingest_refusal_counts, "ingest_tail_refusals": refusals, "refusal_counts":{kind:sum(row["kind"]==kind for row in refusals) for kind in ("ambiguous_ack","index_paused","other_503")}, "accepted_documents": accepted, "restored_documents": actual_count, "primary_documents": primary_count,
                "all_document_payloads_match": True, "replay_tail_writes": tail_writes if small_records else 1,
                "small_record_mode": small_records, "loaded_single_write_latency": loaded_latency,
                "snapshot_write_quiesce_ms": snapshot["write_quiesce_ms"], "snapshot_contents_seq": snapshot["contents_seq"],
                "snapshot_write_probe_statuses": {str(value):sum(row["status"]==value for row in observations) for value in set(row["status"] for row in observations)}, "index_bytes_before_snapshot": index_bytes_before_snapshot,
                "restored_index_bytes": sum(p.stat().st_size for p in (root / "fresh/docs").rglob("*") if p.is_file()),
                "snapshot_bytes": snapshot["size_bytes"], "snapshot_upload_ms": snapshot["snapshot_upload_ms"],
                "first_write_after_snapshot_ms": first_write_ms, "first_write_after_snapshot_status":first_status, "snapshot_export_ms": snapshot["snapshot_export_ms"], "snapshot_http_total_ms": snapshot_http_ms,
                "snapshot_memory": peak.result(), "restore": metrics, "restore_to_ready_ms": ready_ms}
            (output / "large-measurements.json").write_text(json.dumps(result, indent=2) + "\n")
            (output / "large-restore-timing.txt").write_text(restore_line + "\n")
            return result
        finally:
            if "loaded_observations" in locals():
                (output / "loaded-write-attempts.json").write_text(json.dumps(loaded_observations, indent=2)+"\n")
            for name in ("data", "fresh"):
                pause = root / name / "docs/write_backpressure_pause.json"
                if pause.exists():
                    shutil.copyfile(pause, output / (name+"-backpressure-observation.json"))
            if "refusals" in locals():
                (output / "ingest-tail-refusals.json").write_text(json.dumps(refusals, indent=2)+"\n")
            for engine in reversed(engines):
                engine.close()
                shutil.copyfile(engine.log.name, output / Path(engine.log.name).name)
