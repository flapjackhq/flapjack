use super::*;
use serde_json::{json, Value};

const GRACE_ENV: &str = UPLOAD_OUTCOME_GRACE_ENV;

struct Grace(Option<std::ffi::OsString>);

impl Grace {
    fn seconds(value: &str) -> Self {
        let old = std::env::var_os(GRACE_ENV);
        std::env::set_var(GRACE_ENV, value);
        Self(old)
    }
}

impl Drop for Grace {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var(GRACE_ENV, value),
            None => std::env::remove_var(GRACE_ENV),
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn barrier(root: &Path, name: &str, tenant: &str, identity: &str, ended: Option<Value>) -> PathBuf {
    let path = root.join(name);
    let mut value = json!({"tenant":tenant,"identity":identity,"key":"owned-test-key"});
    if let Some(ended) = ended {
        value["ended_at_ms"] = ended;
    }
    atomic_write(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
    path
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
#[serial_test::serial]
fn retirement_grace_starts_at_first_observation_and_stamps_all_attempts() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let paths: Vec<_> = [".ha-log-put-a.json", ".ha-snapshot-upload-b.json"]
        .iter()
        .map(|name| barrier(root.path(), name, "docs", "id", None))
        .collect();
    // Even an old file has no evidence of when its remote attempt ended.
    for path in &paths {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
    }
    let before = now_ms();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    let after = now_ms();
    let stamps: Vec<_> = paths
        .iter()
        .map(|path| {
            read(path)["ended_at_ms"]
                .as_u64()
                .expect("first retirement must stamp every matching attempt")
        })
        .collect();
    assert!(stamps.iter().all(|stamp| (before..=after).contains(stamp)));
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    for (path, stamp) in paths.iter().zip(stamps) {
        assert_eq!(
            read(path)["ended_at_ms"],
            stamp,
            "a retry must not restart the grace"
        );
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_removes_all_expired_attempts_in_one_scan() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    for name in [".ha-log-put-a.json", ".ha-snapshot-upload-b.json"] {
        barrier(
            root.path(),
            name,
            "docs",
            "id",
            Some(json!(now_ms() - 2001)),
        );
    }
    assert!(!has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
#[serial_test::serial]
fn retirement_grace_restamps_a_far_future_clock_without_shortening_the_hold() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let path = barrier(
        root.path(),
        ".ha-log-put-future.json",
        "docs",
        "id",
        Some(json!(now_ms() + 60_000)),
    );
    let before = now_ms();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    let after = now_ms();
    assert!((before..=after).contains(&read(&path)["ended_at_ms"].as_u64().unwrap()));
}

#[test]
#[serial_test::serial]
fn retirement_grace_leaves_foreign_tenants_and_old_identities_untouched() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let paths = [
        barrier(root.path(), ".ha-log-put-other.json", "other", "id", None),
        barrier(
            root.path(),
            ".ha-snapshot-upload-old.json",
            "docs",
            "old-id",
            Some(json!(1)),
        ),
    ];
    let before: Vec<_> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    assert!(!has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    for (path, original) in paths.iter().zip(before) {
        assert_eq!(std::fs::read(path).unwrap(), original);
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_skips_an_attempt_removed_after_listing() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let path = barrier(root.path(), ".ha-log-put-vanished.json", "docs", "id", None);
    let entries: Vec<_> = std::fs::read_dir(root.path()).unwrap().collect();
    std::fs::remove_file(path).unwrap();
    assert!(!scan_uncertain_remote_upload(entries.into_iter(), "docs", "id").unwrap());
}

#[test]
#[serial_test::serial]
fn retirement_grace_skips_not_found_from_the_directory_iterator() {
    let _grace = Grace::seconds("2");
    let entries = std::iter::once(Err(std::io::Error::from(std::io::ErrorKind::NotFound)));
    assert!(!scan_uncertain_remote_upload(entries, "docs", "id").unwrap());
}

#[test]
#[serial_test::serial]
fn retirement_grace_refuses_malformed_timestamps_without_rewriting_them() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    for value in [json!(null), json!("old"), json!(-1), json!(1.5)] {
        let path = barrier(
            root.path(),
            ".ha-log-put-malformed.json",
            "docs",
            "id",
            Some(value),
        );
        let before = std::fs::read(&path).unwrap();
        assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_keeps_a_near_future_timestamp_and_its_full_hold() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let path = barrier(
        root.path(),
        ".ha-log-put-near-future.json",
        "docs",
        "id",
        Some(json!(now_ms() + 1000)),
    );
    let before = std::fs::read(&path).unwrap();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
#[serial_test::serial]
fn retirement_grace_keeps_existing_barrier_validation_fail_closed() {
    let _grace = Grace::seconds("2");
    for body in [vec![b' '; 4097], b"{".to_vec()] {
        let root = tempfile::tempdir().unwrap();
        atomic_write(&root.path().join(".ha-log-put-invalid.json"), &body).unwrap();
        assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".ha-log-put-directory.json")).unwrap();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
    #[cfg(unix)]
    {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::write(&real, b"{}").unwrap();
        std::os::unix::fs::symlink(&real, root.path().join(".ha-log-put-symlink.json")).unwrap();
        assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_rejects_invalid_configuration_before_remote_setup() {
    let _credentials = super::super::tests::Credentials::local();
    for value in ["0", "-1", "", "wrong", "18446744073709551616"] {
        let _grace = Grace::seconds(value);
        let error = HaLogConfig::from_env()
            .err()
            .expect("invalid grace must refuse startup");
        assert!(error.to_string().contains(GRACE_ENV), "{error}");
    }
}

#[test]
#[serial_test::serial]
fn untracked_retirement_quarantine_is_durable_per_identity_and_retains_settled_proof() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    assert!(has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    let path = root.path().join(format!(
        ".ha-retirement-quarantine-{}.json",
        sha256(&serde_json::to_vec(&("docs", "a")).unwrap())
    ));
    let original = read(&path);
    assert!(has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    assert_eq!(read(&path), original);
    let mut elapsed = original.clone();
    elapsed["ended_at_ms"] = json!(now_ms() - 2001);
    atomic_write(&path, &serde_json::to_vec(&elapsed).unwrap()).unwrap();
    assert!(!has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    assert_eq!(read(&path), elapsed);
    assert!(!has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    assert!(has_untracked_remote_upload(root.path(), "docs", "b").unwrap());
    assert!(has_untracked_remote_upload(root.path(), "other", "a").unwrap());
    assert_eq!(read(&path), elapsed);
}

#[test]
#[serial_test::serial]
fn untracked_retirement_quarantine_restamps_future_and_refuses_corruption() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    assert!(has_untracked_remote_upload(root.path(), "docs", "id").unwrap());
    let path = std::fs::read_dir(root.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut value = read(&path);
    value["ended_at_ms"] = json!(now_ms() + 60000);
    atomic_write(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
    let before = now_ms();
    assert!(has_untracked_remote_upload(root.path(), "docs", "id").unwrap());
    assert!((before..=now_ms()).contains(&read(&path)["ended_at_ms"].as_u64().unwrap()));
    for broken in [
        json!({"tenant":"foreign","identity":"id","ended_at_ms":0}),
        json!({"tenant":"docs","identity":"id","ended_at_ms":"bad"}),
    ] {
        let bytes = serde_json::to_vec(&broken).unwrap();
        atomic_write(&path, &bytes).unwrap();
        assert!(has_untracked_remote_upload(root.path(), "docs", "id").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn registration_refuses_while_retirement_operation_owns_identity() {
    let _credentials = super::super::tests::Credentials::local();
    for locked in [true, false] {
        let server = wiremock::MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let mut config = super::super::tests::config(&server.uri());
        config.identities.clear();
        manager.enable_ha_log(config).await.unwrap();
        let log = manager.ha_log().unwrap();
        let slot = Arc::new(Mutex::new(None));
        log.retirements
            .lock()
            .unwrap()
            .insert(("docs".into(), "unique-docs".into()), slot.clone());
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        if !locked {
            *slot.lock().await = Some(tokio::spawn(async move {
                let _ = wait.await;
                Ok(RemovalOutcome::Unknown)
            }));
        }
        let owner = if locked {
            Some(slot.lock().await)
        } else {
            None
        };
        let before =
            std::fs::read(root.path().join(super::super::registry::REGISTRY_FILE)).unwrap();
        let outcome = log
            .register_index(
                &manager,
                IndexRegistration {
                    tenant_id: "docs".into(),
                    identity: "unique-docs".into(),
                    bucket: "test".into(),
                    region: "us-east-1".into(),
                    prefix: String::new(),
                    snapshots: false,
                },
            )
            .await
            .unwrap();
        let after = std::fs::read(root.path().join(super::super::registry::REGISTRY_FILE)).unwrap();
        let published = log.contains_index("docs");
        drop(owner);
        let _ = release.send(());
        if let Some(handle) = slot.lock().await.take() {
            handle.await.unwrap().unwrap();
        }
        manager.graceful_shutdown().await;
        assert!(
            matches!(outcome, RegistrationOutcome::Busy),
            "registration escaped active retirement (locked={locked})"
        );
        assert!(!published, "retirement failed to exclude a late context");
        assert_eq!(
            after, before,
            "refused registration changed durable membership"
        );
    }
}
