use super::*;
use serde_json::json;
use std::process::Command;

fn binding(root: &Path) -> AttemptBinding {
    AttemptBinding {
        protocol_version: 1,
        purpose: "planned_writer_handover".into(),
        attempt_id: "handover-attempt-1".into(),
        shared_incarnation: "4f35339e-61f3-4db1-98fc-f5058fe978de".into(),
        logical_index: "docs".into(),
        log_identity: "docs-log".into(),
        storage: StorageBinding {
            backend_endpoint: "local-object-store".into(),
            account: "local-account".into(),
            region: "us-east-1".into(),
            bucket: "local-bucket".into(),
            prefix: "unchanged-prefix".into(),
        },
        local: LocalDescriptor {
            engine_id: "old-copy".into(),
            registration_generation: 7,
            data_root: root.canonicalize().unwrap().to_string_lossy().into(),
            host_id: "local-host".into(),
            boot_id: "local-boot".into(),
            runtime_id: "local-process".into(),
        },
        membership_epoch: 1,
        admitted_engines: vec!["old-copy".into(), "new-copy".into()],
        old_writer: "old-copy".into(),
        old_promotion_number: 1,
        new_writer: "new-copy".into(),
        new_promotion_number: 2,
    }
}

#[tokio::test]
async fn handover_foundation_disabled_path_never_reads_or_writes_new_record() {
    FORBID_NEW_RECORD_READ.set(true);
    let root = tempfile::tempdir().unwrap();
    let fence = GlobalMutationFence::open(root.path()).unwrap();
    fence.admit_mutation().await.unwrap();
    fence.acquire("legacy-transaction").await.unwrap();
    let legacy = std::fs::read(&*fence.state_path).unwrap();
    assert_eq!(legacy, b"{\"schemaVersion\":1,\"kind\":\"flapjack_global_mutation_fence\",\"transactionId\":\"legacy-transaction\",\"active\":true}\n");
    let restarted = GlobalMutationFence::open(root.path()).unwrap();
    assert!(restarted.try_admit_mutation().is_err());
    restarted.release("legacy-transaction").await.unwrap();
    restarted.admit_mutation().await.unwrap();
    let v2 = json!({"schemaVersion":2,"kind":"flapjack_global_mutation_fence",
            "transactionId":"handover-attempt-1","active":true,
            "handover":{"state":"incomplete","binding":binding(root.path())}});
    std::fs::write(&*fence.state_path, serde_json::to_vec(&v2).unwrap()).unwrap();
    assert!(GlobalMutationFence::open(root.path()).is_err());
    FORBID_NEW_RECORD_READ.set(false);
}

#[tokio::test]
async fn handover_foundation_persists_full_incomplete_intent_and_never_legacy_releases() {
    let root = tempfile::tempdir().unwrap();
    let expected = binding(root.path());
    let fence = GlobalMutationFence::open_handover_foundation(root.path(), &expected).unwrap();
    fence.begin_handover_foundation(&expected).await.unwrap();
    let bytes = std::fs::read(&*fence.state_path).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(record["schemaVersion"], 2, "intent is not durable");
    assert_eq!(record["handover"]["state"], "incomplete");
    assert_eq!(record["handover"]["binding"], json!(expected));
    fence.begin_handover_foundation(&expected).await.unwrap();
    assert_eq!(bytes, std::fs::read(&*fence.state_path).unwrap());
    assert!(fence.acquire(&expected.attempt_id).await.is_err());
    assert!(fence.release(&expected.attempt_id).await.is_err());
    assert!(fence.admit_mutation().await.is_err());
    assert!(fence.try_admit_mutation().is_err());
    let restarted = GlobalMutationFence::open_handover_foundation(root.path(), &expected).unwrap();
    assert!(restarted.admit_mutation().await.is_err());
    assert!(restarted.release(&expected.attempt_id).await.is_err());
}

#[tokio::test]
async fn handover_foundation_legacy_active_is_not_upgraded_or_claimed_complete() {
    let root = tempfile::tempdir().unwrap();
    let expected = binding(root.path());
    let legacy = GlobalMutationFence::open(root.path()).unwrap();
    legacy.acquire(&expected.attempt_id).await.unwrap();
    let bytes = std::fs::read(&*legacy.state_path).unwrap();
    let loaded = GlobalMutationFence::open_handover_foundation(root.path(), &expected).unwrap();
    assert!(loaded.admit_mutation().await.is_err());
    assert!(loaded.begin_handover_foundation(&expected).await.is_err());
    assert_eq!(bytes, std::fs::read(&*legacy.state_path).unwrap());
}

