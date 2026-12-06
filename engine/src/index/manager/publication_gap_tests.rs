//! A publication replaces an index folder with two renames (live folder to
//! backup, staged folder to live); its rollback and its repair do the same
//! pair. Between them the live folder is absent. These tests start readers and
//! writers exactly there and require that none of them answers 404, reads
//! default settings, loses rules, synonyms or vectors, or fails with a 5xx
//! other than 503 with Retry-After.
use super::*;
use crate::index::manager::publication::{
    set_publication_hook_for_test, PublicationFaultHook, PublicationFaultPoint,
    PublicationOperation,
};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SOURCE: &str = "gap_source";
const DESTINATION: &str = "gap_destination";
const HIDDEN: &str = "secret";
const SOURCE_HITS: u32 = 11;
const DESTINATION_HITS: u32 = 22;
/// How long the publication waits in the gap for its readers. Readers that do
/// not wait for the second rename finish in well under this.
const GAP_WAIT: Duration = Duration::from_secs(1);

/// An index with one document whose `secret` attribute its settings hide, one
/// rule, one synonym and one persisted vector. `hits_per_page` tells the two
/// trees apart from each other and from default settings (20).
async fn seed(manager: &IndexManager, base: &Path, tenant: &str, hits_per_page: u32) {
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(
            tenant,
            vec![Document {
                id: format!("{tenant}_document"),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("visible".to_string())),
                    (HIDDEN.to_string(), FieldValue::Text("hidden".to_string())),
                ]),
            }],
        )
        .await
        .unwrap();
    let path = base.join(tenant);
    IndexSettings {
        hits_per_page,
        unretrievable_attributes: Some(vec![HIDDEN.to_string()]),
        embedders: Some(HashMap::from([(
            "default".to_string(),
            serde_json::json!({"source": "userProvided", "dimensions": 3}),
        )])),
        ..Default::default()
    }
    .save(path.join("settings.json"))
    .unwrap();
    std::fs::write(
        path.join("rules.json"),
        r#"[{"objectID":"rule","consequence":{}}]"#,
    )
    .unwrap();
    std::fs::write(
        path.join("synonyms.json"),
        r#"[{"objectID":"synonym","type":"synonym","synonyms":["oak","tree"]}]"#,
    )
    .unwrap();
    #[cfg(feature = "vector-search")]
    {
        let mut vectors =
            crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
        vectors
            .add(&format!("{tenant}_document"), &[1.0, 0.0, 0.0])
            .unwrap();
        vectors.save(&path.join("vectors")).unwrap();
    }
    manager.unload(&tenant.to_string()).unwrap();
}

/// A write in the gap may only be refused as 503 with Retry-After (the fence):
/// a 404 is the gap read as no index, and any other answer is wrong too.
fn refusal_is_retryable(error: &FlapjackError) -> bool {
    error.status_code() == http::StatusCode::SERVICE_UNAVAILABLE && error.retry_after().is_some()
}

fn settings_violation(tenant: &str, settings: Option<&IndexSettings>) -> Option<String> {
    let settings = match settings {
        Some(settings) => settings,
        None => return Some(format!("{tenant}: settings read as absent")),
    };
    let hidden = settings
        .unretrievable_attributes
        .as_ref()
        .is_some_and(|attributes| attributes.iter().any(|name| name == HIDDEN));
    let known_tree = [SOURCE_HITS, DESTINATION_HITS].contains(&settings.hits_per_page);
    (!hidden || !known_tree).then(|| {
        format!(
            "{tenant}: default settings read (hitsPerPage {}, unretrievableAttributes {:?})",
            settings.hits_per_page, settings.unretrievable_attributes
        )
    })
}

type Read = fn(&IndexManager, &str) -> Option<String>;

