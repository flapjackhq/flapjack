//! Stub summary for engine/flapjack-http/src/handlers/migration/import_contract_recovery_tests.rs.

use super::*;
use crate::dto::SearchRequest;
use crate::handlers::migration::spool::{
    AsyncMigrationPublicationSemantic, MigrationImportOutcome, MigrationImportWarning,
};
use crate::handlers::migration::AsyncMigrationSourceProvider;
use flapjack::index::manager::publication::{
    PreStagedPublication, PublicationFaultPoint, PublicationPhase, PublicationScanAction,
    PublicationTarget, PublicationTargetDisposition,
};
use flapjack::index::settings::IndexSettings;
use flapjack::types::Document;

type SharedAppState = Arc<crate::handlers::AppState>;
type ReplacementDocument = (&'static str, &'static str, &'static str, &'static str);
type ReplacementDocuments = [ReplacementDocument; 3];
type BulkReplaceDocument = (&'static str, &'static str, &'static str, i64);

const BULK_REPLACE_TARGET: &str = "stage4_bulk_replace_target";
const BULK_REPLACE_SOURCE: &str = "stage4_bulk_replace_source";
const BULK_REPLACE_OLD: &[BulkReplaceDocument] = &[
    ("old-rank-1", "old bulk generation", "old", 100),
    ("old-rank-2", "old bulk generation", "old", 10),
];
const BULK_REPLACE_NEW: &[BulkReplaceDocument] = &[
    ("new-rank-1", "new bulk generation", "new", 100),
    ("new-rank-2", "new bulk generation", "new", 20),
    ("new-rank-3", "new bulk generation", "new", 10),
];

struct InterruptedBulkReplace {
    tmp: TempDir,
    job_uuid: uuid::Uuid,
    transaction_id: flapjack::index::manager::publication::PublicationTransactionId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublicBulkGeneration {
    count: usize,
    rank_1_object_id: String,
    generation: String,
}

struct InterruptedPrivacyScrub {
    tmp: TempDir,
    private_key: String,
    owner_identity: String,
    job_uuid: uuid::Uuid,
    durable_phase: MigrationPhaseRecord,
}

async fn interrupt_privacy_scrub_request(
    expected_generation: &str,
    boundary: PrivacyScrubBoundary,
    hooks: Arc<PrivacyScrubTestHooks>,
    expected_disposition: MigrationDisposition,
    expect_terminal: bool,
) -> InterruptedPrivacyScrub {
    let tmp = TempDir::new().unwrap();
    let payload = privacy_scrub_payload(PRIVACY_SCRUB_ID, expected_generation);
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    let key_store = Arc::new(KeyStore::load_or_create(tmp.path(), "admin-key"));
    let private_key = privacy_scrub_private_key(&key_store);
    let owner_identity = privacy_scrub_owner_identity(&private_key);
    seed_preexisting_target_resources(&state, PRIVACY_SCRUB_TARGET).await;
    write_current_generation_evidence(
        &state.manager.base_path,
        PRIVACY_SCRUB_TARGET,
        expected_generation,
    );
    let app = privacy_scrub_test_router_with_hooks(
        &tmp,
        Arc::clone(&state),
        key_store,
        Arc::clone(&hooks),
    );
    let request_app = app.clone();
    let request_key = private_key.clone();
    let mut request =
        tokio::spawn(async move { post_privacy_scrub(&request_app, &request_key, payload).await });

    observe_privacy_scrub_boundary(&mut request, &hooks, boundary).await;
    let spool = SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap();
    let jobs = spool.job_uuids().unwrap();
    assert_eq!(
        jobs.len(),
        1,
        "interrupted scrub must retain one durable job"
    );
    let durable_phase = spool.read_migration_phase(jobs[0]).unwrap();
    assert_eq!(durable_phase.disposition, expected_disposition);
    assert_eq!(
        durable_phase.terminal_at.is_some(),
        expect_terminal,
        "interrupted scrub fixture must preserve the expected terminality"
    );
    assert_privacy_scrub_intent(
        &read_privacy_scrub_intent(&spool, jobs[0]),
        &owner_identity,
        PRIVACY_SCRUB_ID,
        expected_generation,
    );
    assert_preexisting_target_resources_exactly_absent(&state, PRIVACY_SCRUB_TARGET).await;
    request.abort();
    release_privacy_scrub_boundary(&hooks, boundary);
    let cancelled = tokio::time::timeout(PRIVACY_SCRUB_BOUNDARY_TIMEOUT, request)
        .await
        .expect("interrupted scrub request must settle after cancellation")
        .expect_err("interrupted scrub request must not deliver its ACK");
    assert!(cancelled.is_cancelled());
    drop(app);
    drop(state);

    InterruptedPrivacyScrub {
        tmp,
        private_key,
        owner_identity,
        job_uuid: jobs[0],
        durable_phase,
    }
}

fn repair_publications(
    state: &SharedAppState,
) -> Vec<flapjack::index::manager::publication::PublicationRepairReport> {
    state.manager.repair_publications_before_serve().unwrap()
}

async fn recover_jobs(
    state: &SharedAppState,
    reports: &[flapjack::index::manager::publication::PublicationRepairReport],
) {
    state
        .migration_runner
        .recover_async_jobs_before_serve(reports)
        .await
        .unwrap();
}

fn assert_terminal_phase(
    spool: &SpoolStore,
    job_uuid: uuid::Uuid,
    disposition: MigrationDisposition,
) -> MigrationPhaseRecord {
    let phase = spool.read_migration_phase(job_uuid).unwrap();
    assert_eq!(phase.disposition, disposition);
    assert!(phase.terminal_at.is_some());
    phase
}

#[tokio::test]
async fn source_import_recovery_marks_running_export_interrupted_before_serve() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = uuid::Uuid::new_v4();
    let source_identity_digest = hex::encode(Sha256::digest(b"restart-source"));
    spool
        .create_async_migration_admission_for_provider_owner(
            job_uuid,
            TARGET_INDEX,
            None,
            AsyncMigrationSourceProvider::Algolia,
            AsyncMigrationPublicationSemantic::CreateOnly,
            None,
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
        .unwrap();
    let view = spool
        .create_export(
            job_uuid,
            &source_identity_digest,
            ResourceDenominators {
                settings: 1,
                documents: 2,
                rules: 0,
                synonyms: 0,
                config: 0,
            },
        )
        .unwrap();
    spool
        .commit_document_page_with_ids(
            job_uuid,
            br#"[{"objectID":"restart-doc-1"}]"#,
            &["restart-doc-1"],
        )
        .unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    let reopened = spool_for_state(&state);
    let phase = reopened.read_migration_phase(job_uuid).unwrap();
    assert_eq!(phase.disposition, MigrationDisposition::Running);
    assert!(phase.terminal_at.is_none());
    assert_eq!(
        reopened
            .checkpoint(&view.checkpoint_handle, &source_identity_digest)
            .unwrap()
            .state,
        "Interrupted",
        "pre-publication source-import recovery must preserve the existing frontier as resumable"
    );
    assert_eq!(
        reopened.completed_document_ids(job_uuid).unwrap(),
        vec!["restart-doc-1".to_string()],
        "recovery must not recreate or clear completed-ID sidecars"
    );
}

#[tokio::test]
async fn source_import_recovery_preserves_already_interrupted_export() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = uuid::Uuid::new_v4();
    let source_identity_digest = hex::encode(Sha256::digest(b"already-interrupted-source"));
    spool
        .create_async_migration_admission_for_provider_owner(
            job_uuid,
            TARGET_INDEX,
            None,
            AsyncMigrationSourceProvider::Algolia,
            AsyncMigrationPublicationSemantic::CreateOnly,
            None,
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
        .unwrap();
    let view = spool
        .create_export(
            job_uuid,
            &source_identity_digest,
            ResourceDenominators {
                settings: 1,
                documents: 2,
                rules: 0,
                synonyms: 0,
                config: 0,
            },
        )
        .unwrap();
    spool
        .commit_document_page_with_ids(
            job_uuid,
            br#"[{"objectID":"interrupted-doc-1"}]"#,
            &["interrupted-doc-1"],
        )
        .unwrap();
    spool
        .interrupt_export(job_uuid, &source_identity_digest)
        .unwrap();
    let before_manifest = spool.manifest_json(job_uuid).unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    let reopened = spool_for_state(&state);
    assert_eq!(
        reopened.manifest_json(job_uuid).unwrap(),
        before_manifest,
        "already-interrupted source imports must be idempotent across recovery"
    );
    assert_eq!(
        reopened
            .checkpoint(&view.checkpoint_handle, &source_identity_digest)
            .unwrap()
            .state,
        "Interrupted"
    );
}

#[tokio::test]
async fn meilisearch_source_import_recovery_fails_closed_without_resume_state() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = uuid::Uuid::new_v4();
    let source_identity_digest = hex::encode(Sha256::digest(b"meili-restart-source"));
    spool
        .create_async_migration_admission_for_provider_owner(
            job_uuid,
            TARGET_INDEX,
            None,
            AsyncMigrationSourceProvider::Meilisearch,
            AsyncMigrationPublicationSemantic::CreateOnly,
            None,
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
        .unwrap();
    let view = spool
        .create_export(
            job_uuid,
            &source_identity_digest,
            ResourceDenominators {
                settings: 1,
                documents: 2,
                rules: 0,
                synonyms: 0,
                config: 0,
            },
        )
        .unwrap();
    spool
        .commit_document_page_with_ids(
            job_uuid,
            br#"[{"objectID":"meili-doc-1"}]"#,
            &["meili-doc-1"],
        )
        .unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    let reopened = spool_for_state(&state);
    let phase = reopened.read_migration_phase(job_uuid).unwrap();
    assert_eq!(phase.disposition, MigrationDisposition::Failed);
    assert!(phase.terminal_at.is_some());
    assert_eq!(
        reopened.resumable_export_handle(job_uuid).unwrap(),
        None,
        "non-Algolia source imports must not gain a resume handle during restart recovery"
    );
    assert_eq!(
        reopened
            .checkpoint(&view.checkpoint_handle, &source_identity_digest)
            .unwrap()
            .state,
        "Running",
        "restart classification must not project Meilisearch source imports as Interrupted"
    );
}

#[tokio::test]
async fn legacy_source_import_recovery_settles_running_export_failed() {
    assert_legacy_source_import_recovery_settles_failed(LegacyExportLifecycle::Running).await;
}

#[tokio::test]
async fn legacy_source_import_recovery_settles_interrupted_export_failed() {
    assert_legacy_source_import_recovery_settles_failed(LegacyExportLifecycle::Interrupted).await;
}

#[derive(Clone, Copy, Debug)]
enum LegacyExportLifecycle {
    Running,
    Interrupted,
}

/// A spool written before `spool_format_version` existed can neither be resumed nor
/// read as accepted, so restart recovery must settle it terminally instead of
/// advertising a resume that every later claim rejects.
async fn assert_legacy_source_import_recovery_settles_failed(lifecycle: LegacyExportLifecycle) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = uuid::Uuid::new_v4();
    let source_identity_digest = hex::encode(Sha256::digest(b"legacy-restart-source"));
    spool
        .create_async_migration_admission_for_provider_owner(
            job_uuid,
            TARGET_INDEX,
            None,
            AsyncMigrationSourceProvider::Algolia,
            AsyncMigrationPublicationSemantic::CreateOnly,
            None,
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
        .unwrap();
    let view = spool
        .create_export(
            job_uuid,
            &source_identity_digest,
            ResourceDenominators {
                settings: 1,
                documents: 2,
                rules: 0,
                synonyms: 0,
                config: 0,
            },
        )
        .unwrap();
    spool
        .commit_document_page_with_ids(
            job_uuid,
            br#"[{"objectID":"legacy-doc-1"}]"#,
            &["legacy-doc-1"],
        )
        .unwrap();
    if matches!(lifecycle, LegacyExportLifecycle::Interrupted) {
        spool
            .interrupt_export(job_uuid, &source_identity_digest)
            .unwrap();
    }
    spool
        .downgrade_manifest_to_legacy_format_for_test(job_uuid)
        .unwrap();
    let legacy_manifest = spool.manifest_json(job_uuid).unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    let reopened = spool_for_state(&state);
    assert_terminal_phase(&reopened, job_uuid, MigrationDisposition::Failed);
    assert_eq!(
        reopened.manifest_json(job_uuid).unwrap(),
        legacy_manifest,
        "{lifecycle:?}: settling an unsupported-format export must not rewrite its manifest"
    );
    // Recovery settles the migration phase without rewriting the manifest, so the
    // manifest lifecycle still decides which of the two closed refusals applies.
    match lifecycle {
        LegacyExportLifecycle::Running => assert_eq!(
            reopened.resumable_export_handle(job_uuid).unwrap(),
            None,
            "a settled legacy export left Running must expose no resume handle"
        ),
        LegacyExportLifecycle::Interrupted => assert_eq!(
            reopened
                .resumable_export_handle(job_uuid)
                .expect_err("an Interrupted legacy manifest must fail the format gate")
                .kind(),
            SpoolErrorKind::UnsupportedSpoolFormat,
            "a settled legacy export left Interrupted must refuse on the format gate"
        ),
    }
    assert_eq!(
        reopened
            .claim_interrupted_export(&view.checkpoint_handle, &source_identity_digest)
            .expect_err("a legacy export must never be claimable after recovery")
            .kind(),
        SpoolErrorKind::UnsupportedSpoolFormat,
        "{lifecycle:?}: the resume claim must keep failing closed on the format gate"
    );
}

#[tokio::test]
async fn privacy_scrub_recovery_replays_ack_after_response_loss_and_restart() {
    let hooks = Arc::new(PrivacyScrubTestHooks::default().with_boundaries([
        PrivacyScrubBoundary::ResponseLoss,
        PrivacyScrubBoundary::Restart,
        PrivacyScrubBoundary::AckReplay,
    ]));
    let interrupted = interrupt_privacy_scrub_request(
        "generation-response-loss",
        PrivacyScrubBoundary::ResponseLoss,
        Arc::clone(&hooks),
        MigrationDisposition::Succeeded,
        true,
    )
    .await;

    let state = TestStateBuilder::new(&interrupted.tmp)
        .with_analytics()
        .build_shared();
    let key_store = Arc::new(KeyStore::load_or_create(
        interrupted.tmp.path(),
        "admin-key",
    ));
    let restart_state = Arc::clone(&state);
    let restart_hooks = Arc::clone(&hooks);
    let mut restart = tokio::spawn(async move {
        restart_hooks.wait_at(PrivacyScrubBoundary::Restart).await;
        let reports = repair_publications(&restart_state);
        restart_state
            .migration_runner
            .recover_async_jobs_before_serve(&reports)
            .await
    });
    observe_privacy_scrub_boundary(&mut restart, &hooks, PrivacyScrubBoundary::Restart).await;
    let restart_spool = SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap();
    assert_eq!(
        restart_spool
            .read_migration_phase(interrupted.job_uuid)
            .unwrap(),
        interrupted.durable_phase,
        "restart must expose the earned terminal outcome before recovery runs"
    );
    assert_privacy_scrub_intent(
        &read_privacy_scrub_intent(&restart_spool, interrupted.job_uuid),
        &interrupted.owner_identity,
        PRIVACY_SCRUB_ID,
        "generation-response-loss",
    );
    assert_preexisting_target_resources_exactly_absent(&state, PRIVACY_SCRUB_TARGET).await;
    release_privacy_scrub_boundary(&hooks, PrivacyScrubBoundary::Restart);
    tokio::time::timeout(PRIVACY_SCRUB_BOUNDARY_TIMEOUT, restart)
        .await
        .expect("restart recovery must finish after release")
        .expect("restart recovery task must not panic")
        .expect("restart recovery must reconcile the privacy scrub");

    let app = privacy_scrub_test_router_with_hooks(
        &interrupted.tmp,
        Arc::clone(&state),
        key_store,
        Arc::clone(&hooks),
    );
    let request_app = app.clone();
    let private_key = interrupted.private_key.clone();
    let payload = privacy_scrub_payload(PRIVACY_SCRUB_ID, "generation-response-loss");
    let mut replay =
        tokio::spawn(async move { post_privacy_scrub(&request_app, &private_key, payload).await });
    observe_privacy_scrub_boundary(&mut replay, &hooks, PrivacyScrubBoundary::AckReplay).await;
    let replay_spool = SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap();
    assert_eq!(
        replay_spool
            .read_migration_phase(interrupted.job_uuid)
            .unwrap(),
        interrupted.durable_phase,
        "ACK replay must leave the durable terminal phase unchanged"
    );
    assert_privacy_scrub_intent(
        &read_privacy_scrub_intent(&replay_spool, interrupted.job_uuid),
        &interrupted.owner_identity,
        PRIVACY_SCRUB_ID,
        "generation-response-loss",
    );
    assert_preexisting_target_resources_exactly_absent(&state, PRIVACY_SCRUB_TARGET).await;
    release_privacy_scrub_boundary(&hooks, PrivacyScrubBoundary::AckReplay);
    let replay = tokio::time::timeout(PRIVACY_SCRUB_BOUNDARY_TIMEOUT, replay)
        .await
        .expect("ACK replay must finish after release")
        .expect("ACK replay request task must not panic");
    assert_eq!(
        replay.status(),
        StatusCode::ACCEPTED,
        "restart recovery must preserve the earned ACK for the stable scrub ID"
    );
    let replay_ack = body_json(replay).await;
    assert_eq!(replay_ack["scrubId"], PRIVACY_SCRUB_ID);
    assert_eq!(replay_ack["disposition"], "acknowledged");
    assert_preexisting_target_resources_exactly_absent(&state, PRIVACY_SCRUB_TARGET).await;
}

#[tokio::test]
async fn privacy_scrub_restart_replays_ack_after_post_commit_crash() {
    let hooks = Arc::new(
        PrivacyScrubTestHooks::default().with_boundaries([PrivacyScrubBoundary::EngineCommit]),
    );
    let interrupted = interrupt_privacy_scrub_request(
        "generation-post-commit-crash",
        PrivacyScrubBoundary::EngineCommit,
        Arc::clone(&hooks),
        MigrationDisposition::Running,
        false,
    )
    .await;

    let state = TestStateBuilder::new(&interrupted.tmp)
        .with_analytics()
        .build_shared();
    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;
    let key_store = Arc::new(KeyStore::load_or_create(
        interrupted.tmp.path(),
        "admin-key",
    ));
    let app = privacy_scrub_test_router_with_hooks(
        &interrupted.tmp,
        Arc::clone(&state),
        key_store,
        Arc::clone(&hooks),
    );

    let payload = privacy_scrub_payload(PRIVACY_SCRUB_ID, "generation-post-commit-crash");
    let replay = post_privacy_scrub(&app, &interrupted.private_key, payload).await;
    assert_eq!(
        replay.status(),
        StatusCode::ACCEPTED,
        "a restarted delivery must finish the durable transport once exact absence is already true"
    );
    let replay_ack = body_json(replay).await;
    assert_eq!(replay_ack["scrubId"], PRIVACY_SCRUB_ID);
    assert_eq!(replay_ack["disposition"], "acknowledged");
    let replay_spool = SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap();
    let durable_phase = replay_spool
        .read_migration_phase(interrupted.job_uuid)
        .unwrap();
    assert_eq!(durable_phase.disposition, MigrationDisposition::Succeeded);
    assert!(
        durable_phase.terminal_at.is_some(),
        "replayed post-commit crash must settle the durable terminal phase"
    );
    assert_privacy_scrub_intent(
        &read_privacy_scrub_intent(&replay_spool, interrupted.job_uuid),
        &interrupted.owner_identity,
        PRIVACY_SCRUB_ID,
        "generation-post-commit-crash",
    );
    assert_preexisting_target_resources_exactly_absent(&state, PRIVACY_SCRUB_TARGET).await;
}

#[tokio::test]
async fn async_recovery_leaves_terminal_jobs_untouched() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let failed = uuid::Uuid::new_v4();
    let succeeded = uuid::Uuid::new_v4();

    spool
        .create_async_migration_admission(
            failed,
            "terminal_failed",
            AsyncMigrationPublicationSemantic::CreateOnly,
        )
        .unwrap();
    spool.fail_migration(failed).unwrap();
    spool
        .create_async_migration_admission(
            succeeded,
            "terminal_succeeded",
            AsyncMigrationPublicationSemantic::CreateOnly,
        )
        .unwrap();
    advance_to_activating(&spool, succeeded);
    spool.succeed_migration(succeeded, None).unwrap();
    let failed_before = spool.read_migration_phase(failed).unwrap();
    let succeeded_before = spool.read_migration_phase(succeeded).unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    assert_eq!(spool.read_migration_phase(failed).unwrap(), failed_before);
    assert_eq!(
        spool.read_migration_phase(succeeded).unwrap(),
        succeeded_before
    );
}

#[tokio::test]
async fn async_recovery_settles_safe_nonterminal_jobs_failed() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let jobs = [
        admitted_async_job(&spool, "submitted_only", None),
        admitted_async_job(&spool, "exporting_only", Some(MigrationPhase::Exporting)),
        admitted_async_job(&spool, "preparing_only", Some(MigrationPhase::Preparing)),
        admitted_async_job(&spool, "staging_only", Some(MigrationPhase::Staging)),
        admitted_async_job(
            &spool,
            "activating_without_tx",
            Some(MigrationPhase::Activating),
        ),
    ];

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    for job_uuid in jobs {
        let phase = assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Failed);
        assert_eq!(phase.disposition, MigrationDisposition::Failed);
        assert!(
            phase.terminal_at.is_some(),
            "recovery must persist a terminal failed phase for {job_uuid}"
        );
    }
}