#[tokio::test]
async fn handover_foundation_failed_intent_sync_keeps_admission_closed() {
    let root = tempfile::tempdir().unwrap();
    let expected = binding(root.path());
    let fence = GlobalMutationFence::open(root.path()).unwrap();
    std::fs::create_dir(&*fence.state_path).unwrap();
    assert!(fence.begin_handover_foundation(&expected).await.is_err());
    assert!(
        fence.try_admit_mutation().is_err(),
        "a failed sync must retain HOLD"
    );
    std::fs::remove_dir(&*fence.state_path).unwrap();
    fence.begin_handover_foundation(&expected).await.unwrap();
    assert!(
        GlobalMutationFence::open_handover_foundation(root.path(), &expected)
            .unwrap()
            .try_admit_mutation()
            .is_err()
    );
}

#[tokio::test]
async fn handover_foundation_every_saved_binding_field_must_match() {
    let owner = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir_in(owner.path()).unwrap();
    let expected = binding(root.path());
    let fence = GlobalMutationFence::open(root.path()).unwrap();
    fence.begin_handover_foundation(&expected).await.unwrap();
    let bytes = std::fs::read(&*fence.state_path).unwrap();
    let mut variants = Vec::new();
    // Mutate every scalar, including each membership element, rather than
    // checking only the transaction or a convenient digest of it.
    fn mutate(value: &serde_json::Value, path: Vec<String>, out: &mut Vec<Vec<String>>) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, value) in fields {
                    let mut p = path.clone();
                    p.push(key.clone());
                    mutate(value, p, out);
                }
            }
            serde_json::Value::Array(values) => {
                for (i, value) in values.iter().enumerate() {
                    let mut p = path.clone();
                    p.push(i.to_string());
                    mutate(value, p, out);
                }
            }
            _ => out.push(path),
        }
    }
    mutate(&json!(expected), vec![], &mut variants);
    for path in variants {
        let mut changed = json!(expected);
        let pointer = "/".to_owned() + &path.join("/");
        let field = changed.pointer_mut(&pointer).unwrap();
        *field = match field {
            serde_json::Value::Number(n) => json!(n.as_u64().unwrap() + 1),
            _ => json!("changed-binding"),
        };
        let changed: AttemptBinding = serde_json::from_value(changed).unwrap();
        assert!(
            GlobalMutationFence::open_handover_foundation(root.path(), &changed).is_err(),
            "{pointer}"
        );
        assert!(
            fence.begin_handover_foundation(&changed).await.is_err(),
            "{pointer}"
        );
        assert_eq!(bytes, std::fs::read(&*fence.state_path).unwrap());
        let mut saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        saved["handover"]["binding"] = json!(changed);
        let altered = serde_json::to_vec(&saved).unwrap();
        std::fs::write(&*fence.state_path, &altered).unwrap();
        assert!(
            GlobalMutationFence::open_handover_foundation(root.path(), &expected).is_err(),
            "saved {pointer}"
        );
        assert_eq!(altered, std::fs::read(&*fence.state_path).unwrap());
        std::fs::write(&*fence.state_path, &bytes).unwrap();
    }
    assert!(GlobalMutationFence::open_handover_foundation(root.path(), &expected).is_ok());
}

#[tokio::test]
async fn handover_foundation_corrupt_partial_unknown_and_duplicate_refuse_closed() {
    let owner = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir_in(owner.path()).unwrap();
    let expected = binding(root.path());
    let fence = GlobalMutationFence::open(root.path()).unwrap();
    fence.begin_handover_foundation(&expected).await.unwrap();
    let original = std::fs::read(&*fence.state_path).unwrap();
    let text = String::from_utf8(original.clone()).unwrap();
    let mut unknown: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unknown["schemaVersion"] = json!(99);
    let mut wrong_kind: serde_json::Value = serde_json::from_slice(&original).unwrap();
    wrong_kind["kind"] = json!("other-fence");
    let mut wrong_attempt: serde_json::Value = serde_json::from_slice(&original).unwrap();
    wrong_attempt["transactionId"] = json!("other-attempt");
    let mut inactive: serde_json::Value = serde_json::from_slice(&original).unwrap();
    inactive["active"] = json!(false);
    let mut unknown_state: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unknown_state["handover"]["state"] = json!("complete-but-unsupported");
    let mut unknown_field: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unknown_field["handover"]["unexpected"] = json!(true);
    let oversized = [vec![b' '; MAX_RECORD_BYTES], original.clone()].concat();
    let trailing_oversized = [original.clone(), vec![b' '; MAX_RECORD_BYTES]].concat();
    assert!(serde_json::from_slice::<PlannedRecord>(&oversized).is_ok());
    assert!(serde_json::from_slice::<PlannedRecord>(&trailing_oversized).is_ok());
    for bad in [
        b"{".to_vec(),
        original[..original.len() / 2].to_vec(),
        serde_json::to_vec(&unknown_state).unwrap(),
        serde_json::to_vec(&unknown_field).unwrap(),
        vec![b'x'; MAX_RECORD_BYTES + 1],
        oversized,
        trailing_oversized,
        serde_json::to_vec(&unknown).unwrap(),
        serde_json::to_vec(&wrong_kind).unwrap(),
        serde_json::to_vec(&wrong_attempt).unwrap(),
        serde_json::to_vec(&inactive).unwrap(),
        text.replacen(
            "\"schemaVersion\":",
            "\"schemaVersion\":2,\"schemaVersion\":",
            1,
        )
        .into_bytes(),
        text.replacen(
            "\"attemptId\":",
            "\"attemptId\":\"duplicate\",\"attemptId\":",
            1,
        )
        .into_bytes(),
    ] {
        std::fs::write(&*fence.state_path, &bad).unwrap();
        assert!(
            GlobalMutationFence::open_handover_foundation(root.path(), &expected).is_err(),
            "accepted {bad:?}"
        );
        assert!(GlobalMutationFence::open(root.path()).is_err());
        assert_eq!(bad, std::fs::read(&*fence.state_path).unwrap());
    }
    let at_limit = [
        original.clone(),
        vec![b' '; MAX_RECORD_BYTES - original.len()],
    ]
    .concat();
    std::fs::write(&*fence.state_path, at_limit).unwrap();
    assert!(GlobalMutationFence::open_handover_foundation(root.path(), &expected).is_ok());
    std::fs::write(&*fence.state_path, original).unwrap();
    assert!(GlobalMutationFence::open_handover_foundation(root.path(), &expected).is_ok());
}

