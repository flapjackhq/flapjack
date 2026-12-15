use super::epoch::{
    capture_publication_epoch, set_publication_epoch_admission_lock_checkpoint_hook_for_test,
    set_publication_epoch_admission_pre_lock_checkpoint_hook_for_test,
    set_publication_epoch_advance_checkpoint_hook_for_test,
    set_publication_epoch_open_lock_file_checkpoint_hook_for_test,
    try_validate_publication_epoch_admission, PublicationEpochAdmissionError,
};
use super::{
    compare_and_advance_publication_epoch, run_if_publication_admission_unfenced, PublicationEpoch,
    PublicationEpochError, PublicationTarget,
};
use std::fs;
use std::sync::{mpsc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

fn target(name: &str) -> PublicationTarget {
    PublicationTarget::new(name).unwrap()
}

async fn complete_guarded_copy(
    manager: &crate::IndexManager,
    source: &str,
    destination: &str,
) -> crate::error::Result<(crate::types::TaskInfo, bool)> {
    let held = manager
        .copy_index_requiring_source_held(source, destination, None)
        .await?;
    let task = held.task().clone();
    let copied = held.copied();
    let settings = manager
        .get_settings(source)
        .and_then(|settings| serde_json::to_value(settings.as_ref()).ok());
    let read_resource = |name| {
        std::fs::read(manager.base_path.join(source).join(name))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    };
    held.finish_log(serde_json::json!({"source":source,"destination":destination,"scope":null,
        "source_settings":settings,"source_rules":read_resource("rules.json"),"source_synonyms":read_resource("synonyms.json")})).await?;
    Ok((task, copied))
}

#[tokio::test]
async fn guarded_noop_does_not_erase_pending_or_unowned_analytics_without_a_collector() {
    for existing_artifacts in [false, true] {
        let tmp = TempDir::new().unwrap();
        let manager = crate::IndexManager::new(tmp.path());
        let config = crate::analytics::AnalyticsConfig {
            data_dir: tmp.path().join("custom-analytics"),
            ..crate::analytics::AnalyticsConfig::for_data_dir(tmp.path())
        };
        manager.set_analytics_config(config.clone());
        let (_, copied) = complete_guarded_copy(&manager, "source", "destination")
            .await
            .unwrap();
        assert!(!copied);
        let source = target("source");
        let marker = config
            .target_artifact_paths("source")
            .events_dir
            .join("retained.parquet");
        if existing_artifacts {
            std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
            std::fs::write(&marker, b"retained analytics").unwrap();
        } else {
            super::mark_analytics_purge_pending(tmp.path(), &source).unwrap();
        }
        let error = manager
            .delete_tenant(&"source".to_owned())
            .await
            .unwrap_err();
        assert!(!matches!(error, crate::FlapjackError::TenantNotFound(_)));
        assert!(super::analytics_purge_is_pending(tmp.path(), &source).unwrap());
        if existing_artifacts {
            assert_eq!(std::fs::read(marker).unwrap(), b"retained analytics");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_copy_accepts_main_sidecars_from_a_refused_first_write() {
    use std::sync::Arc;
    let tmp = TempDir::new().unwrap();
    let manager = Arc::new(crate::IndexManager::new(tmp.path()));
    manager.create_tenant("z-destination").unwrap();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let base = tmp.path().to_owned();
    let source = target("a-source");
    let reserving = std::thread::spawn(move || {
        run_if_publication_admission_unfenced(&base, &source, || {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .unwrap();
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let copying = manager.clone();
    let copy =
        tokio::spawn(
            async move { complete_guarded_copy(&copying, "a-source", "z-destination").await },
        );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !super::publication_admission_is_fenced(tmp.path(), &target("a-source")) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let refused = manager.create_tenant("a-source");
    let namespace = tmp.path().join(".publication/a-source");
    let created_sidecars =
        namespace.join("epoch.lock").is_file() && !namespace.join("epoch").exists();
    release_tx.send(()).unwrap();
    reserving.join().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), copy)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(refused, Err(crate::FlapjackError::IndexPaused(_))));
    assert!(
        created_sidecars,
        "a refused first write must retain main's lock-only effect: {result:?}"
    );
    let (_, copied) = result.unwrap();
    assert!(!copied);
    assert!(!tmp.path().join("a-source").exists());
    assert_eq!(std::fs::read(namespace.join("epoch")).unwrap(), b"0");
    manager.get_or_load("z-destination").unwrap();
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(publication_epoch_admission_lock_checkpoint_hook)]
async fn guarded_copy_waits_for_admitted_first_creator_before_classifying_vacancy() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let tmp = TempDir::new().unwrap();
    let manager = Arc::new(crate::IndexManager::new(tmp.path()));
    manager.create_tenant("z-destination").unwrap();
    let lock_path = tmp.path().join(".publication/a-source/epoch.lock");
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let release_rx = Mutex::new(release_rx);
    let paused = AtomicBool::new(false);
    let _hook = set_publication_epoch_admission_lock_checkpoint_hook_for_test(move |path| {
        if path == lock_path && !paused.swap(true, Ordering::SeqCst) {
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    });
    let creating = manager.clone();
    let creator = std::thread::spawn(move || creating.create_tenant("a-source"));
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(!tmp.path().join("a-source").exists());
    let copying = manager.clone();
    let mut copy =
        tokio::spawn(
            async move { complete_guarded_copy(&copying, "a-source", "z-destination").await },
        );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !super::publication_admission_is_fenced(tmp.path(), &target("a-source"))
            && !copy.is_finished()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let early = tokio::time::timeout(Duration::from_millis(50), &mut copy).await;
    release_tx.send(()).unwrap();
    creator.join().unwrap().unwrap();
    assert!(
        early.is_err(),
        "copy must wait for the admitted creator: {early:?}"
    );
    let (_, copied) = tokio::time::timeout(Duration::from_secs(5), copy)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(copied);
    assert!(tmp.path().join("z-destination/meta.json").is_file());
    manager.get_or_load("z-destination").unwrap();
    manager.graceful_shutdown().await;
}

/// Moves must share the lexical fence order used by cross-index copies.
#[tokio::test]
#[serial_test::serial(publication_epoch_advance_checkpoint_hook)]
async fn move_does_not_hold_higher_source_fence_while_acquiring_lower_destination() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let tmp = TempDir::new().unwrap();
    let manager = crate::IndexManager::new(tmp.path());
    let source = format!("z{}", uuid::Uuid::new_v4().simple());
    let destination = format!("a{}", uuid::Uuid::new_v4().simple());
    manager.create_tenant(&source).unwrap();
    let source_target = target(&source);
    let destination_target = target(&destination);
    let base = tmp.path().to_owned();
    let reached = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&reached);
    let _hook = set_publication_epoch_advance_checkpoint_hook_for_test(move |target, _| {
        if target != &destination_target {
            return;
        }
        // A competing A->Z operation may already own A and need Z. Owning Z
        // here would make the reverse move wait in a cyclic lock dependency.
        let epoch = capture_publication_epoch(&base, &source_target).unwrap();
        assert!(try_validate_publication_epoch_admission(&base, &source_target, epoch).is_ok());
        observed.store(true, Ordering::SeqCst);
    });
    manager.move_index(&source, &destination).await.unwrap();
    assert!(reached.load(Ordering::SeqCst));
    manager.graceful_shutdown().await;
}

#[test]
fn matching_observation_holds_admission_guard_until_dropped() {
    let tmp = TempDir::new().unwrap();
    let products = target("products");
    let observed = capture_publication_epoch(tmp.path(), &products).unwrap();
    let guard = try_validate_publication_epoch_admission(tmp.path(), &products, observed).unwrap();
    let (tx, rx) = mpsc::channel();
    let base = tmp.path().to_path_buf();

    let handle = std::thread::spawn(move || {
        tx.send(
            compare_and_advance_publication_epoch(&base, &target("products"), observed)
                .map(|fence| fence.advanced()),
        )
        .unwrap();
    });

    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    drop(guard);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),
        PublicationEpoch(1)
    );
    handle.join().unwrap();
}

#[test]
fn stale_observation_is_rejected_without_refreshing_to_current_epoch() {
    let tmp = TempDir::new().unwrap();
    let target = target("products");
    let observed = capture_publication_epoch(tmp.path(), &target).unwrap();
    drop(compare_and_advance_publication_epoch(
        tmp.path(),
        &target,
        observed,
    ));

    match try_validate_publication_epoch_admission(tmp.path(), &target, observed) {
        Err(PublicationEpochAdmissionError::Stale { observed, current }) => {
            assert_eq!(observed, PublicationEpoch(0));
            assert_eq!(current, PublicationEpoch(1));
        }
        other => panic!("expected stale admission observation, got {other:?}"),
    }
}

#[test]
fn exclusive_fence_fails_same_target_admission_fast_but_not_other_targets() {
    let tmp = TempDir::new().unwrap();
    let products = target("products");
    let users = target("users");
    let observed_products = capture_publication_epoch(tmp.path(), &products).unwrap();
    let observed_users = capture_publication_epoch(tmp.path(), &users).unwrap();
    let fence =
        compare_and_advance_publication_epoch(tmp.path(), &products, observed_products).unwrap();

    assert!(matches!(
        try_validate_publication_epoch_admission(tmp.path(), &products, observed_products),
        Err(PublicationEpochAdmissionError::Busy)
    ));
    let users_guard =
        try_validate_publication_epoch_admission(tmp.path(), &users, observed_users).unwrap();
    drop(users_guard);
    drop(fence);
}

#[test]
#[serial_test::serial(publication_epoch_advance_checkpoint_hook)]
fn pending_exclusive_fence_request_fails_same_target_admission_fast() {
    let tmp = TempDir::new().unwrap();
    let products = target("pending_products");
    let users = target("pending_users");
    let observed_products = capture_publication_epoch(tmp.path(), &products).unwrap();
    let observed_users = capture_publication_epoch(tmp.path(), &users).unwrap();
    let active_admission =
        try_validate_publication_epoch_admission(tmp.path(), &products, observed_products).unwrap();
    let (pending_tx, pending_rx) = mpsc::channel();
    let _hook = set_publication_epoch_advance_checkpoint_hook_for_test({
        let products = products.clone();
        move |target, expected| {
            if target == &products && expected == PublicationEpoch(0) {
                pending_tx.send(()).unwrap();
            }
        }
    });
    let base = tmp.path().to_path_buf();
    let advance_target = products.clone();
    let advance = std::thread::spawn(move || {
        compare_and_advance_publication_epoch(&base, &advance_target, PublicationEpoch(0))
    });

    pending_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("exclusive epoch advance must publish its pending request before waiting");

    assert!(matches!(
        try_validate_publication_epoch_admission(tmp.path(), &products, observed_products),
        Err(PublicationEpochAdmissionError::Busy)
    ));
    let unrelated_guard =
        try_validate_publication_epoch_admission(tmp.path(), &users, observed_users).unwrap();
    drop(unrelated_guard);

    drop(active_admission);
    let fence = advance.join().unwrap().unwrap();
    assert_eq!(fence.advanced(), PublicationEpoch(1));
}

#[test]
fn epoch_advance_waits_for_preexisting_unfenced_operation() {
    let tmp = TempDir::new().unwrap();
    let products = target("reserved_load_products");
    let (reservation_started_tx, reservation_started_rx) = mpsc::channel();
    let (release_reservation_tx, release_reservation_rx) = mpsc::channel();
    let reservation_base = tmp.path().to_path_buf();
    let reservation_target = products.clone();
    let reservation = std::thread::spawn(move || {
        run_if_publication_admission_unfenced(&reservation_base, &reservation_target, || {
            reservation_started_tx.send(()).unwrap();
            release_reservation_rx.recv().unwrap();
        })
        .expect("the pre-existing load operation must reserve the unfenced path");
    });
    reservation_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the load reservation must become active");

    let (advance_result_tx, advance_result_rx) = mpsc::channel();
    let advance_base = tmp.path().to_path_buf();
    let advance_target = products.clone();
    let advance = std::thread::spawn(move || {
        advance_result_tx
            .send(
                compare_and_advance_publication_epoch(
                    &advance_base,
                    &advance_target,
                    PublicationEpoch(0),
                )
                .map(|fence| fence.advanced()),
            )
            .unwrap();
    });

    let premature_result = advance_result_rx.recv_timeout(Duration::from_millis(100));
    let advanced_before_release = premature_result.is_ok();
    release_reservation_tx.send(()).unwrap();
    reservation.join().unwrap();
    let advance_result = match premature_result {
        Ok(result) => result,
        Err(_) => advance_result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("epoch advance must finish after the load reservation releases"),
    };
    advance.join().unwrap();

    assert!(
        !advanced_before_release,
        "epoch advance must wait for a load that reserved the unfenced path first"
    );
    assert_eq!(advance_result.unwrap(), PublicationEpoch(1));
}

#[test]
#[serial_test::serial(
    publication_epoch_advance_checkpoint_hook,
    publication_epoch_admission_lock_checkpoint_hook
)]
fn admission_that_acquires_shared_lock_before_pending_advance_proceeds() {
    let tmp = TempDir::new().unwrap();
    let products = target("postlock_products");
    let observed = capture_publication_epoch(tmp.path(), &products).unwrap();
    let expected_lock_path = tmp.path().join(".publication/postlock_products/epoch.lock");
    let (shared_locked_tx, shared_locked_rx) = mpsc::channel();
    let (release_validation_tx, release_validation_rx) = mpsc::channel();
    let release_validation_rx = std::sync::Mutex::new(release_validation_rx);
    let _admission_hook =
        set_publication_epoch_admission_lock_checkpoint_hook_for_test(move |lock_path| {
            if lock_path == expected_lock_path {
                shared_locked_tx.send(()).unwrap();
                release_validation_rx.lock().unwrap().recv().unwrap();
            }
        });
    let (advance_pending_tx, advance_pending_rx) = mpsc::channel();
    let _advance_hook = set_publication_epoch_advance_checkpoint_hook_for_test({
        let products = products.clone();
        move |target, expected| {
            if target == &products && expected == PublicationEpoch(0) {
                advance_pending_tx.send(()).unwrap();
            }
        }
    });
    let (admission_result_tx, admission_result_rx) = mpsc::channel();
    let (drop_guard_tx, drop_guard_rx) = mpsc::channel();
    let admission_base = tmp.path().to_path_buf();
    let admission_target = products.clone();
    let admission = std::thread::spawn(move || {
        let result =
            try_validate_publication_epoch_admission(&admission_base, &admission_target, observed);
        match result {
            Ok(guard) => {
                admission_result_tx.send(Ok(guard.observed())).unwrap();
                drop_guard_rx.recv().unwrap();
                drop(guard);
            }
            Err(error) => admission_result_tx.send(Err(format!("{error:?}"))).unwrap(),
        }
    });

    shared_locked_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("admission must acquire the shared epoch lock");
    let advance_base = tmp.path().to_path_buf();
    let advance_target = products.clone();
    let advance = std::thread::spawn(move || {
        compare_and_advance_publication_epoch(&advance_base, &advance_target, PublicationEpoch(0))
    });
    advance_pending_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("exclusive epoch advance must register its pending request");

    release_validation_tx.send(()).unwrap();
    let admission_result = admission_result_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("admission validation must finish");
    drop_guard_tx.send(()).ok();
    admission.join().unwrap();
    let fence = advance.join().unwrap().unwrap();

    assert_eq!(admission_result.unwrap(), PublicationEpoch(0));
    assert_eq!(fence.advanced(), PublicationEpoch(1));
}

