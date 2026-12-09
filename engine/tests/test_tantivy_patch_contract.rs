//! Pinned crates.io Tantivy 0.26.2, archive SHA256
//! 861facfabd71044968f364837f9a083b56464ba5a59079f88706ee5c451ca069.
//! The manifest omits dropped targets and disables the omitted README.
//! Strip exactly the named accessors and clear helper methods before hashing every retained file.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const WRITER_ACCESSOR: &str = "    /// Whether a merge is running or queued, without waiting for it to finish.\n    pub fn is_merging(&self) -> bool {\n        self.segment_updater.is_merging()\n    }\n\n";
const UPDATER_ACCESSOR: &str = "    pub(crate) fn is_merging(&self) -> bool {\n        !self.merge_operations.list().is_empty()\n    }\n\n";

const WRITER_CLEAR: &str = r#"    /// Flush pending workers without publishing a commit, then clear every
    /// registered segment using the same updater and merge inventory.
    pub fn clear_pending_and_committed_documents(&mut self) -> crate::Result<Opstamp> {
        if !self.segment_updater.is_alive() || !self.index_writer_status.is_alive() {
            self.segment_updater.kill();
            drop(self.index_writer_status.create_bomb());
            return Err(TantivyError::SystemError("clear writer is unusable".to_string()));
        }
        // PreparedCommit has no Drop action: the workers register their segments,
        // but neither a commit nor a rollback is published by dropping this handle.
        if let Err(error) = self.prepare_commit().map(drop) {
            self.segment_updater.kill();
            drop(self.index_writer_status.create_bomb());
            return Err(error);
        }
        // Keep stamps increasing: existing delete cursors must never apply an
        // older delete to a document added after this clear.
        self.segment_updater.remove_all_segments();
        Ok(self.stamper.stamps(0).start)
    }

"#;

const OLD_SEND_GUARD: &str = r#"        if self.index_writer_status.is_alive() && self.operation_sender.send(add_ops).is_ok() {"#;
const CLEAR_SEND_GUARD: &str = r#"        if self.segment_updater.is_alive()
            && self.index_writer_status.is_alive()
            && self.operation_sender.send(add_ops).is_ok()
        {"#;

const WRITER_REDUCTION: &str = r#"    /// Segment-count reduction from pending merges over the sampled live inputs.
    pub fn pending_merge_reduction(&self, live_segments: &[SegmentId]) -> usize {
        self.segment_updater.pending_merge_reduction(live_segments)
    }

"#;

const UPDATER_REDUCTION: &str = r#"    pub(crate) fn pending_merge_reduction(&self, live_segments: &[SegmentId]) -> usize {
        self.merge_operations.pending_merge_reduction(live_segments)
    }

"#;

const INVENTORY_REDUCTION: &str = r#"    pub(crate) fn pending_merge_reduction(&self, live_segments: &[SegmentId]) -> usize {
        self.list()
            .iter()
            .map(|operation| {
                operation.segment_ids.iter().filter(|id| live_segments.contains(id))
                    .count().saturating_sub(1)
            })
            .sum()
    }

"#;

const WRITER_OBSERVER: &str = r#"    /// Observe the live weak merge registry without retaining a writer or operation.
    pub fn merge_reduction_observer(&self) -> impl Fn(&[SegmentId]) -> usize + Send + Sync + 'static {
        self.segment_updater.merge_reduction_observer()
    }

"#;

const UPDATER_OBSERVER: &str = r#"    pub(crate) fn merge_reduction_observer(&self) -> impl Fn(&[SegmentId]) -> usize + Send + Sync + 'static {
        self.merge_operations.merge_reduction_observer()
    }

"#;

const INVENTORY_OBSERVER: &str = r#"    pub(crate) fn merge_reduction_observer(&self) -> impl Fn(&[SegmentId]) -> usize + Send + Sync + 'static {
        let inventory = Self(self.0.clone());
        move |live| inventory.pending_merge_reduction(live)
    }

