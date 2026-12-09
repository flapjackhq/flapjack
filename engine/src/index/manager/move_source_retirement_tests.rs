//! A moved source leaves the live namespace the way a deleted index does: one
//! rename into the retired area under the name's load lock, erased only after
//! the move's write fences are released. Readers of the source name see the
//! whole source or 404, never a partly erased folder.
use super::*;
use std::os::unix::fs::PermissionsExt;

/// `replaceAllObjects` moves a temporary index over the live one.
const SOURCE: &str = "products_tmp";
const DESTINATION: &str = "products";
const SOURCE_DOCS: usize = 300;

fn doc(n: usize) -> Document {
    Document {
        id: format!("doc-{n}"),
        fields: HashMap::from([(
            "title".to_string(),
            FieldValue::Text(format!("shoe number {n}")),
        )]),
    }
}

async fn seed(manager: &IndexManager, name: &str, count: usize) {
    manager.create_tenant(name).unwrap();
    manager
        .add_documents_sync(name, (0..count).map(doc).collect())
        .await
        .unwrap();
    // Drain the writer so nothing below writes into the tree.
    drop(manager.quiesce_tenant(&name.to_owned()).await.unwrap());
}

/// The HTTP move: an accepted pending task, run to its terminal record.
async fn pending_move(manager: &IndexManager) -> Result<()> {
    let accepted = manager.accept_pending_move(SOURCE, DESTINATION, true, None, None)?;
    let job = accepted.job.expect("first request runs the move");
    manager
        .move_index_for_task(
            SOURCE,
            DESTINATION,
            true,
            accepted.task_id,
            Some(job.signal),
        )
        .await
}

fn total(manager: &IndexManager, name: &str) -> Result<usize> {
    manager
        .search(name, "", None, None, 10)
        .map(|result| result.total)
}

/// What a client would get: the answer, or the HTTP status of the error.
fn answer<T>(result: Result<T>) -> std::result::Result<T, u16> {
    result.map_err(|error| error.status_code().as_u16())
}

/// An error a client may meet during a move: 404, or 503 with Retry-After.
fn allowed_error(error: &FlapjackError) -> bool {
    let status = error.status_code().as_u16();
    status == 404 || (status == 503 && error.retry_after().is_some())
}

fn retired_root(root: &Path) -> PathBuf {
    root.join(".retired_indexes")
}

async fn retired_erased(root: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let empty = std::fs::read_dir(retired_root(root))
            .map_or(true, |mut entries| entries.next().is_none());
        if empty {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A cold load holds the source's load lock while it opens the tree. The
/// move's source removal must wait for it, so the load opens the whole tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_source_removal_waits_for_a_load_holding_the_source_lock() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    seed(&manager, SOURCE, SOURCE_DOCS).await;
    seed(&manager, DESTINATION, 1).await;
    let source_path = root.path().join(SOURCE);

    let (held, holding) = mpsc::channel();
    let (release, releasing) = mpsc::channel::<()>();
    let loader = {
        let manager = Arc::clone(&manager);
        std::thread::spawn(move || {
            let load_lock = manager.tenant_load_lock(SOURCE);
            let _loading = load_lock.lock().unwrap();
            held.send(()).unwrap();
            let _ = releasing.recv_timeout(Duration::from_secs(30));
            // What the load opens before it lets go of the lock.
            Index::open(&source_path)
                .map(|index| index.reader().searcher().num_docs() as usize)
                .map_err(|error| error.to_string())
        })
    };
    holding.recv_timeout(Duration::from_secs(10)).unwrap();
    let mover = Arc::clone(&manager);
    let mut moving = tokio::spawn(async move { pending_move(&mover).await });
    // A small move finishes well inside this window unless it waits.
    let finished_during_load = tokio::time::timeout(Duration::from_secs(3), &mut moving)
        .await
        .is_ok();
    release.send(()).unwrap();
    let loaded_docs = loader.join().unwrap();

    assert_eq!(
        (finished_during_load, loaded_docs),
        (false, Ok(SOURCE_DOCS)),
        "(move finished while a load held the source lock, documents the load opened)"
    );
    moving.await.unwrap().unwrap();
    assert_eq!(answer(total(&manager, SOURCE)), Err(404));
    assert_eq!(answer(total(&manager, DESTINATION)), Ok(SOURCE_DOCS));
    assert!(retired_erased(root.path()).await);
    manager.graceful_shutdown().await;
}

/// The erase of the old source tree is not part of the write refusal: when
/// it starts, both names accept writes again and the source name is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_source_erase_starts_after_write_fences_release() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    seed(&manager, SOURCE, SOURCE_DOCS).await;
    seed(&manager, DESTINATION, 1).await;
    let observed = Arc::new(std::sync::Mutex::new(None));
    let seen = Arc::clone(&observed);
    let base = root.path().to_path_buf();
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, kind| {
        if tenant == SOURCE && kind == "move-source-before-remove" {
            let fenced = |name: &str| {
                publication::publication_admission_is_fenced(
                    &base,
                    &publication::PublicationTarget::new(name).unwrap(),
                )
            };
            *seen.lock().unwrap() = Some((
                fenced(SOURCE),
                fenced(DESTINATION),
                base.join(SOURCE).exists(),
            ));
        }
    }));

    pending_move(&manager).await.unwrap();
    assert!(retired_erased(root.path()).await);

    assert_eq!(
        *observed.lock().unwrap(),
        Some((false, false, false)),
        "(source fenced, destination fenced, source still live) as the erase starts"
    );
    assert_eq!(answer(total(&manager, DESTINATION)), Ok(SOURCE_DOCS));
    manager.graceful_shutdown().await;
}

