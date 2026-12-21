# Operations & Release Discipline

<!-- markdownlint-disable-file MD013 MD060 -->

This document is the canonical operator-facing guide for release proof,
upgrade/rollback discipline, and day-2 runbooks in the open-source Flapjack
repo.

- For deployment shapes and example topologies, see [DEPLOYMENT.md](./DEPLOYMENT.md).
- For environment variables and defaults, see [OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md).
- For security contracts (production auth floor, admin-only surfaces, request correlation), see [SECURITY_BASELINE.md](./SECURITY_BASELINE.md).
- For shipped/readiness status, see [../FEATURES.md](../FEATURES.md).

## Cross-references

- [DISASTER_RECOVERY.md](./DISASTER_RECOVERY.md)

## What is already verified

The repo already has executable proof surfaces for the core operational paths:

| Concern | Current proof surface |
|---|---|
| Single-node Linux/systemd deployment | `engine/examples/systemd/README.md` plus the 2026-03-26 live VPS verification recorded in `FEATURES.md` |
| Crash/restart durability for acknowledged writes | `cargo test -p flapjack-server --test crash_durability_test -- acknowledged_batch_write_remains_searchable_after_crash_restart` |
| Restart catch-up before a restarted replica serves traffic | `cargo test -p flapjack --test test_replication -- test_restart_catches_up_before_serving` |
| File-snapshot export/import DR contract under active writes | `engine/tests/test_snapshot_restore_under_load.rs` plus [`DISASTER_RECOVERY.md`](./DISASTER_RECOVERY.md) |
| Snapshot upload/list/restore/scheduled backup/auto-restore | `engine/examples/s3-snapshot/test_snapshots.sh` |
| Startup failure (env, auth, lock, blank key) | `cargo test -p flapjack-server --test env_mode_test` |
| Admin-key rotation and recovery | `cargo test -p flapjack-server --test admin_key_test` |
| Metrics auth contract | `cargo test -p flapjack-http router::tests::metrics_returns_200_with_admin_key_only -- --exact` |
| Release-to-release data-dir handoff | Exact predecessor declarations in `engine/package/engine_compatibility.json`, enforced by `release.yml` through `engine/tests/upgrade_smoke.sh` |

The main remaining gap is not whether these flows exist. It is how much
long-duration and release-to-release evidence has been captured around them.