"#;

fn files(root: &Path, path: &Path, result: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        assert!(
            !kind.is_symlink(),
            "vendored sources must not escape the tree"
        );
        if kind.is_dir() {
            files(root, &entry.path(), result);
        } else {
            result.push(entry.path().strip_prefix(root).unwrap().to_owned());
        }
    }
}

#[test]
fn pinned_tantivy_sources_differ_only_by_the_named_accessors() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/tantivy");
    let mut names = Vec::new();
    files(&root, &root, &mut names);
    names.sort();
    assert_eq!(
        names.len(),
        273,
        "re-vendor deliberately when the pinned source changes"
    );
    let mut digest = Sha256::new();
    for name in names {
        let mut bytes = std::fs::read(root.join(&name)).unwrap();
        let patches: &[&str] = match name.to_str().unwrap() {
            "src/indexer/index_writer.rs" => &[
                WRITER_ACCESSOR,
                WRITER_REDUCTION,
                WRITER_OBSERVER,
                WRITER_CLEAR,
            ],
            "src/indexer/segment_updater.rs" => {
                &[UPDATER_ACCESSOR, UPDATER_REDUCTION, UPDATER_OBSERVER]
            }
            "src/indexer/merge_operation.rs" => &[INVENTORY_REDUCTION, INVENTORY_OBSERVER],
            _ => &[],
        };
        for patch in patches {
            let text = String::from_utf8(bytes).unwrap();
            assert_eq!(
                text.matches(*patch).count(),
                1,
                "{} must contain exactly its declared accessor",
                name.display()
            );
            bytes = text.replacen(*patch, "", 1).into_bytes();
        }
        if name == Path::new("src/indexer/index_writer.rs") {
            let text = String::from_utf8(bytes).unwrap();
            assert_eq!(text.matches(CLEAR_SEND_GUARD).count(), 1);
            bytes = text
                .replacen(CLEAR_SEND_GUARD, OLD_SEND_GUARD, 1)
                .into_bytes();
        }
        digest.update(name.to_str().unwrap().as_bytes());
        digest.update([0]);
        digest.update(bytes);
        digest.update([0]);
    }
    assert_eq!(
        format!("{:x}", digest.finalize()),
        "184860e68314f7ab32e54b8d8ea368bd0aa6d27f2d26af95438d13af44fa744d",
        "only the named accessors, clear helpers and manifest target omissions are allowed over crates.io0.26.2"
    );
}

#[test]
fn locked_tantivy_is_the_pinned_path_copy() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let packages: Vec<_> = lock
        .split("[[package]]")
        .filter(|p| p.lines().any(|line| line == "name = \"tantivy\""))
        .collect();
    assert_eq!(packages.len(), 1);
    assert!(packages[0]
        .lines()
        .any(|line| line == "version = \"0.26.2\""));
    assert!(!packages[0]
        .lines()
        .any(|line| line.starts_with("source =") || line.starts_with("checksum =")));
    let output = std::process::Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["metadata", "--locked", "--format-version", "1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let copies: Vec<_> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "tantivy")
        .collect();
    assert_eq!(copies.len(), 1);
    assert!(copies[0]["source"].is_null());
    assert_eq!(
        Path::new(copies[0]["manifest_path"].as_str().unwrap()),
        root.join("vendor/tantivy/Cargo.toml")
    );
}

#[test]
fn tantivy_sources_are_visible_in_private_and_public_git_layouts() {
    use std::process::Command;
    let engine = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut layouts = vec![(engine.join(".gitignore"), "vendor/tantivy/src/probe.rs")];
    if engine.parent().unwrap().join(".debbie.toml").is_file() {
        layouts.push((
            engine.parent().unwrap().join(".gitignore"),
            "engine/vendor/tantivy/src/probe.rs",
        ));
    }
    for (ignore, relative) in layouts {
        let repo = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .arg(repo.path())
            .status()
            .unwrap()
            .success());
        std::fs::copy(ignore, repo.path().join(".gitignore")).unwrap();
        let path = repo.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "// fixture").unwrap();
        assert_eq!(
            Command::new("git")
                .current_dir(repo.path())
                .args(["check-ignore", "--no-index", "--quiet", relative])
                .status()
                .unwrap()
                .code(),
            Some(1)
        );
    }
}

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant};
use tantivy::directory::{
    error::{DeleteError, LockError, OpenReadError, OpenWriteError},
    Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle,
    WritePtr,
};