#[tokio::test]
async fn async_recovery_preserves_preexisting_target_before_publication_prepare() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_preexisting_target_resources(&state, TARGET_INDEX).await;
    let before = directory_snapshot(&state.manager.base_path.join(TARGET_INDEX));
    let spool = spool_for_state(&state);
    let job_uuid = admitted_async_job(&spool, TARGET_INDEX, Some(MigrationPhase::Preparing));

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Failed);
    assert_eq!(
        directory_snapshot(&state.manager.base_path.join(TARGET_INDEX)),
        before,
        "a target that predates publication preparation must survive byte-for-byte"
    );
    assert_preexisting_target_resources(&state, TARGET_INDEX).await;
}

#[tokio::test]
async fn async_recovery_settles_cancel_requested_without_publication_cancelled() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = admitted_async_job(&spool, "cancel_without_tx", Some(MigrationPhase::Preparing));
    spool.request_migration_cancel(job_uuid).unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Cancelled);
    assert!(!state.manager.base_path.join("cancel_without_tx").exists());
}

#[tokio::test]
async fn async_recovery_aborts_unjournaled_cancelled_publication_and_preserves_preexisting_target()
{
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_preexisting_target_resources(&state, TARGET_INDEX).await;
    let before = directory_snapshot(&state.manager.base_path.join(TARGET_INDEX));
    let (job_uuid, transaction_namespace) =
        create_unjournaled_async_publication(&state, TARGET_INDEX).await;
    let spool = spool_for_state(&state);
    spool.request_migration_cancel(job_uuid).unwrap();

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Cancelled);
    assert!(
        !transaction_namespace.exists(),
        "cancel recovery must remove only the unjournaled publication transaction"
    );
    assert_eq!(
        directory_snapshot(&state.manager.base_path.join(TARGET_INDEX)),
        before,
        "cancel recovery must preserve a pre-existing destination byte-for-byte"
    );
    assert_preexisting_target_resources(&state, TARGET_INDEX).await;
}

