# Experimental HA S3 index log

Ported from public-base `v1.0.21..6700109` onto private main after #149 and #150.
Historical run output and reports are intentionally excluded from this change.

The flag is **off by default**. Unset, empty and `0` mean off; `1` enables it.
Every other value refuses startup. With it enabled, a successful document save,
document batch or individual delete waits for its exact committed task rows to
be confirmed in the numbered S3 log. Local admission alone cannot satisfy that
wait. Unsupported HTTP mutations are refused in this mode; POST searches remain
available. Batch document actions are `addObject`, `updateObject`, `deleteObject`,
`partialUpdateObject` and `partialUpdateObjectNoCreate`. Batch `delete` is an
index action and receives HTTP 400 on both batch routes. Batch clear and unknown
actions receive the fixed HA refusal. The ordinary API is unchanged when the flag is off.

## Configuration

Use the existing S3 bucket, region, endpoint and credential configuration, plus:

```sh
export FLAPJACK_HA_S3_LOG=1
export FLAPJACK_HA_INDEX_IDENTITIES='{"products":"unique-index-creation-identity"}'
export FLAPJACK_HA_S3_PREFIX='' # optional isolated object namespace
# Optional; defaults shown:
export FLAPJACK_HA_ACK_TIMEOUT_MS=10000
export FLAPJACK_HA_IO_TIMEOUT_MS=3000
export FLAPJACK_HA_POLL_INTERVAL_MS=2000
export FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS=1800000
# Optional manual/scheduled snapshot production uses the same checkpoint:
export FLAPJACK_SNAPSHOT_INTERVAL=0
```

Every configured index needs a distinct, stable identity. A recreated index
must get a new identity. The environment mapping is an optional bootstrap input;
with it absent the engine loads only persisted runtime registrations. Startup
creates/restores configured absent indexes before serving HTTP. Enabling HA on an existing nonempty tree without HA state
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
promotion number, writer identity and previous-object hash.
The journal stores the exact serialized payload once as `pending_wire`,
so every restart and re-send uses those bytes directly. Existing slice-1a
journals migrate from their raw pending JSON field. Entry and chain hashes are
checked against stored wire bytes, without reconstructing payload JSON.
The journal uses the existing atomic-write helper, including file and directory
sync, before the first network PUT. PUT carries `If-None-Match: *`.

An initial create-if-absent PUT returning a clean 200 confirms that slot directly,
without a read-back. Every other initial outcome, and every pending slot found
on restart, settles by GET. Only exact byte equality with the journaled object
advances a pending cursor. A takeover or foreign batch stops/holds a writer for that index.
A confirmed 404 permits a conditional re-send of identical journaled bytes to
the identical slot, followed by GET even if that re-send returns 200. A 412 is
also settled by GET. Failed reads do not establish absence. Pending retries
back off to 100 ms. The journal binds the namespace, preventing a restart from
moving uncertainty to another prefix.

HA snapshot export/download/digest/install stream through files on the index
volume. The existing whole-message FJSNAPE1 encrypted envelope cannot use that
bounded-memory path: HA plus a snapshot key is refused at startup. Non-HA
encrypted and byte-based snapshot APIs keep their existing behavior.
Snapshots above 5,000,000,000 bytes use bounded multipart upload. Each part is
at least 64 MiB except the last; completion carries `If-None-Match: *` and must
return a valid success body. An HTTP 200 containing an S3 error is refused.
Initiation, parts and completion share one absolute transfer deadline. Failed or
cancelled uploads abort their own multipart ID with a separate bounded cleanup. Fault-test builds can
lower the threshold with `FLAPJACK_HA_TEST_MULTIPART_THRESHOLD_BYTES`.

HA requests share a connection pool while loading current credentials for every
request, including after credentials-file rotation. Snapshot transfers have their
own configurable 30-minute timeout and a matching client timeout. Large bodies
use bounded transport chunks within one signed conditional PUT, preserving exact
content length and bytes. Log I/O retains
its separate short timeout. One 10-second document-request deadline spans body
handling and every task in a batch or PUT. Snapshot/checkpoint work uses its own
long budget. Confirmation expiry returns 503 with
`x-flapjack-write-ambiguous: true` and no `Retry-After`; the write may appear later.
Do not blindly resend an ambiguous request. This outer deadline also covers work
before admission and conservatively keeps the unknown answer. A known refusal
before admission, or a successfully compensated stopped worker, may retain
`Retry-After: 1`. If any group of a multi-index request committed, every later
failure is ambiguous even if that later group itself was refused.
Its body preserves that group's refusal message. A proven pre-admission refusal
states that the earlier groups committed and nothing in the refused group was
admitted; it does not claim an unknown outcome. The `true` marker and absence
of `Retry-After` still prevent replay of the already-committed whole batch.
If the later group was admitted,
`taskID` names its task, not an earlier finished task; otherwise it names the last
committed task. The additive `committedTaskIDs` map names all finished prefix
groups. Clients need both facts: the prefix is done, and only the later admitted
task still needs reconciliation.
The ingest CLI polls the indexed task route after an ambiguous reply carrying
`taskID`; it does not resend over a possibly newer client's value. Publication
ends successfully; `task_failed` ends as a terminal error. Only a 404 from that
writer permits the identical stable-ID upsert/delete envelope to be resent.
It makes at most three task reads, 100 ms apart, with the existing 5 s socket
read/write bounds; a pending, unreadable or malformed answer ends
`outcome_unknown` without another write. A lost answer without a task ID also
ends unknown without resend. `task_polls` and `retries` report reads and repeated
writes separately. Stable IDs prevent duplicates; they do not prevent an old
retry from overwriting a newer value. Once stopped-worker compensation removes
all replay paths, its task becomes failed; the accepted ID is retained and both
indexed and global task routes return terminal `task_failed`, never an endless
pending answer. Failed compensation retains the existing unknown/replay policy.

