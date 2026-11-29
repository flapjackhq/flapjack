# Experimental HA slice 1 document log

Ported from public-base `v1.0.21..6700109` onto private main after #149 and #150.
Historical run output and reports are intentionally excluded from this change.

The flag is **off by default**. Unset, empty and `0` mean off; `1` enables it.
Every other value refuses startup. With it enabled, a successful document save,
document batch or individual delete waits for its exact committed task rows to
be confirmed in the numbered S3 log. Local admission alone cannot satisfy that
wait. Unsupported HTTP mutations are refused in this mode; POST searches remain
available. Batch actions are limited to `addObject`, `updateObject` and
`deleteObject`. The ordinary API is unchanged when the flag is off.

## Configuration

Use the existing S3 bucket, region, endpoint and credential configuration, plus:

```sh
export FLAPJACK_HA_S3_LOG=1
export FLAPJACK_HA_INDEX_IDENTITIES='{"products":"unique-index-creation-identity"}'
export FLAPJACK_HA_S3_PREFIX='' # optional isolated object namespace
# Optional; defaults shown:
export FLAPJACK_HA_ACK_TIMEOUT_MS=10000
export FLAPJACK_HA_IO_TIMEOUT_MS=3000
export FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS=1800000
# Optional manual/scheduled snapshot production uses the same checkpoint:
export FLAPJACK_SNAPSHOT_INTERVAL=0
```

Every configured index needs a distinct, stable identity. A recreated index
must get a new identity. This slice accepts that mapping as configuration; it
does not integrate the Go API. Startup creates/restores configured absent indexes
before serving HTTP. Enabling HA on an existing nonempty tree without HA state
is refused. Use an empty data folder for the experiment.

The existing `FLAPJACK_S3_SSE` and optional KMS key ID apply. Snapshot key-file
configuration (`FLAPJACK_SNAPSHOT_KEY_FILE`) is refused when HA is enabled.
A custom S3 endpoint uses path-style addressing.

## Protocol and recovery

There is one uploader and one journal per index. New log objects contain at most
8 MiB of encoded entries, except that an oversized single row is always sent.
A larger committed backlog advances through consecutive confirmed slots. The journal contains the last
confirmed cursor and an optional pending object. The pending object contains
the immutable entries, consecutive slot, UUID batch identity, entry digest,
promotion number (zero in this slice), writer identity and previous-object hash.
The journal stores the exact serialized payload once as `pending_wire`,
so every restart and re-send uses those bytes directly. Existing slice-1a
journals migrate from their raw pending JSON field. Entry and chain hashes are
checked against stored wire bytes, without reconstructing payload JSON.
The journal uses the existing atomic-write helper, including file and directory
sync, before the first network PUT. PUT carries `If-None-Match: *`.

An initial create-if-absent PUT returning a clean 200 confirms that slot directly,
without a read-back. Every other initial outcome, and every pending slot found
on restart, settles by GET. Only exact byte equality with the journaled object
advances a pending cursor. A takeover or foreign batch stops/holds that index.
A confirmed 404 permits a conditional re-send of identical journaled bytes to
the identical slot, followed by GET even if that re-send returns 200. A 412 is
also settled by GET. Failed reads do not establish absence. Pending retries
back off to 100 ms. The journal binds the namespace, preventing a restart from
moving uncertainty to another prefix.

HA snapshot export/download/digest/install stream through files on the index
volume. The existing whole-message FJSNAPE1 encrypted envelope cannot use that
bounded-memory path: HA plus a snapshot key is refused at startup. Non-HA
encrypted and byte-based snapshot APIs keep their existing behavior.
Single-PUT snapshots above 5,000,000,000 bytes are refused; no multipart path is added.

HA requests share a connection pool while loading current credentials for every
request, including after credentials-file rotation. Snapshot transfers have their
own configurable 30-minute timeout and a matching client timeout. Large bodies
use bounded transport chunks within one signed conditional PUT, preserving exact
content length and bytes. Log I/O retains
its separate short timeout. One 10-second document-request deadline spans body
handling and every task in a batch or PUT. Snapshot/checkpoint work uses its own
long budget. Confirmation expiry returns 503 with
`x-flapjack-write-ambiguous: true` and `Retry-After: 1`; the write may appear later.