#[derive(Debug, Default)]
struct MergeGate {
    entered: AtomicBool,
    waiting: AtomicBool,
    deny_worker_writes: AtomicBool,
    deny_meta_reads: AtomicBool,
    hold_worker_open: AtomicBool,
    hold_worker_write: AtomicBool,
    hold_worker_terminate: AtomicBool,
    released: Mutex<bool>,
    changed: Condvar,
}
impl MergeGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn wait_for_release(&self) {
        self.waiting.store(true, Ordering::SeqCst);
        let guard = self
            .changed
            .wait_timeout_while(
                self.released.lock().unwrap(),
                Duration::from_secs(15),
                |released| !*released,
            )
            .unwrap();
        assert!(!guard.1.timed_out(), "test did not release its worker gate");
    }
}
struct ReleaseOnDrop(Arc<MergeGate>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}
#[derive(Debug, Clone)]
struct HeldDirectory {
    inner: MmapDirectory,
    gate: Arc<MergeGate>,
}
struct HeldWorkerWrite {
    inner: WritePtr,
    gate: Arc<MergeGate>,
    store: bool,
}
impl std::io::Write for HeldWorkerWrite {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.gate.hold_worker_write.swap(false, Ordering::SeqCst) {
            self.gate.wait_for_release();
        }
        self.inner.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
impl tantivy::directory::TerminatingWrite for HeldWorkerWrite {
    fn terminate_ref(&mut self, token: tantivy::directory::AntiCallToken) -> std::io::Result<()> {
        self.inner.terminate_ref(token)?;
        if self.store
            && self
                .gate
                .hold_worker_terminate
                .swap(false, Ordering::SeqCst)
        {
            // SegmentSerializer closes the store last, before schedule_add_segment.
            self.gate.wait_for_release();
        }
        Ok(())
    }
}

impl Directory for HeldDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        let worker = std::thread::current()
            .name()
            .is_some_and(|n| n.starts_with("thrd-tantivy-index"));
        if worker && self.gate.hold_worker_open.swap(false, Ordering::SeqCst) {
            self.gate.wait_for_release();
        }

        if self.gate.deny_worker_writes.load(Ordering::SeqCst)
            && std::thread::current()
                .name()
                .is_some_and(|n| n.starts_with("thrd-tantivy-index"))
        {
            return Err(OpenWriteError::wrap_io_error(
                std::io::Error::other("injected indexing output failure"),
                path.to_owned(),
            ));
        }