An acknowledgment requires a succeeded task and its complete committed sequence
certificate, attached by durable write-queue finalization, with the final row
confirmed by the uploader. It never searches old oplog rows for task evidence.
The uploader uses segment sequence bounds and a byte cursor to read only a capped
committed suffix. Queue recreation streams task IDs rather than retaining row
payload history. Rejected/incomplete task evidence does not produce an HA 200. Local
oplog retention removes only whole sealed segments bounded by one more than the
minimum of the committed sequence, confirmed upload source sequence and latest
verified snapshot source sequence. Followers have no upload bound and use the
committed and verified snapshot sequences. The active segment stays. The bound refreshes
on commit, snapshot publication and observation of a verified snapshot note.
The frozen-tree copy and every local trim share a path-stable exclusion pin,
including across oplog reopen. A cancelled HTTP request retains its checkpoint
until its blocking copy has finished. Compression runs after the copy pin ends.
S3 log objects are never cleaned up. Snapshot pair retention is described below.

S3 log slots and local oplog sequence numbers are different coordinates: a slot
can contain several consecutive entries. Both are recorded in the cursor.

Writer snapshots drain admitted writes and await confirmation before holding the
per-index apply gate. Follower snapshots hold that gate between whole log
objects, then drain replay tasks. Both keep the existing tenant quiesce guard
and exact cursor through the frozen-tree copy, including HTTP cancellation.
The embedded manifest records the exact S3 slot, source sequence, chain hash,
floor and current writer intent. The floor stays zero without S3 cleanup.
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
index with no snapshot can recover from slot 1 alone. A 404 establishes end only after re-reading the latest note and listing all
pages for higher numbered slots. A hole refuses promotion and holds application;
a missing slot at or below the floor requires snapshot restore. Store failures during position discovery retry at the same applied cursor
(up to three attempts with 100 ms backoff); exhaustion fails startup without
publishing a partial tree. Invalid contents and holes never become end-of-log. With no cleanup, the floor remains zero.

All restore/replay work happens in a temporary data root. The completely restored
tenant tree, including its recovered cursor, is renamed into the absent live
location after writers close. A crash during restore leaves the live index
absent so restart repeats recovery. Same-disk primary restart instead reads the
existing journal and settles its pending slot before uploading another batch.

Task IDs after recovery, customer deletion and S3 log cleanup remain outside
this implementation. The HTTP scope guard refuses mutations outside the closed
list described below before they can invalidate recovery coordinates.

## Runtime local membership

With HA enabled, private admin `POST /internal/ha/indexes` accepts `tenant_id`,
`identity`, `bucket`, `region`, `prefix` and `snapshots` and returns 202 after
persisting local membership. Restore and following start in the background;
status remains `restoring` until activation completes. Repeating the same body
succeeds; only `snapshots` is mutable. Other changes return 409. Each registration
uses its own bucket, region and prefix for restore, following, promotion and
snapshot work. Empty or unsafe bucket/region components are refused before
membership is persisted. Changing storage requires removing and registering the
index again. Startup restores from the persisted tuple, including when a local
tree has been lost. A different destination gets its own transport pool; request
credential refresh, transfer deadlines and engine-wide traffic counters remain
shared policy.

The existing global S3 settings are still required to start HA and provide
defaults for bootstrap identities. They do not override persisted registrations.
`snapshots` controls scheduled duty per index. With HA on, a positive
`FLAPJACK_SNAPSHOT_INTERVAL` sets the cadence; absent or zero uses 60 seconds, so
an initially empty engine can receive snapshot duty later without a restart.
Bootstrap identities derive their initial flag from a positive interval; the
stored flag owns duty thereafter. An export admitted while true may finish
after disable, using its captured registration generation and namespace. Disable
prevents new scheduled admissions. Manual checkpoint calls remain available
when the flag is false. With HA off, interval and backup behavior are unchanged.

`DELETE /internal/ha/indexes` accepts `tenant_id` and `identity`, probes the next
slot, and returns 409 if this engine remains the writer. A follower or superseded
writer is stopped and removed through canonical local deletion, including its
analytics data. No S3 object is deleted. The call returns 200 when settled, 404
for unknown membership, 409 for a different identity, or 503 while removal is
unfinished. Repeating after 503 continues the same owned work. An explicitly
removed bootstrap name stays suppressed across restart until explicitly added
again. Removing and registering is the online rebuild path for `needs_rebuild`.
Other indexes retain their workers and queues.

Status adds `identity`, `state` (`restoring`, `following`, `writer`,
`needs_rebuild`), `takeover_slot`, `end_confirmed_at_ms` and `snapshots`.
Unknown membership returns 404. Local registration generations bind background
work and task certificates so a replacement cannot confirm an old task using
its watermark. Runtime registration routes are not mounted with HA off or
with authentication disabled. Private admin application-configuration PUT is
allowed before registration; other non-document mutations remain refused.

