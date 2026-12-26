use super::*;
use std::path::Path;
use std::sync::mpsc;
use tantivy::directory::{
    error::*, Directory, FileHandle, MmapDirectory, OwnedBytes, WatchCallback, WatchHandle,
    WritePtr,
};

#[derive(Debug, PartialEq)]
pub(super) enum Signal {
    Parked,
    Slice {
        owner: u64,
        retained: Option<usize>,
        expired: bool,
    },
    Complete(u64),
}
static SIGNALS: OnceLock<mpsc::Sender<Signal>> = OnceLock::new();
pub(super) fn signal(event: Signal) {
    if let Some(sender) = SIGNALS.get() {
        let _ = sender.send(event);
    }
}
pub(super) fn slice_done(request: &Request, deadline: Instant) -> Option<u64> {
    signal(Signal::Slice {
        owner: request.owner.serial,
        retained: request
            .progress
            .as_ref()
            .map(|(_, proof)| proof.data.coverage.docs.len()),
        expired: Instant::now() >= deadline,
    });
    (request.readers.is_empty() && request.progress.is_none()).then_some(request.owner.serial)
}

#[derive(Debug)]
struct Gate {
    armed: AtomicBool,
    entered: mpsc::Sender<Instant>,
    release: Mutex<mpsc::Receiver<()>>,
}
#[derive(Clone, Debug)]
struct GatedDirectory(MmapDirectory, Arc<Gate>);
#[derive(Debug)]
struct GatedHandle(Arc<dyn FileHandle>, Arc<Gate>);
impl tantivy_common::HasLen for GatedHandle {
    fn len(&self) -> usize {
        self.0.len()
    }
}
impl FileHandle for GatedHandle {
    fn read_bytes(&self, range: std::ops::Range<usize>) -> std::io::Result<OwnedBytes> {
        if range.start == 0 && self.1.armed.swap(false, Ordering::SeqCst) {
            self.1.entered.send(Instant::now()).unwrap();
            self.1.release.lock().unwrap().recv().unwrap();
        }
        self.0.read_bytes(range)
    }
}
impl Directory for GatedDirectory {
    fn acquire_lock(
        &self,
        lock: &tantivy::directory::Lock,
    ) -> Result<tantivy::directory::DirectoryLock, LockError> {
        self.0.acquire_lock(lock)
    }
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let handle = self.0.get_file_handle(path)?;
        Ok(if path.extension().is_some_and(|s| s == "store") {
            Arc::new(GatedHandle(handle, self.1.clone()))
        } else {
            handle
        })
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.0.delete(path)
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.0.exists(path)
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.0.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.0.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.0.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.0.sync_directory()
    }
    fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
        panic!("the liveness fixture requires a manual reader")
    }
}

fn await_initial_parked(receive: &mpsc::Receiver<Signal>, expected_owner: u64) {
    let mut started = false;
    for _ in 0..128 {
        match receive
            .recv()
            .expect("production worker must signal startup work")
        {
            Signal::Complete(owner) => {
                assert_eq!(owner, expected_owner);
                started = true;
                break;
            }
            Signal::Slice { owner, .. } => assert_eq!(owner, expected_owner),
            Signal::Parked => (),
        }
    }
    assert!(
        started,
        "the production start must complete its first request"
    );
    assert_eq!(receive.recv().unwrap(), Signal::Parked);
}

fn await_timed_completion(receive: &mpsc::Receiver<Signal>, expected_owner: u64) {
    let (mut timed_partial, mut completed, mut retained) = (false, false, 0);
    let mut target_slice_seen = false;
    for _ in 0..128 {
        match receive
            .recv()
            .expect("the real worker must signal continuation and completion")
        {
            Signal::Slice {
                owner,
                retained: rows,
                expired,
            } => {
                assert_eq!(owner, expected_owner);
                target_slice_seen = true;
                if let Some(rows) = rows {
                    assert!(
                        expired,
                        "a partial slice must follow the production deadline"
                    );
                    assert!(
                        rows >= retained && rows <= 64,
                        "partial coverage must be retained across timed continuations"
                    );
                    retained = rows;
                    timed_partial |= rows > 0 && rows < 64;
                }
            }
            Signal::Complete(owner) => {
                assert_eq!(owner, expected_owner);
                completed = true;
                break;
            }
            Signal::Parked => assert!(
                !target_slice_seen,
                "the production worker parked before completing its continuation"
            ),
        }
    }
    assert!(
        timed_partial && completed,
        "real timed partial work must continue to an explicit completion signal"
    );
    assert_eq!(receive.recv().unwrap(), Signal::Parked);
}

