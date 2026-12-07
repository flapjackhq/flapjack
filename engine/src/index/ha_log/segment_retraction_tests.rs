//! A compensated failed task must not undo the local log's retained coordinates.
use super::*;
use crate::types::{Document, TaskStatus};
use serde_json::json;

struct PipelineOff(Option<std::ffi::OsString>);
impl PipelineOff {
    fn new() -> Self {
        let previous = std::env::var_os("FLAPJACK_HA_PIPELINE");
        std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
        Self(previous)
    }
}
impl Drop for PipelineOff {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var("FLAPJACK_HA_PIPELINE", value),
            None => std::env::remove_var("FLAPJACK_HA_PIPELINE"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn one_stage_compensation_after_verified_trim_preserves_segment_id_and_sequence() {
    let _credentials = tests::Credentials::local();
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = tests::capture_writer_fixture(root.path()).await;
    assert!(!log.config.pipeline_enabled());
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    // Put the completed metadata intent above id1, then retain it across a
    // later document commit, as on a real long-lived writer.
    oplog.rotate_segment_for_test().unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let task = manager
        .admit_ha_metadata_action_wait(
            "docs",
            &index,
            metadata::MetadataAction {
                operation: "settings".into(),
                payload: serde_json::to_value(crate::index::settings::IndexSettings::default())
                    .unwrap(),
                replay: None,
                client: None,
            },
            None,
        )
        .await
        .unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&json!({
                "objectID":"accepted", "marker":"before-failure"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let committed = oplog.committed_seq().unwrap().unwrap();
    oplog.rotate_segment_for_test().unwrap();
    let context = log.index_context("docs").unwrap();
    // Capture, upload and read back a real immutable archive and note before
    // using the production verified-snapshot trim owner.
    let capture = log
        .capture_snapshot_context(&manager, &context, &mut SnapshotMetrics::default())
        .await
        .unwrap();
    assert_eq!(capture.note.cursor.source_seq, committed);
    let archive = capture.stage.archive().unwrap();
    let mut note = capture.note.clone();
    note.snapshot_key = format!(
        "snapshots/unique-docs/{:020}-retraction.tar.gz",
        note.cursor.slot
    );
    note.snapshot_sha256 = sha256_file(archive.path()).unwrap();
    log.config
        .create(&note.snapshot_key, &std::fs::read(archive.path()).unwrap())
        .await
        .unwrap();
    log.config
        .create(
            &format!("{}.json", note.snapshot_key),
            &serde_json::to_vec(&note).unwrap(),
        )
        .await
        .unwrap();
    drop(capture.guard); // archive consumed the stage; release capture ownership
    log.refresh_snapshot_context(&manager, &context)
        .await
        .unwrap();
    let dir = root.path().join("docs/oplog");
    let retained: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.starts_with("segment_").then_some(name)
        })
        .collect();
    assert_eq!(retained, vec!["segment_0003.jsonl"]);
    assert_eq!(
        std::fs::metadata(dir.join("segment_0003.jsonl"))
            .unwrap()
            .len(),
        0
    );

    #[cfg(unix)]
    let active_inode = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir.join("segment_0003.jsonl"))
            .unwrap()
            .ino()
    };

    // Native commit/compensation does not own the uploader gate. Keep its
    // observer from turning the broken coordinates into a hold before their
    // native records and exact coordinates are inspected. A real upload can
    // hold this same gate across remote I/O while a native commit fails.
    let uploader_pause = context.upload.apply_gate.lock().await;
    let fault = crate::index::write_queue::fail_next_commit_for_test("docs");
    let failed = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&json!({
                "objectID":"rejected", "marker":"failed-batch"
            }))
            .unwrap()],
        )
        .unwrap();
    assert!(matches!(
        manager.wait_for_write_durable(&failed.id).await,
        Err(FlapjackError::Tantivy(_))
    ));
    assert!(fault.was_triggered());
    assert!(matches!(
        manager.get_task(&failed.id).unwrap().status,
        TaskStatus::Failed(_)
    ));
    assert!(manager.drain_all_write_queues().await.is_err());
    drop(fault);
    // The acknowledged native set remains intact; this regression concerns
    // coordinates and subsequent availability, not a synthetic lost ACK.
    assert_eq!(
        manager
            .get_document("docs", "accepted")
            .unwrap()
            .unwrap()
            .to_json()["marker"],
        "before-failure"
    );
    assert!(manager.get_document("docs", "rejected").unwrap().is_none());
    let tail = oplog.current_seq();
    let retained: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.starts_with("segment_").then_some(name)
        })
        .collect();
    println!("SEGMENT ID RESTART after real one-stage native failure: committed={committed}, tail={tail}, retained={retained:?}");
    assert_eq!(
        tail, committed,
        "compensation reset the retained sequence floor"
    );
    assert_eq!(
        retained,
        vec!["segment_0003.jsonl"],
        "compensation reused an older segment id"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::metadata(dir.join("segment_0003.jsonl"))
                .unwrap()
                .ino(),
            active_inode,
            "compensation must retain the active inode, not allocate a replacement under ENOSPC"
        );
    }
    drop(uploader_pause);
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&json!({
                "objectID":"later", "marker":"after-compensation"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let cursor = context.upload.journal.lock().await.cursor.clone();
    let bytes = log
        .config
        .get(&log_key("unique-docs", cursor.slot))
        .await
        .unwrap()
        .unwrap();
    let object: LogObject = serde_json::from_slice(&bytes).unwrap();
    let later = object
        .entries
        .iter()
        .find(|row| row.payload["objectID"] == "later")
        .unwrap();
    assert_eq!(
        later.seq,
        committed + 1,
        "next accepted row must upload at the next committed sequence"
    );
    assert_eq!(cursor.source_seq, committed + 1);
    assert!(context.upload.held.lock().unwrap().is_none());
    manager.graceful_shutdown().await;
    let config = log.config.clone();
    drop(context);
    drop(log);
    drop(manager);
    let reopened = IndexManager::new(root.path());
    reopened.enable_ha_log(config).await.unwrap();
    for (id, marker) in [
        ("accepted", "before-failure"),
        ("later", "after-compensation"),
    ] {
        assert_eq!(
            reopened
                .get_document("docs", id)
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            marker
        );
    }
    assert!(reopened.get_document("docs", "rejected").unwrap().is_none());
    reopened.graceful_shutdown().await;
}