## Follower and manual promotion

With HA enabled every new or fresh-folder-restored engine starts as a follower,
including on an empty log. It serves reads and returns plain 403 before document
admission. Its UUID, role, applied cursor, highest intent and any uncertain
promotion persist in the journal. A same-disk writer restart retains its intent.
An existing slice-1 journal is reconciled before it can be treated as a follower;
unlogged legacy local writes refuse startup rather than being discarded.

Authenticated admin routes (unavailable in `--no-auth` mode):

```sh
curl -H 'X-Algolia-Application-Id: <app>' -H 'X-Algolia-API-Key: <admin-key>' \
  -H 'Content-Type: application/json' -d '{"tenant_id":"products","promotion_number":1}' \
  http://127.0.0.1:7700/internal/ha/promote
curl -H 'X-Algolia-Application-Id: <app>' -H 'X-Algolia-API-Key: <admin-key>' \
  'http://127.0.0.1:7700/internal/ha/status?tenant_id=products'
```

The caller supplies the operator's recorded positive promotion number. A candidate
reads and validates the chain to the full confirmed end before applying its
backlog. It persists the checked slot hashes and exact conditional takeover
bytes, then claims the next slot. A takeover has zero entries and may occupy
slot 1. Every subsequent batch carries its intent and writer UUID.

The claimed `takeover_slot` is persisted separately from the applied cursor.
Status stays `following`, with writes disabled and its previous End timestamp
aging, while the candidate re-reads the checked objects and verifies their hashes.
Only application through the own takeover publishes writer readiness and its
confirmation watermark. A restart or cancelled HTTP waiter resumes the same
persisted plan and claim through the per-index worker. The admitted HTTP mutation
permit remains owned until that promotion settles or is stopped.

Repeating the current own intent succeeds without another object. A higher
number on the current writer first freezes admission and drains/uploads its
already-admitted suffix, then creates a new permanent takeover. A foreign next
object fences that old writer; it never merges foreign rows into its task state.
A new intent clears the previous `takeover_slot` until the new claim is stored.
Lower/equal foreign numbers and a different number during an admitted promotion
are refused. An uncertain attempt returns 503; repeat the SAME number. Restart
and missing-slot re-sends retain the SAME journaled bytes and slot. Authoritative
foreign bytes resolve a lost claim: a candidate checks that one object and tries
the next slot directly, without another full end scan. A higher/equal foreign
intent stops its claim.

Following and fresh-folder restore combine consecutive objects up to 8 MiB of
encoded bytes per replay group; one oversized object still makes progress.
Every canonical row remains ordered, including repeated IDs. The applied cursor
moves only after the group commits. After a crash, whole objects already covered
by the committed position are skipped before exact endpoint checks. Snapshot
checkpoints still require equality between the committed and applied positions.
A prefetch 404 ends only a group and never establishes End.
Live replay retains the exact admitted task and expected source endpoint outside
the HTTP waiter. After a cancelled promotion, a retry settles that task before
choosing another suffix; it cannot admit the same uncommitted rows again. Temporary
backpressure or queue-capacity refusal before task admission waits and retries the
same ordered actions; ordinary document admission keeps its existing refusals. A
process restart drains durable admissions before recovering the committed prefix.
Status reports role, intent, applied slot/source, age, held state and **engine-wide**
S3 request/payload-byte counters (not HTTP/TLS overhead). GET/LIST counters count
attempts, including error responses; body counters measure attempted request
payloads and received response payloads. Snapshot notes carry the highest intent.
Set `snapshots: true` on the snapshot-producing copy, normally a follower, and
false on the other copies. The interval sets cadence rather than selecting
indexes. Both roles observe and verify notes in each index's namespace before
trimming sealed local segments. Follower write refusal is separate from snapshot
quiescence.

If a running follower falls below a snapshot floor, it holds and persists an
external rebuild mark. Restart moves its tree to a sibling quarantine directory
before ordinary fresh-folder restore. There is no live wipe or automatic deletion
of the quarantined tree.

### Superseded writers and moving home

A writer's conditional upload fences competing writers at the next slot. When
that slot contains a valid newer takeover, the old writer stops admission without
advancing its confirmed source or applying foreign rows to its own queued tasks.
An idle writer also probes its next slot after the polling interval without
successful upload progress. Read failures confer no authority; an unexpected
occupant or log hole holds the writer rather than confirming local work.

Every superseded writer conservatively persists a rebuild mark outside the index,
even if it appears clean: a concurrent admission makes a dirty/clean classification
unsafe. The cursor, uncertain bytes and confirmed source stay unchanged. Restart
moves the marked tree aside, restores from the snapshot and ordered log, and
returns as a follower. No live wipe or quarantine cleanup occurs.

To move back, start a fresh home-region engine with the same index identity and
namespace. After it catches up, promote it with the next recorded number. The
other writer fences on its next conditional upload or idle probe and becomes a
follower after restart. The experimental engine does not record the Go API intent
or change placement; the operator supplies that intent through the admin call.

### Behavior with HA off

No role journal, polling, promotion or HA transport is enabled. The two private
admin routes return disabled/not-found when authenticated; the admin route
inventory and ACL include them. Ordinary write admission and peer replay retain
their existing paths. Internal peer snapshot export now uses the shared snapshot
boundary helper, whose HA-off branch preserves its existing quiesce guard. The
new replay admission mode is private and selected only by HA replay. Public
OpenAPI excludes these private admin controls, like the release-fence controls.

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
are unchanged by the history port. Slice 4 freezes managed immutable segments
and independent copies of mutable SQLite/oplog metadata under that boundary,
then reopens writes before archive creation.