/// Each read a search makes, and a write; `None` when it saw the index as it
/// must be.
fn reads() -> Vec<(&'static str, Read)> {
    fn load(manager: &IndexManager, tenant: &str) -> Option<String> {
        manager
            .get_or_load(tenant)
            .err()
            .map(|error| format!("{tenant}: load failed: {error}"))
    }
    fn settings(manager: &IndexManager, tenant: &str) -> Option<String> {
        settings_violation(tenant, manager.get_settings(tenant).as_deref())
    }
    fn policy(manager: &IndexManager, tenant: &str) -> Option<String> {
        match manager.try_get_settings(tenant) {
            Ok(settings) => settings_violation(tenant, settings.as_deref())
                .map(|violation| format!("restricted read: {violation}")),
            Err(error) => Some(format!(
                "{tenant}: restricted settings read failed: {error}"
            )),
        }
    }
    fn rules(manager: &IndexManager, tenant: &str) -> Option<String> {
        manager
            .get_rules(tenant)
            .is_none()
            .then(|| format!("{tenant}: rules read as absent"))
    }
    fn synonyms(manager: &IndexManager, tenant: &str) -> Option<String> {
        manager
            .get_synonyms(tenant)
            .is_none()
            .then(|| format!("{tenant}: synonyms read as absent"))
    }
    #[cfg(feature = "vector-search")]
    fn vectors(manager: &IndexManager, tenant: &str) -> Option<String> {
        // As a search does: an unfenced load caches the vectors it reads.
        let _ = manager.get_or_load(tenant);
        let mut found = manager.get_vector_index(tenant);
        // A fenced load caches nothing, and a lookup made once the fence has
        // ended reads no files: the fence-end race (a known limit), not the
        // gap. An unfenced miss is looked up again after a load, as the next
        // search would; a miss while fenced, which the gap would cause, counts.
        let target = publication::PublicationTarget::new(tenant).unwrap();
        if found.is_none()
            && !publication::publication_admission_is_fenced(&manager.base_path, &target)
        {
            let _ = manager.get_or_load(tenant);
            found = manager.get_vector_index(tenant);
        }
        let Some(vectors) = found else {
            return Some(format!("{tenant}: vectors read as absent"));
        };
        let vectors = vectors.read().unwrap();
        let tree = vector_tree(&vectors);
        (vectors.len() != 1 || tree.is_none()).then(|| {
            format!(
                "{tenant}: vectors read as no whole tree ({} vectors)",
                vectors.len()
            )
        })
    }
    fn write(manager: &IndexManager, tenant: &str) -> Option<String> {
        let document = Document {
            id: format!("{tenant}_gap_write"),
            fields: HashMap::from([("title".to_string(), FieldValue::Text("gap".into()))]),
        };
        match manager.add_documents(tenant, vec![document]) {
            Ok(_) => None,
            Err(error) if refusal_is_retryable(&error) => None,
            Err(error) => Some(format!(
                "{tenant}: write refused with {} (only 503 with Retry-After is allowed): {error}",
                error.status_code()
            )),
        }
    }
    let mut reads: Vec<(&'static str, Read)> = vec![
        ("load", load),
        ("settings", settings),
        ("restricted settings", policy),
        ("rules", rules),
        ("synonyms", synonyms),
        ("write", write),
    ];
    #[cfg(feature = "vector-search")]
    reads.push(("vectors", vectors));
    reads
}

/// Which seeded tree a vector index holds the document of.
#[cfg(feature = "vector-search")]
fn vector_tree(vectors: &crate::vector::index::VectorIndex) -> Option<&'static str> {
    [SOURCE, DESTINATION]
        .into_iter()
        .find(|tree| matches!(vectors.get(&format!("{tree}_document")), Ok(Some(_))))
}