async fn assert_fallback_records_rejected(records: Vec<serde_json::Value>) {
    let owner = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir_in(owner.path()).unwrap();
    let expected = binding(root.path());
    let fence = GlobalMutationFence::open(root.path()).unwrap();
    fence.begin_handover_foundation(&expected).await.unwrap();
    for record in records {
        let bytes = serde_json::to_vec(&record).unwrap();
        std::fs::write(&*fence.state_path, &bytes).unwrap();
        let foundation_refused =
            GlobalMutationFence::open_handover_foundation(root.path(), &expected).is_err();
        let legacy_refused = GlobalMutationFence::open(root.path()).is_err();
        assert!(fence.try_admit_mutation().is_err());
        assert!(fence.release(&expected.attempt_id).await.is_err());
        assert_eq!(bytes, std::fs::read(&*fence.state_path).unwrap());
        assert!(
            foundation_refused && legacy_refused,
            "foundation_refused={foundation_refused}, legacy_refused={legacy_refused}"
        );
    }
}

#[tokio::test]
async fn handover_foundation_fallback_validates_legacy_envelope() {
    let base = json!({"schemaVersion":1,"kind":GLOBAL_FENCE_KIND,
        "transactionId":"handover-attempt-1","active":true});
    let mut missing_handover = base.clone();
    missing_handover["schemaVersion"] = json!(2);
    let mut wrong_kind = base.clone();
    wrong_kind["kind"] = json!("other-fence");
    let mut invalid_transaction = base;
    invalid_transaction["transactionId"] = json!("..");
    assert_fallback_records_rejected(vec![missing_handover, wrong_kind, invalid_transaction]).await;
}

#[tokio::test]
async fn handover_foundation_both_openers_refuse_malformed_legacy_handover() {
    assert_fallback_records_rejected(vec![json!({"schemaVersion":1,"kind":GLOBAL_FENCE_KIND,
        "transactionId":"handover-attempt-1","active":true,"handover":null})])
    .await;
}

#[tokio::test]
async fn handover_foundation_status_distinguishes_incomplete_hold_and_preserves_legacy_wire() {
    let owner = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir_in(owner.path()).unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
    state
        .global_mutation_fence
        .acquire("legacy-status")
        .await
        .unwrap();
    let legacy =
        crate::handlers::internal::release_write_fence_status(axum::extract::State(state.clone()))
            .await;
    assert_eq!(
        serde_json::to_string(&legacy.0).unwrap(),
        r#"{"active":true,"transactionId":"legacy-status"}"#
    );
    state
        .global_mutation_fence
        .release("legacy-status")
        .await
        .unwrap();
    let expected = binding(root.path());
    state
        .global_mutation_fence
        .begin_handover_foundation(&expected)
        .await
        .unwrap();
    let status = state.global_mutation_fence.status().await.unwrap();
    assert_eq!(
        serde_json::to_value(status).unwrap()["handoverState"],
        "incomplete"
    );
    let held =
        crate::handlers::internal::release_write_fence_status(axum::extract::State(state.clone()))
            .await;
    assert_eq!(
        serde_json::to_value(held.0).unwrap(),
        json!({
            "active":true,"transactionId":expected.attempt_id,"handoverState":"incomplete"
        })
    );
    let restarted = GlobalMutationFence::open_handover_foundation(root.path(), &expected).unwrap();
    assert_eq!(
        serde_json::to_value(restarted.status().await.unwrap()).unwrap()["handoverState"],
        "incomplete"
    );
    assert!(restarted.release(&expected.attempt_id).await.is_err());
}

