#![allow(deprecated)] // Command::cargo_bin — macro alternative requires same-package binary

//! Task reads across a real process restart: a kill in the middle of a commit,
//! and an earlier release run on the same folder in between.
mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::{http_request, RunningServer, TempDir};

const PUBLISH_TIMEOUT: Duration = Duration::from_secs(60);

fn records(prefix: &str, count: usize) -> Value {
    let requests: Vec<_> = (0..count)
        .map(|n| {
            json!({"action":"addObject","body":{"objectID": format!("{prefix}{n}"), "name": "Item"}})
        })
        .collect();
    json!({ "requests": requests })
}

/// The stock client's task read, as status and body.
fn read_task(server: &RunningServer, index: &str, task: i64) -> (u16, Value) {
    let response = http_request(
        server.bind_addr(),
        "GET",
        &format!("/1/indexes/{index}/task/{task}"),
        None,
    )
    .unwrap();
    (
        response.status,
        serde_json::from_str(&response.body).unwrap_or(Value::String(response.body)),
    )
}

fn published() -> (u16, Value) {
    (200, json!({"status":"published","pendingTask":false}))
}

fn version_store_journal(data_dir: &Path, index: &str) -> PathBuf {
    data_dir
        .join(index)
        .join("version_store")
        .join("versions.sqlite3-journal")
}

/// Design test 6: SIGKILL while a commit's version transaction is open leaves
/// a hot journal; after the restart the first request on the index, a read
/// of an older id, answers published. A kill can miss the open transaction,
/// so the run repeats until one lands in it (each run checks the answer).
#[test]
fn killed_during_a_commit_the_first_read_after_restart_answers_an_older_id_published() {
    const ATTEMPTS: usize = 5;
    for attempt in 1..=ATTEMPTS {
        let tmp = TempDir::new("fj_task_read_kill");
        let mut server = RunningServer::spawn_no_auth_auto_port(tmp.path());
        let older = server.add_documents_batch("docs", records("old", 1));
        server.wait_for_task_published("docs", older, PUBLISH_TIMEOUT);

        let bind_addr = server.bind_addr().to_string();
        let writer = std::thread::spawn(move || {
            let body = records("new", 10_000).to_string();
            let _ = http_request(&bind_addr, "POST", "/1/indexes/docs/batch", Some(&body));
        });
        let journal = version_store_journal(tmp.root(), "docs");
        let deadline = Instant::now() + PUBLISH_TIMEOUT;
        while !journal.exists() && !writer.is_finished() && Instant::now() < deadline {
            std::hint::spin_loop();
        }
        let mut hot = false;
        server.kill_inspect_and_restart_no_auth_auto_port(tmp.path(), || {
            hot = std::fs::metadata(&journal).is_ok_and(|meta| meta.len() > 0);
        });
        let _ = writer.join();

        assert_eq!(
            read_task(&server, "docs", older),
            published(),
            "attempt {attempt}: first read after the restart (journal left hot: {hot})"
        );
        if hot {
            println!("TASK_READ_KILL attempt={attempt} hot_journal=true first_read=published");
            return;
        }
    }
    panic!("fixture: no kill landed in an open version transaction in {ATTEMPTS} attempts");
}

/// Design test 8: an earlier release (no client task table) starts on a
/// folder this build wrote, writes, and stops; this build then still reads
/// its own earlier ids. The earlier release's ids read 404 once memory has
/// lost them: it kept no rows. Needs that release's binary:
/// `FLAPJACK_PREVIOUS_BIN=/path/to/flapjack cargo test ... -- --ignored`.
#[test]
#[ignore]
fn an_earlier_release_runs_on_the_folder_and_this_build_still_reads_its_ids() {
    let previous = PathBuf::from(
        std::env::var("FLAPJACK_PREVIOUS_BIN")
            .expect("FLAPJACK_PREVIOUS_BIN must name an earlier release's flapjack binary"),
    );
    let tmp = TempDir::new("fj_task_read_previous");
    let mut server = RunningServer::spawn_no_auth_auto_port(tmp.path());
    let ours = server.add_documents_batch("docs", records("a", 1));
    server.wait_for_task_published("docs", ours, PUBLISH_TIMEOUT);
    assert!(server.shutdown(PUBLISH_TIMEOUT).success());

    let mut earlier = RunningServer::spawn_no_auth_auto_port_with_executable(&previous, tmp.path());
    let theirs = earlier.add_documents_batch("docs", records("b", 1));
    earlier.wait_for_task_published("docs", theirs, PUBLISH_TIMEOUT);
    assert_eq!(read_task(&earlier, "docs", theirs), published());
    assert!(earlier.shutdown(PUBLISH_TIMEOUT).success());

    let mut server = RunningServer::spawn_no_auth_auto_port(tmp.path());
    assert_eq!(
        read_task(&server, "docs", ours),
        published(),
        "this build's id"
    );
    assert_eq!(
        read_task(&server, "docs", theirs).0,
        404,
        "the earlier release's id: it kept no row"
    );
    let hits = server.search("docs", json!({"query": ""}))["nbHits"].clone();
    assert_eq!(hits, json!(2), "both releases' records are served");
    let next = server.add_documents_batch("docs", records("c", 1));
    server.wait_for_task_published("docs", next, PUBLISH_TIMEOUT);
    assert!(server.shutdown(PUBLISH_TIMEOUT).success());
    let server = RunningServer::spawn_no_auth_auto_port(tmp.path());
    assert_eq!(read_task(&server, "docs", ours), published());
    assert_eq!(read_task(&server, "docs", next), published());
    println!(
        "TASK_READ_PREVIOUS_RELEASE previous={} ours=published theirs=404 next=published",
        previous.display()
    );
}