#[test]
#[serial_test::serial(
    publication_epoch_advance_checkpoint_hook,
    publication_epoch_admission_pre_lock_checkpoint_hook
)]
fn admission_prevents_pending_advance_registration_before_shared_lock_acquisition() {
    let tmp = TempDir::new().unwrap();
    let products = target("prelock_products");
    let observed = capture_publication_epoch(tmp.path(), &products).unwrap();
    let expected_lock_path = tmp.path().join(".publication/prelock_products/epoch.lock");
    let (before_try_lock_tx, before_try_lock_rx) = mpsc::channel();
    let (release_admission_tx, release_admission_rx) = mpsc::channel();
    let release_admission_rx = std::sync::Mutex::new(release_admission_rx);
    let _admission_hook =
        set_publication_epoch_admission_pre_lock_checkpoint_hook_for_test(move |lock_path| {
            if lock_path == expected_lock_path {
                before_try_lock_tx.send(()).unwrap();
                release_admission_rx.lock().unwrap().recv().unwrap();
            }
        });
    let (advance_pending_tx, advance_pending_rx) = mpsc::channel();
    let _advance_hook = set_publication_epoch_advance_checkpoint_hook_for_test({
        let products = products.clone();
        move |target, expected| {
            if target == &products && expected == PublicationEpoch(0) {
                advance_pending_tx.send(()).unwrap();
            }
        }
    });
    let (admission_result_tx, admission_result_rx) = mpsc::channel();
    let admission_base = tmp.path().to_path_buf();
    let admission_target = products.clone();
    let admission = std::thread::spawn(move || {
        let result =
            try_validate_publication_epoch_admission(&admission_base, &admission_target, observed);
        admission_result_tx
            .send(result.map(|guard| guard.observed()))
            .unwrap();
    });

    before_try_lock_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("admission must pause after the pending check and before shared lock acquisition");
    let advance_base = tmp.path().to_path_buf();
    let advance_target = products.clone();
    let advance = std::thread::spawn(move || {
        compare_and_advance_publication_epoch(&advance_base, &advance_target, PublicationEpoch(0))
    });
    assert!(
        advance_pending_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "exclusive epoch advance must not register between pending check and shared lock"
    );

    release_admission_tx.send(()).unwrap();
    assert_eq!(
        admission_result_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        PublicationEpoch(0)
    );
    admission.join().unwrap();
    advance_pending_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("exclusive epoch advance should register after admission takes the shared lock");
    let fence = advance.join().unwrap().unwrap();
    assert_eq!(fence.advanced(), PublicationEpoch(1));
}