fn crash_case(stage: &str, legacy_adapter: bool) {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pause_registry::handover::tests::handover_foundation_crash_child",
            "--nocapture",
        ])
        .env("FLAPJACK_FOUNDATION_CRASH_CHILD", root.path())
        .env("FLAPJACK_FOUNDATION_CRASH_STAGE", stage)
        .env(
            "FLAPJACK_FOUNDATION_LEGACY_ADAPTER",
            if legacy_adapter { "1" } else { "0" },
        )
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(77),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data_root = PathBuf::from(std::fs::read_to_string(root.path().join("child-root")).unwrap());
    let expected = binding(&data_root);
    assert_eq!(
        root.path().join("settle-reply.json").exists(),
        stage == "after-settle"
    );
    let resumed = GlobalMutationFence::open_handover_foundation(&data_root, &expected).unwrap();
    assert!(resumed.try_admit_mutation().is_err());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        assert!(
            resumed.release(&expected.attempt_id).await.is_err(),
            "an incomplete fence must reject legacy release"
        );
        resumed.begin_handover_foundation(&expected).await.unwrap();
    });
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&*resumed.state_path).unwrap()).unwrap();
    assert_eq!(record["schemaVersion"], 2);
    assert_eq!(record["handover"]["state"], "incomplete");
    assert_eq!(
        root.path().join("settle-reply.json").exists(),
        stage == "after-settle"
    );
    assert!(
        GlobalMutationFence::open(&data_root).is_err(),
        "disabled reader must refuse the new record"
    );
}

#[test]
fn handover_foundation_intent_sync_then_process_exit_recovers_incomplete_hold() {
    crash_case("after-intent", false);
}

#[test]
fn handover_foundation_real_settle_then_exit_before_completion_recovers_incomplete_hold() {
    crash_case("after-settle", false);
}

#[test]
#[should_panic(expected = "an incomplete fence must reject legacy release")]
fn handover_foundation_real_settle_crash_control_detects_legacy_record() {
    crash_case("after-settle", true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::await_holding_lock)]
async fn handover_foundation_crash_child() {
    let Ok(parent) = std::env::var("FLAPJACK_FOUNDATION_CRASH_CHILD") else {
        return;
    };
    use crate::test_helpers::{EnvVarRestoreGuard, TestStateBuilder};
    let root = tempfile::tempdir_in(&parent).unwrap();
    flapjack::index::atomic_write_private_file(
        &Path::new(&parent).join("child-root"),
        root.path().to_str().unwrap().as_bytes(),
    )
    .unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    let expected = binding(root.path());
    if std::env::var("FLAPJACK_FOUNDATION_LEGACY_ADAPTER").as_deref() == Ok("1") {
        state
            .global_mutation_fence
            .acquire(&expected.attempt_id)
            .await
            .unwrap();
    } else {
        state
            .global_mutation_fence
            .begin_handover_foundation(&expected)
            .await
            .unwrap();
    }
    if std::env::var("FLAPJACK_FOUNDATION_CRASH_STAGE").unwrap() == "after-settle" {
        let _env = crate::test_helpers::ENV_MUTEX.lock().unwrap();
        let server = crate::ha_log::snapshot_capture_tests::store().await;
        let _guards = [
            EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
            EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete"),
            EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
            EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri()),
            EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
            EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
            EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
            EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "foundation-local"),
            EnvVarRestoreGuard::set(
                "FLAPJACK_HA_INDEX_IDENTITIES",
                r#"{"docs":"foundation-docs"}"#,
            ),
        ];
        state.manager.create_tenant("docs").unwrap();
        let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
            .unwrap()
            .unwrap();
        config.ack_timeout = std::time::Duration::from_secs(5);
        config.prepare_registrations(root.path()).unwrap();
        state.manager.enable_ha_log(config).await.unwrap();
        assert!(state
            .manager
            .ha_log()
            .unwrap()
            .promote(&state.manager, "docs", 1)
            .await
            .unwrap());
        let reply = crate::ha_log::settle(
            axum::extract::State(state.clone()),
            axum::extract::Path("docs".into()),
        )
        .await
        .unwrap_or_else(|_| panic!("real settle failed"));
        assert_eq!(reply.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(reply.into_body(), 65536)
            .await
            .unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["taskID"].is_number());
        flapjack::index::atomic_write_private_file(
            &Path::new(&parent).join("settle-reply.json"),
            &bytes,
        )
        .unwrap();
    }
    // Bypass every Rust Drop and graceful shutdown after the synced effect.
    std::process::exit(77);
}