#[tokio::test]
async fn async_recovery_fails_uncommitted_replacement_without_deleting_existing_target() {
    assert_uncommitted_replacement_recovery(
        false,
        MigrationDisposition::Failed,
        "replacement recovery must abort only the matching uncommitted staging transaction",
        "replacement recovery must not classify the committed target as disposable create-owned state",
    )
    .await;
}

#[tokio::test]
async fn async_recovery_cancels_uncommitted_replacement_without_deleting_existing_target() {
    assert_uncommitted_replacement_recovery(
        true,
        MigrationDisposition::Cancelled,
        "replacement cancel recovery must abort only the matching uncommitted staging transaction",
        "replacement cancel recovery must preserve the committed destination byte-for-byte",
    )
    .await;
}

#[tokio::test]
async fn async_recovery_settles_committed_replacement_failed_without_doubled_union() {
    assert_committed_replacement_recovery(
        false,
        MigrationDisposition::Failed,
        "existing replacement recovery contract settles committed, non-cancelled jobs as Failed",
        "committed replacement recovery must not rewrite the committed target",
    )
    .await;
}

#[tokio::test]
async fn async_recovery_treats_cancel_requested_committed_publication_as_succeeded() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = create_committed_async_job(&state, "cancel_committed_primary", Vec::new()).await;
    spool.request_migration_cancel(job_uuid).unwrap();
    let before = directory_snapshot(&state.manager.base_path.join("cancel_committed_primary"));

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    let phase = assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Succeeded);
    assert_eq!(phase.import_outcome, Some(recovery_import_outcome()));
    assert_eq!(
        directory_snapshot(&state.manager.base_path.join("cancel_committed_primary")),
        before,
        "post-commit cancel recovery must preserve the committed target"
    );
    assert_eq!(
        query_hit_count(&state, "cancel_committed_primary", "Recovery document").await,
        1
    );
}

#[tokio::test]
async fn async_recovery_treats_cancel_requested_committed_replacement_as_succeeded() {
    assert_committed_replacement_recovery(
        true,
        MigrationDisposition::Succeeded,
        "committed publication evidence must win over a late replacement cancel request",
        "post-commit replacement cancel recovery must preserve the committed target",
    )
    .await;
}

#[tokio::test]
async fn async_recovery_removes_committed_job_owned_primary_and_replica_sidecars() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let spool = spool_for_state(&state);
    let job_uuid = create_committed_async_job(
        &state,
        "recovery_primary",
        vec![
            "virtual(recovery_replica_sidecar)".to_string(),
            "virtual(recovery_replica_empty)".to_string(),
        ],
    )
    .await;
    write_replica_sidecar(&state, "recovery_replica_sidecar", "recovery_primary");
    std::fs::create_dir(state.manager.base_path.join("recovery_replica_empty")).unwrap();

    let reports = repair_publications(&state);
    assert!(reports.iter().any(|report| {
        report.target.as_str() == "recovery_primary"
            && report.disposition == PublicationTargetDisposition::Loadable
    }));
    recover_jobs(&state, &reports).await;

    assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Failed);
    assert!(!state.manager.base_path.join("recovery_primary").exists());
    assert!(!state
        .manager
        .base_path
        .join("recovery_replica_sidecar")
        .exists());
    assert!(!state
        .manager
        .base_path
        .join("recovery_replica_empty")
        .exists());
}