#[test]
#[serial_test::serial(publication_epoch_open_lock_file_checkpoint_hook)]
fn paused_lock_file_open_for_one_target_does_not_delay_unrelated_target_admission_or_advance() {
    let tmp = TempDir::new().unwrap();
    let products = target("paused_products");
    let users = target("paused_users");
    let observed_products = capture_publication_epoch(tmp.path(), &products).unwrap();
    let observed_users = capture_publication_epoch(tmp.path(), &users).unwrap();
    let products_lock_path = tmp.path().join(".publication/paused_products/epoch.lock");
    let (products_open_tx, products_open_rx) = mpsc::channel();
    let (release_products_open_tx, release_products_open_rx) = mpsc::channel();
    let release_products_open_rx = Mutex::new(release_products_open_rx);
    let _hook = set_publication_epoch_open_lock_file_checkpoint_hook_for_test(move |lock_path| {
        if lock_path == products_lock_path {
            products_open_tx.send(()).unwrap();
            release_products_open_rx.lock().unwrap().recv().unwrap();
        }
    });
    let (products_result_tx, products_result_rx) = mpsc::channel();
    let products_base = tmp.path().to_path_buf();
    let products_target = products.clone();
    let products_admission = std::thread::spawn(move || {
        products_result_tx
            .send(
                try_validate_publication_epoch_admission(
                    &products_base,
                    &products_target,
                    observed_products,
                )
                .map(|guard| guard.observed()),
            )
            .unwrap();
    });

    products_open_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("target A admission must pause during lock-file open");

    let (users_admission_tx, users_admission_rx) = mpsc::channel();
    let users_admission_base = tmp.path().to_path_buf();
    let users_admission_target = users.clone();
    let users_admission = std::thread::spawn(move || {
        users_admission_tx
            .send(
                try_validate_publication_epoch_admission(
                    &users_admission_base,
                    &users_admission_target,
                    observed_users,
                )
                .map(|guard| guard.observed()),
            )
            .unwrap();
    });
    let users_admission_result = users_admission_rx.recv_timeout(Duration::from_secs(2));

    let (users_advance_tx, users_advance_rx) = mpsc::channel();
    let users_advance_base = tmp.path().to_path_buf();
    let users_advance_target = users.clone();
    let users_advance = std::thread::spawn(move || {
        users_advance_tx
            .send(
                compare_and_advance_publication_epoch(
                    &users_advance_base,
                    &users_advance_target,
                    PublicationEpoch(0),
                )
                .map(|fence| fence.advanced()),
            )
            .unwrap();
    });
    let users_advance_result = users_advance_rx.recv_timeout(Duration::from_secs(2));

    release_products_open_tx.send(()).unwrap();
    assert_eq!(
        products_result_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        PublicationEpoch(0)
    );
    products_admission.join().unwrap();
    users_admission.join().unwrap();
    users_advance.join().unwrap();

    assert_eq!(
        users_admission_result.unwrap().unwrap(),
        PublicationEpoch(0)
    );
    assert_eq!(users_advance_result.unwrap().unwrap(), PublicationEpoch(1));
}