An acknowledgment requires a succeeded task and its complete committed sequence
certificate, attached by durable write-queue finalization, with the final row
confirmed by the uploader. It never searches old oplog rows for task evidence.
The uploader uses segment sequence bounds and a byte cursor to read only a capped
committed suffix. Queue recreation streams task IDs rather than retaining row
payload history. Rejected/incomplete task evidence does not produce an HA 200. Local
oplog retention is disabled while this flag is enabled so neither unuploaded
entries nor the task evidence can be retired. Storage grows without cleanup.

S3 log slots and local oplog sequence numbers are different coordinates: a slot
can contain several consecutive entries. Both are recorded in the cursor.

Snapshots hold the existing tenant quiesce guard across queue drain, log
confirmation, writing `ha-snapshot.json`, and byte export. The embedded manifest
records the exact S3 slot, source sequence, chain hash and floor (always zero).
`POST /1/indexes/<index>/snapshot` uploads immutable bytes under the configured
identity and then a digest-bound JSON note. Scheduled backups use that same
path. HA snapshots bypass the ordinary snapshot retention/deletion routine.
The publication artifact policy explicitly preserves both HA sidecars.

Recovery picks the latest complete snapshot note, verifies its digest and its
embedded checkpoint, and replays subsequent slots through a dedicated ordered HA path.
It applies every row without last-writer-wins filtering, splitting into another
write operation when an object ID repeats. Existing peer replication is unchanged.
HTTP batches use private main's request-order reducer from #150, with disjoint
final save/delete IDs and every response ID retained. This slice adds no separate
save de-duplication rule. HA admits all final changes in a mixed request before
waiting for its durable task and log confirmation. An HA PUT admits one upsert,
without a separate delete; a log-object cut therefore cannot expose an absent
value between the old and new versions. Multi-document batches can span objects;
their final actions are independent per document, not a cross-document transaction.
HTTP document-write preflight refuses unconfigured or held HA identities before
creating or loading a tenant; generic manager reopening keeps its existing behavior.
On same-disk HA reopen with a persisted HA journal, an invalid unterminated active oplog tail is durably
truncated; a valid final row missing only its newline keeps its bytes and gains
the delimiter. Complete malformed lines still fail the HA reader's checks.
After a snapshot, HA reopen uses the
canonical load lock so the reader and writer share the same runtime index. It checks identity, consecutive slots and entries,
payload digests, hash chaining, and restored local sequence coordinates. A new
index with no snapshot can recover from slot 1 alone. Only HTTP 404 means end of
log; other store errors fail startup. With no cleanup, the floor remains zero.

All restore/replay work happens in a temporary data root. The completely restored
tenant tree, including its recovered cursor, is renamed into the absent live
location after writers close. A crash during restore leaves the live index
absent so restart repeats recovery. Same-disk primary restart instead reads the
existing journal and settles its pending slot before uploading another batch.

Followers, takeover execution, settings and other write implementations, task
IDs after recovery, Go API integration, log cleanup and customer deletion remain
outside this slice. The HTTP scope guard prevents those mutations from
invalidating the active document log's coordinates.

## Reproduce the proof

From `engine/`, with Rust, Python 3.9+ and Docker available:

```sh
cargo build --locked -p flapjack-server --features fault-injection
cargo test --locked -p flapjack --lib index::ha_log::tests -- --test-threads=1
python3 tests/ha_slice1/run.py target/debug/flapjack
```

The runner starts a pinned SeaweedFS image on an ephemeral loopback port and
removes its container and anonymous data volume in `finally`. Engine processes,
their temporary folders and the fault proxies are also closed by the harness.
It does not use AWS. Each run uses fresh buckets and index identities.

The HTTP suite continuously records and fsyncs every document-write 200, captures
a checkpoint during active traffic, SIGKILLs the engine with writers still
running, deletes its entire data folder, and restores into another empty folder.
It checks all recorded effects against both the log and restored HTTP reads.
Additional cases drop successful PUT replies, delay replies past the uploader's
deadline, interrupt PUT before storage, restart with an uncertain journal,
deliver the original object late, and occupy a slot with a takeover record.
It checks the journal already matches each observed PUT, conditional headers,
consecutive slots, no batch UUID in two slots, and per-index isolation.
The same suite repeats the 16-way conditional-create race and then tries a
conditional overwrite, checking the original bytes after both operations.
The restore test records an engine-side timer around snapshot download/install,
log replay and final tree publication, plus the restored index's document count,
on-disk bytes (including oplog/sidecars), and compressed snapshot size. A separate
restore-to-ready timer includes process startup overhead. These are local figures.

Run output belongs outside the repository; runners reject repository output
directories. Use an explicit external `--output` directory for review artifacts.