/// Put back write permission on every `oplog` folder the test locked.
fn unlock_oplogs(root: &Path) {
    let mut folders = vec![root.join(SOURCE).join("oplog")];
    if let Ok(entries) = std::fs::read_dir(retired_root(root)) {
        folders.extend(entries.flatten().map(|entry| entry.path().join("oplog")));
    }
    for folder in folders.into_iter().filter(|folder| folder.is_dir()) {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// The erase fails partway (a folder whose entries cannot be removed). The
/// source name still answers 404, the half-erased tree stays out of the live
/// namespace, and the next start erases it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_source_erase_failure_answers_404_and_restart_erases_leftover() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    seed(&manager, SOURCE, SOURCE_DOCS).await;
    seed(&manager, DESTINATION, 1).await;
    let oplog = root.path().join(SOURCE).join("oplog");
    assert!(oplog.is_dir());
    let (failed, failing) = mpsc::channel();
    let failed = std::sync::Mutex::new(failed);
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, kind| {
        if tenant == SOURCE && kind == "move-source-cleanup-failed" {
            let _ = failed.lock().unwrap().send(());
        }
    }));
    std::fs::set_permissions(&oplog, std::fs::Permissions::from_mode(0o500)).unwrap();

    let moved = pending_move(&manager).await;
    let erase_failed = failing.recv_timeout(Duration::from_secs(10)).is_ok();
    let search = answer(total(&manager, SOURCE));
    let write = answer(manager.add_documents(SOURCE, vec![doc(0)]).map(|_| ()));
    let leftover_retired = !retired_erased_now(root.path());
    unlock_oplogs(root.path());

    assert_eq!(
        (moved.is_ok(), erase_failed, search, write, leftover_retired),
        (true, true, Err(404), Err(404), true),
        "(move published, erase failed, source search, source write, leftover in retired area)"
    );
    assert!(!root.path().join(SOURCE).exists());

    manager.graceful_shutdown().await;
    drop(manager);
    let restarted = IndexManager::new(root.path());
    restarted.repair_publications_before_serve().unwrap();
    assert!(retired_erased_now(root.path()));
    assert_eq!(answer(total(&restarted, SOURCE)), Err(404));
    assert_eq!(answer(total(&restarted, DESTINATION)), Ok(SOURCE_DOCS));
    restarted.graceful_shutdown().await;
}

fn retired_erased_now(root: &Path) -> bool {
    std::fs::read_dir(retired_root(root)).map_or(true, |mut entries| entries.next().is_none())
}

async fn await_rounds(rounds: &AtomicUsize, at_least: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rounds.load(AtomicOrdering::SeqCst) < at_least {
        assert!(Instant::now() < deadline, "the read/write loop stalled");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Searches and writes on the source name, in a loop through the whole move
/// and its cleanup: each answer is the whole source, 404, or 503 with
/// Retry-After, and once the source answers 404 it never answers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_source_reads_and_writes_see_whole_source_or_404_through_move() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    seed(&manager, SOURCE, SOURCE_DOCS).await;
    seed(&manager, DESTINATION, 1).await;
    let rounds = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    // Hold the erase until the loop has run against the cleanup for a while.
    let held_rounds = Arc::clone(&rounds);
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, kind| {
        if tenant == SOURCE && kind == "move-source-before-remove" {
            let until = held_rounds.load(AtomicOrdering::SeqCst) + 20;
            let deadline = Instant::now() + Duration::from_secs(10);
            while held_rounds.load(AtomicOrdering::SeqCst) < until && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }));
    let looper = {
        let manager = Arc::clone(&manager);
        let rounds = Arc::clone(&rounds);
        let stop = Arc::clone(&stop);
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            // Loads start the write queue's worker on this runtime.
            let _runtime = runtime.enter();
            let mut violations = Vec::new();
            let mut gone = false;
            while !stop.load(AtomicOrdering::SeqCst) {
                match total(&manager, SOURCE) {
                    Ok(found) if found == SOURCE_DOCS && !gone => {}
                    Ok(found) => violations.push(format!("search answered {found} (gone={gone})")),
                    Err(error) if allowed_error(&error) => {
                        gone |= error.status_code().as_u16() == 404;
                    }
                    Err(error) => violations.push(format!("search: {error}")),
                }
                // Upsert an existing record and wait for it, as a client
                // does: the source keeps its count.
                match runtime.block_on(manager.add_documents_sync(SOURCE, vec![doc(0)])) {
                    Ok(()) if !gone => {}
                    Ok(()) => violations.push("write accepted after 404".to_string()),
                    Err(error) if allowed_error(&error) => {}
                    Err(error) => violations.push(format!("write: {error}")),
                }
                rounds.fetch_add(1, AtomicOrdering::SeqCst);
            }
            // The first few say what went wrong; the count says how often.
            let count = violations.len();
            violations.truncate(6);
            (count, violations, gone)
        })
    };
    await_rounds(&rounds, 5).await;

    pending_move(&manager).await.unwrap();
    assert!(retired_erased(root.path()).await);
    await_rounds(&rounds, rounds.load(AtomicOrdering::SeqCst) + 5).await;
    stop.store(true, AtomicOrdering::SeqCst);
    let (count, violations, gone) = looper.join().unwrap();

    assert_eq!(
        (count, violations, gone),
        (0, Vec::<String>::new(), true),
        "(violations, first violations, source answered 404 at the end)"
    );
    assert_eq!(answer(total(&manager, DESTINATION)), Ok(SOURCE_DOCS));
    manager.graceful_shutdown().await;
}