## Shared changes that also execute with the flag off

* IndexManager carries empty HA and lazy replica-namespace OnceLocks when off.
* Router/startup/admission/wait/export helpers check that empty owner or the flag
  and then follow the existing non-HA path. Snapshot timeout selection falls back
  to the original request timeout. No HA uploader, HA store request, restore,
  temporary-file cleanup, HA replica policy or snapshot-key refusal runs off.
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

## Slice 2 snapshot extension

A document write refused before admission because its identity is unconfigured
or held returns a plain 403, without the ambiguous-write header. Already admitted
writes whose confirmation deadline expires retain the ambiguous 503 contract.
Snapshots use an independent upload budget. Their response reports export,
upload and write-quiesce milliseconds; write admission reopens after staging,
before compression and upload.

With the flag off, the additional atomic trim ceiling is initialized to zero
and the optional copy pin to None. Oplog open and snapshot staging check the
flag; export checks the empty HA owner. Truncation checks the empty copy pin
and evaluates the HA cache predicate before taking its original scan path. No multipart upload, observer or HA trim runs. The public
snapshot OpenAPI response documentation now includes the HA 403 and removes
the obsolete single-PUT size refusal; test-only oplog scan diagnostics are
compiled only for unit/fault builds and require an explicit environment setting.
The local retention fast path is selected only with the HA flag on. The existing
flag-off truncation path and snapshot upload path are preserved.

## Slice 3 end checks

With `FLAPJACK_HA_S3_LOG=1`, startup and promotion use the full missing-slot
check: re-read snapshot metadata and list every remaining page above the
current slot, using its fully scoped key as `start-after`. A racing next slot
is re-read before a higher slot is classified as a hole.

Waiting followers and idle writers normally read just the next slot. A cheap
404 does not establish the end. They repeat the full check once a minute,
polling every two seconds after seeing an object and every ten seconds after
a minute without one. `FLAPJACK_HA_POLL_INTERVAL_MS` still overrides the active
interval; an override longer than ten seconds also bounds the idle interval.
The separate snapshot-note observer runs once a minute and verifies archives
outside the uploader/apply gate.

Private HA status adds nullable `end_confirmed_at_ms`. Only a successful full
end check sets it; cheap misses and successful uploads never refresh it. A
hole, floor miss, error or rebuild clears it. It is runtime evidence, reset
on restart rather than recovered from disk.

This extension changes no execution path with the flag off. Its state,
workers, store requests and status field exist only in the enabled HA owner;
there are no new public routes, schemas or switch defaults.

## Slice 3 busy promotion and grouped replay

These paths require `FLAPJACK_HA_S3_LOG=1`; no new execution path runs with the
flag off. The existing HA replay settlement helper has crate visibility so the
HA group applier can join its exact outstanding task before inspecting the
committed position. That visibility change adds no flag-off work. Private
controls and public OpenAPI routes/schemas are unchanged.

A fresh restore finishes a fully checked prefix rather than chasing arrivals
through another post-commit End check. Startup performs one bounded catch-up
group before background following. When a due full End check covers a prefetched
group, its original check time is published only after that prefix commits.
This lets a busy follower become eligible while retaining the minute cadence;
a cheap prefetch miss alone still supplies no End evidence. Promotion scans
never publish that follower evidence while their plan is unapplied.

## Scheduled snapshot thresholds and retention

With HA enabled, scheduled duty exports only when a newer applied log object
exists and one configured limit is reached:

- `FLAPJACK_HA_SNAPSHOT_MAX_OBJECTS`: more than 5,000 objects by default.
- `FLAPJACK_HA_SNAPSHOT_MAX_BYTES`: the minimum encoded log-object byte threshold
  since the latest snapshot, 67,108,864 bytes by default (64 MiB). The byte rule
  fires at `max(minimum, FLAPJACK_HA_SNAPSHOT_LOG_RATIO * latest archive bytes)`.
- `FLAPJACK_HA_SNAPSHOT_LOG_RATIO`: positive finite multiplier, 1 by default.
  Archive size comes from the snapshot listing and is cached for that immutable
  key. If the archive is absent from the listing, use the minimum threshold.
- `FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS`: 21,600 seconds by default (six hours).
  Age comes from the newest note's immutable key, or this engine's persisted
  registration time when no note exists. Old local registries initialize that
  time once on upgrade. The object, minimum-byte and age limits must be positive integers.

The scheduler interval remains the check cadence, not an unconditional export.
Manual checkpoints remain available. These settings have no effect with HA off.
No new field is added to the snapshot note.

After publishing and reading back a note, the engine keeps the two newest notes
in key order. Only older validated note/archive pairs are deleted. An archive
with no note may be an upload in flight and is left alone. Interrupted cleanup
is finished by the next publication; a restore whose selected snapshot vanishes
reselects the newest note with fresh staging, bounded to three attempts. No log
object or takeover record is deleted, and newly published floors remain zero.

Snapshot duty uses convergence, not a versioned ownership lease. The Go
controller corrects duty within its five-second reconciliation interval. Two
snapshotters may briefly overlap; unique immutable names and conditional creates
make that harmless. An already-admitted export may finish after duty changes.