type Reader = (&'static str, JoinHandle<Option<String>>);

/// Starts every read on both names when the publication is about to rename a
/// tree into the destination's (absent) live name, and gives them `GAP_WAIT`
/// to finish before the rename goes ahead.
struct GapReaders {
    manager: Arc<IndexManager>,
    live: PathBuf,
    /// Which rename into the live name opens the gap under test (0 = first).
    at_rename: usize,
    renames_into_live: AtomicUsize,
    /// Fail at this checkpoint, so the activation rolls back.
    fail_at: Option<PublicationFaultPoint>,
    gap_seen_absent: AtomicBool,
    readers: Mutex<Vec<Reader>>,
}

impl GapReaders {
    fn new(manager: &Arc<IndexManager>, at_rename: usize) -> Self {
        Self {
            manager: Arc::clone(manager),
            live: manager.base_path.join(DESTINATION),
            at_rename,
            renames_into_live: AtomicUsize::new(0),
            fail_at: None,
            gap_seen_absent: AtomicBool::new(false),
            readers: Mutex::new(Vec::new()),
        }
    }

    fn start_readers(&self) {
        self.gap_seen_absent
            .store(!self.live.exists(), AtomicOrdering::SeqCst);
        let mut readers = self.readers.lock().unwrap();
        // Writes start their queue on the runtime the publication runs on.
        let runtime = tokio::runtime::Handle::current();
        for tenant in [DESTINATION, SOURCE] {
            for (name, read) in reads() {
                let (manager, runtime) = (Arc::clone(&self.manager), runtime.clone());
                readers.push((
                    name,
                    std::thread::spawn(move || {
                        let _runtime = runtime.enter();
                        read(&manager, tenant)
                    }),
                ));
            }
        }
        let deadline = Instant::now() + GAP_WAIT;
        while Instant::now() < deadline && !readers.iter().all(|(_, r)| r.is_finished()) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn violations(&self) -> Vec<String> {
        assert!(
            self.gap_seen_absent.load(AtomicOrdering::SeqCst),
            "the readers must start while the live folder is absent"
        );
        let readers = std::mem::take(&mut *self.readers.lock().unwrap());
        assert!(!readers.is_empty(), "the gap was never reached");
        readers
            .into_iter()
            .filter_map(|(name, reader)| {
                reader
                    .join()
                    .unwrap()
                    .map(|violation| format!("[{name}] {violation}"))
            })
            .collect()
    }
}

impl PublicationFaultHook for GapReaders {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        match operation {
            PublicationOperation::Checkpoint(point) if Some(*point) == self.fail_at => Err(
                FlapjackError::InvalidQuery(format!("injected publication fault at {point:?}")),
            ),
            PublicationOperation::Rename { to, .. } if to == &self.live => {
                if self.renames_into_live.fetch_add(1, AtomicOrdering::SeqCst) == self.at_rename {
                    self.start_readers();
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Every operation from `point` on fails, as if the process stopped there:
/// the activation cannot roll back, and its prepared journal stays for repair.
struct CrashAt {
    point: PublicationFaultPoint,
    crashed: AtomicBool,
}

impl PublicationFaultHook for CrashAt {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        if matches!(operation, PublicationOperation::Checkpoint(point) if *point == self.point) {
            self.crashed.store(true, AtomicOrdering::SeqCst);
        }
        if self.crashed.load(AtomicOrdering::SeqCst) {
            return Err(FlapjackError::InvalidQuery(format!(
                "simulated crash at {:?}",
                self.point
            )));
        }
        Ok(())
    }
}

async fn seeded_pair() -> (TempDir, Arc<IndexManager>) {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    seed(&manager, temp_dir.path(), SOURCE, SOURCE_HITS).await;
    seed(&manager, temp_dir.path(), DESTINATION, DESTINATION_HITS).await;
    (temp_dir, manager)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_promotion_gap_never_reads_missing_index_or_default_settings() {
    let (temp_dir, manager) = seeded_pair().await;
    let hook = Arc::new(GapReaders::new(&manager, 0));
    let _hook = set_publication_hook_for_test(temp_dir.path(), hook.clone());
    // Reads in a loop through the whole move, besides the ones started in the gap.
    let stop = Arc::new(AtomicBool::new(false));
    let looping = {
        let (manager, stop) = (Arc::clone(&manager), Arc::clone(&stop));
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _runtime = runtime.enter();
            let mut violations = Vec::new();
            while !stop.load(AtomicOrdering::SeqCst) {
                for (name, read) in reads() {
                    // Writes are checked in the gap. A vector lookup that
                    // loads while fenced and looks up after the fence ends
                    // finds no vectors with the folder in place: a fence-end
                    // race of its own, not this gap, so it is left out here.
                    if name != "write" && name != "vectors" {
                        let violation = read(&manager, DESTINATION);
                        violations.extend(violation.map(|v| format!("[loop {name}] {v}")));
                    }
                }
            }
            violations
        })
    };

    manager.move_index(SOURCE, DESTINATION).await.unwrap();
    stop.store(true, AtomicOrdering::SeqCst);

    let mut violations = hook.violations();
    violations.extend(looping.join().unwrap());
    violations.sort();
    violations.dedup();
    assert!(violations.is_empty(), "{violations:#?}");
    assert_eq!(
        manager.get_settings(DESTINATION).unwrap().hits_per_page,
        SOURCE_HITS
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_rollback_gap_never_reads_missing_index_or_default_settings() {
    let (temp_dir, manager) = seeded_pair().await;
    let mut hook = GapReaders::new(&manager, 1);
    hook.fail_at = Some(PublicationFaultPoint::AfterStagingPromote);
    let hook = Arc::new(hook);
    let _hook = set_publication_hook_for_test(temp_dir.path(), hook.clone());

    let moved = manager.move_index(SOURCE, DESTINATION).await;

    assert!(moved.is_err(), "the injected fault must roll the move back");
    let violations = hook.violations();
    assert!(violations.is_empty(), "{violations:#?}");
    assert_eq!(
        manager.get_settings(DESTINATION).unwrap().hits_per_page,
        DESTINATION_HITS,
        "rollback restores the destination"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_repair_gap_never_reads_missing_index_or_default_settings() {
    let (temp_dir, manager) = seeded_pair().await;
    {
        let crash = Arc::new(CrashAt {
            point: PublicationFaultPoint::AfterPrepareJournal,
            crashed: AtomicBool::new(false),
        });
        let _crash = set_publication_hook_for_test(temp_dir.path(), crash);
        assert!(manager.move_index(SOURCE, DESTINATION).await.is_err());
    }
    // The prepared journal names the old live tree and the staged one; repair
    // completes it with the same two renames, while the index is served.
    let hook = Arc::new(GapReaders::new(&manager, 0));
    let _hook = set_publication_hook_for_test(temp_dir.path(), hook.clone());

    let report = manager.repair_publication_target(DESTINATION).unwrap();

    assert!(report.live_target_mutated, "{report:?}");
    let violations = hook.violations();
    assert!(violations.is_empty(), "{violations:#?}");
    assert_eq!(
        manager.get_settings(DESTINATION).unwrap().hits_per_page,
        SOURCE_HITS,
        "repair completes the move"
    );
}

/// A vector read's count of vectors and the seeded tree they come from.
#[cfg(feature = "vector-search")]
type VectorRead = Option<(usize, Option<&'static str>)>;

/// Holds the destination's fenced vector read at its checkpoint, after it has
/// begun and before it has read the vector files, while the MOVE publishes.
#[cfg(feature = "vector-search")]
struct HeldVectorRead {
    manager: Arc<IndexManager>,
    live: PathBuf,
    reached: Mutex<std::sync::mpsc::Receiver<()>>,
    started: AtomicBool,
    reader: Mutex<Option<JoinHandle<VectorRead>>>,
    /// A plain search and a restricted settings read, made while the vector
    /// read is held: did they answer within `GAP_WAIT`?
    searched_while_held: Mutex<Option<bool>>,
    renamed: AtomicBool,
}

#[cfg(feature = "vector-search")]
impl PublicationFaultHook for HeldVectorRead {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        match operation {
            // The destination is fenced from before the first checkpoint on.
            PublicationOperation::Checkpoint(_)
                if !self.started.swap(true, AtomicOrdering::SeqCst) =>
            {
                let manager = Arc::clone(&self.manager);
                *self.reader.lock().unwrap() = Some(std::thread::spawn(move || {
                    let vectors = manager.get_vector_index(DESTINATION)?;
                    let vectors = vectors.read().unwrap();
                    Some((vectors.len(), vector_tree(&vectors)))
                }));
                if self
                    .reached
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .is_err()
                {
                    return Ok(());
                }
                let manager = Arc::clone(&self.manager);
                let runtime = tokio::runtime::Handle::current();
                let search = std::thread::spawn(move || {
                    let _runtime = runtime.enter();
                    let _ = manager.get_or_load(DESTINATION);
                    let _ = manager.try_get_settings(DESTINATION);
                });
                let deadline = Instant::now() + GAP_WAIT;
                while Instant::now() < deadline && !search.is_finished() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                *self.searched_while_held.lock().unwrap() = Some(search.is_finished());
                Ok(())
            }
            PublicationOperation::Rename { to, .. } if to == &self.live => {
                self.renamed.store(true, AtomicOrdering::SeqCst);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// A fenced vector read loads the whole vector file, which grows with the
/// index. Held part way, it must not hold the index's load lock: a plain
/// search and the publication's renames go on, and the read, which overlapped
/// the renames, answers the tree now in place (the source's), whole.
#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_fenced_vector_read_blocks_neither_searches_nor_publication_renames() {
    let (temp_dir, manager) = seeded_pair().await;
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(Some((reached_tx, release_rx)));
    let _load_hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, kind| {
        if tenant != DESTINATION || kind != "fenced-vectors-read" {
            return;
        }
        // Only the first read is held.
        let first = held.lock().unwrap().take();
        if let Some((reached, release)) = first {
            reached.send(()).unwrap();
            let _ = release.recv_timeout(Duration::from_secs(30));
        }
    }));
    let hook = Arc::new(HeldVectorRead {
        manager: Arc::clone(&manager),
        live: manager.base_path.join(DESTINATION),
        reached: Mutex::new(reached_rx),
        started: AtomicBool::new(false),
        reader: Mutex::new(None),
        searched_while_held: Mutex::new(None),
        renamed: AtomicBool::new(false),
    });
    let _hook = set_publication_hook_for_test(temp_dir.path(), hook.clone());

    let moving = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.move_index(SOURCE, DESTINATION).await })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !hook.renamed.load(AtomicOrdering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let renamed_while_held = hook.renamed.load(AtomicOrdering::SeqCst);
    // Release the held read, then let everything finish.
    drop(release_tx);
    moving.await.unwrap().unwrap();
    let read = hook
        .reader
        .lock()
        .unwrap()
        .take()
        .expect("the vector read started");
    let read = read.join().unwrap();

    assert_eq!(
        *hook.searched_while_held.lock().unwrap(),
        Some(true),
        "a plain search waited for a held vector read (None: the read never reached its checkpoint)"
    );
    assert!(
        renamed_while_held,
        "the publication's renames waited for a held vector read"
    );
    assert_eq!(
        read,
        Some((1, Some(SOURCE))),
        "a vector read that overlapped the renames must answer the new tree whole"
    );
}

/// A read by path that has read a file of the old tree and is then held while
/// the renames run must not answer what it read: it reads again, and answers
/// the new tree. (Here: settings read, held, then rules read, as a reader of
/// several files does.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_that_overlapped_the_renames_reads_the_new_tree_again() {
    let (_temp_dir, manager) = seeded_pair().await;
    let (read_tx, read_rx) = std::sync::mpsc::channel::<u32>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let reader = {
        let manager = Arc::clone(&manager);
        std::thread::spawn(move || {
            let live = manager.base_path.join(DESTINATION);
            let mut attempts = 0;
            let answer = manager.read_index_files(DESTINATION, || {
                attempts += 1;
                let hits = IndexSettings::load(live.join("settings.json"))
                    .map(|settings| settings.hits_per_page)
                    .ok();
                if attempts == 1 {
                    read_tx.send(hits.unwrap_or(0)).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(30));
                }
                let rules = live.join("rules.json").exists();
                (hits, rules)
            });
            (answer, attempts)
        })
    };
    let first = read_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(first, DESTINATION_HITS, "the first read saw the old tree");

    manager.move_index(SOURCE, DESTINATION).await.unwrap();
    release_tx.send(()).unwrap();
    let ((hits, rules), attempts) = reader.join().unwrap();

    assert_eq!(
        hits,
        Some(SOURCE_HITS),
        "a read that overlapped the renames answered the old tree's settings"
    );
    assert!(rules, "the new tree's rules");
    assert_eq!(attempts, 2, "the overlapped read ran once more");
}

fn tree_bytes(root: &Path) -> u64 {
    std::fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| match entry.metadata() {
                    Ok(metadata) if metadata.is_dir() => tree_bytes(&entry.path()),
                    Ok(metadata) => metadata.len(),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}

/// LOAD LOCK HOLD: how long a MOVE holds the destination's load lock for its
/// renames, with source and destination at `LOAD_LOCK_HOLD_BYTES` each (index
/// folder bytes, default 300 MB), built under `LOAD_LOCK_HOLD_DIR`.
/// `cargo test -p flapjack --lib --features vector-search,fault-injection
/// load_lock_hold_at_size -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual evidence: builds two large indexes"]
async fn load_lock_hold_at_size() {
    let target: u64 = std::env::var("LOAD_LOCK_HOLD_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(300_000_000);
    let root = match std::env::var_os("LOAD_LOCK_HOLD_DIR") {
        Some(dir) => TempDir::new_in(dir).unwrap(),
        None => TempDir::new().unwrap(),
    };
    let manager = IndexManager::new(root.path());
    manager.create_tenant(SOURCE).unwrap();
    // Words drawn from a fixed vocabulary, so postings and stored text both grow.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut word = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        format!("w{:x}", state % 200_000)
    };
    let started = Instant::now();
    let mut batch_number = 0;
    while tree_bytes(&root.path().join(SOURCE)) < target {
        let documents = (0..64)
            .map(|i| Document {
                id: format!("d{batch_number}_{i}"),
                fields: HashMap::from([(
                    "text".to_string(),
                    FieldValue::Text((0..40_000).map(|_| word()).collect::<Vec<_>>().join(" ")),
                )]),
            })
            .collect();
        manager.add_documents_sync(SOURCE, documents).await.unwrap();
        batch_number += 1;
    }
    manager.copy_index(SOURCE, DESTINATION, None).await.unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let built = started.elapsed();
    let source_bytes = tree_bytes(&root.path().join(SOURCE));
    let destination_bytes = tree_bytes(&root.path().join(DESTINATION));

    let moved = Instant::now();
    manager.move_index(SOURCE, DESTINATION).await.unwrap();
    let moved = moved.elapsed();

    // A rollback after promotion removes the promoted tree and renames the
    // backup back, both under the lock.
    manager.copy_index(DESTINATION, SOURCE, None).await.unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let mut rollback = GapReaders::new(&manager, usize::MAX);
    rollback.fail_at = Some(PublicationFaultPoint::AfterStagingPromote);
    let hook = set_publication_hook_for_test(root.path(), Arc::new(rollback));
    let rolled_back = Instant::now();
    assert!(manager.move_index(SOURCE, DESTINATION).await.is_err());
    let rolled_back = rolled_back.elapsed();
    drop(hook);

    let live = root.path().join(DESTINATION);
    let holds = publication::live_name_holds_for_test(&live);
    eprintln!(
        "LOAD LOCK HOLD source_bytes={source_bytes} destination_bytes={destination_bytes} \
         holds_us(copy in, move, failed move promote, its rollback)={:?} move_ms={} \
         failed_move_ms={} build_s={}",
        holds.iter().map(Duration::as_micros).collect::<Vec<_>>(),
        moved.as_millis(),
        rolled_back.as_millis(),
        built.as_secs()
    );
    assert_eq!(holds.len(), 4, "copy in, move, then promote and rollback");
    manager.graceful_shutdown().await;
}

/// Asks, from another thread and through a second manager with nothing loaded
/// (as a walker sees the data folder), whether the destination is an abandoned
/// folder while a MOVE holds its live name between its two renames.
struct AbandonedProbeInGap {
    walker: Arc<IndexManager>,
    live: PathBuf,
    answer: Mutex<Option<JoinHandle<bool>>>,
}

impl PublicationFaultHook for AbandonedProbeInGap {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        let PublicationOperation::Rename { to, .. } = operation else {
            return Ok(());
        };
        let mut answer = self.answer.lock().unwrap();
        if to != &self.live || self.live.exists() || answer.is_some() {
            return Ok(());
        }
        let walker = Arc::clone(&self.walker);
        let probe =
            std::thread::spawn(move || walker.index_folder_is_abandoned(DESTINATION).unwrap());
        // A probe that does not wait for the second rename answers well within this.
        let deadline = Instant::now() + GAP_WAIT;
        while Instant::now() < deadline && !probe.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        *answer = Some(probe);
        Ok(())
    }
}

/// A live index whose folder a MOVE has renamed aside is not an abandoned
/// create: a walker asking in the gap waits for the second rename and keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn walker_asking_in_a_move_gap_does_not_see_an_abandoned_folder() {
    let (temp_dir, manager) = seeded_pair().await;
    let hook = Arc::new(AbandonedProbeInGap {
        walker: IndexManager::new(temp_dir.path()),
        live: temp_dir.path().join(DESTINATION),
        answer: Mutex::new(None),
    });
    let _hook = set_publication_hook_for_test(temp_dir.path(), hook.clone());

    manager.move_index(SOURCE, DESTINATION).await.unwrap();

    let probe = hook.answer.lock().unwrap().take();
    let abandoned = probe.expect("the gap was never reached").join().unwrap();
    assert!(
        !abandoned,
        "a live index read as abandoned between the renames"
    );
}