        if std::thread::current()
            .name()
            .is_some_and(|n| n.starts_with("merge_thread_"))
            && !self.gate.entered.swap(true, Ordering::SeqCst)
        {
            self.gate.waiting.store(true, Ordering::SeqCst);
            let (released, timeout) = self
                .gate
                .changed
                .wait_timeout_while(
                    self.gate.released.lock().unwrap(),
                    Duration::from_secs(15),
                    |released| !*released,
                )
                .unwrap();
            self.gate.waiting.store(false, Ordering::SeqCst);
            assert!(
                !timeout.timed_out() && *released,
                "test must release actual merge"
            );
        }
        let inner = self.inner.open_write(path)?;
        if worker {
            Ok(std::io::BufWriter::new(Box::new(HeldWorkerWrite {
                inner,
                gate: self.gate.clone(),
                store: path.extension().is_some_and(|e| e == "store"),
            })))
        } else {
            Ok(inner)
        }
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        if path == Path::new("meta.json") && self.gate.deny_meta_reads.load(Ordering::SeqCst) {
            return Err(OpenReadError::wrap_io_error(
                std::io::Error::other("injected meta read failure"),
                path.to_owned(),
            ));
        }

        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

#[test]
fn accessor_is_false_then_true_during_actual_held_merge_then_false() {
    let root = tempfile::tempdir().unwrap();
    let gate = Arc::new(MergeGate::default());
    let mut schema = tantivy::schema::Schema::builder();
    let text = schema.add_text_field("text", tantivy::schema::TEXT | tantivy::schema::STORED);
    let index = tantivy::Index::builder()
        .schema(schema.build())
        .open_or_create(HeldDirectory {
            inner: MmapDirectory::open(root.path()).unwrap(),
            gate: gate.clone(),
        })
        .unwrap();
    let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
        .unwrap();
    let release = ReleaseOnDrop(gate.clone());
    assert!(!writer.is_merging());
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for value in ["first", "second"] {
        writer.add_document(tantivy::doc!(text => value)).unwrap();
        writer.commit().unwrap();
    }
    assert!(!writer.is_merging());
    let ids = index.searchable_segment_ids().unwrap();
    assert_eq!(ids.len(), 2);
    let merge = writer.merge(&ids);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gate.waiting.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "real merge must reach the held output"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let started = Instant::now();
    assert!(writer.is_merging());
    assert!(
        gate.waiting.load(Ordering::SeqCst) && !*gate.released.lock().unwrap(),
        "the accessor must answer while the real merge is still held"
    );
    eprintln!(
        "is_merging answered before release: {:.6}s",
        started.elapsed().as_secs_f64()
    );
    drop(release);
    assert_eq!(merge.wait().unwrap().unwrap().num_docs(), 2);
    assert!(!writer.is_merging());
    writer.wait_merging_threads().unwrap();
    assert_eq!(index.searchable_segment_ids().unwrap().len(), 1);
}

#[derive(Debug)]
struct ChainedMergePolicy {
    armed: AtomicBool,
    reached: std::sync::mpsc::SyncSender<()>,
    resume: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl tantivy::merge_policy::MergePolicy for ChainedMergePolicy {
    fn compute_merge_candidates(
        &self,
        segments: &[tantivy::SegmentMeta],
    ) -> Vec<tantivy::merge_policy::MergeCandidate> {
        if segments.len() != 2 || !self.armed.swap(false, Ordering::SeqCst) {
            return Vec::new();
        }
        self.reached.send(()).unwrap();
        self.resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        vec![tantivy::merge_policy::MergeCandidate(
            segments.iter().map(|s| s.id()).collect(),
        )]
    }
}
struct ResumePolicyOnDrop(Option<std::sync::mpsc::SyncSender<()>>);
impl Drop for ResumePolicyOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

#[test]
fn merge_inventory_remains_nonempty_during_followup_policy_evaluation() {
    let mut schema = tantivy::schema::Schema::builder();
    let field = schema.add_text_field("text", tantivy::schema::TEXT);
    let index = tantivy::Index::create_in_ram(schema.build());
    let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for text in ["one", "two", "three"] {
        writer.add_document(tantivy::doc!(field => text)).unwrap();
        writer.commit().unwrap();
    }
    let segments = index.searchable_segment_ids().unwrap();
    assert_eq!(segments.len(), 3);
    let (reached, arrived) = std::sync::mpsc::sync_channel(1);
    let (resume, continuing) = std::sync::mpsc::sync_channel(1);
    // Release the updater before writer teardown even if an assertion fails.
    let resume = ResumePolicyOnDrop(Some(resume));
    writer.set_merge_policy(Box::new(ChainedMergePolicy {
        armed: AtomicBool::new(true),
        reached,
        resume: Mutex::new(continuing),
    }));
    let first = writer.merge(&segments[..2]);
    arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("end_merge must evaluate its follow-up");
    // No follow-up is registered yet: the policy is paused before returning it.
    assert_eq!(index.searchable_segment_ids().unwrap().len(), 2);
    assert_eq!(
        writer.pending_merge_reduction(&index.searchable_segment_ids().unwrap()),
        0
    );
    assert!(
        writer.is_merging(),
        "the completed operation must remain in the inventory until follow-up registration"
    );
    drop(resume);
    assert_eq!(first.wait().unwrap().unwrap().num_docs(), 2);
    writer.wait_merging_threads().unwrap();
    let final_segments = index.searchable_segment_metas().unwrap();
    assert_eq!(
        final_segments.len(),
        1,
        "the policy's cascading merge must actually run"
    );
    assert_eq!(final_segments[0].num_docs(), 3);
}

#[test]
fn reduction_counts_queued_merge_but_not_already_replaced_inputs() {
    let root = tempfile::tempdir().unwrap();
    let gate = Arc::new(MergeGate::default());
    let mut schema = tantivy::schema::Schema::builder();
    let text = schema.add_text_field("text", tantivy::schema::TEXT);
    let index = tantivy::Index::builder()
        .schema(schema.build())
        .open_or_create(HeldDirectory {
            inner: MmapDirectory::open(root.path()).unwrap(),
            gate: gate.clone(),
        })
        .unwrap();
    let mut writer = index
        .writer_with_options::<tantivy::TantivyDocument>(
            tantivy::indexer::IndexWriterOptions::builder()
                .num_merge_threads(1)
                .memory_budget_per_thread(15_000_000)
                .build(),
        )
        .unwrap();
    let release = ReleaseOnDrop(gate.clone());
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for value in ["one", "two", "three", "four"] {
        writer.add_document(tantivy::doc!(text => value)).unwrap();
        writer.commit().unwrap();
    }
    let ids = index.searchable_segment_ids().unwrap();
    assert_eq!(ids.len(), 4);
    assert_eq!(writer.pending_merge_reduction(&ids), 0);
    let first = writer.merge(&ids[..2]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gate.entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let observe = writer.merge_reduction_observer();
    assert_eq!(observe(&ids), 1);
    // Only one merge thread exists and is held: this second merge is queued.
    let second = writer.merge(&ids[2..]);
    assert_eq!(writer.pending_merge_reduction(&ids), 2);
    assert_eq!(observe(&ids), 2);
    assert_eq!(writer.pending_merge_reduction(&ids[..2]), 1);
    drop(release);
    assert_eq!(first.wait().unwrap().unwrap().num_docs(), 2);
    assert_eq!(second.wait().unwrap().unwrap().num_docs(), 2);
    let completed = index.searchable_segment_ids().unwrap();
    assert_eq!(completed.len(), 2);
    assert_eq!(writer.pending_merge_reduction(&completed), 0);
    assert!(
        !writer.is_merging(),
        "observer must not retain merge operations"
    );
    writer.wait_merging_threads().unwrap();
    assert_eq!(observe(&completed), 0);
}

#[test]
fn clear_keeps_a_running_merge_tracked_until_writer_close() {
    for buffered in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let gate = Arc::new(MergeGate::default());
        let mut schema = tantivy::schema::Schema::builder();
        let text = schema.add_text_field("text", tantivy::schema::TEXT | tantivy::schema::STORED);
        let index = tantivy::Index::builder()
            .schema(schema.build())
            .open_or_create(HeldDirectory {
                inner: MmapDirectory::open(root.path()).unwrap(),
                gate: gate.clone(),
            })
            .unwrap();
        let mut writer = index
            .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for text_value in ["first", "second"] {
            writer
                .add_document(tantivy::doc!(text=>text_value))
                .unwrap();
            writer.commit().unwrap();
        }
        let release = ReleaseOnDrop(gate.clone());
        let merge = writer.merge(&index.searchable_segment_ids().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gate.waiting.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "merge did not reach its output gate"
            );
            std::thread::yield_now();
        }
        if buffered {
            writer
                .add_document(tantivy::doc!(text=>"buffered"))
                .unwrap();
        }
        writer.clear_pending_and_committed_documents().unwrap();
        let tracked = writer.is_merging();
        let closing = std::thread::spawn(move || {
            writer.commit().unwrap();
            writer.wait_merging_threads().unwrap();
        });
        drop(release);
        let _ = merge.wait();
        closing.join().unwrap();
        assert!(
            tracked,
            "clear orphaned a running merge; buffered={buffered}"
        );
        let reader = index.reader().unwrap();
        assert_eq!(reader.searcher().num_docs(), 0);
        let gc_writer = index
            .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
            .unwrap();
        let gc = gc_writer.garbage_collect_files().wait().unwrap();
        assert!(
            gc.failed_to_delete_files.is_empty(),
            "clear left undeletable merge output"
        );
        gc_writer.wait_merging_threads().unwrap();
        assert!(
            index.directory().list_managed_files().iter().all(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                !name.as_bytes().first().is_some_and(u8::is_ascii_hexdigit)
            }),
            "clear left a live or leaked segment file"
        );
    }
}