## Ordered HA metadata

With HA enabled, settings, rule and synonym saves, batches, deletes and clears
join document writes on the existing per-index write worker. Metadata appends
are synced before their atomic files are published, and the append receipt
excludes snapshots/retraction until the file and committed position agree.
Follower application, fresh-folder restore and deferred same-disk recovery use
the same core plans. Replacement-batch flags are preserved. Language and facet
changes rebuild existing native documents inside the synced metadata receipt,
then publish the settings file and watermark. Same-disk HA recovery repeats each
pending settings rebuild even when the file already matches; file equality is
not a completion certificate. Ordinary settings and recovery are unchanged.

Settings keep the bounded engine-wide worker and return a task before S3
confirmation. Only polling that task as `published` establishes durability:
its exact row must be confirmed under the same registration generation. An old
generation answers 404. The global worker waits for local completion only;
one index's blocked uploads cannot block another's settings publication.
Rules and synonyms retain confirmation before a successful reply.

Standard `replicas` are accepted as HA views, as described below. Settings
mentioning `primary` or `embedders`, including explicit null, and `virtual()`
replica names receive 409 with `This operation is not available on a high-availability index`.
Other settings preserve existing embedder configuration. HA metadata reads load
the existing atomic files instead of using the legacy settings/rule/synonym
caches, preventing an old concurrent reader from resurrecting a value after
publication. This adds metadata-file I/O per HA read. Ordinary caches and
settings/resource behavior remain unchanged with the switch off.

The new HA row types are `settings`, `save_rule`, `save_rules`, `delete_rule`,
`clear_rules`, `save_synonym`, `save_synonyms`, `delete_synonym` and
`clear_synonyms`. Their first public emitter is v1.0.25, and they are written
only with HA enabled.
An older engine meeting an unknown type still holds that index. Snapshot notes
retain their existing strict schema.


## Whole-document mutations and the closed list

With HA enabled, both partial-update verbs resolve their patch once and enqueue
one complete replacement `upsert`, without a separate delete. Replaying an
increment reuses the resolved value. Expiry of the request deadline leaves the
whole admitted operation running; it cannot expose an intermediate deletion.

Delete-by-query resolves its matching IDs before any deletion.
`FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES` defaults to 100,000; a larger result
receives 409 with `This operation is not available on a high-availability index`
and changes nothing. The setting must be a positive integer at HA startup. It
is ignored when HA is off.

HA clear is an ordered write-worker operation. It syncs the existing
`clear_index` row before removing documents and vectors in place, then advances
the committed position. Settings, rules, synonyms, the oplog, version store and
HA journal retain their coordinates. Following, fresh restore and same-disk
recovery apply the same clear. The first release containing this change writes
HA `clear_index` rows; the change is unreleased and assigns no version here.
Older engines hold on an unknown row type. The snapshot-note schema is unchanged.

Every mounted mutation route and batch action is either logged or receives the
same fixed 409 refusal. This includes mutations unrelated to an individual
index, such as keys, dictionaries and events. Existing read routes, HA controls
and the configuration put remain available. Router-derived and batch-derived
tests make additions fail closed. Admission for every newly allowed write runs
before creating a tenant or changing its files. The existing private write
preflight still runs before HA batch-action admission.

With the switch off, the added HA-owner checks, optional delete-by-query limit
check and recovery-mode predicates select their existing ordinary fallbacks.
Ordinary clear retains the separate in-place implementation already on main.
No route or schema was added or changed.

## Slice 4: client task numbers and retirement

Every newly logged HA row carries the client task number and its position in a
bounded task frame. The number becomes published only after the complete frame
is confirmed, including when it spans several log objects. Replay registers
only complete eligible frames under the exact index name. Internal replay and
settings-worker tasks are not client task IDs. Before each HA admission, the
counter is raised above observed replayed numbers and to at least the current
epoch millisecond. This is a per-process counter, not a globally coordinated ID.
Settings retain their existing early response: poll the returned client number
until published. A no-row operation can publish on its issuing generation.

The hot task map keeps its existing 1,000-record per-index bound (private work
also occupies records). Native APPLY records complete eligible frames in the
index's bounded client-task table, trimmed to the newest 200,000 numbers every
20,000 inserts. The final-frame commit owns the row; uploader confirmation writes no
task-table transaction. After a same-disk restart or replay, an index task read
can use that row only when both native applied and remote confirmed positions
cover its source sequence in the captured registration generation.

A missing row returns 404 only from the admitted writer after a forced log-end
probe (at most 500 ms) and another admission check. Other uncertain reads return
`notPublished`: a follower or superseded writer cannot certify an absent row,
and a busy store or uncovered row cannot certify publication. The engine-wide
task route remains memory-only. No-row tasks have no durable frame
and remain unknown after restart or failover. Snapshots captured from a writer
commit omit the client-task table, so task history already inside that snapshot
is not transferred; native replay of the log tail can create its own rows.
Retention and an unavailable frame prefix can also leave an old number unknown.
Only complete eligible frames can create a client task certificate.


### Client API: reconcile an in-flight write after failover

Poll `GET /1/indexes/{indexName}/task/{taskID}` on the current copy. Settings
may return HTTP 200 and a task ID before background work runs; document writes
may return an ambiguous HTTP 503 carrying a task ID. Neither response proves
publication. After losing the issuer:

* HTTP 200 with `status: notPublished, pendingTask: true` means keep polling.
  Followers cannot certify absence and keep this answer for a missing task.
* HTTP 200 with `status: published, pendingTask: false` proves publication.
* HTTP 404 from the **newly admitted writer**, after its fresh log-end probe,
  means this copy holds no record of that task's outcome. It does **not** prove
  that no rows were applied. An interrupted large batch can replay a durable
  prefix; a record rejected at commit can leave accepted rows without a task
  record; a restored snapshot can contain rows while omitting their task history.
* After that 404, resend the identical settings write or document upsert/delete
  with the **same stable record IDs**. This converges even if some rows already
  applied. The retry has its own task ID; poll it to published. Writes without
  stable IDs are not safe to resend. A 404 is neither a succeeded nor a failed
  task, and must never be read as proof that nothing applied.

Use the indexed route, not the memory-only global task route. This rule is for
reconciling the current failover, not auditing arbitrary old tasks: snapshots
and bounded task retention can omit already-applied historical task IDs, as
specified above. Do not repeat a non-idempotent increment or replay an entire
multi-index batch whose `committedTaskIDs` already identify a published prefix.

The recurring HA HTTP cases
`test_ha_second_copy_settings_refusal_404_then_identical_retry` and
`test_ha_second_copy_ambiguous_document_404_then_identical_retry` SIGKILL the
issuer before failover, prove no effect, and verify one successful identical
retry in those held-before-commit scenarios. Each case runs in one of eight private HA
protocol shards on pull requests and pushes to main when Rust/protocol inputs
change. They require no new log entry type or failure certificate.

The private removal call accepts `retire: true`. It persistently fences the exact
index identity, joins its remote workers and any captured snapshots, settles
only its already-journaled pending slot with the same bytes in the same slot,
and then removes the local copy. Repeated HTTP deadlines rejoin one owned job;
`removed` means finished. An ordinary removal without `retire` keeps its existing
contract, including a captured snapshot finishing in its original namespace.
A retired identity cannot be registered again; a replacement identity is not
removed by a retry for the old one. Retirement does not delete remote objects.

A timed-out or cancelled remote create may still reach storage after its caller
has gone. Before dispatch, each attempt therefore records a durable barrier
outside the index folder. A clean 200 (or a completed log-create 412) clears only
that attempt's barrier; a later GET or successful resend cannot erase uncertainty
about an earlier attempt. After joining workers and waiting for snapshot lifetimes,
retirement records the first observed end time of every matching leftover attempt.
It returns retryable 503 while an attempt's uncertainty grace remains, then removes
expired barriers on the next retirement call. File age never shortens this grace;
a timestamp more than one grace in the future is restamped. A different tenant
or identity is neither counted nor changed, and vanished files are skipped.

`FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS` defaults to 900 seconds. Serving builds
refuse values below 60 at startup; unit/fault-injection builds allow positive
short values for tests. No status classification or remote call is added, a
successful resend never clears an earlier attempt, and the engine deletes no
remote archive. History predating attempt tracking and an unrecoverable pending
journal still hold retirement; their separate repairs are not part of this
barrier settlement. Ordinary indexes are unaffected.

No snapshot-note fields are added. The new row task annotation is an optional
payload field, read by this slice; older readers cannot reconstruct its client
status. All HA behavior remains behind `FLAPJACK_HA_S3_LOG`, off by default.

## Slice 4: stage HA snapshots before compression

The HA snapshot boundary still drains local writes, waits for their exact log
position, and writes the embedded checkpoint. While that boundary is held, the
engine stages a frozen tree on the data volume. It hard-links only immutable
Tantivy files named in `.managed.json`, excluding `meta.json` and the managed
list itself. The oplog and version database are always byte-copied; other files
are copied too. Any link error falls back to an independent copy. Temporary
names and listed files that have disappeared are skipped, and symlinks are
refused. The shared recursive copy used by ordinary snapshots and publication
is unchanged.

The same blocking owner releases the write-refusing guard immediately after
staging. Compression, validation, hashing and upload use the frozen tree while
new writes can be confirmed. The pause still includes draining writes, waiting
for a native merge and copying mutable files; it is not a live-writer capture.
`write_quiesce_ms` records that actual guard window, while `snapshot_export_ms`
also includes compression and validation. Local measurements are not a promise
about another filesystem or server.

The whole-operation snapshot lifetime introduced for retirement remains active
through archiving, upload and publication. A retired identity is checked before
the archive create and before its note create. Plain removal can still finish a
captured snapshot in its original namespace. Startup also removes owned
`.tmp-ha-verify-` orphans, using the existing exact temporary-name filter. No log
object, snapshot-note field, default switch or ordinary snapshot path changes.

## One-pass HA restore

HA restore hashes the chunks as they are downloaded and checks that digest
against the snapshot note before extraction. Extraction reads the compressed
archive once, checks each entry's path and type before unpacking it into an
owned staging tree, and finishes the gzip stream so its trailer is checked.
Directory permissions are applied after their children, as in the existing tar
importer. Only a fully checked, synced tree is renamed into an absent or empty
destination; an existing non-empty destination is refused.

This removes the separate archive-file hash read and validation re-decode from
HA installation. Snapshot-note fields, compression and encryption formats are
unchanged. The shared header predicate is factored without changing its checks
or errors, so ordinary byte-based exports and imports keep their existing behavior. Existing
HA background downloads retain the no-hash API. No ordinary customer path or
switch default changes.