/// The ordinary move has published and renamed its source, but its background
/// erase has not begun. Kill that process and require startup to erase the
/// known leftover while preserving every destination record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_move_killed_before_retired_source_erase_is_swept_on_restart() {
    use std::process::{Command, Stdio};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    #[cfg(feature = "s3-snapshots")]
    assert!(manager.ha_log().is_none());
    seed(&manager, SOURCE, SOURCE_DOCS).await;
    seed(&manager, DESTINATION, 1).await;
    manager.graceful_shutdown().await;
    drop(manager);

    let log_path = root.path().join(".move-retire-child.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child_test = format!(
        "{}::ordinary_move_retired_source_crash_child",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = Child(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", &child_test, "--nocapture"])
            .env("FLAPJACK_MOVE_RETIRED_CRASH_ROOT", root.path())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    let ready = root.path().join(".move-retire-ready.json");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before erase checkpoint: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "move never reached retired-source erase checkpoint"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let retired: PathBuf = serde_json::from_slice(&std::fs::read(&ready).unwrap()).unwrap();
    assert_eq!(
        retired.parent(),
        Some(root.path().join(".retired_indexes").as_path())
    );
    assert!(
        retired.join("meta.json").is_file(),
        "retired source must exist before kill"
    );
    assert!(!root.path().join(SOURCE).exists());
    child.0.kill().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    assert!(
        retired.exists(),
        "the killed process did not erase this known source tree"
    );

    let restarted = IndexManager::new(root.path());
    assert!(
        !retired.exists(),
        "startup must erase the exact leftover, not merely hide its live name"
    );
    assert!(std::fs::read_dir(root.path().join(".retired_indexes"))
        .unwrap()
        .next()
        .is_none());
    assert!(!root.path().join(SOURCE).exists());
    assert_eq!(answer(total(&restarted, SOURCE)), Err(404));
    assert_eq!(answer(total(&restarted, DESTINATION)), Ok(SOURCE_DOCS));
    for n in 0..SOURCE_DOCS {
        let record = restarted
            .get_document(DESTINATION, &doc(n).id)
            .unwrap()
            .unwrap();
        assert_eq!(record.id, doc(n).id);
        match record.fields.get("title") {
            Some(FieldValue::Text(title)) => assert_eq!(title, &format!("shoe number {n}")),
            other => panic!("destination doc-{n} title differs: {other:?}"),
        }
    }
    restarted.graceful_shutdown().await;
}

#[test]
#[ignore = "subprocess helper for ordinary move retirement crash test"]
fn ordinary_move_retired_source_crash_child() {
    let Ok(root) = std::env::var("FLAPJACK_MOVE_RETIRED_CRASH_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let manager = IndexManager::new(&root);
        #[cfg(feature = "s3-snapshots")]
        assert!(manager.ha_log().is_none());
        let checkpoint_root = root.clone();
        let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, kind| {
            if tenant == SOURCE && kind == "move-source-before-remove" {
                let folders: Vec<_> = std::fs::read_dir(checkpoint_root.join(".retired_indexes"))
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect();
                assert_eq!(folders.len(), 1);
                crate::index::utils::atomic_write(
                    &checkpoint_root.join(".move-retire-ready.json"),
                    &serde_json::to_vec(&folders[0]).unwrap(),
                )
                .unwrap();
                loop {
                    std::thread::park();
                }
            }
        }));
        manager.move_index(SOURCE, DESTINATION).await.unwrap();
        tokio::time::sleep(Duration::from_secs(40)).await;
        panic!("parent did not kill child at retired-source erase checkpoint");
    });
}