fn clear_fault_fixture() -> (
    tempfile::TempDir,
    tantivy::Index,
    tantivy::IndexWriter,
    tantivy::schema::Field,
    Arc<MergeGate>,
) {
    let root = tempfile::tempdir().unwrap();
    let gate = Arc::new(MergeGate::default());
    let mut schema = tantivy::schema::Schema::builder();
    let text = schema.add_text_field("text", tantivy::schema::TEXT | tantivy::schema::STORED);
    let index = tantivy::Index::builder()
        .schema(schema.build())
        .open_or_create(HeldDirectory {
            inner: MmapDirectory::open(root.path()).unwrap(),
            gate: gate.clone(),
        })
        .unwrap();
    let writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
        .unwrap();
    (root, index, writer, text, gate)
}

#[test]
fn clear_flush_without_a_merge_does_not_publish_a_prepared_commit() {
    let (_root, index, mut writer, text, _gate) = clear_fault_fixture();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    writer
        .add_document(tantivy::doc!(text=>"committed"))
        .unwrap();
    writer.commit().unwrap();
    let before = index.load_metas().unwrap();
    writer
        .add_document(tantivy::doc!(text=>"buffered"))
        .unwrap();
    writer.clear_pending_and_committed_documents().unwrap();
    let after = index.load_metas().unwrap();
    assert_eq!(after.opstamp, before.opstamp);
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    assert!(index.load_metas().unwrap().segments.is_empty());
}