#[test]
fn corrupt_epoch_evidence_fails_capture_and_locked_validation_closed() {
    let tmp = TempDir::new().unwrap();
    let products = target("products");
    let namespace = tmp.path().join(".publication/products");
    fs::create_dir_all(&namespace).unwrap();
    fs::write(namespace.join("epoch"), b"01").unwrap();

    assert!(matches!(
        capture_publication_epoch(tmp.path(), &products),
        Err(PublicationEpochAdmissionError::Epoch(
            PublicationEpochError::CorruptState { .. }
        ))
    ));
    assert!(matches!(
        try_validate_publication_epoch_admission(tmp.path(), &products, PublicationEpoch(0)),
        Err(PublicationEpochAdmissionError::Epoch(
            PublicationEpochError::CorruptState { .. }
        ))
    ));
}

mod existing_epoch_tests {
    use super::super::epoch::*;
    use super::super::{PublicationPaths, PublicationTarget, PublicationTransactionId};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Arc, Barrier};
    use std::time::Duration;
    use tempfile::TempDir;

    fn target(name: &str) -> PublicationTarget {
        PublicationTarget::new(name).unwrap()
    }

    fn transaction(id: &str) -> PublicationTransactionId {
        PublicationTransactionId::new(id).unwrap()
    }

    #[test]
    fn epoch_paths_are_per_target_and_transaction_independent() {
        let tmp = TempDir::new().unwrap();
        let products = target("products");
        let users = target("users");
        let first = PublicationPaths::new(tmp.path(), &products, &transaction("txn_001"));
        let second = PublicationPaths::new(tmp.path(), &products, &transaction("txn_002"));
        let other = PublicationPaths::new(tmp.path(), &users, &transaction("txn_001"));

        assert_eq!(
            first.epoch_path(),
            tmp.path().join(".publication/products/epoch")
        );
        assert_eq!(
            first.epoch_temp_path(),
            tmp.path().join(".publication/products/epoch.tmp")
        );
        assert_eq!(
            first.epoch_lock_path(),
            tmp.path().join(".publication/products/epoch.lock")
        );
        assert_eq!(first.epoch_path(), second.epoch_path());
        assert_eq!(first.epoch_temp_path(), second.epoch_temp_path());
        assert_eq!(first.epoch_lock_path(), second.epoch_lock_path());
        assert_ne!(first.epoch_path(), other.epoch_path());
        assert_ne!(first.epoch_lock_path(), other.epoch_lock_path());
    }

    #[test]
    fn missing_epoch_reads_as_initial_zero() {
        let tmp = TempDir::new().unwrap();

        assert_eq!(
            read_publication_epoch(tmp.path(), &target("products")).unwrap(),
            PublicationEpoch(0)
        );
    }

    #[test]
    fn missing_epoch_with_lock_residue_still_reads_zero_but_observes_sidecar_state() {
        let tmp = TempDir::new().unwrap();
        let target = target("products");
        let paths = publication_epoch_paths_for_target_path(&tmp.path().join("products"));
        fs::create_dir_all(paths.lock.parent().unwrap()).unwrap();
        fs::write(&paths.lock, b"").unwrap();

        assert_eq!(
            read_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpoch(0)
        );
        assert_eq!(
            observe_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpochObservation::AbsentWithSidecars
        );
    }

    #[test]
    fn epoch_reader_rejects_noncanonical_or_overflowing_state_with_typed_error() {
        let tmp = TempDir::new().unwrap();
        let target = target("products");
        let paths = publication_epoch_paths_for_target_path(&tmp.path().join("products"));
        fs::create_dir_all(paths.epoch.parent().unwrap()).unwrap();

        for bytes in [
            b"".as_slice(),
            b"-1".as_slice(),
            b" 1".as_slice(),
            b"1 ".as_slice(),
            b"1\n".as_slice(),
            b"01".as_slice(),
            b"1x".as_slice(),
            &[0xff, b'1'],
            b"18446744073709551616".as_slice(),
        ] {
            fs::write(&paths.epoch, bytes).unwrap();
            match read_publication_epoch(tmp.path(), &target) {
                Err(PublicationEpochError::CorruptState { path }) => {
                    assert_eq!(path, paths.epoch);
                }
                other => panic!("expected corrupt epoch state for {bytes:?}, got {other:?}"),
            }
        }

        fs::write(&paths.epoch, b"18446744073709551615").unwrap();
        assert_eq!(
            read_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpoch(u64::MAX)
        );
    }

    #[cfg(unix)]
    #[test]
    fn epoch_reader_rejects_oversized_state_before_loading_contents() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let target = target("products");
        let paths = publication_epoch_paths_for_target_path(&tmp.path().join("products"));
        fs::create_dir_all(paths.epoch.parent().unwrap()).unwrap();
        fs::write(&paths.epoch, b"184467440737095516150").unwrap();
        fs::set_permissions(&paths.epoch, fs::Permissions::from_mode(0o000)).unwrap();

        let result = read_publication_epoch(tmp.path(), &target);

        fs::set_permissions(&paths.epoch, fs::Permissions::from_mode(0o600)).unwrap();
        match result {
            Err(PublicationEpochError::CorruptState { path }) => {
                assert_eq!(path, paths.epoch);
            }
            other => {
                panic!("expected oversized epoch state to fail closed as corrupt, got {other:?}")
            }
        }
    }

    #[test]
    fn epoch_io_rejects_symlinked_managed_components_without_external_mutation() {
        let tmp = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".publication")).unwrap();
        symlink_dir(external.path(), tmp.path().join(".publication/products")).unwrap();

        match read_publication_epoch(tmp.path(), &target("products")) {
            Err(PublicationEpochError::Io { path, source }) => {
                assert_eq!(path, tmp.path().join(".publication/products/epoch"));
                assert_eq!(source.kind(), io::ErrorKind::InvalidInput);
            }
            other => panic!("expected symlink rejection for epoch read, got {other:?}"),
        }

        match compare_and_advance_publication_epoch(
            tmp.path(),
            &target("products"),
            PublicationEpoch(0),
        ) {
            Err(PublicationEpochError::Io { path, source }) => {
                assert_eq!(path, tmp.path().join(".publication/products/epoch.lock"));
                assert_eq!(source.kind(), io::ErrorKind::InvalidInput);
            }
            other => panic!("expected symlink rejection for lock open, got {other:?}"),
        }

        assert!(!external.path().join("epoch").exists());
        assert!(!external.path().join("epoch.tmp").exists());
        assert!(!external.path().join("epoch.lock").exists());
    }

    #[test]
    fn epoch_advance_persists_monotonic_value_and_survives_reopen() {
        let tmp = TempDir::new().unwrap();
        let target = target("products");

        let guard = compare_and_advance_publication_epoch(tmp.path(), &target, PublicationEpoch(0))
            .unwrap();
        assert_eq!(guard.previous(), PublicationEpoch(0));
        assert_eq!(guard.advanced(), PublicationEpoch(1));
        drop(guard);

        assert_eq!(
            read_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpoch(1)
        );
        let guard = compare_and_advance_publication_epoch(tmp.path(), &target, PublicationEpoch(1))
            .unwrap();
        assert_eq!(guard.previous(), PublicationEpoch(1));
        assert_eq!(guard.advanced(), PublicationEpoch(2));
    }

    #[test]
    fn epoch_advance_rejects_stale_expected_value_without_mutation() {
        let tmp = TempDir::new().unwrap();
        let target = target("products");
        drop(compare_and_advance_publication_epoch(
            tmp.path(),
            &target,
            PublicationEpoch(0),
        ));

        match compare_and_advance_publication_epoch(tmp.path(), &target, PublicationEpoch(0)) {
            Err(PublicationEpochError::ExpectedMismatch { expected, actual }) => {
                assert_eq!(expected, PublicationEpoch(0));
                assert_eq!(actual, PublicationEpoch(1));
            }
            other => panic!("expected stale epoch mismatch, got {other:?}"),
        }
        assert_eq!(
            read_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpoch(1)
        );
    }

    #[test]
    fn concurrent_epoch_advances_have_exactly_one_winner() {
        let tmp = TempDir::new().unwrap();
        let base = Arc::new(tmp.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();

        for _ in 0..2 {
            let base = Arc::clone(&base);
            let barrier = Arc::clone(&barrier);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let target = target("products");
                barrier.wait();
                tx.send(compare_and_advance_publication_epoch(
                    &base,
                    &target,
                    PublicationEpoch(0),
                ))
                .unwrap();
            });
        }
        drop(tx);

        let mut winners = 0;
        let mut stale = 0;
        for _ in 0..2 {
            let result = rx.recv().unwrap();
            match result {
                Ok(guard) => {
                    assert_eq!(guard.previous(), PublicationEpoch(0));
                    assert_eq!(guard.advanced(), PublicationEpoch(1));
                    winners += 1;
                    drop(guard);
                }
                Err(PublicationEpochError::ExpectedMismatch { expected, actual }) => {
                    assert_eq!(expected, PublicationEpoch(0));
                    assert_eq!(actual, PublicationEpoch(1));
                    stale += 1;
                }
                other => panic!("unexpected concurrent advance result: {other:?}"),
            }
        }
        assert_eq!(winners, 1);
        assert_eq!(stale, 1);
        assert_eq!(
            read_publication_epoch(&base, &target("products")).unwrap(),
            PublicationEpoch(1)
        );
    }

    #[test]
    fn epoch_fence_stays_exclusive_until_returned_guard_is_dropped() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().to_path_buf();
        let products = target("products");
        let guard =
            compare_and_advance_publication_epoch(&base, &products, PublicationEpoch(0)).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let base_for_thread = base.clone();

        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = compare_and_advance_publication_epoch(
                &base_for_thread,
                &target("products"),
                PublicationEpoch(1),
            );
            done_tx.send(result.map(|guard| guard.advanced())).unwrap();
        });

        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(guard);

        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            PublicationEpoch(2)
        );
        handle.join().unwrap();
        assert_eq!(
            read_publication_epoch(&base, &target("products")).unwrap(),
            PublicationEpoch(2)
        );
    }

    #[test]
    fn epoch_advance_rejects_u64_overflow_without_mutation() {
        let tmp = TempDir::new().unwrap();
        let target = target("products");
        let paths = publication_epoch_paths_for_target_path(&tmp.path().join("products"));
        fs::create_dir_all(paths.epoch.parent().unwrap()).unwrap();
        fs::write(&paths.epoch, u64::MAX.to_string()).unwrap();

        match compare_and_advance_publication_epoch(tmp.path(), &target, PublicationEpoch(u64::MAX))
        {
            Err(PublicationEpochError::Overflow { current }) => {
                assert_eq!(current, PublicationEpoch(u64::MAX));
            }
            other => panic!("expected overflow rejection, got {other:?}"),
        }
        assert_eq!(
            read_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpoch(u64::MAX)
        );
    }

    #[test]
    fn epoch_advance_io_failure_returns_typed_error_without_success() {
        let tmp = TempDir::new().unwrap();
        let target = target("products");
        let paths = publication_epoch_paths_for_target_path(&tmp.path().join("products"));
        fs::create_dir_all(&paths.temp).unwrap();

        match compare_and_advance_publication_epoch(tmp.path(), &target, PublicationEpoch(0)) {
            Err(PublicationEpochError::Io { path, source }) => {
                assert_eq!(path, paths.temp);
                assert!(matches!(
                    source.kind(),
                    io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
                ));
            }
            other => panic!("expected temp write I/O failure, got {other:?}"),
        }
        assert_eq!(
            read_publication_epoch(tmp.path(), &target).unwrap(),
            PublicationEpoch(0)
        );
    }

    #[cfg(unix)]
    fn symlink_dir(target: &Path, link: PathBuf) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn symlink_dir(target: &Path, link: PathBuf) -> io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }
}

