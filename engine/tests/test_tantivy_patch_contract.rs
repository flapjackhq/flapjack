//! Pinned crates.io Tantivy 0.26.2, archive SHA256
//! 861facfabd71044968f364837f9a083b56464ba5a59079f88706ee5c451ca069.
//! The manifest omits dropped targets and disables the omitted README.
//! Strip exactly the named accessor methods before hashing every retained file.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const WRITER_ACCESSOR: &str = "    /// Whether a merge is running or queued, without waiting for it to finish.\n    pub fn is_merging(&self) -> bool {\n        self.segment_updater.is_merging()\n    }\n\n";
const UPDATER_ACCESSOR: &str = "    pub(crate) fn is_merging(&self) -> bool {\n        !self.merge_operations.list().is_empty()\n    }\n\n";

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
            "src/indexer/index_writer.rs" => &[WRITER_ACCESSOR, WRITER_REDUCTION, WRITER_OBSERVER],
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
        digest.update(name.to_str().unwrap().as_bytes());
        digest.update([0]);
        digest.update(bytes);
        digest.update([0]);
    }
    assert_eq!(
        format!("{:x}", digest.finalize()),
        "184860e68314f7ab32e54b8d8ea368bd0aa6d27f2d26af95438d13af44fa744d",
        "only the named accessors and manifest target omissions are allowed over crates.io0.26.2"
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
    released: Mutex<bool>,
    changed: Condvar,
}
impl MergeGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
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
        if std::thread::current()
            .name()
            .is_some_and(|n| n.starts_with("merge_thread_"))
            && !self.gate.entered.swap(true, Ordering::SeqCst)
        {
            let (released, timeout) = self
                .gate
                .changed
                .wait_timeout_while(
                    self.gate.released.lock().unwrap(),
                    Duration::from_secs(15),
                    |released| !*released,
                )
                .unwrap();
            assert!(
                !timeout.timed_out() && *released,
                "test must release actual merge"
            );
        }
        self.inner.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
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
    while !gate.entered.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "real merge must reach the held output"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let started = Instant::now();
    assert!(writer.is_merging());
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "the accessor must not join the merge"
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