#[test]
fn clear_does_not_reopen_metadata_to_discard_buffered_records() {
    let (_root, index, mut writer, text, gate) = clear_fault_fixture();
    writer
        .add_document(tantivy::doc!(text=>"buffered"))
        .unwrap();
    gate.deny_meta_reads.store(true, Ordering::SeqCst);
    let clear = writer.clear_pending_and_committed_documents();
    gate.deny_meta_reads.store(false, Ordering::SeqCst);
    assert!(
        clear.is_ok(),
        "clear should flush the existing writer, not reopen meta.json: {clear:?}"
    );
    writer.clear_pending_and_committed_documents().unwrap();
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    assert_eq!(index.reader().unwrap().searcher().num_docs(), 0);
}

#[test]
fn clear_flush_failure_marks_the_writer_unusable_without_a_second_call_panic() {
    let (_root, _index, mut writer, text, gate) = clear_fault_fixture();
    gate.deny_worker_writes.store(true, Ordering::SeqCst);
    writer
        .add_document(tantivy::doc!(text=>"must-fail-to-flush"))
        .unwrap();
    assert!(
        writer.clear_pending_and_committed_documents().is_err(),
        "clear silently swallowed the indexing-worker failure"
    );
    gate.deny_worker_writes.store(false, Ordering::SeqCst);
    assert!(
        writer.clear_pending_and_committed_documents().is_err(),
        "a poisoned clear owner must stay refused"
    );
    assert!(writer
        .add_document(tantivy::doc!(text=>"must-not-admit"))
        .is_err());
    assert!(writer.commit().is_err());
    assert!(writer
        .add_document(tantivy::doc!(text=>"still-must-not-admit"))
        .is_err());
}