#[test]
fn geo_real_worker_start_wake_and_timed_continuation_complete() {
    const CHILD: &str = "FLAPJACK_REAL_GEO_WORKER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = format!(
            "{}::geo_real_worker_start_wake_and_timed_continuation_complete",
            module_path!().split_once("::").unwrap().1
        );
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1");
        let started = Instant::now();
        let output = tests::audit_child_with_watchdog(command);
        let elapsed = started.elapsed();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("running 1 test") && stdout.contains("1 passed"),
            "the real-worker child must run exactly 1 test"
        );
        println!(
            "GEO_REAL_WORKER_TEST elapsed_seconds={:.3}",
            elapsed.as_secs_f64()
        );
        return;
    }
    let off = tests::SettingGuard::set(Some("0"));
    let root = tempfile::tempdir().unwrap();
    let index = tests::legacy_index(root.path());
    let docs = (0..64).map(|n| serde_json::json!({"objectID":n.to_string(),"_geoloc":[{"lat":1,"lng":2},{"lat":3,"lng":4}]})).collect::<Vec<_>>();
    tests::legacy_documents(&index, &docs);
    let mut writer = index.writer().unwrap();
    writer
        .merge(&index.inner().searchable_segment_ids().unwrap())
        .wait()
        .unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let (entered, entered_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let gate = Arc::new(Gate {
        armed: AtomicBool::new(false),
        entered,
        release: Mutex::new(release_rx),
    });
    let native = tantivy::Index::open(GatedDirectory(
        MmapDirectory::open(root.path()).unwrap(),
        gate.clone(),
    ))
    .unwrap();
    let reader: IndexReader = native
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    assert_eq!(reader.searcher().segment_readers().len(), 1);
    let source = Source::new(root.path(), &reader, &index.converter());
    let empty_root = tempfile::tempdir().unwrap();
    let empty = crate::index::Index::create_in_dir(empty_root.path()).unwrap();
    assert!(
        STATE.get().is_none(),
        "the real test must not preinstall STATE or start a replacement worker"
    );
    let (send, receive) = mpsc::channel();
    assert!(SIGNALS.set(send).is_ok());
    drop(off);
    let _on = tests::SettingGuard::set(Some("1"));
    empty.reload().unwrap().build();
    await_initial_parked(&receive, empty.geo_source().serial);
    gate.armed.store(true, Ordering::SeqCst);
    enqueue(&source);
    let entered_at = entered_rx
        .recv()
        .expect("the real worker must read the gated legacy store");
    let (hold, never) = mpsc::channel::<()>();
    assert!(matches!(
        never.recv_timeout(AUDIT_TIME.saturating_sub(entered_at.elapsed())),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(hold);
    release.send(()).unwrap();
    await_timed_completion(&receive, source.serial);
    for segment in reader.searcher().segment_readers() {
        let coverage =
            certificate(segment).expect("production continuation must publish its coverage");
        assert_eq!(
            (0..segment.max_doc())
                .map(|n| coverage.locations(n).len())
                .sum::<usize>(),
            128
        );
        assert_eq!(
            slice_tests::bytes(&coverage),
            slice_tests::bytes(&audit(segment, &index.converter(), Deadline(None)).unwrap())
        );
    }
    let state = STATE.get().unwrap();
    assert!(state.pending.lock().unwrap().is_empty());
    assert!(state.active.lock().unwrap().is_none());
    assert_eq!(state.budget.available_permits(), PENDING_BYTES);
    assert_eq!(state.metadata.available_permits(), PENDING_BYTES / 2);
}