#[tokio::test]
async fn replacement_recovery_accepts_stale_clean_report_for_old_generation() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    create_committed_target_publication(
        &state,
        "mismatch_primary",
        ASYNC_REPLACE_INITIAL_DOCUMENTS,
    )
    .await;
    let reports = repair_publications(&state);
    assert_committed_replacement_report(&reports, "mismatch_primary");
    let spool = spool_for_state(&state);
    let (job_uuid, transaction_namespace) = create_unjournaled_async_publication_with_semantic(
        &state,
        "mismatch_primary",
        AsyncMigrationPublicationSemantic::ReplaceExisting,
    )
    .await;
    let before = directory_snapshot(&state.manager.base_path.join("mismatch_primary"));

    state
        .migration_runner
        .recover_async_jobs_before_serve(&reports)
        .await
        .expect("stale clean report describes the old replacement generation");

    assert!(state.manager.base_path.join("mismatch_primary").exists());
    let phase = spool.read_migration_phase(job_uuid).unwrap();
    assert_eq!(phase.disposition, MigrationDisposition::Failed);
    assert!(phase.terminal_at.is_some());
    assert!(
        !transaction_namespace.exists(),
        "replacement recovery must delete the interrupted job-owned staging transaction"
    );
    assert_eq!(
        directory_snapshot(&state.manager.base_path.join("mismatch_primary")),
        before,
        "mismatched replacement recovery must leave the committed target unchanged"
    );
    assert_async_replacement_exact_state(
        &state,
        "mismatch_primary",
        ASYNC_REPLACE_INITIAL_DOCUMENTS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_crash_before_activation_preserves_old_index() {
    for fault in [
        PublicationFaultPoint::BeforeStagingDigest,
        PublicationFaultPoint::DuringPrepareJournalWrite,
    ] {
        let interrupted = interrupt_bulk_replace_at(fault, Some(BULK_REPLACE_OLD)).await;
        let restart_state = restart_bulk_replace_state(&interrupted.tmp);
        let reports = repair_publications(&restart_state);
        recover_jobs(&restart_state, &reports).await;

        assert_eq!(
            public_bulk_generation(&restart_state).await,
            expected_bulk_generation(BULK_REPLACE_OLD),
            "{fault:?} must preserve the old public generation after recovery"
        );
        assert_no_replacement_transaction_residue(
            &restart_state,
            BULK_REPLACE_TARGET,
            &interrupted.transaction_id,
        );
        let spool = spool_for_state(&restart_state);
        assert_terminal_phase(&spool, interrupted.job_uuid, MigrationDisposition::Failed);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_crash_after_intent_recovers_one_complete_generation() {
    for fault in [
        PublicationFaultPoint::AfterPrepareJournal,
        PublicationFaultPoint::BeforeCommitJournal,
        PublicationFaultPoint::AfterCommitJournalRename,
    ] {
        let interrupted = interrupt_bulk_replace_at(fault, None).await;
        let restart_state = restart_bulk_replace_state(&interrupted.tmp);
        let reports = repair_publications(&restart_state);
        assert_repair_report_matches_checkpoint(&reports, fault);
        recover_jobs(&restart_state, &reports).await;

        let observed = public_bulk_generation(&restart_state).await;
        assert!(
            observed == expected_bulk_generation(BULK_REPLACE_OLD)
                || observed == expected_bulk_generation(BULK_REPLACE_NEW),
            "{fault:?} recovered partial or mismatched generation: {observed:?}"
        );
        assert_ne!(
            observed.count,
            BULK_REPLACE_OLD.len() + BULK_REPLACE_NEW.len(),
            "{fault:?} must never expose an old-plus-new union"
        );
        assert_no_replacement_transaction_residue(
            &restart_state,
            BULK_REPLACE_TARGET,
            &interrupted.transaction_id,
        );
        let spool = spool_for_state(&restart_state);
        let phase =
            assert_terminal_phase(&spool, interrupted.job_uuid, MigrationDisposition::Failed);
        assert_eq!(
            phase.import_outcome, None,
            "{fault:?} failed recovery must not fabricate a successful import outcome"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_ack_implies_exact_count_after_restart() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_OLD).await;
    let job_uuid = submit_bulk_replace_import(&state, ImportTestHooks::default()).await;
    wait_for_terminal_phase(&state, job_uuid, MigrationDisposition::Succeeded).await;
    wait_for_active_count(&state, 0).await;

    assert_eq!(
        public_bulk_generation(&state).await,
        expected_bulk_generation(BULK_REPLACE_NEW),
        "observable ACK must follow exact replacement activation"
    );
    let spool = spool_for_state(&state);
    let phase = assert_terminal_phase(&spool, job_uuid, MigrationDisposition::Succeeded);
    let outcome = phase
        .import_outcome
        .expect("successful ACK must persist activated response counts");
    assert!(outcome.settings_applied);
    assert_eq!(outcome.synonyms_imported, 0);
    assert_eq!(outcome.rules_imported, 0);
    let metadata = spool.read_async_migration_metadata(job_uuid).unwrap();
    assert_eq!(
        metadata.publication_semantic,
        AsyncMigrationPublicationSemantic::ReplaceExisting
    );
    assert!(metadata.publication_transaction_id.is_some());
    assert!(metadata.expected_publication_generation.is_some());
    drop(spool);
    drop(state);

    let restart_state = restart_bulk_replace_state(&tmp);
    let reports = repair_publications(&restart_state);
    recover_jobs(&restart_state, &reports).await;

    assert_eq!(
        public_bulk_generation(&restart_state).await,
        expected_bulk_generation(BULK_REPLACE_NEW),
        "restart after ACK must reopen exactly the acknowledged replacement generation"
    );
    let restart_spool = spool_for_state(&restart_state);
    assert_terminal_phase(&restart_spool, job_uuid, MigrationDisposition::Succeeded);
}

async fn assert_uncommitted_replacement_recovery(
    cancel_requested: bool,
    expected_disposition: MigrationDisposition,
    transaction_message: &str,
    snapshot_message: &str,
) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    create_committed_target_publication(&state, TARGET_INDEX, ASYNC_REPLACE_INITIAL_DOCUMENTS)
        .await;
    let before = directory_snapshot(&state.manager.base_path.join(TARGET_INDEX));
    let (job_uuid, transaction_namespace) = create_unjournaled_async_publication_with_semantic(
        &state,
        TARGET_INDEX,
        AsyncMigrationPublicationSemantic::ReplaceExisting,
    )
    .await;
    let spool = spool_for_state(&state);
    if cancel_requested {
        spool.request_migration_cancel(job_uuid).unwrap();
    }

    let reports = repair_publications(&state);
    recover_jobs(&state, &reports).await;

    assert_terminal_phase(&spool, job_uuid, expected_disposition);
    assert!(!transaction_namespace.exists(), "{transaction_message}");
    assert_eq!(
        directory_snapshot(&state.manager.base_path.join(TARGET_INDEX)),
        before,
        "{snapshot_message}"
    );
    assert_async_replacement_exact_state(&state, TARGET_INDEX, ASYNC_REPLACE_INITIAL_DOCUMENTS)
        .await;
}

async fn assert_committed_replacement_recovery(
    cancel_requested: bool,
    expected_disposition: MigrationDisposition,
    disposition_message: &str,
    snapshot_message: &str,
) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_async_replacement_target(&state, TARGET_INDEX, ASYNC_REPLACE_INITIAL_DOCUMENTS).await;
    let spool = spool_for_state(&state);
    let job_uuid = create_committed_async_replacement_job(&state, TARGET_INDEX).await;
    if cancel_requested {
        spool.request_migration_cancel(job_uuid).unwrap();
    }
    let before = directory_snapshot(&state.manager.base_path.join(TARGET_INDEX));
    let reports = repair_publications(&state);
    assert_committed_replacement_report(&reports, TARGET_INDEX);
    recover_jobs(&state, &reports).await;

    let phase = assert_terminal_phase(&spool, job_uuid, expected_disposition);
    assert_eq!(
        phase.cancel_requested, cancel_requested,
        "{disposition_message}"
    );
    assert_eq!(
        phase.import_outcome,
        if expected_disposition == MigrationDisposition::Succeeded {
            Some(recovery_import_outcome())
        } else {
            None
        }
    );
    assert_eq!(
        directory_snapshot(&state.manager.base_path.join(TARGET_INDEX)),
        before,
        "{snapshot_message}"
    );
    assert_async_replacement_exact_state(&state, TARGET_INDEX, ASYNC_REPLACE_FINAL_DOCUMENTS).await;
}

async fn seed_async_replacement_target(
    state: &SharedAppState,
    target_index: &str,
    documents: ReplacementDocuments,
) {
    state.manager.create_tenant(target_index).unwrap();
    write_async_replacement_settings(&state.manager.base_path.join(target_index));
    state
        .manager
        .add_documents_durable(target_index, async_replacement_documents(documents))
        .await
        .unwrap();
    // Durable ack precedes merge quiescence: drain so callers snapshot a settled tree.
    state.manager.drain_all_write_queues().await.unwrap();
    state.manager.unload(&target_index.to_string()).unwrap();
}

async fn assert_async_replacement_exact_state(
    state: &SharedAppState,
    target_index: &str,
    documents: ReplacementDocuments,
) {
    let hits = sorted_exact_hits_by_object_id(
        state,
        target_index,
        10,
        "async replacement recovery target should be queryable",
        |hit| {
            (
                hit["objectID"]
                    .as_str()
                    .expect("hit should contain objectID")
                    .to_string(),
                hit["title"]
                    .as_str()
                    .expect("hit should contain title")
                    .to_string(),
                hit["category"]
                    .as_str()
                    .expect("hit should contain category")
                    .to_string(),
                hit["revision"]
                    .as_str()
                    .expect("hit should contain revision")
                    .to_string(),
            )
        },
    )
    .await;
    assert_eq!(
        hits,
        documents
            .into_iter()
            .map(|(object_id, title, category, revision)| (
                object_id.to_string(),
                title.to_string(),
                category.to_string(),
                revision.to_string(),
            ))
            .collect::<Vec<_>>()
    );
}

async fn interrupt_bulk_replace_at(
    fault: PublicationFaultPoint,
    expected_after_crash: Option<&[BulkReplaceDocument]>,
) -> InterruptedBulkReplace {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_OLD).await;
    let before_activation_state = Arc::clone(&state);
    let hooks = ImportTestHooks::default()
        .with_before_activation(move || {
            assert_eq!(
                public_bulk_generation_sync(&before_activation_state),
                expected_bulk_generation(BULK_REPLACE_OLD),
                "{fault:?} pre-activation hook must still see the old public generation"
            );
        })
        .with_replacement_publication_fault(fault);
    let job_uuid = uuid::Uuid::new_v4();
    let spool = spool_for_state(&state);
    spool
        .create_async_migration_admission(
            job_uuid,
            BULK_REPLACE_TARGET,
            AsyncMigrationPublicationSemantic::ReplaceExisting,
        )
        .unwrap();
    let staging_baseline = state
        .manager
        .capture_replacement_staging_baseline(BULK_REPLACE_TARGET)
        .await
        .unwrap();
    let import_manager = Arc::clone(&state.manager);
    let mut reader = bulk_replace_source_reader();
    let import_task = tokio::spawn(async move {
        crate::handlers::migration::import::import_from_admitted_source_with_test_hooks(
            &import_manager,
            job_uuid,
            crate::handlers::migration::import::SourceImportRequest {
                profile: crate::api_profile::ApiProfile::Full,
                expected_provider:
                    crate::handlers::migration::AsyncMigrationSourceProvider::Algolia,
                target_index: BULK_REPLACE_TARGET.to_string(),
                publication_mode:
                    crate::handlers::migration::MigrationPublicationMode::ReplaceExisting {
                        staging_baseline,
                    },
            },
            &mut reader,
            hooks,
        )
        .await
    });
    let crash = import_task
        .await
        .expect_err("simulated crash must panic before migration settlement");
    assert!(
        crash.is_panic(),
        "{fault:?} fixture must bypass normal async failure settlement"
    );

    if let Some(expected_documents) = expected_after_crash {
        assert_eq!(
            public_bulk_generation(&state).await,
            expected_bulk_generation(expected_documents),
            "{fault:?} must preserve the expected public generation before restart"
        );
    }
    let phase = spool.read_migration_phase(job_uuid).unwrap();
    assert_eq!(
        phase.disposition,
        MigrationDisposition::Running,
        "{fault:?} crash fixture must preserve a durable running replacement job"
    );
    assert!(
        phase.terminal_at.is_none(),
        "{fault:?} crash fixture must not settle the job before restart recovery"
    );
    let metadata = spool.read_async_migration_metadata(job_uuid).unwrap();
    assert_eq!(
        metadata.publication_semantic,
        AsyncMigrationPublicationSemantic::ReplaceExisting
    );
    assert!(metadata.expected_publication_generation.is_some());
    let transaction_id = metadata
        .publication_transaction_id
        .expect("publication transaction must be recorded before activation");
    drop(spool);
    drop(state);

    InterruptedBulkReplace {
        tmp,
        job_uuid,
        transaction_id,
    }
}

async fn submit_bulk_replace_import(state: &SharedAppState, hooks: ImportTestHooks) -> uuid::Uuid {
    let request = MigrateFromAlgoliaRequest {
        target_index: Some(BULK_REPLACE_TARGET.to_string()),
        source_index: BULK_REPLACE_SOURCE.to_string(),
        overwrite: true,
        ..valid_request()
    };
    state
        .migration_runner
        .submit_algolia_import_with_test_hooks(request, |_| Ok(bulk_replace_source_reader()), hooks)
        .await
        .expect("overwrite=true async replacement should be admitted")
        .0
}

async fn seed_bulk_replace_generation(state: &SharedAppState, documents: &[BulkReplaceDocument]) {
    state.manager.create_tenant(BULK_REPLACE_TARGET).unwrap();
    write_bulk_replace_settings(&state.manager.base_path.join(BULK_REPLACE_TARGET));
    state
        .manager
        .add_documents_durable(BULK_REPLACE_TARGET, bulk_replace_documents(documents))
        .await
        .unwrap();
    // Durable ack precedes merge quiescence: drain so callers snapshot a settled tree.
    state.manager.drain_all_write_queues().await.unwrap();
    state
        .manager
        .unload(&BULK_REPLACE_TARGET.to_string())
        .unwrap();
}

fn bulk_replace_source_reader() -> ScriptedSourceReader {
    hermetic_source_reader_with_settings_and_pages(
        bulk_replace_settings_json(),
        vec![bulk_replace_document_values(BULK_REPLACE_NEW)],
    )
}

fn bulk_replace_documents(documents: &[BulkReplaceDocument]) -> Vec<Document> {
    documents
        .iter()
        .map(|(object_id, title, generation, rank)| {
            Document::from_json(&json!({
                "objectID": object_id,
                "title": title,
                "generation": generation,
                "rank": rank,
            }))
            .unwrap()
        })
        .collect()
}

fn bulk_replace_document_values(documents: &[BulkReplaceDocument]) -> Vec<serde_json::Value> {
    documents
        .iter()
        .map(|(object_id, title, generation, rank)| {
            json!({
                "objectID": object_id,
                "title": title,
                "generation": generation,
                "rank": rank,
            })
        })
        .collect()
}

fn write_bulk_replace_settings(index_path: &std::path::Path) {
    let settings: IndexSettings = serde_json::from_value(bulk_replace_settings_json()).unwrap();
    settings.save(index_path.join("settings.json")).unwrap();
}

fn bulk_replace_settings_json() -> serde_json::Value {
    json!({
        "searchableAttributes": ["title"],
        "ranking": ["custom"],
        "customRanking": ["desc(rank)"],
        "attributesForFaceting": ["generation"],
    })
}

async fn public_bulk_generation(state: &SharedAppState) -> PublicBulkGeneration {
    let Json(search_response) = crate::handlers::search::search_single(
        State(Arc::clone(state)),
        BULK_REPLACE_TARGET.to_string(),
        SearchRequest {
            query: String::new(),
            hits_per_page: Some(10),
            ..Default::default()
        },
    )
    .await
    .expect("bulk replacement target should be queryable");
    let hits = search_response["hits"].as_array().unwrap();
    PublicBulkGeneration {
        count: search_response["nbHits"].as_u64().unwrap() as usize,
        rank_1_object_id: hits[0]["objectID"].as_str().unwrap().to_string(),
        generation: hits[0]["generation"].as_str().unwrap().to_string(),
    }
}

fn public_bulk_generation_sync(state: &SharedAppState) -> PublicBulkGeneration {
    let result = state
        .manager
        .search(BULK_REPLACE_TARGET, "", None, None, 10)
        .expect("bulk replacement target should be queryable");
    let first = result
        .documents
        .first()
        .expect("bulk replacement target should contain at least one hit");
    let generation = first
        .document
        .fields
        .get("generation")
        .and_then(|value| value.as_text())
        .expect("rank-1 hit should contain a text generation")
        .to_string();
    PublicBulkGeneration {
        count: result.total,
        rank_1_object_id: first.document.id.clone(),
        generation,
    }
}

fn expected_bulk_generation(documents: &[BulkReplaceDocument]) -> PublicBulkGeneration {
    let (rank_1_object_id, _, generation, _) = documents
        .iter()
        .max_by_key(|(_, _, _, rank)| *rank)
        .unwrap();
    PublicBulkGeneration {
        count: documents.len(),
        rank_1_object_id: (*rank_1_object_id).to_string(),
        generation: (*generation).to_string(),
    }
}

fn restart_bulk_replace_state(tmp: &TempDir) -> SharedAppState {
    TestStateBuilder::new(tmp).build_shared()
}

fn assert_no_replacement_transaction_residue(
    state: &SharedAppState,
    target_index: &str,
    transaction_id: &flapjack::index::manager::publication::PublicationTransactionId,
) {
    let target = PublicationTarget::new(target_index).unwrap();
    let paths = flapjack::index::manager::publication::PublicationPaths::new(
        &state.manager.base_path,
        &target,
        transaction_id,
    );
    assert!(!paths.staging.exists(), "staging residue must be removed");
    assert!(!paths.backup.exists(), "backup residue must be removed");
}

fn assert_repair_report_matches_checkpoint(
    reports: &[flapjack::index::manager::publication::PublicationRepairReport],
    fault: PublicationFaultPoint,
) {
    let report = reports
        .iter()
        .find(|report| report.target.as_str() == BULK_REPLACE_TARGET)
        .unwrap_or_else(|| panic!("{fault:?} must produce a target-scoped repair report"));
    assert_eq!(report.disposition, PublicationTargetDisposition::Loadable);
    assert!(
        matches!(
            report.action,
            PublicationScanAction::Clean | PublicationScanAction::Repaired(_)
        ),
        "{fault:?} must classify to a loadable clean or repaired target: {:?}",
        report.action
    );
    if matches!(report.phase, Some(PublicationPhase::Committed)) {
        assert!(report.transaction_id.is_some());
    }
}

fn async_replacement_documents(documents: ReplacementDocuments) -> Vec<Document> {
    documents
        .into_iter()
        .map(|(object_id, title, category, revision)| {
            Document::from_json(&json!({
                "objectID": object_id,
                "title": title,
                "category": category,
                "revision": revision,
            }))
            .unwrap()
        })
        .collect()
}

fn write_async_replacement_settings(index_path: &std::path::Path) {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".to_string()]),
        attributes_for_faceting: vec!["category".to_string()],
        ..Default::default()
    };
    settings.save(index_path.join("settings.json")).unwrap();
}