## Handoff corrections and practical limits

* Existing snapshots had an exact **local** position, but no S3 log slot or
  floor. Merely reading the highest sequence would not implement rule 4. The
  new manifest joins the two under the existing checkpoint boundary.
* The existing snapshot importer rejects unknown tenant artifacts. HA journal
  and checkpoint files required explicit artifact ownership before import could
  accept the new snapshot.
* `rust-s3`'s high-level PUT builder automatically retries transport failures.
  The HA path uses its signed single-attempt request primitive so uncertainty
  immediately transfers to the persisted-slot GET procedure. The follow-up
  fault suite verifies that every explicit repeated PUT follows a confirmed
  404 and retains the exact journaled bytes, slot and conditional header.
* The handoff's original read-only uncertainty rule had a liveness gap: a crash after
  journal sync but before PUT, or a request lost before reaching storage, can
  leave a permanently missing slot. The follow-up protocol amendment fixes this
  with an explicit conditional re-send after a confirmed 404. Bytes, batch
  identity, digest and slot stay unchanged. Fault tests cover post-sync crash,
  lost request, and the original arriving after the re-send. No batch appears
  in two slots. Failed reads still cannot authorize a re-send.
* §5.10 overstates duplicate risk for identical automatic-ID inserts at this
  tag: the HTTP path already derives a deterministic content hash. Partial
  increments and task/idempotency portability were not implemented here.
* The engine did not already emit the Go-facing ambiguous-write header. This
  slice adds `x-flapjack-write-ambiguous: true` to HA confirmation timeouts;
  Go integration remains untested and out of scope.
* The local store needed an explicit throwaway SSE key to accept the engine's
  existing AES256 snapshot headers. This was test-store setup, not a change to
  the recovery design.

## Private-main integration

The request preflight from #149 stays before index creation or admission. Batch
size/body validation retains the original request positions. Prepared document
validation precedes the single-upsert HA PUT admission, and completed-task rejection
validation precedes S3 confirmation. The #150 reducer owns request ordering for
both flag settings; the original HA-specific deduplication code is removed.
HA timeouts do not turn local durable
admission into success and do not cancel the queued remainder of a request.

Publication sidecars, numbered log identity, immutable pending bytes, conditional
creation, uncertainty settlement, checkpoint coordinates and fresh-folder replay
are unchanged by the history port. The write block still includes tree copying
and archive creation; shortening it requires pinning a consistent generation of
immutable segments and safe copies/reflinks of mutable SQLite/oplog metadata.

## Shared changes that also execute with the flag off

* IndexManager carries an empty HA OnceLock when off.
* Router/startup/admission/wait/export helpers check that empty owner or the flag
  and then follow the existing non-HA path. Snapshot timeout selection falls back
  to the original request timeout. No HA uploader, HA store request, restore,
  temporary-file cleanup, replica refusal or snapshot-key refusal runs off.
  HTTP document writes check the same empty owner before creating/loading a tenant.
* OpLog open/retraction gathers per-segment sequence bounds in its existing scan;
  append/retraction maintain those bounds and the log has a bounded-reader cursor.
  These fields and mutexes exist off too. Task-ID history extraction streams rows
  rather than materializing payload history. Iteration considers numeric segment
  filenames only. Non-HA recovery retains one ordinary read/replay batch.
  Open checks the flag before HA-only active-tail repair; off performs no such
  tail inspection or repair and retains the ordinary recovery behavior.
* Timeout-error response conversion also consults the flag; off responses keep
  their existing payload and headers.
* TaskInfo gains a serde-skipped optional shared sequence certificate. Off tasks
  hold None; finalization checks the flag and does not allocate a sequence list.
  Queue creation checks the flag before its HA-only empty-admission scan shortcut;
  oplog truncation checks it before retaining rows. With the flag off, ordinary
  admission reconciliation and retention still run.
* Publication artifact classification recognizes/preserves both HA sidecars even
  for ordinary snapshot/tree callers. It does not enable HA processing off.
* OpenAPI exports describe the HA snapshot 400 refusal response even when the
  runtime flag is off; the off handler behavior is unchanged.
* Build-info reports the fault-injection build feature when it is compiled in.
  serde_json raw_value and the HTTP tempfile dependency are available at build
  time; the new raw-log/file APIs are unused by ordinary off request handling.
  Writer-lifecycle import cfg changes are compile-only. The allocation meter and
  row-read instrumentation are test-only.