## Standard HA replica views (E2)

With `FLAPJACK_HA_S3_LOG=1`, standard names in a primary's `replicas`
settings create settings-only views of its records. Each view begins with the
primary's complete settings. The primary's single logged settings row and
settings file carry the authoritative view settings in the private
`_flapjack_ha_replicas` map. This field is omitted from public settings responses
and is absent from ordinary settings files. No public settings schema changes.

Derived sibling folders contain only `settings.json` with a `primary` link.
They are rebuilt on settings application, replay, registration, restore and
startup, and removed when detached or when their primary is removed or retired.
A view has no records, log identity or snapshot of its own. Listing reports it
as a standard replica, with the primary's record count. Searching redirects to
that primary's reader with the view's query settings; index-time settings do
not reindex its shared records. Rules and synonyms belong to the primary.
`virtual()` replicas, primary-field changes and embedder changes remain refused.
An existing physical index or registered primary cannot be claimed as a view.

With HA off, ordinary replica behavior is unchanged. Shared `IndexSettings`
gains an absent-by-default optional private map and public-response redaction;
the manager gains a lazily allocated HA namespace lock. No new switch or default.

## HA replica settings and reads (E3)

A settings mutation addressed to a standard HA view is admitted and logged
through its primary's registration. It changes the view's entry in the complete
primary settings map in one `settings` row. `forwardToReplicas=true` on a primary
merges the supplied non-topology settings into every view in that same row.
Native indexing settings on a view are stored but do not reindex shared records.
An HA view cannot itself have replicas. Primary/embedder changes and `virtual()`
names remain refused.

Settings keep A3's asynchronous acknowledgement: wait for the returned task to
be `published` before relying on a newly created replica or its settings. Task
polling under an existing view's name resolves only to that view's primary and
uses its original row/generation certificate, including replay after promotion.
It cannot look up another primary's task. Restart and native replay use the
primary's bounded client-task table when both applied and confirmed positions
cover the row. History captured inside a snapshot can still be absent after a
fresh-folder restore; a copier resends settings on an admitted writer's 404.
Record, rule and synonym mutations to
a view return 400 before any admission or effect. Document/browse/search and
resource reads resolve to the same primary; the view has no separate records,
rules or synonyms.

With HA off, settings, task, resource-load and admission helpers take their
original path after the empty-owner check. There is no new public route, schema,
switch or default, and ordinary replica behavior is unchanged.

## Atomic replacement staging (E4)

With `FLAPJACK_HA_S3_LOG=1`, the private admin-only
`POST /internal/ha/replace` stages a part:

```json
{"tenant_id":"docs","id":"move-opaque-id","part":0,"records":[{"objectID":"one","price":12}]}
```

The index must be a writable registered primary. IDs are safe ASCII tokens of
at most 128 bytes; `committed` is reserved. Parts are zero-based and bounded to
1,000 records and 1 MiB of record JSON. Records need explicit `objectID` or `id`
values and use the batch path's identity conversion, size and vector checks.
An empty part is allowed (an empty replacement can stage part zero, then commit
one part when E5 is present). Staged records do not change searches.

The existing metadata worker checks ordering immediately before append. The next
part appends one `replace_stage` row; the identical last part reuses its exact row
and adds none. A different last part, a gap or a new ID starting above zero gives
409 with no row. A new ID's part zero replaces the old staged set. Each part is
atomically written at `replace/<id>/<part>`, including its source row sequence,
before the committed sequence advances. Replay reapplies the written row; these
files are copied into HA snapshots. A restart after the file write but before the
watermark repeats the same file effect. There is no snapshot-note change.

A 200 waits for the exact row in the log. The admin route also checks the remote
tail before replying, including a duplicate that attempts no new conditional PUT;
a takeover, foreign object, hole or read failure refuses the reply. Normal document
PUT confirmation retains its existing clean-create behavior. Followers refuse
staging and change no part file. A 503 is uncertain: resend the identical part,
not a new index or slot. E5 adds the commit form on this same route.

With HA off, the route is not mounted. Its private admin ACL classification and
the added operation-name classifier are shared code; ordinary routes emit no such
row. The reused batch helper changes only widen Rust visibility. No default,
public settings schema, ordinary record behavior or snapshot format changes.

## Atomic staged replacement commit

The same admin `POST /internal/ha/replace` route accepts exactly one of the
stage form above or `{"tenant_id":"docs","id":"token","parts":3}`.
The existing per-index worker validates the active id and complete part count
before appending one `replace_commit` row. An unknown id or wrong count is 409
with no row. Repeating the last committed id and its count waits for the original
row's confirmation, checks the remote tail, and adds no row, including when the
first call is still queued. That committed id cannot start a new stage.

The effect flushes earlier native writes, deletes all records, and prepares and
adds staged records in part order before one native commit and reader reload.
The existing batch preparation rejects individual records; rejected records have
no delete effect. A later accepted copy of an objectID wins. No per-record log
rows or vectors are installed for staged records. Settings, rules, synonyms and
primary-backed replica views stay in place. A save ordered before the commit is
replaced; one ordered after it remains.