Canonical ownership reminder: deployment topology/catalog ownership lives in
[DEPLOYMENT.md](./DEPLOYMENT.md#deployment-surfaces-in-this-repo), and verified
example-path catalog ownership lives in
[OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md#verified-example-paths).

## Release proof pack

Each release proof pack should record the same four things:

1. exact dev commit and exact staging/public commit
2. exact focused validations run
3. staged/public CI result for that commit
4. known acceptable caveats that still remain true

Keep the proof pack concise. Prefer links to the canonical docs and executable
proof surfaces over restating their contents.

## Upgrade smoke

Flapjack does not infer upgrade safety from semantic versions. Every release
artifact manifest carries the target-selected projection of the canonical
`engine/package/engine_compatibility.json` map. Each projection names the exact
artifact target; a target absent from the map receives an empty predecessor set
and cannot infer upgrade safety from another architecture. A predecessor is
eligible only when its release tag, published manifest SHA-256, and installed
executable SHA-256 all match one entry declared for that target. The declaration
starts with no predecessors; adding one makes the bounded same-data-directory
smoke for that target a mandatory pre-publication release job. The production
aarch64 and x86_64 Linux targets are certified in parallel; the aarch64 lane
uses the release workflow's existing QEMU/binfmt authority.

Before deciding whether that target declares any predecessor, the release gate
validates the archive's exact two-member shape, materializes its single regular
non-link `flapjack` entry through the shared safe extractor, verifies its binary
digest, and executes `build-info --json` under a hard timeout. The output must be
strict duplicate-free JSON whose object is type-for-type equal to `manifest.build`;
JSON object field order is not significant. The aarch64 execution uses
the same full-commit QEMU action and immutable binfmt image as the Docker fallback;
x86_64 executes natively. Repeated predecessor binary digests, or a predecessor
digest equal to the candidate, are invalid declarations rather than extra proof.

Release artifact manifest schema 2 binds both the final archive digest
(`artifact.sha256`) and the executable digest (`artifact.binarySha256`). The
manifest `build` object is the executable's embedded BuildInfo. An operator can
attest the running process with authenticated `GET /internal/build-info` and
require exact JSON equality with `manifest.build`. Public `GET /health` remains
a deliberately reduced projection and must not be used for exact attestation.

### Minimum upgrade smoke

1. Stop the current service cleanly.
2. Capture the currently running binary version/commit and back up the data dir.
3. Stage the new binary without changing the data directory.
4. Start the new binary or restart the systemd service.
5. Verify `GET /health` and `GET /health/ready`.
6. Run one known-good search against pre-existing data.
7. Run one write path and wait for its task to publish.
8. Load `/dashboard` and confirm it renders.
9. Record the exact commands, commits, and any caveats.

For the documented Linux/systemd path, use the same deployment contract in
`engine/examples/systemd/README.md`: binary on disk, `EnvironmentFile`,
`systemctl enable --now`, then health/readiness verification.

The repo also ships a reusable focused harness:

```bash
engine/tests/upgrade_smoke.sh \
  --old-bin <old-binary> \
  --old-manifest <old-manifest> \
  --old-binary-sha256 <declared-predecessor-binary-sha256> \
  --new-bin <new-binary> \
  --new-manifest <new-manifest> \
  --rollback-mode <restore_pre_upgrade_backup|binary_reactivate_same_data>
```

That script exercises:

- pre-existing data dir still loads
- searches still work after upgrade
- writes still work after upgrade
- `/health` and `/health/ready` still succeed
- `/dashboard` still serves HTML on the upgraded binary
- the authenticated runtime BuildInfo exactly matches the new executable and manifest
- `binary_reactivate_same_data`, when declared, also proves the predecessor can
  restart after the new binary accepted a write and can search both generations

## Required storage-format reader gate

This is the compatibility reader only. It emits no format marker and supports
no new required feature. Legacy data without a marker remains readable and
writable; geo requests retain the current exact scan and existing bounded-work
refusal. Missing future geo coverage never introduces a rebuild refusal.

The shared data-root requirement for future geo generations and resumable
imports is `.flapjack-required-format.json`. Schema version 1 is strict JSON:

```json
{"version":1,"requiredFeatures":[]}
```

Requirements are mandatory, not hints. Unknown version/features, missing or
unknown schema fields, malformed JSON, more than 64 KiB, symlinks and non-regular
files refuse access. This reader supports only the empty requirement. Future
feature names in tests are unsupported fixtures, not emitted product formats.
The check reads only; it neither repairs nor removes a marker. Its error tells
the operator to use a compatible engine and retain the requirement.

The requirement applies to the entire data root. Lexical and physical ancestors
are checked so direct index opens and symlink aliases retain that requirement.
Server startup checks before opening the mutation fence, generating auth keys,
constructing infrastructure or repairing publications. The legacy infallible
`IndexManager` constructor panics before retired-directory cleanup on an
unsupported root; embedders wanting a recoverable startup error should call
`format_gate::require_compatible` first. Direct index open/create/writer entry
points return an error. Uncached manager loads check before generic open-error
oplog recovery; publication startup repair checks before mutation.

The marker is immutable for a running process; this is not a live format switch
or a filesystem access firewall. Future writers must stop service, durably
install the root requirement before any dependent file, and restart only a
compatible reader. There is no per-query marker scan. The subsequent writer
must preserve requirements across backup/restore, copy/replacement and replay
before it is allowed to emit its format. That writer is not part of this change.
A future reader must use this same gate for geo and import resume.

A prior gate-aware engine refuses startup before accepting either reads or
writes, preserving file bytes and names. Pre-gate binaries cannot provide that
protection: downgrading to them after a required-format writer is unsupported.
No released or pre-gate engine is claimed to refuse these future formats.

Run the opt-in real-process proof against an existing local binary:

```sh
nice -n 10 python3 engine/tests/format_gate_probe.py \
  --binary /absolute/path/to/flapjack --evidence /owned/new/folder
```

It first proves legacy and empty-requirement read/write behavior, then checks
future geo/resume requirements, version, schema, size and file-type refusals.
Each refusal must precede serving and preserve a complete byte/name snapshot,
including a retired-cleanup sentinel. Core `format_gate` tests also cover the
infallible constructor, direct opens/creates/writers, the open-error recovery
boundary, publication repair, new paths and physical-parent aliases.

## Rollback guidance

Rollback currently means restoring the previous known-good binary and, when
needed, restoring operator-controlled data taken before the upgrade.

### What is safe to assume today

- Forward startup on an existing data directory is exercised by normal restart
  and upgrade-smoke workflows.
- Backward compatibility is pair-specific. Only a predecessor entry with
  `rollbackMode: binary_reactivate_same_data` has proved binary-only rollback
  after target startup and a target write. All other pairs require restoration
  of the pre-upgrade backup before the predecessor restarts.
- Operators should treat a pre-upgrade snapshot or filesystem backup as the
  rollback boundary.

### Recommended rollback procedure

1. Stop the upgraded process.
2. Restore the previous binary or package.
3. If no post-upgrade writes were accepted, restart on the same data dir and
   verify health/readiness.
4. If post-upgrade writes were accepted and rollback is required, restore the
   pre-upgrade snapshot or backup before restarting the older binary.
5. Re-run the same search + write + readiness checks used in upgrade smoke.

## Runbooks

### Scenario: Startup failure from data-dir or `.admin_key` permissions

**Symptom:** Startup exits with `ERROR: Failed to create data directory <path>: Permission denied`, or `❌ Error: Failed to save admin key: Permission denied`.
**Diagnosis:** The service user cannot read/write `FLAPJACK_DATA_DIR`, its parent directory, or `.admin_key`.
**Recovery:** Verify ownership/mode for the data dir and `.admin_key`, fix permissions, and restart.
**Test (where applicable):** `cargo test -p flapjack-server --test env_mode_test`

### Scenario: Startup failure from bind address or port conflict

**Symptom:** Startup exits before the banner with an OS bind error such as `Address already in use`.
**Diagnosis:** `FLAPJACK_BIND_ADDR` or `--bind-addr` points to a listener that is already occupied.
**Recovery:** Free the conflicting listener or choose a different bind address, then restart and confirm the resolved bind URL prints in startup output.
**Test (where applicable):** `cargo test -p flapjack-server --test env_mode_test`

### Scenario: Startup failure from missing or short production admin key

**Symptom:** Startup prints `ERROR: FLAPJACK_ADMIN_KEY is required in production mode.` or `ERROR: FLAPJACK_ADMIN_KEY must be at least 16 characters in production.`
**Diagnosis:** Production mode is active and `FLAPJACK_ADMIN_KEY` is absent or shorter than the required floor.
**Recovery:** Set `FLAPJACK_ADMIN_KEY` once in your secret store or environment file with length >= 16, then restart.
**Test (where applicable):** `cargo test -p flapjack-server --test env_mode_test`

### Scenario: Startup failure from `.process.lock` contention

**Symptom:** Startup prints `ERROR: Data directory already in use: <data_dir>/.process.lock. Use unique --data-dir per instance.`
**Diagnosis:** Multiple processes are attempting to use the same `--data-dir`.
**Recovery:** Ensure only one process owns that data dir (or assign unique dirs per instance), then restart after the conflicting process exits.
**Test (where applicable):** `cargo test -p flapjack-server --test env_mode_test`

### Scenario: Startup failure from blank or unreadable `.admin_key`

**Symptom:** Startup prints `❌ Error: .admin_key file <path> is empty` or `❌ Error: Failed to read .admin_key file <path>: <io error>` and includes `Run: flapjack --data-dir <path> reset-admin-key`.
**Diagnosis:** The local admin-key file exists but is empty or unreadable.
**Recovery:** Stop the server, run `flapjack --data-dir <path> reset-admin-key`, restart, and re-verify admin-authenticated endpoints.
**Test (where applicable):** `cargo test -p flapjack-server --test env_mode_test -- blank_admin_key_file_prints_explicit_reset_hint`

### Scenario: Readiness returns canonical 503 while liveness remains 200

**Symptom:** `/health` returns 200 while `/health/ready` returns `{"message":"Service unavailable","status":503}` with readiness probe failure logs.
**Diagnosis:** Tenant visibility/searchability checks failed for the current data dir.
**Recovery:** Verify data-dir readability and tenant-directory integrity, run a direct tenant query when visible tenants exist, and keep automation keyed to the canonical 503 body.
**Test (where applicable):** `cargo test -p flapjack-http handlers::readiness::tests::ready_returns_canonical_503_when_visible_tenant_discovery_fails -- --exact`

### Scenario: Readiness returns ready with no visible tenants

**Symptom:** `/health/ready` returns `{"ready":true}` and no visible tenant directories are present.
**Diagnosis:** The data dir is empty/new and no tenant needs search validation yet.
**Recovery:** Treat this as expected; escalate only if tenant directories exist but readiness remains 503.
**Test (where applicable):** `cargo test -p flapjack-http handlers::readiness::tests::ready_returns_ready_when_no_visible_tenants_exist -- --exact`

### Scenario: Disk-full or memory-pressure triage

**Symptom:** Elevated write-path `429` rates, rising request latency, or storage exhaustion near the data-dir/snapshot target.
**Diagnosis:** Resource pressure is constraining write throughput or service headroom.
**Recovery:** Check free disk space, inspect `/metrics` for latency/oplog progress, and verify configured memory bounds used by load tests before scaling or throttling traffic. For write-path saturation tuning, use the canonical `FLAPJACK_WRITE_QUEUE_BATCH_SIZE` row in [OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md#limits); type, default, fallback semantics, and tradeoff are owned there. PL-10 retained evidence remains in [`engine/loadtest/BENCHMARKS.md`](../../loadtest/BENCHMARKS.md); the operator-facing harness verdict signature `TUNABLE_VERIFIED` is produced by [`engine/loadtest/tests/pl10_saturation_acceptance.sh`](../../loadtest/tests/pl10_saturation_acceptance.sh).
**Test (where applicable):** `cd engine && timeout 600 cargo test -p flapjack --lib -- write_queue_batch_size`; `engine/loadtest/soak_proof.sh`

### Migration jobs

Async Algolia migration jobs are admin-only, app-owned, create-only imports exposed as `POST /1/migrations/algolia`, `GET /1/migrations/algolia/{job_id}`, and `POST /1/migrations/algolia/{job_id}/cancel`; the legacy synchronous `/1/migrate-from-algolia` route remains separate. <!-- owner: engine/flapjack-http/src/router.rs:218 --> <!-- owner: engine/flapjack-http/src/auth/route_acl.rs:50 --> <!-- owner: engine/flapjack-http/src/openapi.rs:141 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:287 -->

Admission validates the same migration payload as the synchronous path, refuses `overwrite=true`, refuses HA imports while replication peers are configured, records the authenticated app owner, creates a UUID job directory, persists `async_migration.json` and `migration_phase.json`, returns HTTP `202`, and starts the import in the background. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:46 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:489 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:495 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:343 --> <!-- owner: engine/flapjack-http/src/handlers/migration/job_runner.rs:68 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:548 -->

Use these command templates with the Flapjack application id in `x-algolia-application-id`, the Flapjack admin key in `x-algolia-api-key`, and the source Algolia credentials in the JSON body. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:53 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:306 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:369 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:406 -->

```bash
curl -sS -i -X POST "$FLAPJACK_URL/1/migrations/algolia" -H "content-type: application/json" -H "x-algolia-application-id: $FLAPJACK_APP_ID" -H "x-algolia-api-key: $FLAPJACK_ADMIN_KEY" --data '{"appId":"'"$ALGOLIA_APP_ID"'","apiKey":"'"$ALGOLIA_API_KEY"'","sourceIndex":"'"$ALGOLIA_SOURCE_INDEX"'","targetIndex":"'"$FLAPJACK_TARGET_INDEX"'"}'
curl -sS -i -X GET "$FLAPJACK_URL/1/migrations/algolia/$JOB_ID" -H "x-algolia-application-id: $FLAPJACK_APP_ID" -H "x-algolia-api-key: $FLAPJACK_ADMIN_KEY"
curl -sS -i -X POST "$FLAPJACK_URL/1/migrations/algolia/$JOB_ID/cancel" -H "content-type: application/json" -H "x-algolia-application-id: $FLAPJACK_APP_ID" -H "x-algolia-api-key: $FLAPJACK_ADMIN_KEY" --data '{}'
```

Status responses expose the job id, phase, disposition, optional export progress, creation/update timestamps, and terminal timestamp; only the owning authenticated app id can read or cancel a retained job record. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:161 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:573 -->

The phase sequence is `submitted`, `exporting`, `preparing`, `staging`, `activating`; dispositions are `running`, `succeeded`, `failed`, and `cancelled`. <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:159 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:103 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:127 -->

Durable job state lives under `migration_exports/jobs/<uuid>/` and may include `manifest.json`, `migration_phase.json`, `async_migration.json`, artifact files with `settings`, `documents`, `rules`, `synonyms`, or `config` prefixes, and completed-ID sidecars for documents, rules, and synonyms. <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:19 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:21 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:29 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:138 -->

Cancellation is cooperative: before the publication commit boundary, the runner checks the durable cancel flag and can settle the job as `cancelled`; after a recorded publication transaction has a journal, the cancel route returns HTTP `409` with `code=cancel_too_late`, and committed targets are not rolled back by cancel. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:384 --> <!-- owner: engine/flapjack-http/src/handlers/migration/import.rs:319 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:743 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:769 -->

On graceful shutdown, the server waits for active migration imports to drain within `FLAPJACK_SHUTDOWN_TIMEOUT_SECS`; on startup, pre-serve publication repair runs first and async migration recovery uses those repair reports to recover running jobs before serving. <!-- owner: engine/flapjack-http/src/server.rs:118 --> <!-- owner: engine/flapjack-http/src/server.rs:245 --> <!-- owner: engine/flapjack-http/src/server.rs:291 --> <!-- owner: engine/flapjack-http/src/handlers/migration/job_runner.rs:246 -->

Recovery does not run from `startup_catchup.rs`: it is invoked from `server.rs`, and the only periodic background loops started today are SSL, analytics, S3 backup, replication, usage, metrics, and alert tasks. <!-- owner: engine/flapjack-http/src/server.rs:123 --> <!-- owner: engine/flapjack-http/src/background_tasks.rs:212 --> <!-- owner: engine/flapjack-http/src/background_tasks.rs:391 -->

Failed jobs expose terminal status but no retryability taxonomy; treat a failed migration as an investigation target, inspect the durable status and server logs, and submit a fresh job only after the source or target cause is understood. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:161 --> <!-- owner: engine/flapjack-http/src/handlers/migration/import.rs:968 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:803 -->

An admitted import document batch is never resent: the importer observes the same task for up to 120 seconds from admission, including the initial acknowledgment wait. Retry-safe refusals before admission retain their separate backpressure budget. A final failed task aborts the private build without publishing its data. <!-- owner: engine/flapjack-http/src/handlers/migration/document_write.rs -->

Cancellation interrupts that observation without waiting for the settlement bound. If an aborted job still has an active private writer, its completion runtime stays alive in the background until the worker and merges exit; cleanup then retries removal of that job's unjournaled transaction folder. <!-- owner: engine/flapjack-http/src/handlers/migration/bulk_build.rs -->

If that bound expires, or the process restarts with an unjournaled private import, the job fails with `import_stalled_outcome_unknown`, a batch number and the recorded task ID (or “not recorded” before admission or between batches). Status reports `resumable=false`; startup discards the private staging generation. The checkpoint exists from staging creation through publication journaling, including source/translation gaps between batches. A finished failed or cancelled job with a leftover checkpoint also has its unjournaled residue removed at startup, preserving its terminal status. Journaled/committed publication stays with the existing publication-recovery owner and is never aborted by this checkpoint path. Submit a new import from zero. The public HTTP write replies are unchanged. <!-- owner: engine/flapjack-http/src/handlers/migration/job_runner.rs -->

Operators may inspect spool internals during incident review, but should not manually delete `migration_exports/jobs/<uuid>` contents: deletion mechanics are code-owned, cancellation deletes export artifacts only through `delete_export_artifacts_if_present`, and production migration spool garbage collection is not automated until `ROADMAP.md` MIG-9 defines the owner. <!-- owner: engine/flapjack-http/src/handlers/migration/import.rs:957 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:1136 --> <!-- owner: engine/flapjack-http/src/handlers/migration/spool.rs:1195 --> <!-- owner: ROADMAP.md:37 -->

Captured output examples from `docs/reference/research/20260720_rf4_migration_runbook_probe_transcript.md:320` through `:410`:

```text
POST /1/migrations/algolia -> HTTP 202, body capture: logs/migration-response.json
GET /1/migrations/algolia/49807e7c-98db-4d53-843d-0b04a0d151fb -> HTTP 200, terminal body capture: logs/async-status.json
terminal body: {"jobId":"49807e7c-98db-4d53-843d-0b04a0d151fb","phase":"activating","disposition":"succeeded","exportProgress":{"completed":4,"total":4},"createdAt":"2026-07-20T23:45:47.216757Z","updatedAt":"2026-07-20T23:45:59.590485Z","terminalAt":"2026-07-20T23:45:59.590485Z"}
precommit POST /1/migrations/algolia/73da012a-fb7f-4934-abf6-14be04994250/cancel -> HTTP 200, body capture: logs/cancel-precommit-cancel.json
terminal-cancelled body: {"jobId":"73da012a-fb7f-4934-abf6-14be04994250","phase":"activating","disposition":"cancelled","exportProgress":{"completed":2501,"total":2501},"createdAt":"2026-07-20T23:46:29.821562Z","updatedAt":"2026-07-20T23:46:37.815544Z","terminalAt":"2026-07-20T23:46:37.815544Z"}
postcommit POST /1/migrations/algolia/6e69d2b6-44f8-4866-b6da-1f7a9de0a0c3/cancel -> HTTP 409, body capture: logs/cancel-postcommit-cancel.json
cancel-too-late body: {"message":"Migration has already committed and cannot be cancelled","code":"cancel_too_late","status":409}
terminal-success body: {"jobId":"6e69d2b6-44f8-4866-b6da-1f7a9de0a0c3","phase":"activating","disposition":"succeeded","exportProgress":{"completed":2501,"total":2501},"createdAt":"2026-07-20T23:46:38.874758Z","updatedAt":"2026-07-20T23:46:47.086956Z","terminalAt":"2026-07-20T23:46:47.086956Z"}
invalid-key POST /1/migrations/algolia -> HTTP 202, body capture: manual_session/logs/failure-admission.json
terminal-failed body: {"jobId":"12ab9764-eee1-45c8-9026-b28996ccdc5d","phase":"exporting","disposition":"failed","createdAt":"2026-07-20T23:47:08.525962Z","updatedAt":"2026-07-20T23:47:09.129694Z","terminalAt":"2026-07-20T23:47:09.129694Z"}
restart GET /1/migrations/algolia/ef4c16f4-3281-42c8-b5f9-553b9f4a265d -> HTTP 200
restart body: {"jobId":"ef4c16f4-3281-42c8-b5f9-553b9f4a265d","phase":"activating","disposition":"succeeded","exportProgress":{"completed":4,"total":4},"createdAt":"2026-07-20T23:47:12.499361Z","updatedAt":"2026-07-20T23:47:14.682685Z","terminalAt":"2026-07-20T23:47:14.682685Z"}
```

#### Migration preview (pre-admission dry run)

Preview reads and translates a source without admitting a job. The three admin-authenticated preview routes are all `POST`: `/1/migrations/algolia/preview`, `/1/migrations/meilisearch/preview`, and `/1/migrations/typesense/preview`. Send the Flapjack application id in `x-algolia-application-id` and the Flapjack admin key in `x-algolia-api-key`; source credentials go in the JSON body. Do not embed real credentials in scripts or logs. <!-- owner: engine/flapjack-http/src/router.rs:134 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:937 --> <!-- owner: engine/docs2/openapi.json -->

Request-body ownership is per provider: Algolia uses `MigrateFromAlgoliaRequest` (`appId`, `apiKey`, `sourceIndex`, optional `targetIndex`, `overwrite`); Meilisearch uses `MigrateFromMeilisearchRequest` (`endpoint`, `apiKey`, `sourceIndex`, optional `targetIndex`, `overwrite`); Typesense uses `MigrateFromTypesenseRequest` (`node`, `apiKey`, `sourceIndex`, required literal `sourceWriteFrozen: true`, optional `targetIndex`, `overwrite`). The generated wire contract in `engine/docs2/openapi.json` is the source of truth for these shapes. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:92 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:114 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:134 -->

On HTTP `200` the body is `MigrationPreviewResponse`. Its value contract is exactly:

- `sourceCounts.indexes` and `sourceCounts.records` — non-negative integers.
- `report.entries[]`, each with `severity`, `code`, `resource`, `jsonPath`, and the nullable `pageIndex`/`itemIndex`.
- `report.summary.totalEntries`, `report.summary.hardRejections`, `report.summary.warnings`, `report.summary.scopeGaps` — non-negative integers.
- `report.reportDigest` — optional, nullable string.
- `documentSample` — optional, present for Algolia: `records` is the number of documents checked (at most 1,000), `maxPages` is 1, and `note` explains that document compatibility was sampled. `sourceCounts.records` comes from the source catalog, not the sample; it can differ from the eventual import. Import validates all documents. A missing catalog count is refused, never replaced by a full preview browse. A count above the import spool’s default per-resource limit (1,000,000) is refused with HTTP `400` before configuration or sampling.

Non-2xx responses are not empty reports: HTTP `400` signals an invalid migration request or unsupported source payload, HTTP `502` signals an upstream source-provider request or client-initialization failure, and an unsupported provider fails closed with `400` carrying the exact code `source_provider_unsupported`. Algolia preview has one eight-second deadline covering client construction, quiescence, configuration, sampling and fallback-host retries. Expiry returns HTTP `504` with `source did not answer in time for preview; the import job is unaffected`, never a partial or zero count. A consumer must branch on status and must not treat a non-2xx body as a zero-entry report. Import deadlines and retries are unchanged. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:68 --> <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:970 -->

Separation-of-concerns boundary: `mod.rs::preview_source_migration` reads source configuration and, for Algolia, at most one document sample page (other providers read their source snapshot), collects replica settings, and translates through `translation_session.rs::translate_spool_report`, then stops. It does not admit a job, construct a durable spool, or enter the publication owners (`import.rs::import_accepted_export_inner` → `BulkBuildService::{prepare_publication,create_staging,activate}`). The byte-identity proof for this boundary — the 51-surface durable-state comparison and the reverted `migration_exports/jobs/preview_mutation_sentinel` red mutation — is owned by [`../4_EVIDENCE/2026_07_31_stage3_migration_preview_safety_receipt.md`](../4_EVIDENCE/2026_07_31_stage3_migration_preview_safety_receipt.md); it is not duplicated here. <!-- owner: engine/flapjack-http/src/handlers/migration/mod.rs:1203 --> <!-- owner: engine/flapjack-http/src/handlers/migration/translation_session.rs:128 -->

Per-provider disposition (published OpenAPI path presence is not a claim that a provider's preview succeeds):

| Provider | Request schema | Proof method | Disposition |
| --- | --- | --- | --- |
| Algolia | `MigrateFromAlgoliaRequest` | Fixture route proof returns the catalog count and an explicitly marked, at-most-one-page document sample. | Fixture-proven. No real-Algolia preview claim. |
| Meilisearch | `MigrateFromMeilisearchRequest` | Pinned local source lifecycle reached; the production route stays unproven. | Real-source parity **open**. Two residuals: `MeilisearchClient::new` rejects the loopback endpoint (strict HTTPS `*.meilisearch.io`), and `source_reader.rs::normalize_meilisearch_settings` collects then discards its translation warnings. |
| Typesense | `MigrateFromTypesenseRequest` with `sourceWriteFrozen: true` | Real-source KAT passes when the caller attests that source writes are frozen; missing or false attestation fails before source I/O. | Fails closed without explicit write-freeze attestation. |

Stage 2 used a true zero-write path and introduced no ephemeral-scope fallback residual.

### Snapshot export/import runtime offload

Snapshot export and import offload their synchronous tar/gzip work onto a blocking worker via `tokio::task::spawn_blocking` in `engine/flapjack-http/src/handlers/snapshot.rs::export_snapshot` and `::import_snapshot`, so `/health` checks and task polling are not starved by those operations. The restore and import scenarios below cover the operator-visible outcomes.
**Test (where applicable):** `cd engine && timeout 600 cargo test -p flapjack-http -- export_with_retry_`; `cd engine && timeout 600 cargo test -p flapjack --test test_snapshot_import_failure_contract`

### Scenario: Restore the latest snapshot for an index

**Symptom:** `POST /1/indexes/<index>/restore` with an empty body returns `{"status":"restored","key":"snapshots/<index>/...tar.gz","size_bytes":<n>}`.
**Diagnosis:** The service accepted a latest-snapshot restore request for the requested index.
**Recovery:** Use latest restore for standard rollback, then run a known query immediately to verify expected hits.
**Test (where applicable):** `engine/examples/s3-snapshot/test_snapshots.sh`

### Scenario: Restore by explicit snapshot key

**Symptom:** `POST /1/indexes/<index>/restore` with `{"key":"snapshots/<index>/<file>.tar.gz"}` returns a matching restored key.
**Diagnosis:** A specific backup point under the target index prefix was selected successfully.
**Recovery:** Use explicit keys when rolling back to a specific point and keep keys under the same index prefix.
**Test (where applicable):** `engine/examples/s3-snapshot/test_snapshots.sh`

### Scenario: Cross-index restore key is rejected

**Symptom:** `POST /1/indexes/<index>/restore` with a key outside `snapshots/<index>/` returns `400 {"message":"key must reference a snapshot for the requested index","status":400}`.
**Diagnosis:** The restore key does not belong to the requested index namespace.
**Recovery:** Select a key from `GET /1/indexes/<index>/snapshots` and retry restore.
**Test (where applicable):** `engine/examples/s3-snapshot/test_snapshots.sh`

### Scenario: Invalid snapshot import payload is sanitized

**Symptom:** `POST /1/indexes/<index>/import` with corrupt bytes returns `500 {"message":"Internal server error","status":500}` without tar/gzip parser internals.
**Diagnosis:** Import payload is corrupt and rejected by snapshot parsing layers.
**Recovery:** Re-export/re-download the artifact and retry; verify existing indexed data remains queryable after the failed import.
**Test (where applicable):** `cargo test -p flapjack --test test_snapshot_import_failure_contract`

### Scenario: Empty data dir triggers S3 auto-restore on startup

**Symptom:** Startup logs include `Empty data dir detected, attempting S3 auto-restore...` and successful restore logs include `S3 auto-restore: restored <tenant> from <key> (<bytes> bytes)`.
**Diagnosis:** Auto-restore bootstrap is running for an empty data dir with S3 snapshot configuration.
**Recovery:** Treat as expected bootstrap behavior and verify with a known query after startup completes.
**Test (where applicable):** `engine/examples/s3-snapshot/test_snapshots.sh`

### Scenario: Diagnose node-level replication status

**Symptom:** `curl -s -H "x-algolia-api-key: $FLAPJACK_ADMIN_KEY" https://<node>/internal/status` reports `node_id`, `replication_enabled`, `peer_count`, `storage_total_bytes`, and `tenant_count`. For localhost-only debugging without TLS termination, substitute `http://127.0.0.1:7700`.
**Diagnosis:** `replication_enabled=false` with `peer_count=0` indicates standalone mode, not peer failure.
**Recovery:** Confirm replication mode first; if replication is enabled and data is stale, continue with peer reachability and catch-up checks.
**Test (where applicable):** `cargo test -p flapjack-http handlers::internal::tests::status_includes_storage_total_and_tenant_count -- --exact`

### Scenario: Interpret peer health statuses during catch-up

**Symptom:** Peer status reports `never_contacted`, `healthy`, `stale`, `unhealthy`, or `circuit_open`.
**Diagnosis:** `never_contacted` and `circuit_open` indicate bootstrap risk before safe catch-up.
**Recovery:** Resolve network/auth/timeout issues before restarting replicas that must catch up.
**Test (where applicable):** `cargo test -p flapjack-http handlers::internal::tests::cluster_status_ha_returns_peer_list_with_correct_shape -- --exact`; `cargo test -p flapjack-replication manager::tests::test_peer_statuses_initially_never_contacted -- --exact`

### Scenario: Dead-node auto-heal

**Symptom:** An HA peer is unreachable long enough that operators need to know
whether Flapjack will retain it, evict it, or readmit it.
**Diagnosis:** Auto-heal is default-off. Enable it only with
`FLAPJACK_AUTOHEAL_ENABLED=true`; any other value, including an invalid trimmed
case-insensitive boolean, behaves as `false` and logs a warning as documented in
[OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md#replication). When enabled, the
replication health-probe loop uses the fixed threshold of three consecutive
unreachable observations and can take at most one eviction action per
membership-scoped probe pass. The decision owner is
`engine/flapjack-replication/src/autoheal.rs::decide`: `hold`,
`refuse_disabled`, `refuse_would_break_quorum`, `refuse_indeterminate`, or
`evict`.

The quorum guard uses `N = peer_count_at_observation_start + 1`,
`required = floor(N / 2) + 1`, and compares `N - unavailable_peer_count` with
`required`. Healthy or indeterminate observations reset or refuse the candidate
instead of accumulating toward eviction; membership changes replace the active
observation window; process restart starts a fresh in-memory window. Majority
peer loss is refused as possible local isolation. This is a local eviction
safety rule, not leader election, a majority write path, consensus, arbitrary
partition healing, or quorum recovery.

**Recovery:**

1. Query every reachable survivor with the admin-only status endpoint:
   `curl -sS -H "x-algolia-api-key: $FLAPJACK_ADMIN_KEY" "$NODE/internal/cluster/status"`.
   Check `autoheal_enabled`, then each `autoheal_peers[]` entry's
   `peer_id`, `addr`, `observation_count`, exact `decision`, and `action`
   `phase`/`outcome`/`error`.
2. Inspect `${FLAPJACK_DATA_DIR}/autoheal_decisions.jsonl` on survivors for the
   ordered decision IDs, membership snapshots, candidates, intent records, and
   outcomes. `decision_recorded/not_required` means no action was required;
   `eviction_outcome/success` means membership was removed through
   `ReplicationManager::remove_peer`; `eviction_outcome/failure`,
   `readmission_outcome/failure`, or `outcome_unknown` means the operator should
   preserve evidence and investigate storage, membership persistence, or peer
   reachability before issuing manual membership changes.
3. For repeated `refuse_would_break_quorum` or `refuse_indeterminate`, assume
   the local node may be isolated or the observation set is unsafe. Restore
   network/auth reachability and compare survivor status before removing peers.
4. A successfully evicted candidate keeps its address in the journal. When that
   node returns healthy, survivor-side auto-heal readmission uses
   `ReplicationManager::add_peer`; the returning node must still complete
   startup catch-up before authoritative reads.

**Test (where applicable):** `cd engine && timeout 600 cargo test -p flapjack-replication --no-fail-fast -- autoheal`; `cd engine && timeout 600 cargo test -p flapjack-http --no-fail-fast -- cluster_status`; `sh deploy/helm/flapjack/test_live_cluster.sh`

### Scenario: Replica bootstrap refusal when peer is unreachable

**Symptom:** Restarted replica refuses to serve and logs peer fetch failures (`Failed to fetch tenants`, `Failed to fetch ops`, or circuit-breaker trips), including `pre-serve catch-up timed out after <n>s; refusing to serve stale data`.
**Diagnosis:** Pre-serve catch-up cannot complete because required peer routes are unreachable.
**Recovery:** Restore peer reachability (address/auth/network) first, then restart the replica.
**Test (where applicable):** `cargo test -p flapjack --test test_replication -- test_restart_refuses_to_serve_when_peer_is_unreachable`

### Scenario: Peer-failed amplification exceeds acceptance bound

**Symptom:** `engine/loadtest/tests/ha_peer_failed_amplification_acceptance.sh` reports `raw_peer_down_count` outside the absolute window `MIN_PEER_DOWN <= raw_peer_down_count <= MAX_PEER_DOWN` (calibrated `MAX_PEER_DOWN_LITERAL=94`) from the peer-failed probe at `engine/_dev/s/manual-tests/ha-peer-failed-amp-probe.sh`.
**Diagnosis:** The induced peer-down window emitted either too few or too many `Failed to send request to node-b` events for the calibrated bound. The PL-12 v2 contract uses an absolute peer-down count, not a ratio against baseline; the calibration formula is the `CV > 0.30` high-variance fallback `ceil(max(max_observed * 2, 50))` (canonical owner `docs/reference/research/pl12_stage1_baseline.md`), and `DEFAULT_FAILURE_THRESHOLD=3` is intentionally retained rather than retuned in response to amplification deviations (rationale in `docs/reference/research/pl12v2_stage2_tune_plan.md`).
**Recovery:** Re-run the probe against a stable emitter set with re-anchored windows; if deviation persists, recalibrate the bound from a fresh sample using the formula above (`ceil(max(max_observed * 2, 50))`, owner `docs/reference/research/pl12_stage1_baseline.md`) before changing circuit-breaker defaults.
**Test (where applicable):** `bash engine/loadtest/tests/ha_peer_failed_amplification_acceptance.sh`

### Scenario: Roll peer-identity enforcement through an HA cluster

**Symptom:** During a binary rollout, a node with replication intent and no
`FLAPJACK_REPLICATION_API_KEY` fails startup unless
`FLAPJACK_ALLOW_UNAUTHENTICATED_REPLICATION_PEERS=1` is set. Any node refuses
an `http://` peer unless
`FLAPJACK_ALLOW_CLEARTEXT_REPLICATION_PEERS=1` is set, including when the
dedicated peer credential or server authentication is absent.
**Diagnosis:** Replication fan-out and analytics rollup fan-out now require an
outbound peer identity for configured replication, and credentialed cleartext
peer origins are default-off. A rejected startup peer fails configuration
loading instead of being dropped and allowing the node to serve with reduced
topology. Analytics queries forward caller-supplied API keys to peers even when
server authentication is disabled, so the unauthenticated-replication escape
does not make those requests safe for cleartext transport.
`FLAPJACK_BOOTSTRAP_PEER` and runtime
`POST /internal/cluster/peers` share the same cleartext transport policy.
Bootstrap join remains admin-only and sends the admin API key, so the
unauthenticated-replication escape does not by itself permit an `http://`
bootstrap origin; that requires the separate cleartext escape. Peer
credentials do not authorize add/remove membership or
`POST /internal/rotate-admin-key`.
**Recovery:**

1. Generate one shared `FLAPJACK_REPLICATION_API_KEY` and set it on all nodes
   before or during the binary rollout. Keep `FLAPJACK_ADMIN_KEY` configured on
   every node.
2. Prefer `https://` peer origins for `FLAPJACK_PEERS`,
   `FLAPJACK_BOOTSTRAP_PEER`, persisted `node.json`, and runtime membership
   changes.
3. If zero-downtime compatibility requires it, set
   `FLAPJACK_ALLOW_UNAUTHENTICATED_REPLICATION_PEERS=1` only on nodes that must
   start before the shared peer key is present, and set
   `FLAPJACK_ALLOW_CLEARTEXT_REPLICATION_PEERS=1` only for temporary
   `http://` peers on operator-controlled transport. This separate override is
   required for analytics query fan-out and an admin-authenticated `http://`
   bootstrap join even when the dedicated peer key or server authentication is
   absent.
4. Remove both escape variables after `/internal/cluster/status` shows the
   cluster has converged with the shared peer key and safe peer origins.

**Test (where applicable):** `cd engine && timeout 1200 cargo test -p flapjack-replication --lib -- cleartext_`; `cd engine && timeout 1200 cargo test -p flapjack-http --lib -- startup_unauthenticated_peer_escape_still_requires_tls_for_authenticated_analytics`; `cd engine && timeout 1200 cargo test -p flapjack-http --lib -- add_cluster_peer_rejects_cleartext_transport_without_peer_key`; `cd engine && bash tests/replication_peer_auth_http_probe.sh`

### Scenario: Add or remove an HA node

**Symptom:** Operators need to change HA membership while preserving catch-up
safety and external load-balancer routing.
**Diagnosis:** Membership is startup-loaded from `NodeConfig`: a valid
`{DATA_DIR}/node.json` takes precedence over environment fallback and contains
`{node_id, bind_addr, peers:[{node_id, addr}]}`. Without a valid `node.json`,
`FLAPJACK_NODE_ID`, `FLAPJACK_BIND_ADDR`, and `FLAPJACK_PEERS` in
`node_id=addr,...` form provide the fallback. Runtime membership changes use
the admin-only `/internal/cluster/peers` add/remove endpoints, which persist
through `ReplicationManager::{add_peer,remove_peer}` and the existing
`node.json` owner.
**Recovery:**

1. **ADD:** Start the new node while it is still drained from the external-LB,
   with either a static peer list or `FLAPJACK_BOOTSTRAP_PEER` pointed at a
   running survivor so strict startup catch-up has a discovery source. Keep
   strict bootstrap enabled: `run_pre_serve_catchup` runs before serving,
   discovers tenants from peers, pulls oplog data or restores snapshots as
   needed, and defaults to strict bootstrap. Setting
   `FLAPJACK_STARTUP_CATCHUP_STRICT=0` or `false` permits startup after catch-up
   or reachability failures and risks stale reads. After the node is healthy,
   add it through the admin-only `/internal/cluster/peers` endpoint on each
   existing member and verify `/internal/cluster/status` reports the same peer
   set before routing client traffic to it.
2. **REMOVE:** Drain and remove the node from the external load balancer first,
   reload the LB, then delete it through the admin-only
   `/internal/cluster/peers/:node_id` endpoint on each survivor. Verify
   `/internal/cluster/status` no longer lists the removed peer before stopping
   it. A stale removed-peer entry is not harmless under strict bootstrap: an
   unreachable configured peer can make a restarted node refuse to serve instead
   of risking stale reads.
3. **LB:** Flapjack does not provide a built-in load balancer. Additions enter
   the upstream list only after the post-rollout final catch-up and health
   verification; removals leave it before process shutdown. The worked
   external-LB example remains
   [`engine/examples/ha-cluster/nginx.conf`](../../examples/ha-cluster/nginx.conf).

**Test (where applicable):** Source-owned audit of
`engine/flapjack-replication/src/config.rs`,
`engine/flapjack-replication/src/manager.rs`,
`engine/flapjack-http/src/server.rs`,
`engine/flapjack-http/src/server_init.rs`, and
`engine/flapjack-http/src/startup_catchup.rs`.

### Scenario: Rotate admin key online

**Symptom:** `POST /internal/rotate-admin-key` returns `{"key":"fj_admin_<32hex>","message":"Admin key rotated"}`, old key fails admin routes, and new key succeeds.
**Diagnosis:** Admin key rotation completed and old credentials are immediately invalidated.
**Recovery:** Store the new key immediately, update automation to the new key, and verify old-key rejection plus new-key success on `/metrics`. Under concurrent rotation requests, only documented `200` or `403` responses are produced, at least one successful response key matches the persisted final `.admin_key`, the starting key fails `/metrics`, and the persisted final key authorizes `/metrics`; admin-only surface policy remains owned by [SECURITY_BASELINE.md](./SECURITY_BASELINE.md).
**Test (where applicable):** `cd engine && timeout 600 cargo test -p flapjack-server --test admin_key_test -- rotate_admin_key_concurrent_requests_allow_only_documented_outcomes --exact`; `cargo test -p flapjack-server --test admin_key_test`

### Scenario: Recover after admin key is lost

**Symptom:** `flapjack --data-dir <path> reset-admin-key` prints a new `fj_admin_...` key.
**Diagnosis:** Local key recovery path is available for the configured data dir.
**Recovery:** Stop the service, run reset-admin-key, store the emitted key securely, restart, and re-verify admin-only routes.
**Test (where applicable):** `cargo test -p flapjack-server --test admin_key_test`

### Scenario: Admin key recovery fails because `keys.json` is missing

**Symptom:** `flapjack --data-dir <path> reset-admin-key` exits non-zero with `ERROR: No keys.json found. Start the server first to initialize.`
**Diagnosis:** Key store initialization has not happened yet for that data dir.
**Recovery:** Start the server once to initialize `keys.json`, then rerun `reset-admin-key`.
**Test (where applicable):** `cargo test -p flapjack-server --test admin_key_test`

### Scenario: Recover a partial GHCR release after Docker publish failure

**Symptom:** release automation published tag/release assets but Docker publish failed with `denied: permission_denied: write_package`, often when GHCR package metadata shows `repository:null`.
**Diagnosis:** In `.github/workflows/release.yml`, the `release` job can complete before Docker promotion jobs run; a package-authorization failure then leaves a partial release where `v<version>` exists but `ghcr.io/flapjackhq/flapjack:<version>` is missing.
**Recovery:** Keep the existing tag/release and re-dispatch the same workflow with `gh workflow run release.yml -f version=<v>`; do not recreate the git tag. Ensure GHCR auth uses `${{ secrets.GITHUB_TOKEN }}` (the workflow's docker/login owner) so Docker jobs can publish.
**Proof:** `docker run ghcr.io/flapjackhq/flapjack:<v> --version`
**Test (where applicable):** N/A (operator runbook sourced from `.github/workflows/release.yml` release + docker_prepare ownership)

## Runbook behavioral reference

- Security policy ownership for production admin-key floor and admin-only operational surfaces remains in [SECURITY_BASELINE.md](./SECURITY_BASELINE.md).
- Deployment/readiness probe contracts remain in [DEPLOYMENT.md](./DEPLOYMENT.md), and runtime configuration ownership remains in [OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md).
- Under sustained rolling restarts with continuous writes, the nginx-routed example topology keeps availability while converging to a bounded per-node document-count spread; the residual reflects nginx restart-window write loss and is tracked as roadmap PL-8. Narrative seam is ADR `0004`; canonical retained evidence is [`engine/loadtest/BENCHMARKS.md`](../../loadtest/BENCHMARKS.md).
- For PL-10 write-path saturation revalidation, operators should use [`engine/loadtest/BENCHMARKS.md`](../../loadtest/BENCHMARKS.md) as the numeric SSOT; private Stage 6 research evidence retains the dual-scenario verdict details.
- Engine deploy-model fact mirror: flapjack reaches fjcloud via a `Packer AMI`, and `/version.dev_sha` is fjcloud control-plane SHA rather than engine version. Canonical owner remains private operator rules.

## Idempotency contract

Write paths admit an optional `X-Flapjack-Idempotency-Key` header that lets
clients retry safely without double-applying a write. Behavior is owned by
[`engine/flapjack-http/src/idempotency.rs`](../../flapjack-http/src/idempotency.rs)
and ADR `0005`.

| Surface | Current contract |
|---|---|
| Header name | `X-Flapjack-Idempotency-Key` (case-insensitive per HTTP). |
| TTL | Runtime TTL ownership lives in [OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md#idempotency-restart-durability-proof). |
| Scope | Per application + index segment + idempotency key; node-local cache ownership. |
| Hit semantics | Cache hit replays the original `2xx` response and adds `X-Flapjack-Idempotency-Replayed: true`. |
| Restart | Same-node restart durability proof and persistent-cache ownership live in [OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md#idempotency-restart-durability-proof); the canonical SQLite path is `${FLAPJACK_DATA_DIR}/_idempotency/cache.db`. |
| Add durability | `add_documents_durable` waits for `await_task_terminal`/`wait_for_write_durable` before acking success, so accepted add writes are durable-commit acknowledgements rather than queue-only acceptance. |
| Delete durability | PL-14 is done: delete handlers route through the durable delete path instead of unbounded `delete_documents_sync` calls. Behavioral ownership remains with `delete_documents_durable` in `engine/src/index/manager/write.rs`, delete callers in `objects/batch.rs`, `objects/mod.rs`, and `replicas.rs`, plus the non-terminal task eviction guard in `engine/src/index/manager/mod.rs`. |
| 429 / 503 | Known retry-safe refusals include `Retry-After: 1`; retry with the same key. A response with `x-flapjack-write-ambiguous: true` has no retry hint: its write may appear later, so do not blindly resend. A committed prefix makes every later failure of that multi-index request ambiguous; its body keeps the later refusal message and the later task ID when one exists. The additive `committedTaskIDs` map identifies finished prefix groups. A proven pre-admission refusal states that the later group admitted nothing; only uncertain outcomes retain unknown wording. The marker still forbids a whole-batch resend because the prefix committed. |

### Known limitations (current self-hosted posture)

- **Same key, different body**: the cache key is the header value only. Sending the
  same `X-Flapjack-Idempotency-Key` with a different body within the TTL window
  returns the original response and silently drops the new body. Clients SHOULD
  generate a fresh idempotency key per unique request. Stricter Stripe-style
  body-matching (return `409` on mismatch) is a known gap not yet captured in
  an ADR open question; track as a v1.0.x post-beta follow-up.
- **Cross-node durability**: replay persistence is node-local and does not
  provide replication-aware cross-node replay guarantees; that remains
  explicitly deferred in ADR-0005.
- **Multi-index batch envelopes**: idempotency replay is per-request, not per
  operation. A batch envelope with one new + one previously-applied operation
  will replay the original batch response; it will not partially execute.
  Tracked as ADR-0005 Open Question 3 ("Multi-index batch semantics:
  idempotency per operation or per batch envelope?").

### Recommended client retry pattern

1. Generate a fresh idempotency key per logical write attempt (UUID v4 is fine).
2. Re-use that key only when retrying the *same* request after a certified
   retry-safe refusal. After an ambiguous answer with a task ID, poll its indexed
   task route; do not resend while it is pending. A missing response without a
   task ID remains unknown, rather than proving that the write was refused.
3. Honor `Retry-After` (currently always `1s` on transient errors).
4. Treat `X-Flapjack-Idempotency-Replayed: true` as confirmation of a prior
   successful execution; do not re-emit the request.
5. Do not treat queue admission as success: accepted add writes acknowledge only
   after durable commit. On a known retry-safe `429`/`503`, retry the same request
   with the same idempotency key. An ambiguous reply takes the polling path above;
   only a writer's task 404 permits an identical stable-ID resend. The ingest CLI
   uses three bounded task reads and ends unknown if they cannot establish an
   answer, without sending the older write over a newer client's value.

Canonical runtime and proof commands are owned by
[OPS_CONFIGURATION.md](./OPS_CONFIGURATION.md#idempotency-restart-durability-proof).

## Observability contract

Operators can rely on the following today:

| Surface | Current contract |
|---|---|
| `/health` | Liveness probe semantics are owned by [DEPLOYMENT.md](./DEPLOYMENT.md#health-probes) |
| `/health/ready` | Readiness probe semantics are owned by [DEPLOYMENT.md](./DEPLOYMENT.md#health-probes) |
| `/metrics` | Admin-only surface contract is owned by [SECURITY_BASELINE.md](./SECURITY_BASELINE.md#admin-only-operational-surfaces) |
| `x-request-id` | Correlation/error-consistency contract is owned by [SECURITY_BASELINE.md](./SECURITY_BASELINE.md#request-correlation-and-error-consistency) |
| Structured JSON logs | Enabled by `FLAPJACK_LOG_FORMAT=json` |
| Request latency histograms | Exposed under `/metrics`; admin-surface policy remains in [SECURITY_BASELINE.md](./SECURITY_BASELINE.md#admin-only-operational-surfaces) |
| OpenTelemetry export | Available when the server is built with `--features otel` and `OTEL_EXPORTER_OTLP_ENDPOINT` is set |

Not yet shipped:

- richer release-proof packaging beyond checklist/proof-pack docs

## Documentation rule

When operational behavior changes, update the executable proof surface or this
document first, then update higher-level status docs. Avoid creating second
copies of runbooks in roadmap or status files.
