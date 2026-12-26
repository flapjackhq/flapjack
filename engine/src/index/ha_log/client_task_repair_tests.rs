//! SQL-trim boundary regressions for a real acknowledged task. These unit
//! fixtures advance the existing bounded certificate writer in batches; the
//! separate HTTP retention test owns the canonical snapshot/restore proof.
use super::*;
use crate::index::version_store::{
    ClientTaskRead, ClientTaskRow, VersionStore, CLIENT_TASK_KEEP, CLIENT_TASK_TRIM_EVERY,
};

struct RetryMode(Option<std::ffi::OsString>);
impl RetryMode {
    fn on() -> Self {
        let old = std::env::var_os("FLAPJACK_HA_RETRY_RESULTS");
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
        Self(old)
    }
}
impl Drop for RetryMode {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", value),
            None => std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS"),
        }
    }
}

fn newer_rows(path: &Path, first: i64, count: usize, sequence: u64) {
    let rows: Vec<_> = (0..count)
        .map(|offset| ClientTaskRow {
            number: first + offset as i64,
            last_seq: sequence,
        })
        .collect();
    VersionStore::record_client_tasks(path, &rows).unwrap();
}

async fn trim_boundary(after_retry: bool) {
    let _credentials = Credentials::local();
    let _mode = RetryMode::on();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    let original = acknowledged_write(&writer, "original").await;
    let number = original.numeric_id;
    let sequence = original.ha_source_seq().unwrap();
    writer.graceful_shutdown().await;
    drop(writer);
    let writer = ha_engine(root.path(), &server, None).await;
    assert!(writer
        .ha_client_task(Some("docs"), &number.to_string())
        .is_err());
    let path = root.path().join("docs");
    newer_rows(&path, number + 1, CLIENT_TASK_KEEP, sequence);
    assert_eq!(
        VersionStore::read_client_task(&path, number),
        ClientTaskRead::Unknown
    );
    let pending = CLIENT_TASK_TRIM_EVERY - if after_retry { 2 } else { 1 };
    let next = number + CLIENT_TASK_KEEP as i64 + 1;
    newer_rows(&path, next, pending, sequence);
    writer.raise_ha_task_floor(next + pending as i64).unwrap();
    let log = writer.ha_log().unwrap();
    let context = log.index_context("docs").unwrap();
    // OFF performs neither repair nor registration, on this same missing row.
    std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS");
    repair_retry_task(&writer, &context, number, sequence).unwrap();
    assert_eq!(
        VersionStore::read_client_task(&path, number),
        ClientTaskRead::Unknown
    );
    assert!(writer
        .ha_client_task(Some("docs"), &number.to_string())
        .is_err());
    std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
    repair_retry_task(&writer, &context, number, sequence)
        .expect("a trim inside repair must repeat once instead of refusing the retry");
    if after_retry {
        // An actual later ordinary save reaches the next trim, between retry
        // and GET. Its fresh number is above the fixture's allocator floor.
        acknowledged_write(&writer, "ordinary-after-retry").await;
        assert_eq!(
            VersionStore::read_client_task(&path, number),
            ClientTaskRead::Unknown
        );
    } else {
        assert_eq!(
            VersionStore::read_client_task(&path, number),
            ClientTaskRead::Published(sequence),
            "the second repair must restore the row removed by the first repair's trim"
        );
    }
    assert_published_and_bounded(&writer, number, sequence, next + pending as i64 + 10);
    writer.graceful_shutdown().await;
}

fn assert_published_and_bounded(
    writer: &IndexManager,
    number: i64,
    sequence: u64,
    first_later: i64,
) {
    let resident = writer
        .ha_client_task(Some("docs"), &number.to_string())
        .expect("the GET handler's first lookup must survive SQL cleanup");
    assert_eq!(resident.ha_source_seq(), Some(sequence));
    assert!(writer.ha_log().unwrap().task_published(&resident).unwrap());
    // Recovered proof uses the ordinary 1,000-entry owner, not an unbounded
    // exception: later listed tasks evict it exactly as an ordinary task.
    for later in 0..crate::index::manager::MAX_TASKS_PER_TENANT {
        writer.register_ha_replayed_task(
            "docs",
            first_later + later as i64,
            sequence,
            writer
                .ha_log()
                .unwrap()
                .index_context("docs")
                .unwrap()
                .generation(),
        );
    }
    assert!(writer
        .ha_client_task(Some("docs"), &number.to_string())
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn recovered_task_survives_the_next_ordinary_save_sql_trim() {
    trim_boundary(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn recovered_task_repeats_once_when_repair_itself_trims() {
    trim_boundary(false).await;
}