After the native commit, `replace/committed` records the id, source sequence and
part count. Only after the committed watermark covers it are its part files
removed. Restart repeats an incomplete effect from the retained files, or cleans
up a watermark-covered marker. Missing parts stop the index. Stage and commit
rows share the ordered document recovery pass so one stage cannot erase another
commit's inputs before that commit is replayed. Snapshots still copy the whole
folder and need no additional note fields.

HA facet-cache identities include the full generation of the request's captured
searcher, including its segments and deletes. An older query completing after a
reader reload can only refill its older generation's cache. A query on a primary
or sorted view therefore returns coherent old or new records, counts and facets.
The documented promotion gap can still expose new, old, new, each whole.

This remains behind `FLAPJACK_HA_S3_LOG`, off by default. With it off, facet keys
construct an absent generation and retain ordinary cache behavior; search checks
the empty HA owner. The replacement and recovery effects require HA admission.
No new route, switch, public schema, default or snapshot-note field is added.


### Temporary two-stage worker (off by default)

`FLAPJACK_HA_PIPELINE=1` opts registered HA indexes into NUMBERING/APPLY workers.
NUMBERING validates whole tasks and syncs consecutive final rows; APPLY commits
those rows in order, strictly persists changed vectors, publishes the checked
watermark and reader, then succeeds the task. Grouping and the unapplied window
use a soft 8 MiB bound, ending at task boundaries. Metadata is a barrier between
document groups. Failure or panic holds that registration; numbered rows and
nonterminal tasks remain for recovery. Both workers finish, and native merges
close, before their combined completion is reported.

Both stages retain their own dedicated thread and runtime. Idle receives wake
on input, cancellation or a hold of their captured generation. An idle native
writer also wakes for a registered global writer waiter and yields after merge
quiescence. Native work stays off the HTTP runtime. Ordinary queues are unchanged.
Active-work waits keep their existing budgets; idle receives do not poll timers.

HTTP 200 still waits for Succeeded and S3 confirmation, and the uploader still
reads only committed rows. The switch remains off in every deployment. It adds
no log-format change. Both local HA drivers accept `--pipeline` to opt their
HA engines into the temporary path; neither enables it by default.

HA startup refuses ordinary replication peers/bootstrap engine-wide. A registered
index whose stored settings name a provider embedder is held on its own, with
its role and cursor retained and `needs_rebuild` reported; healthy indexes still
serve. Registration and settings replay admit only `userProvided` embedders.
These policies apply with the temporary worker switch off too. Changed-vector
persistence failure holds the old HA worker as well; its follower waiter returns
and local removal can proceed after the owned native writer closes. It does not
certify or retract the failed batch. Ordinary non-HA writes retain their existing
worker and vector error policy.

Writer snapshots keep confirmed boundaries from the newest one at or below
applied through the latest confirmed point, selecting the newest boundary at
or below captured committed contents. Numbering is not parked for capture;
the read-only snapshot permit and follower branch keep their existing ownership.


HA replacement stages now accept supplied vectors only and make no provider
request. The public search API currently has no direct query-vector input for a
`userProvided` embedder, so semantic HTTP queries on such an index fall back to
keyword search. This API gap is separate from the worker pipeline. The local
vector publication tests supply a precomputed query through a fault-build-only
fixture, which still requires the named userProvided embedder and its matching
dimensions; they do not prove a production query-vector API.


### Ordered admissions and writer settle

With `FLAPJACK_HA_PIPELINE=1`, supported document, metadata/settings and replay
producers wait for per-index channel capacity. At most four producers may wait
per index; another is refused immediately with 429. Cancellation releases its
place. They hold no publication pin while waiting, and revalidate the captured
epoch, registration, hold and canonical loaded index before sending. Capacity
waits, including background settings, replacement jobs and replay, have the HA
acknowledgment deadline. With the pipeline off, admission keeps the existing
nonblocking capacity behavior, including on an HA engine.

With `FLAPJACK_HA_PIPELINE=1`, non-partial batches retain each requested upsert
and delete in order. Delete-by-query resolves its filter on the canonical worker
reader after preceding APPLY work drains; an over-limit match has no effect.
`FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES` is positive and at most 100,000 (also
the default). Resolving the query parks all numbering for that index and reads
one stored document per match, up to this cap; this is a size-dependent write
stall, not an unbounded background scan.
Empty operations are marked in queue order and confirm the tail captured at that
mark, then force the existing full authority probe. Pipeline document admissions
have no restart journal: restart replays numbered log rows, not queued requests.
Partial-update read/merge is handled by the separate write-thread change.

`POST /internal/ha/settle/:index` is an admin-only HA control route. It first joins
the snapshot of already accepted tasks in that registration generation, including background settings
which have answered before reaching the channel. It then queues a zero-row
barrier, waits for preceding APPLY work, and uses the same tail/probe
confirmation. Settings keep their asynchronous task API. Settle owns the HA
acknowledgment deadline and refuses followers,
held or superseded writers. Admin settle remains available under an active
release write fence; ordinary writes remain refused. Missing or valid non-admin
keys receive 403 with the fence up or down.

The build-info feature `fence_control_settle` means this support is compiled in,
not that the route exists in the running configuration. Settle is mounted only
with HA enabled and authentication enabled. A 404 from settle means the route is
absent on that engine; the update tool must hold rather than infer a completed
barrier from the marker. The temporary
pipeline switch and `FLAPJACK_HA_S3_LOG` remain off by default; neither early ACK
nor the uploader's committed-row limit changes here.