fn assert_committed_replacement_report(
    reports: &[flapjack::index::manager::publication::PublicationRepairReport],
    target_index: &str,
) {
    assert!(reports.iter().any(|report| {
        report.target.as_str() == target_index
            && report.disposition == PublicationTargetDisposition::Loadable
            && report.phase == Some(PublicationPhase::Committed)
            && report.transaction_id.is_some()
    }));
}

async fn create_committed_target_publication(
    state: &SharedAppState,
    target_index: &str,
    documents: ReplacementDocuments,
) {
    let publication = PreStagedPublication::prepare(
        &state.manager.base_path,
        PublicationTarget::new(target_index).unwrap(),
    )
    .unwrap();
    populate_staging_index_with_documents(
        &publication,
        Vec::new(),
        async_replacement_documents(documents),
    )
    .await;
    publication.activate_create_only().unwrap();
    state.manager.unload(&target_index.to_string()).unwrap();
}

async fn create_committed_async_replacement_job(
    state: &SharedAppState,
    target_index: &str,
) -> uuid::Uuid {
    let spool = spool_for_state(state);
    let job_uuid = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(
            job_uuid,
            target_index,
            AsyncMigrationPublicationSemantic::ReplaceExisting,
        )
        .unwrap();
    advance_to_preparing(&spool, job_uuid);
    let staging_baseline = state
        .manager
        .capture_replacement_staging_baseline(target_index)
        .await
        .unwrap();
    let publication = PreStagedPublication::prepare(
        &state.manager.base_path,
        PublicationTarget::new(target_index).unwrap(),
    )
    .unwrap();
    spool
        .record_async_publication_transaction_if_present(
            job_uuid,
            publication.transaction_id().clone(),
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Staging)
        .unwrap();
    populate_replacement_staging_index(&publication).await;
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Activating)
        .unwrap();
    state
        .manager
        .replace_index_contents_from_pre_staged(publication, target_index, staging_baseline)
        .await
        .unwrap();
    spool
        .record_import_outcome(job_uuid, recovery_import_outcome())
        .unwrap();
    state.manager.unload(&target_index.to_string()).unwrap();
    job_uuid
}

async fn create_committed_async_job(
    state: &SharedAppState,
    target_index: &str,
    replicas: Vec<String>,
) -> uuid::Uuid {
    let spool = spool_for_state(state);
    let job_uuid = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(
            job_uuid,
            target_index,
            AsyncMigrationPublicationSemantic::CreateOnly,
        )
        .unwrap();
    advance_to_preparing(&spool, job_uuid);
    let publication = PreStagedPublication::prepare(
        &state.manager.base_path,
        PublicationTarget::new(target_index).unwrap(),
    )
    .unwrap();
    spool
        .record_async_publication_transaction_if_present(
            job_uuid,
            publication.transaction_id().clone(),
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Staging)
        .unwrap();
    populate_staging_index(&publication, target_index, replicas).await;
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Activating)
        .unwrap();
    publication.activate_create_only().unwrap();
    spool
        .record_import_outcome(job_uuid, recovery_import_outcome())
        .unwrap();
    state.manager.unload(&target_index.to_string()).unwrap();
    job_uuid
}

fn recovery_import_outcome() -> MigrationImportOutcome {
    MigrationImportOutcome {
        settings_applied: true,
        objects_imported: 0,
        synonyms_imported: 1,
        rules_imported: 0,
        warnings: vec![MigrationImportWarning {
            code: "PersistedNoBehaviorSetting".to_string(),
            message: "Source setting is preserved for compatibility but has no Flapjack behavior."
                .to_string(),
            resource: "Settings".to_string(),
            page_index: None,
            item_index: None,
            json_path: "$.hitsPerPage".to_string(),
        }],
    }
}

async fn create_unjournaled_async_publication(
    state: &SharedAppState,
    target_index: &str,
) -> (uuid::Uuid, std::path::PathBuf) {
    create_unjournaled_async_publication_with_semantic(
        state,
        target_index,
        AsyncMigrationPublicationSemantic::CreateOnly,
    )
    .await
}

async fn create_unjournaled_async_publication_with_semantic(
    state: &SharedAppState,
    target_index: &str,
    publication_semantic: AsyncMigrationPublicationSemantic,
) -> (uuid::Uuid, std::path::PathBuf) {
    let spool = spool_for_state(state);
    let job_uuid = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(job_uuid, target_index, publication_semantic)
        .unwrap();
    advance_to_preparing(&spool, job_uuid);
    let publication = PreStagedPublication::prepare(
        &state.manager.base_path,
        PublicationTarget::new(target_index).unwrap(),
    )
    .unwrap();
    let transaction_namespace = publication.paths().staging.parent().unwrap().to_path_buf();
    spool
        .record_async_publication_transaction_if_present(
            job_uuid,
            publication.transaction_id().clone(),
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Staging)
        .unwrap();
    match publication_semantic {
        AsyncMigrationPublicationSemantic::CreateOnly => {
            populate_staging_index(&publication, target_index, Vec::new()).await;
        }
        AsyncMigrationPublicationSemantic::ReplaceExisting => {
            populate_replacement_staging_index(&publication).await;
        }
    }
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Activating)
        .unwrap();
    (job_uuid, transaction_namespace)
}

async fn populate_staging_index(
    publication: &PreStagedPublication,
    target_index: &str,
    replicas: Vec<String>,
) {
    populate_staging_index_with_documents(
        publication,
        replicas,
        vec![Document::from_json(&json!({
            "objectID": "recovery-doc",
            "title": format!("Recovery document for {target_index}"),
        }))
        .unwrap()],
    )
    .await;
}

async fn populate_replacement_staging_index(publication: &PreStagedPublication) {
    populate_staging_index_with_documents(
        publication,
        Vec::new(),
        async_replacement_documents(ASYNC_REPLACE_FINAL_DOCUMENTS),
    )
    .await;
}