#[test]
fn clear_waits_for_pulled_mid_flush_and_unregistered_worker_segments() {
    for phase in ["pulled", "mid-flush", "written-unregistered"] {
        let (_root, index, mut writer, text, gate) = clear_fault_fixture();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        match phase {
            "pulled" => gate.hold_worker_open.store(true, Ordering::SeqCst),
            "mid-flush" => gate.hold_worker_write.store(true, Ordering::SeqCst),
            _ => gate.hold_worker_terminate.store(true, Ordering::SeqCst),
        }
        let release = ReleaseOnDrop(gate.clone());
        let body = if phase == "pulled" {
            "buffered".to_string()
        } else {
            (0..250_000)
                .map(|i| format!("word{i} "))
                .collect::<String>()
        };
        writer.add_document(tantivy::doc!(text=>body)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !gate.waiting.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "worker did not reach {phase}");
            std::thread::yield_now();
        }
        let (entered, entering) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            entered.send(()).unwrap();
            writer.clear_pending_and_committed_documents().unwrap();
            writer
                .add_document(tantivy::doc!(text=>"after-clear"))
                .unwrap();
            writer.commit().unwrap();
            writer.wait_merging_threads().unwrap();
        });
        entering.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(release);
        worker.join().unwrap();
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), 1, "{phase}");
        let by_new = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_text(text, "after"),
            tantivy::schema::IndexRecordOption::Basic,
        );
        assert_eq!(
            searcher
                .search(&by_new, &tantivy::collector::Count)
                .unwrap(),
            1,
            "{phase}"
        );
    }
}

#[test]
fn clear_does_not_reapply_old_delete_terms_to_later_additions() {
    for threads in [1, 4] {
        let mut schema = tantivy::schema::Schema::builder();
        let id = schema.add_text_field("id", tantivy::schema::STRING | tantivy::schema::STORED);
        let value = schema.add_text_field("value", tantivy::schema::STORED);
        let index = tantivy::Index::create_in_ram(schema.build());
        let mut writer = index
            .writer_with_num_threads::<tantivy::TantivyDocument>(threads, 15_000_000 * threads)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for i in 0..32 {
            writer.delete_term(tantivy::Term::from_field_text(id, "same"));
            writer
                .add_document(tantivy::doc!(id=>"same",value=>format!("before-{i}")))
                .unwrap();
        }
        writer.delete_term(tantivy::Term::from_field_text(id, "same"));
        writer.clear_pending_and_committed_documents().unwrap();
        writer.delete_term(tantivy::Term::from_field_text(id, "same"));
        writer
            .add_document(tantivy::doc!(id=>"same",value=>"after-clear"))
            .unwrap();
        writer.commit().unwrap();
        // Later commits must not make older queued deletes consume the new body.
        for i in 0..4 {
            writer
                .add_document(tantivy::doc!(id=>format!("new-{i}"),value=>"new"))
                .unwrap();
            writer.commit().unwrap();
        }
        writer.wait_merging_threads().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let by_id = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_text(id, "same"),
            tantivy::schema::IndexRecordOption::Basic,
        );
        let rows = searcher
            .search(&by_id, &tantivy::collector::DocSetCollector)
            .unwrap();
        assert_eq!(rows.len(), 1, "threads={threads}");
        let stored: tantivy::TantivyDocument = searcher.doc(*rows.iter().next().unwrap()).unwrap();
        use tantivy::schema::Value as _;
        assert_eq!(
            stored.get_first(value).unwrap().as_str(),
            Some("after-clear")
        );
        assert_eq!(searcher.num_docs(), 5);
    }
}