#[test]
#[serial_test::serial(publication_epoch_open_lock_file_checkpoint_hook)]
fn metric_file_observation_does_not_hold_global_admission_registry() {
    let tmp = TempDir::new().unwrap();
    let products = target("metric_products");
    drop(
        try_validate_publication_epoch_admission(tmp.path(), &products, PublicationEpoch(0))
            .unwrap(),
    );
    let paths = super::publication_epoch_paths_for_target_path(&tmp.path().join(products.as_str()));
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let _hook = set_publication_epoch_open_lock_file_checkpoint_hook_for_test(move |path| {
        if path == paths.lock {
            started_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }
    });
    let reader_base = tmp.path().to_path_buf();
    let reader = std::thread::spawn(move || {
        super::epoch::try_lock_publication_observation(&reader_base, &products)
    });
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let other_base = tmp.path().to_path_buf();
    let (admitted_tx, admitted_rx) = mpsc::channel();
    let other = std::thread::spawn(move || {
        let result = super::fence_publication_admission(&other_base, &target("unrelated"));
        admitted_tx.send(result.is_ok()).unwrap();
    });
    let admitted_while_reader_paused = admitted_rx.recv_timeout(Duration::from_millis(100));
    release_tx.send(()).unwrap();
    assert!(reader.join().unwrap().unwrap().is_some());
    other.join().unwrap();
    assert_eq!(
        admitted_while_reader_paused.ok(),
        Some(true),
        "filesystem work must not block unrelated publication admission"
    );
}

#[test]
fn nonadvancing_fence_advances_only_when_publication_is_ready_without_unlocking() {
    let temp = TempDir::new().unwrap();
    let target = target("ready-only");
    let before = super::read_publication_epoch(temp.path(), &target).unwrap();
    let fence = super::fence_publication_admission(temp.path(), &target).unwrap();
    assert_eq!(
        super::read_publication_epoch(temp.path(), &target).unwrap(),
        before
    );
    assert!(super::publication_admission_is_fenced(temp.path(), &target));
    assert!(fence
        .advance_epoch(temp.path(), &self::target("other"), before)
        .is_err());
    let (previous, advanced) = fence.advance_epoch(temp.path(), &target, before).unwrap();
    assert_eq!(previous, before);
    assert_ne!(advanced, before);
    assert_eq!(
        super::read_publication_epoch(temp.path(), &target).unwrap(),
        advanced
    );
    assert!(
        super::publication_admission_is_fenced(temp.path(), &target),
        "advancing must retain the SAME admission guard"
    );
    drop(fence);
    assert!(!super::publication_admission_is_fenced(
        temp.path(),
        &target
    ));
}