async fn populate_staging_index_with_documents(
    publication: &PreStagedPublication,
    replicas: Vec<String>,
    documents: Vec<Document>,
) {
    let staging_parent = publication.paths().staging.parent().unwrap();
    let staging_tenant = publication
        .paths()
        .staging
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let manager = flapjack::IndexManager::new(staging_parent);
    manager.create_tenant(staging_tenant).unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".to_string()]),
        replicas: if replicas.is_empty() {
            None
        } else {
            Some(replicas)
        },
        ..Default::default()
    };
    settings
        .save(publication.paths().staging.join("settings.json"))
        .unwrap();
    manager
        .add_documents_durable(staging_tenant, documents)
        .await
        .unwrap();
    manager.drain_all_write_queues().await.unwrap();
    manager.unload(&staging_tenant.to_string()).unwrap();
    manager
        .scrub_transient_runtime_artifacts(staging_tenant)
        .unwrap();
}

fn write_replica_sidecar(state: &SharedAppState, replica_name: &str, primary_name: &str) {
    let replica_dir = state.manager.base_path.join(replica_name);
    std::fs::create_dir(&replica_dir).unwrap();
    let settings = IndexSettings {
        primary: Some(primary_name.to_string()),
        ..Default::default()
    };
    settings.save(replica_dir.join("settings.json")).unwrap();
}

fn admitted_async_job(
    spool: &SpoolStore,
    target_index: &str,
    phase: Option<MigrationPhase>,
) -> uuid::Uuid {
    let job_uuid = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(
            job_uuid,
            target_index,
            AsyncMigrationPublicationSemantic::CreateOnly,
        )
        .unwrap();
    match phase {
        Some(MigrationPhase::Exporting) => {
            spool
                .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
                .unwrap();
        }
        Some(MigrationPhase::Preparing) => advance_to_preparing(spool, job_uuid),
        Some(MigrationPhase::Staging) => {
            advance_to_preparing(spool, job_uuid);
            spool
                .transition_migration_phase(job_uuid, MigrationPhase::Staging)
                .unwrap();
        }
        Some(MigrationPhase::Activating) => advance_to_activating(spool, job_uuid),
        Some(MigrationPhase::Submitted) | None => {}
    }
    job_uuid
}

fn advance_to_preparing(spool: &SpoolStore, job_uuid: uuid::Uuid) {
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Preparing)
        .unwrap();
}

fn advance_to_activating(spool: &SpoolStore, job_uuid: uuid::Uuid) {
    advance_to_preparing(spool, job_uuid);
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Staging)
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Activating)
        .unwrap();
}

fn spool_for_state(state: &Arc<crate::handlers::AppState>) -> SpoolStore {
    SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_facts_main_bulk_import() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_NEW).await;
    let baseline = state
        .manager
        .capture_replacement_staging_baseline(BULK_REPLACE_TARGET)
        .await
        .unwrap();
    let spool = spool_for_state(&state);
    let job = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(
            job,
            BULK_REPLACE_TARGET,
            AsyncMigrationPublicationSemantic::ReplaceExisting,
        )
        .unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let hooks = ImportTestHooks::default().with_before_document_batch_write(move |_| {
        entered_tx.send(()).unwrap();
        release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        Ok(())
    });
    let manager = state.manager.clone();
    let import = tokio::spawn(async move {
        let mut reader = bulk_replace_source_reader();
        crate::handlers::migration::import::import_from_admitted_source_with_test_hooks(
            &manager,
            job,
            crate::handlers::migration::import::SourceImportRequest {
                profile: crate::api_profile::ApiProfile::Full,
                expected_provider:
                    crate::handlers::migration::AsyncMigrationSourceProvider::Algolia,
                target_index: BULK_REPLACE_TARGET.into(),
                publication_mode:
                    crate::handlers::migration::MigrationPublicationMode::ReplaceExisting {
                        staging_baseline: baseline,
                    },
            },
            &mut reader,
            hooks,
        )
        .await
    });
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    let written = state.manager.add_documents_durable(BULK_REPLACE_TARGET,vec![Document::from_json(&json!({"objectID":"new-rank-1","title":"customer version","generation":"customer","rank":1000})).unwrap()]).await.unwrap();
    let deleted = state
        .manager
        .delete_documents_durable(BULK_REPLACE_TARGET, vec!["new-rank-2".into()])
        .await
        .unwrap();
    for task in [written, deleted] {
        assert_eq!(
            state
                .manager
                .get_task(&task.numeric_id.to_string())
                .unwrap()
                .status,
            flapjack::types::TaskStatus::Succeeded
        );
    }
    tokio::time::sleep(Duration::from_millis(3)).await;
    release_tx.send(()).unwrap();
    let _response = import.await.unwrap().unwrap();
    let written = state
        .manager
        .get_document(BULK_REPLACE_TARGET, "new-rank-1")
        .unwrap()
        .unwrap();
    let deleted = state
        .manager
        .get_document(BULK_REPLACE_TARGET, "new-rank-2")
        .unwrap();
    eprintln!("OVERLAY_FACTS bulk_import same_id={written:?} delete={deleted:?}");
    state.manager.graceful_shutdown().await;
    assert_eq!(
        written.fields["title"],
        flapjack::types::FieldValue::Text("customer version".into())
    );
    assert!(deleted.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_model_bulk_import() {
    use flapjack::index::manager::replacement_overlay_test_support::{exercise, staged};
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_NEW).await;
    let baseline = state
        .manager
        .capture_replacement_staging_baseline(BULK_REPLACE_TARGET)
        .await
        .unwrap();
    let spool = spool_for_state(&state);
    let job = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(
            job,
            BULK_REPLACE_TARGET,
            AsyncMigrationPublicationSemantic::ReplaceExisting,
        )
        .unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(2);
    let entered_rx = Arc::new(std::sync::Mutex::new(entered_rx));
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(2);
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let (entered, release) = (entered_tx.clone(), release_rx.clone());
    let hooks = ImportTestHooks::default()
        .with_before_document_batch_write(move |_| {
            entered.send("baseline").unwrap();
            release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            Ok(())
        })
        .with_before_activation(move || {
            entered_tx.send("staging").unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        });
    let manager = state.manager.clone();
    let publishing = tokio::spawn(async move {
        let mut reader = bulk_replace_source_reader();
        crate::handlers::migration::import::import_from_admitted_source_with_test_hooks(
            &manager,
            job,
            crate::handlers::migration::import::SourceImportRequest {
                profile: crate::api_profile::ApiProfile::Full,
                expected_provider:
                    crate::handlers::migration::AsyncMigrationSourceProvider::Algolia,
                target_index: BULK_REPLACE_TARGET.into(),
                publication_mode:
                    crate::handlers::migration::MigrationPublicationMode::ReplaceExisting {
                        staging_baseline: baseline,
                    },
            },
            &mut reader,
            hooks,
        )
        .await
    });
    let rx = entered_rx.clone();
    assert_eq!(
        tokio::task::spawn_blocking(move || rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap())
        .await
        .unwrap(),
        "baseline"
    );
    let pre = exercise(
        state.manager.clone(),
        BULK_REPLACE_TARGET,
        &["new-rank-1", "k2", "k3", "k4"],
        0x5eed20261208,
    )
    .await;
    release_tx.send(()).unwrap();
    assert_eq!(
        tokio::task::spawn_blocking(move || entered_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap())
        .await
        .unwrap(),
        "staging"
    );
    let post = exercise(
        state.manager.clone(),
        BULK_REPLACE_TARGET,
        &["k4", "k5", "k6", "k7"],
        0x5eed20261209,
    )
    .await;
    release_tx.send(()).unwrap();
    let _reply = publishing.await.unwrap().unwrap();
    let expected =
        post.overlay(pre.overlay(staged(bulk_replace_document_values(BULK_REPLACE_NEW))));
    pre.assert_generation(&state.manager, BULK_REPLACE_TARGET, &expected);
    post.assert_generation(&state.manager, BULK_REPLACE_TARGET, &expected);
    pre.assert_tasks(&tmp.path().join(BULK_REPLACE_TARGET));
    post.assert_tasks(&tmp.path().join(BULK_REPLACE_TARGET));
    state.manager.graceful_shutdown().await;
    state.manager.unload(&BULK_REPLACE_TARGET.into()).unwrap();
    let restarted = flapjack::IndexManager::new(tmp.path());
    restarted.repair_publications_before_serve().unwrap();
    pre.assert_generation(&restarted, BULK_REPLACE_TARGET, &expected);
    post.assert_generation(&restarted, BULK_REPLACE_TARGET, &expected);
    pre.assert_tasks(&tmp.path().join(BULK_REPLACE_TARGET));
    post.assert_tasks(&tmp.path().join(BULK_REPLACE_TARGET));
    restarted.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_trimmed_import_reports_failure_and_removes_staging() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_OLD).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let hooks = ImportTestHooks::default().with_before_document_batch_write(move |_| {
        entered_tx.send(()).unwrap();
        release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        Ok(())
    });
    let request = MigrateFromAlgoliaRequest {
        target_index: Some(BULK_REPLACE_TARGET.into()),
        source_index: BULK_REPLACE_SOURCE.into(),
        overwrite: true,
        ..valid_request()
    };
    let (job, _) = state
        .migration_runner
        .submit_algolia_import_with_test_hooks_for_owner(
            request,
            Some("overlay-owner".into()),
            |_| Ok(bulk_replace_source_reader()),
            hooks,
        )
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(30)).unwrap())
        .await
        .unwrap();
    state
        .manager
        .add_documents_durable(
            BULK_REPLACE_TARGET,
            vec![
                Document::from_json(&json!({"objectID":"during","marker":"acknowledged"})).unwrap(),
            ],
        )
        .await
        .unwrap();
    flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
        &state.manager,
        BULK_REPLACE_TARGET,
    );
    release_tx.send(()).unwrap();
    wait_for_terminal_phase(&state, job, MigrationDisposition::Failed).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        state.migration_runner.drain_active_imports(),
    )
    .await
    .unwrap();
    let Json(status) = crate::handlers::migration::get_source_migration_status(
        state.clone(),
        "overlay-owner".into(),
        job.to_string(),
        Some(AsyncMigrationSourceProvider::Algolia),
    )
    .await
    .unwrap();
    let customer = serde_json::to_value(status).unwrap();
    let namespace = tmp.path().join(".publication").join(BULK_REPLACE_TARGET);
    let stage_left = std::fs::read_dir(namespace)
        .unwrap()
        .any(|entry| entry.unwrap().path().is_dir());
    assert_eq!(
        state
            .manager
            .get_document(BULK_REPLACE_TARGET, "old-rank-1")
            .unwrap()
            .unwrap()
            .fields["title"],
        flapjack::FieldValue::Text("old bulk generation".into())
    );
    assert_eq!(
        state
            .manager
            .get_document(BULK_REPLACE_TARGET, "during")
            .unwrap()
            .unwrap()
            .fields["marker"],
        flapjack::FieldValue::Text("acknowledged".into())
    );
    state
        .manager
        .add_documents_durable(
            BULK_REPLACE_TARGET,
            vec![
                Document::from_json(&json!({"objectID":"after-refusal","marker":"writable"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    eprintln!("TRIMMED_IMPORT customer={customer} stage_left={stage_left}");
    state.manager.graceful_shutdown().await;
    assert_eq!(customer["disposition"], "failed");
    assert!(
        customer.to_string().contains("operation-log history")
            && customer.to_string().contains("FLAPJACK_OPLOG_RETENTION") && customer.to_string().contains("The destination received more changes during the build than the engine keeps; retry when writes are quieter"),
        "{customer}"
    );
    assert!(
        !stage_left,
        "failed import stranded its recorded private staging"
    );
}

async fn assert_unbound_interrupted_replacement_settles_failed(resume: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_OLD).await;
    let job = uuid::Uuid::new_v4();
    let spool = spool_for_state(&state);
    spool
        .create_async_migration_admission_for_owner(
            job,
            BULK_REPLACE_TARGET,
            Some("overlay-owner"),
            AsyncMigrationPublicationSemantic::ReplaceExisting,
        )
        .unwrap();
    spool
        .transition_migration_phase(job, MigrationPhase::Exporting)
        .unwrap();
    let digest = hex::encode(Sha256::digest(b"unbound-interrupted-overlay"));
    let view = spool
        .create_export(
            job,
            &digest,
            ResourceDenominators {
                settings: 1,
                documents: 2,
                rules: 0,
                synonyms: 0,
                config: 0,
            },
        )
        .unwrap();
    spool.interrupt_export(job, &digest).unwrap();
    assert_eq!(
        spool
            .checkpoint(&view.checkpoint_handle, &digest)
            .unwrap()
            .state,
        "Interrupted"
    );
    let called = Arc::new(AtomicUsize::new(0));
    if resume {
        let calls = called.clone();
        let request = MigrateFromAlgoliaRequest {
            target_index: Some(BULK_REPLACE_TARGET.into()),
            source_index: BULK_REPLACE_SOURCE.into(),
            overwrite: true,
            ..valid_request()
        };
        let error = state
            .migration_runner
            .resume_algolia_import(job, view.checkpoint_handle, request, move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(bulk_replace_source_reader())
            })
            .await
            .expect_err("unbound resume must fail before contacting the source");
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert_eq!(error.1 .0["code"], "replacement_baseline_unavailable");
    } else {
        let reports = repair_publications(&state);
        recover_jobs(&state, &reports).await;
    }
    let phase = spool.read_migration_phase(job).unwrap();
    let Json(status) = crate::handlers::migration::get_source_migration_status(
        state.clone(),
        "overlay-owner".into(),
        job.to_string(),
        Some(AsyncMigrationSourceProvider::Algolia),
    )
    .await
    .unwrap();
    let customer = serde_json::to_value(status).unwrap();
    let resume_handle = spool.resumable_export_handle(job).unwrap();
    state.manager.graceful_shutdown().await;
    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert_eq!(
        phase.disposition,
        MigrationDisposition::Failed,
        "resume={resume}: {customer}"
    );
    assert!(phase.terminal_at.is_some());
    assert_eq!(customer["disposition"], "failed");
    assert_eq!(customer["resumable"], false, "{customer}");
    assert_eq!(
        customer["errors"][0]["code"], "replacement_baseline_unavailable",
        "{customer}"
    );
    assert!(
        customer["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Start a new replacement"),
        "{customer}"
    );
    assert!(
        resume_handle.is_none(),
        "failed replacement must not advertise a resume handle"
    );
    assert!(spool
        .read_async_migration_metadata(job)
        .unwrap()
        .publication_transaction_id
        .is_none());
}

#[tokio::test]
async fn replacement_overlay_interrupted_unbound_resume_becomes_terminal_failed() {
    assert_unbound_interrupted_replacement_settles_failed(true).await;
}

#[tokio::test]
async fn replacement_overlay_interrupted_unbound_restart_becomes_terminal_failed() {
    assert_unbound_interrupted_replacement_settles_failed(false).await;
}

async fn assert_interrupted_replacement_resumes_original_cut(restart: bool) {
    let tmp = TempDir::new().unwrap();
    let mut state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.create_tenant(TARGET_INDEX).unwrap();
    state
        .manager
        .add_documents_durable(
            TARGET_INDEX,
            vec![
                Document::from_json(&json!({"objectID":"old-only","title":"pre-cut body"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let cut =
        flapjack::index::oplog::read_committed_seq(&state.manager.base_path.join(TARGET_INDEX));
    let counters = Arc::new(ResumeContractCounters::new());
    let initial_counters = counters.clone();
    let request = MigrateFromAlgoliaRequest {
        overwrite: true,
        ..valid_request()
    };
    let (job, _) = state
        .migration_runner
        .submit_algolia_import(request, move |_| {
            Ok(interrupted_resume_source_reader_with_counters(
                initial_counters,
            ))
        })
        .await
        .unwrap();
    wait_for_resume_interruption(&state, job).await;
    let spool = spool_for_state(&state);
    let (_, handle) = spool.handles(job).unwrap();
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(spool.async_migration_metadata_path(job)).unwrap())
            .unwrap();
    let task = state.manager.add_documents_durable(TARGET_INDEX, vec![
        Document::from_json(&json!({"objectID":"resume-object-001","title":"acknowledged destination body","postCut":true})).unwrap(),
        Document::from_json(&json!({"objectID":"during","title":"post-cut new ID"})).unwrap(),
    ]).await.unwrap();
    if restart {
        state.manager.graceful_shutdown().await;
        drop(state);
        state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
        let reports = repair_publications(&state);
        recover_jobs(&state, &reports).await;
    }
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    release.notify_one();
    let response = state
        .migration_runner
        .resume_algolia_import(
            job,
            handle,
            MigrateFromAlgoliaRequest {
                overwrite: true,
                ..valid_request()
            },
            move |_| Ok(ResumedResumeSourceReader::new(counters, started, release)),
        )
        .await;
    eprintln!("INTERRUPTED_REPLACEMENT restart={restart} persisted={metadata} resume={response:?}");
    if let Err(error) = response {
        state.manager.graceful_shutdown().await;
        panic!("bound replacement must resume its original cut: {error:?}");
    }
    wait_for_terminal_phase(&state, job, MigrationDisposition::Succeeded).await;
    wait_for_active_count(&state, 0).await;
    assert_eq!(
        metadata["replacement_baseline"]["cut"], cut,
        "the original cut must be durable, not captured on resume"
    );
    assert_eq!(state.manager.tenant_doc_count(TARGET_INDEX), Some(7));
    assert!(state
        .manager
        .get_document(TARGET_INDEX, "old-only")
        .unwrap()
        .is_none());
    assert!(state
        .manager
        .get_document(TARGET_INDEX, "during")
        .unwrap()
        .is_some());
    assert_eq!(
        state
            .manager
            .get_document(TARGET_INDEX, "resume-object-001")
            .unwrap()
            .unwrap()
            .to_json()["postCut"],
        true
    );
    let Json(public_task) = crate::handlers::tasks::get_task_for_index(
        axum::extract::State(state.clone()),
        axum::extract::Path((TARGET_INDEX.to_string(), task.numeric_id.to_string())),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "public task read failed: {}",
            error.into_response().status()
        )
    });
    assert_eq!(
        serde_json::to_value(public_task).unwrap()["status"],
        "published"
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_interrupted_export_resumes_original_baseline() {
    assert_interrupted_replacement_resumes_original_cut(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_interrupted_export_restart_resumes_original_baseline() {
    assert_interrupted_replacement_resumes_original_cut(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_overwrite_import_into_missing_target_creates_it() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    let request = MigrateFromAlgoliaRequest {
        target_index: Some(BULK_REPLACE_TARGET.into()),
        source_index: BULK_REPLACE_SOURCE.into(),
        overwrite: true,
        ..valid_request()
    };
    let (job, _) = state
        .migration_runner
        .submit_algolia_import(request, |_| Ok(bulk_replace_source_reader()))
        .await
        .unwrap();
    state.migration_runner.drain_active_imports().await;
    let phase = spool_for_state(&state).read_migration_phase(job).unwrap();
    state.manager.graceful_shutdown().await;
    assert_eq!(
        phase.disposition,
        MigrationDisposition::Succeeded,
        "{phase:?}"
    );
    assert_eq!(phase.import_outcome.unwrap().objects_imported, 3);
}

#[tokio::test]
async fn replacement_overlay_import_capture_preserves_typed_refusal() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    seed_bulk_replace_generation(&state, BULK_REPLACE_OLD).await;
    // The generation fixture stages raw Tantivy content; establish a real
    // acknowledged canonical cut before exercising its retention boundary.
    state
        .manager
        .add_documents_durable(
            BULK_REPLACE_TARGET,
            vec![
                flapjack::Document::from_json(&serde_json::json!({"objectID":"native-cut"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
        &state.manager,
        BULK_REPLACE_TARGET,
    );
    let error = crate::handlers::migration::admit_source_migration_target(
        &state.manager,
        None,
        BULK_REPLACE_TARGET,
        true,
    )
    .await
    .err()
    .expect("trimmed cut must refuse admission");
    state.manager.graceful_shutdown().await;
    assert_eq!(error.0, StatusCode::BAD_REQUEST);
    assert_eq!(error.1 .0["code"], "replacement_history_unavailable");
    assert!(error.1 .0["message"]
        .as_str()
        .unwrap()
        .contains("original cut row"));
}

fn overlay_import_router(state: SharedAppState) -> axum::Router {
    let permit = state.global_mutation_fence.try_admit_mutation().unwrap();
    axum::Router::new()
        .route(
            "/1/migrations/algolia",
            axum::routing::post(super::super::submit_algolia_migration_http),
        )
        .route(
            "/1/migrations/algolia/:job",
            axum::routing::get(super::super::get_algolia_migration_status_http),
        )
        .with_state(state)
        .layer(Extension(permit))
        .layer(Extension(crate::api_profile::ApiProfile::Full))
        .layer(Extension(AuthenticatedAppId("overlay-owner".into())))
        .layer(Extension(TestMigrationSourceReaderFactory::new(|_| {
            Ok(Box::new(bulk_replace_source_reader()))
        })))
}
async fn submit_overlay_import(app: &axum::Router, target: &str) -> uuid::Uuid {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/migrations/algolia")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(
                        &json!({"appId":valid_request().app_id,"apiKey":valid_request().api_key,
                "sourceIndex":BULK_REPLACE_SOURCE,"targetIndex":target,"overwrite":true}),
                    )
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let receipt: serde_json::Value = body_json(response).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    uuid::Uuid::parse_str(receipt["jobId"].as_str().unwrap()).unwrap()
}
fn assert_overlay_import_status(status: &serde_json::Value, busy: bool) {
    if busy {
        assert_eq!(
            status["errors"][0]["code"], "replacement_catch_up_busy",
            "{status}"
        );
        assert_eq!(status["resumable"], false, "{status}");
        assert!(
            status["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("Retry"),
            "{status}"
        );
    } else {
        assert_eq!(status["disposition"], "succeeded", "{status}");
    }
}

async fn assert_http_model_import(busy: bool, in_process: bool) {
    use crate::handlers::replacement_overlay_facts_tests::ContinuousOverlayModel;
    let target = if busy {
        "http-import-busy"
    } else {
        "http-import-overlay"
    };
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.create_tenant(target).unwrap();
    state
        .manager
        .add_documents_durable(
            target,
            vec![Document::from_json(&json!({"objectID":"old","marker":"old"})).unwrap()],
        )
        .await
        .unwrap();
    let app =
        crate::test_helpers::build_test_router_for_state(state.clone(), &root, None, root.path());
    let model = ContinuousOverlayModel::start(
        app,
        target,
        &["new-rank-1", "new-rank-2", "new-rank-3", "http-model-3"],
    )
    .await;
    let model = if busy { model.refuse_at_cap() } else { model };
    let hook = model.observe_phases(&state.manager).await;
    let imports = overlay_import_router(state.clone());
    let job = submit_overlay_import(&imports, target).await;
    wait_for_terminal_phase(
        &state,
        job,
        if busy {
            MigrationDisposition::Failed
        } else {
            MigrationDisposition::Succeeded
        },
    )
    .await;
    wait_for_active_count(&state, 0).await;
    let metadata = spool_for_state(&state)
        .read_async_migration_metadata(job)
        .unwrap();
    assert!(
        metadata.replacement_baseline.is_some(),
        "the HTTP import must persist its captured proof"
    );
    let (_, status) = crate::handlers::replacement_overlay_facts_tests::call(
        &imports,
        "GET",
        &format!("/1/migrations/algolia/{job}"),
        json!(null),
    )
    .await;
    assert_overlay_import_status(&status, busy);
    drop(hook);
    if in_process {
        model
            .finish_with_follow_up(
                &state.manager,
                if busy {
                    vec![json!({"objectID":"old","marker":"old"})]
                } else {
                    bulk_replace_document_values(BULK_REPLACE_NEW)
                },
                &root,
                || async {
                    if !busy {
                        return None;
                    }

                    let retry = submit_overlay_import(&imports, target).await;
                    assert_ne!(
                        retry, job,
                        "an import refusal is not resumable; retry is a fresh upload"
                    );
                    wait_for_terminal_phase(&state, retry, MigrationDisposition::Succeeded).await;
                    wait_for_active_count(&state, 0).await;
                    assert_eq!(state.manager.tenant_durable_doc_count(target).unwrap(), 3);

                    Some(bulk_replace_document_values(BULK_REPLACE_NEW))
                },
            )
            .await;
    } else {
        model
            .finish(
                &state.manager,
                if busy {
                    vec![json!({"objectID":"old","marker":"old"})]
                } else {
                    bulk_replace_document_values(BULK_REPLACE_NEW)
                },
                &root,
            )
            .await;
    }
    if busy && !in_process {
        let fresh = TestStateBuilder::new(&root).build_shared();
        let retry = submit_overlay_import(&overlay_import_router(fresh.clone()), target).await;
        assert_ne!(
            retry, job,
            "an import refusal is not resumable; retry is a fresh upload"
        );
        wait_for_terminal_phase(&fresh, retry, MigrationDisposition::Succeeded).await;
        wait_for_active_count(&fresh, 0).await;
        assert_eq!(fresh.manager.tenant_durable_doc_count(target).unwrap(), 3);
        fresh.manager.graceful_shutdown().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_import_busy_retry_in_same_process() {
    assert_http_model_import(true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_http_model_import_uses_its_persisted_admission() {
    assert_http_model_import(false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_import_busy_status_then_fresh_upload_succeeds() {
    assert_http_model_import(true, false).await;
}

fn assert_invalid_bound_resume_status(
    status: &serde_json::Value,
    code: &str,
    restart: bool,
    trimmed: bool,
) {
    assert_eq!(
        status["disposition"], "failed",
        "restart={restart} trimmed={trimmed}: {status}"
    );
    assert_eq!(status["resumable"], false, "{status}");
    assert_eq!(status["errors"][0]["code"], code, "{status}");
    assert!(status["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains(if trimmed {
            "retry when writes are quieter"
        } else {
            "Start a new replacement"
        }));
}

async fn assert_bound_interrupted_replacement_refuses_invalid_cut(restart: bool, trimmed: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let root = TempDir::new().unwrap();
    let mut state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.create_tenant(TARGET_INDEX).unwrap();
    state
        .manager
        .add_documents_durable(
            TARGET_INDEX,
            vec![Document::from_json(&json!({"objectID":"old-only","mark":"kept"})).unwrap()],
        )
        .await
        .unwrap();
    let counters = Arc::new(ResumeContractCounters::new());
    let (job, _) = state
        .migration_runner
        .submit_algolia_import_for_owner(
            MigrateFromAlgoliaRequest {
                overwrite: true,
                ..valid_request()
            },
            Some("overlay-owner".into()),
            move |_| Ok(interrupted_resume_source_reader_with_counters(counters)),
        )
        .await
        .unwrap();
    wait_for_resume_interruption(&state, job).await;
    let spool = spool_for_state(&state);
    assert!(spool
        .read_async_migration_metadata(job)
        .unwrap()
        .replacement_baseline
        .is_some());
    let (_, handle) = spool.handles(job).unwrap();
    if trimmed {
        state
            .manager
            .add_documents_durable(
                TARGET_INDEX,
                vec![
                    Document::from_json(&json!({"objectID":"after-cut","mark":"acknowledged"}))
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
            &state.manager,
            TARGET_INDEX,
        );
    } else {
        state
            .manager
            .delete_tenant(&TARGET_INDEX.to_owned())
            .await
            .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let code = if trimmed {
        "replacement_history_unavailable"
    } else {
        "replacement_destination_changed"
    };
    if restart {
        state.manager.graceful_shutdown().await;
        drop(state);
        state = TestStateBuilder::new(&root).with_analytics().build_shared();
        let reports = repair_publications(&state);
        recover_jobs(&state, &reports).await;
    } else {
        let source_calls = calls.clone();
        let error = state
            .migration_runner
            .resume_algolia_import(
                job,
                handle,
                MigrateFromAlgoliaRequest {
                    overwrite: true,
                    ..valid_request()
                },
                move |_| {
                    source_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(bulk_replace_source_reader())
                },
            )
            .await
            .expect_err("a bound but invalid cut must refuse before source access");
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert_eq!(error.1 .0["code"], code);
    }
    let Json(status) = crate::handlers::migration::get_source_migration_status(
        state.clone(),
        "overlay-owner".into(),
        job.to_string(),
        Some(AsyncMigrationSourceProvider::Algolia),
    )
    .await
    .unwrap();
    let status = serde_json::to_value(status).unwrap();
    assert_invalid_bound_resume_status(&status, code, restart, trimmed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(spool.resumable_export_handle(job).unwrap().is_none());
    assert!(spool
        .read_async_migration_metadata(job)
        .unwrap()
        .publication_transaction_id
        .is_none());
    if trimmed {
        assert_eq!(
            state
                .manager
                .tenant_durable_doc_count(TARGET_INDEX)
                .unwrap(),
            2
        );
        assert_eq!(
            state
                .manager
                .get_document(TARGET_INDEX, "after-cut")
                .unwrap()
                .unwrap()
                .to_json()["mark"],
            "acknowledged"
        );
    } else {
        assert!(!root.path().join(TARGET_INDEX).exists());
    }
    state.manager.graceful_shutdown().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_bound_interruption_invalid_cut_refuses_on_resume_and_restart() {
    for restart in [false, true] {
        for trimmed in [false, true] {
            assert_bound_interrupted_replacement_refuses_invalid_cut(restart, trimmed).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_missing_import_target_created_during_export_refuses_and_keeps_writes()
{
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let (entered, receive) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = std::sync::Mutex::new(released);
    let hooks = ImportTestHooks::default().with_before_document_batch_write(move |_| {
        entered.send(()).unwrap();
        released
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        Ok(())
    });
    let (job, _) = state
        .migration_runner
        .submit_algolia_import_with_test_hooks_for_owner(
            MigrateFromAlgoliaRequest {
                target_index: Some(BULK_REPLACE_TARGET.into()),
                source_index: BULK_REPLACE_SOURCE.into(),
                overwrite: true,
                ..valid_request()
            },
            Some("overlay-owner".into()),
            |_| Ok(bulk_replace_source_reader()),
            hooks,
        )
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || receive.recv_timeout(Duration::from_secs(15)).unwrap())
        .await
        .unwrap();
    state.manager.create_tenant(BULK_REPLACE_TARGET).unwrap();
    state
        .manager
        .add_documents_durable(
            BULK_REPLACE_TARGET,
            vec![
                Document::from_json(&json!({"objectID":"customer","mark":"acknowledged"})).unwrap(),
            ],
        )
        .await
        .unwrap();
    release.send(()).unwrap();
    wait_for_terminal_phase(&state, job, MigrationDisposition::Failed).await;
    wait_for_active_count(&state, 0).await;
    let Json(status) = crate::handlers::migration::get_source_migration_status(
        state.clone(),
        "overlay-owner".into(),
        job.to_string(),
        Some(AsyncMigrationSourceProvider::Algolia),
    )
    .await
    .unwrap();
    let status = serde_json::to_value(status).unwrap();
    assert_eq!(
        status["errors"][0]["code"], "replacement_destination_created",
        "{status}"
    );
    assert!(status["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("Start a new replacement now that it exists"));
    assert_eq!(
        state
            .manager
            .tenant_durable_doc_count(BULK_REPLACE_TARGET)
            .unwrap(),
        1
    );
    assert_eq!(
        state
            .manager
            .get_document(BULK_REPLACE_TARGET, "customer")
            .unwrap()
            .unwrap()
            .to_json()["mark"],
        "acknowledged"
    );
    let namespace = root.path().join(".publication").join(BULK_REPLACE_TARGET);
    assert!(!std::fs::read_dir(namespace)
        .unwrap()
        .any(|entry| entry.unwrap().path().is_dir()));
    state.manager.graceful_shutdown().await;
}
