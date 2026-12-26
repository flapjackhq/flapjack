use super::*;
use crate::index::Index;
use serde_json::json;
use std::time::{Duration, Instant};
use tantivy::TantivyDocument;
use tempfile::TempDir;

pub(super) fn own_audit_worker(module: &str, name: &str) -> bool {
    const CHILD: &str = "FLAPJACK_OWNED_GEO_AUDIT_TEST";
    let test = format!("{}::{name}", module.split_once("::").unwrap().1);
    if std::env::var(CHILD).ok().as_deref() == Some(test.as_str()) {
        assert!(
            STATE.set(Arc::new(State::default())).is_ok(),
            "the test must own its audit queue before creating an index"
        );
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &test, "--nocapture"])
        .env(CHILD, &test);
    let output = audit_child_with_watchdog(command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("running 1 test") && stdout.contains("1 passed"),
        "the isolated audit fixture must execute exactly 1 test: {stdout}"
    );
    false
}

pub(super) fn audit_child_with_watchdog(
    mut command: std::process::Command,
) -> std::process::Output {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(60);
    let (status, expired, inspect_error) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status, false, None),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let status = child.wait().expect("geo watchdog must reap its own child");
                let inspect_error = result.err();
                break (status, inspect_error.is_none(), inspect_error);
            }
        }
    };
    let output = std::process::Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    };
    assert!(
        inspect_error.is_none(),
        "geo watchdog could not inspect its own child: {inspect_error:?}"
    );
    assert!(
        !expired,
        "geo audit child exceeded its 60-second watchdog; that child was terminated and reaped"
    );
    output
}

pub(super) fn finish_enqueued_audits() {
    let state = STATE
        .get()
        .expect("owned audit fixture was not initialized");
    assert!(
        std::env::var_os("FLAPJACK_OWNED_GEO_AUDIT_TEST").is_some(),
        "audit completion requires an isolated worker"
    );
    let state = state.clone();
    std::thread::spawn(move || {
        let mut next = None;
        let mut turns = 0;
        while let Some(request) = next
            .take()
            .or_else(|| state.pending.lock().unwrap().pop_front())
        {
            turns += 1;
            assert!(
                turns <= 128,
                "owned geo audit exceeded 128 turns without completing"
            );
            if let Some(request) = state.turn(request, || true) {
                next = state.schedule(request);
            }
        }
        assert!(state.pending.lock().unwrap().is_empty());
        assert!(state.active.lock().unwrap().is_none());
        assert_eq!(state.budget.available_permits(), PENDING_BYTES);
        assert_eq!(state.metadata.available_permits(), PENDING_BYTES / 2);
    })
    .join()
    .unwrap();
}

// Keep the legacy audit/scan contracts independent of the new write-time proof.
pub(super) fn legacy_index(path: &std::path::Path) -> Index {
    // Native schema serialized by 1.0.41; historical schema.rs blob is unchanged.
    let schema = serde_json::from_str(include_str!("geo_1_0_41_schema.json")).unwrap();
    drop(tantivy::Index::create_in_dir(path, schema).unwrap());
    Index::open(path).unwrap()
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_written_proof_background_reads_no_store_bytes() {
    use std::path::Path;
    use tantivy::directory::{
        error::*, Directory, FileHandle, MmapDirectory, OwnedBytes, WatchCallback, WatchHandle,
        WritePtr,
    };
    type Reads = Arc<std::sync::Mutex<Vec<std::ops::Range<usize>>>>;
    #[derive(Clone, Debug)]
    struct CountDirectory(MmapDirectory, Reads);
    #[derive(Debug)]
    struct CountHandle(Arc<dyn FileHandle>, Reads);
    impl tantivy_common::HasLen for CountHandle {
        fn len(&self) -> usize {
            self.0.len()
        }
    }
    impl FileHandle for CountHandle {
        fn read_bytes(&self, range: std::ops::Range<usize>) -> std::io::Result<OwnedBytes> {
            self.1.lock().unwrap().push(range.clone());
            self.0.read_bytes(range)
        }
    }
    impl Directory for CountDirectory {
        fn acquire_lock(
            &self,
            lock: &tantivy::directory::Lock,
        ) -> Result<tantivy::directory::DirectoryLock, LockError> {
            self.0.acquire_lock(lock)
        }
        fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
            let handle = self.0.get_file_handle(path)?;
            Ok(if path.extension().is_some_and(|s| s == "store") {
                Arc::new(CountHandle(handle, self.1.clone()))
            } else {
                handle
            })
        }
        fn delete(&self, p: &Path) -> Result<(), DeleteError> {
            self.0.delete(p)
        }
        fn exists(&self, p: &Path) -> Result<bool, OpenReadError> {
            self.0.exists(p)
        }
        fn open_write(&self, p: &Path) -> Result<WritePtr, OpenWriteError> {
            self.0.open_write(p)
        }
        fn atomic_read(&self, p: &Path) -> Result<Vec<u8>, OpenReadError> {
            self.0.atomic_read(p)
        }
        fn atomic_write(&self, p: &Path, b: &[u8]) -> std::io::Result<()> {
            self.0.atomic_write(p, b)
        }
        fn sync_directory(&self) -> std::io::Result<()> {
            self.0.sync_directory()
        }
        fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
            panic!("audit I/O observer must use Manual reload, like the product reader");
        }
    }
    let _off = SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let points = json!([{"lat":45.000000000001,"lng":-0.0},{"lat":-90,"lng":180}]);
    let mut docs = (0..64)
        .map(|n| json!({"objectID":n.to_string(),"_geoloc":points}))
        .collect::<Vec<_>>();
    docs.push(json!({"objectID":"missing"}));
    index.add_documents_simple(&docs).unwrap();
    let mut writer = index.writer().unwrap();
    writer
        .merge(&index.inner().searchable_segment_ids().unwrap())
        .wait()
        .unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let reads = Reads::default();
    let native = tantivy::Index::open(CountDirectory(
        MmapDirectory::open(root.path()).unwrap(),
        reads.clone(),
    ))
    .unwrap();
    // The default reader installs a watcher whose initial callback can reload
    // during this measurement. Product Index readers explicitly use Manual.
    let reader: tantivy::IndexReader = native
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    assert_eq!(reader.searcher().segment_readers().len(), 1);
    for segment in reader.searcher().segment_readers() {
        for flat in [false, true] {
            let mut p = if flat {
                progress::Progress::flat(segment)
            } else {
                progress::Progress::new(segment)
            }
            .unwrap();
            reads.lock().unwrap().clear();
            loop {
                let mut work = 0;
                if p.advance(segment, &index.converter(), || {
                    work += 1;
                    work < 7
                })
                .unwrap()
                {
                    break;
                }
            }
            let observed = reads.lock().unwrap().clone();
            assert!(
                observed.is_empty(),
                "proven segment background read store ranges; flat={flat}: {observed:?}"
            );
            assert!(p.coverage.bytes() <= SEGMENT_BYTES);
            assert!(p.dictionary_bytes_for_test() <= SEGMENT_BYTES);
            let all = (0..segment.max_doc())
                .map(|id| p.coverage.locations(id))
                .collect::<Vec<_>>();
            assert_eq!(all.iter().filter(|p| p.is_empty()).count(), 1);
            assert!(all
                .iter()
                .filter(|p| !p.is_empty())
                .all(|p| **p == [(45.000000000001, -0.0), (-90.0, 180.0)]));
        }
    }
    drop(reader);
    reads.lock().unwrap().clear();
    let reopened: tantivy::IndexReader = native
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    assert_eq!(reopened.searcher().segment_readers().len(), 1);
    let metadata = reads.lock().unwrap().clone();
    // Per segment: Tantivy footer length/magic (8B), footer JSON, store footer
    // (28B), offset index. This last range grows with blocks, not point decoding.
    assert_eq!(
        metadata.len(),
        4,
        "explicit reader-open metadata ranges: {metadata:?}"
    );
    assert_eq!(metadata[0].len(), 8);
    assert_eq!(metadata[1].end, metadata[0].start);
    assert_eq!(metadata[2].len(), 28);
    assert_eq!(metadata[2].end, metadata[1].start);
    assert_eq!(metadata[3].end, metadata[2].start);
    assert!(
        metadata[3].start > 0,
        "reader open must not read the stored payload"
    );
    eprintln!(
        "explicit reader open: {} metadata calls, {} bytes; ranges={metadata:?}",
        metadata.len(),
        metadata.iter().map(std::ops::Range::len).sum::<usize>()
    );
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_written_warm_uses_existing_decoded_cache_without_point_decoding() {
    if !own_audit_worker(
        module_path!(),
        "geo_written_warm_uses_existing_decoded_cache_without_point_decoding",
    ) {
        return;
    }
    let _on = SettingGuard::set(Some("1"));
    let (_root, index) = merged_location_fixture(256, 1);
    index.reload().unwrap().build();
    wait_for_certificate(&index);
    crate::index::geo_coordinates::POINT_READS.with(|n| n.set(0));
    QUERY_STATS.with(|s| s.set((0, 0, 0)));
    let accelerated = geo_ids(&index, true, false);
    let (proven, stored, _) = QUERY_STATS.with(|s| s.get());
    assert!(proven > 0, "accelerated search must use its certificate");
    assert_eq!(stored, 0, "accelerated eligibility read stored JSON");
    assert_eq!(accelerated.len(), 10);
    assert_eq!(accelerated, geo_ids(&index, false, false));
    assert_eq!(
        crate::index::geo_coordinates::POINT_READS.with(|n| n.get()),
        0,
        "warm query decoded exact fast values instead of reusing checked coordinates"
    );
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_written_cache_bounds_temporary_coordinates_independently_of_payload() {
    let _off = SettingGuard::set(Some("0"));
    for count in [DOCUMENT_BYTES / 32, DOCUMENT_BYTES / 32 + 1] {
        let root = TempDir::new().unwrap();
        let index = Index::create_in_dir(root.path()).unwrap();
        index
            .add_documents_simple(&[json!({"objectID":"one",
            "payload":"x".repeat(2 * DOCUMENT_BYTES),
            "_geoloc":vec![json!({"lat":0,"lng":0});count]})])
            .unwrap();
        for reader in index.reader().searcher().segment_readers() {
            for flat in [false, true] {
                let mut p = if flat {
                    progress::Progress::flat(reader)
                } else {
                    progress::Progress::new(reader)
                }
                .unwrap();
                assert_eq!(
                    p.advance(reader, &index.converter(), || true),
                    (count == DOCUMENT_BYTES / 32).then_some(true),
                    "coordinate bound, count={count}, flat={flat}"
                );
                assert!(p.coverage.bytes() <= SEGMENT_BYTES);
                assert!(p.dictionary_bytes_for_test() <= SEGMENT_BYTES);
                if count == DOCUMENT_BYTES / 32 {
                    assert_eq!(p.coverage.locations(0).len(), count);
                }
            }
        }
    }
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_written_partial_or_wrong_postings_keep_fallback_before_and_after_merge() {
    use tantivy::{schema::Value as _, Document as _};
    let _off = SettingGuard::set(Some("0"));
    for bad in [vec![], vec![u64::MAX - 1]] {
        let root = TempDir::new().unwrap();
        let index = Index::create_in_dir(root.path()).unwrap();
        let schema = index.inner().schema();
        let cells = schema.get_field("_geo_cells").unwrap();
        let mut writer = index.writer().unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for (id, values) in [("valid", vec![u64::MAX]), ("gap", bad.clone())] {
            let doc = crate::types::Document::from_json(
                &json!({"objectID":id, "_geoloc":{"lat":0,"lng":0}}),
            )
            .unwrap();
            let original = index.converter().to_tantivy(&doc, None).unwrap();
            let mut altered = TantivyDocument::new();
            for (field, value) in original.iter_fields_and_values() {
                if field != cells || (id == "valid" && value.as_u64() != Some(u64::MAX)) {
                    altered.add_field_value(field, value);
                }
            }
            for value in values {
                altered.add_u64(cells, value);
            }
            writer.add_document(altered).unwrap();
        }
        writer.commit().unwrap();
        index.reload().unwrap().build();
        assert!(crate::index::geo_coordinates::open(
            &index.reader().searcher().segment_readers()[0]
        )
        .unwrap()
        .is_none());
        assert_eq!(geo_ids(&index, true, false), geo_ids(&index, false, false));
        index
            .add_documents(
                &mut writer,
                vec![crate::types::Document::from_json(
                    &json!({"objectID":"new", "_geoloc":{"lat":0,"lng":0}}),
                )
                .unwrap()],
            )
            .unwrap();
        writer.commit().unwrap();
        writer
            .merge(&index.inner().searchable_segment_ids().unwrap())
            .wait()
            .unwrap();
        index.reload().unwrap().build();
        assert_eq!(index.reader().searcher().segment_readers().len(), 1);
        assert!(crate::index::geo_coordinates::open(
            &index.reader().searcher().segment_readers()[0]
        )
        .unwrap()
        .is_none());
        assert_eq!(geo_ids(&index, true, false), geo_ids(&index, false, false));
    }
}
pub(super) fn legacy_documents(index: &Index, docs: &[serde_json::Value]) {
    use tantivy::{schema::Value as _, Document as _};
    let cells = index.inner().schema().get_field("_geo_cells").unwrap();
    let mut writer = index.writer().unwrap();
    let converter = index.converter();
    for doc in docs {
        let document = crate::types::Document::from_json(doc).unwrap();
        let native = converter.to_tantivy(&document, None).unwrap();
        let mut legacy = TantivyDocument::new();
        let points = index.inner().schema().get_field("_geo_points").ok();
        let mut row = 0;
        for (field, value) in native.iter_fields_and_values() {
            if Some(field) == points {
                row += 1;
                if row % 3 != 1 {
                    continue;
                } // Historical packed-only fast column.
            }
            if field != cells || value.as_u64() != Some(u64::MAX) {
                legacy.add_field_value(field, value);
            }
        }
        writer.add_document(legacy).unwrap();
    }
    writer.commit().unwrap();
    index.reload().unwrap().build();
}
fn merged_location_fixture(records: usize, distinct: usize) -> (TempDir, Index) {
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let docs = (0..records)
        .map(|id| {
            json!({"objectID":id.to_string(), "_geoloc":if distinct > 0 {
                (0..distinct).map(|lng| json!({"lat":id as f64 * 1e-7,"lng":lng})).collect::<Vec<_>>()
            } else { vec![json!({"lat":0,"lng":0});110] }})
        })
        .collect::<Vec<_>>();
    index.add_documents_simple(&docs).unwrap();
    let ids = index.inner().searchable_segment_ids().unwrap();
    let mut writer = index.writer().unwrap();
    writer.merge(&ids).wait().unwrap();
    drop(writer);
    (root, index)
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_ready_repeated_exact_location_lists_fit_the_existing_budget() {
    if !own_audit_worker(
        module_path!(),
        "geo_ready_repeated_exact_location_lists_fit_the_existing_budget",
    ) {
        return;
    }
    let (_root, index) = merged_location_fixture(5000, 0);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    for reader in index.reader().searcher().segment_readers() {
        let coverage = audit(reader, &index.converter(), Instant::now() + AUDIT_TIME)
            .expect("repeated exact location lists must share coordinates within 8 MiB");
        assert!(coverage.bytes() <= SEGMENT_BYTES);
        assert!((0..reader.max_doc()).all(|id| coverage.locations(id).len() == 110));
    }
    wait_for_certificate(&index);
    QUERY_STATS.with(|s| s.set((0, 0, 0)));
    assert_eq!(geo_ids(&index, true, false).len(), 10);
    let (certified, stored, _) = QUERY_STATS.with(|s| s.get());
    assert!(certified > 0);
    assert_eq!(stored, 0);
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_open_reload_neither_waits_for_audit_nor_leaks_threads() {
    use std::process::Command;
    if std::env::var_os("FJ_GEO_CHURN_CHILD").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "query::geo_acceleration::tests::geo_review_open_reload_neither_waits_for_audit_nor_leaks_threads", "--nocapture"])
            .env("FJ_GEO_CHURN_CHILD", "1").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let _on = SettingGuard::set(Some("1"));
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    index
        .add_documents_simple(&[json!({"objectID":"one","_geoloc":{"lat":0,"lng":0}})])
        .unwrap();
    index.reload().unwrap().build();
    let flag = ["-L", "-M"][usize::from(cfg!(target_os = "macos"))];
    let pid = std::process::id().to_string();
    let threads = || {
        let output = Command::new("ps")
            .args([flag, "-p", &pid, "-o", "comm="])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().lines().count()
    };
    let before = threads();
    let busy = STATE.get().unwrap().cache.lock().unwrap();
    let path = root.path().to_path_buf();
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        for _ in 0..16 {
            Index::open(&path).unwrap().reload().unwrap().build();
        }
        send.send(()).unwrap();
    });
    let progressed = receive.recv_timeout(Duration::from_secs(1)).is_ok();
    drop(busy);
    worker.join().unwrap();
    let after = threads();
    assert!(progressed && after <= before + 1);
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_distinct_segments_retain_main_capacity() {
    let _off = SettingGuard::set(Some("0"));
    for (records, distinct) in [(200_000, 1), (100_000, 2)] {
        let (_root, index) = merged_location_fixture(records, distinct);
        index.reload().unwrap().build();
        let searcher = index.reader().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let reader = &searcher.segment_readers()[0];
        let coverage = audit(reader, &index.converter(), Deadline(None))
            .expect("main admits distinct one/two-point records within8MiB");
        assert!(coverage.bytes() <= SEGMENT_BYTES);
        assert!((0..reader.max_doc()).all(|id| coverage.locations(id).len() == distinct));
    }
}

#[test]
fn geo_audit_does_not_reconstruct_unrelated_fields() {
    for has_geo in [false, true] {
        let root = TempDir::new().unwrap();
        let index = Index::create_in_dir(root.path()).unwrap();
        let docs = (0..64)
            .map(|id| {
                let mut doc = json!({"objectID":id.to_string(),
                "payload":{"nested":vec!["irrelevant".repeat(64);8]}});
                if has_geo {
                    doc["_geoloc"] = json!([{"lat":45,"lng":90},{"lat":-45,"lng":-90}]);
                }
                doc
            })
            .collect::<Vec<_>>();
        index.add_documents_simple(&docs).unwrap();
        let converter = DocumentConverter::new(index.schema(), &index.inner().schema()).unwrap();
        for reader in index.reader().searcher().segment_readers() {
            let coverage =
                audit(reader, &converter, Instant::now() + Duration::from_secs(2)).unwrap();
            for id in 0..reader.max_doc() {
                assert_eq!(coverage.locations(id).len(), if has_geo { 2 } else { 0 });
            }
        }
        assert_eq!(
            converter.decoded_document_count(),
            0,
            "coverage auditing must project coordinates, not reconstruct every full record"
        );
    }
}

#[test]
fn geo_audit_certifies_every_accepted_location() {
    if !own_audit_worker(
        module_path!(),
        "geo_audit_certifies_every_accepted_location",
    ) {
        return;
    }
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    index
        .add_documents_simple(&[json!({"objectID":"multi", "_geoloc":[
            {"lat":45,"lng":90},{"lat":-45,"lng":-90},{"lat":360,"lng":0}
        ]})])
        .unwrap();
    let searcher = index.reader().searcher();
    enqueue(index.geo_source());
    finish_enqueued_audits();
    assert!(
        certificate(&searcher.segment_readers()[0]).is_some(),
        "a complete multi-location segment must be certified in the background"
    );
}

#[test]
fn geo_audit_store_budget_refuses_expansion_before_deserialization() {
    let root = TempDir::new().unwrap();
    let index = legacy_index(root.path());
    legacy_documents(
        &index,
        &[json!({"objectID":"oversized", "payload":"x".repeat(262_144)})],
    );
    let searcher = index.reader().searcher();
    let reader = &searcher.segment_readers()[0];
    let store = reader.get_store_reader_bounded(1, 1_048_576).unwrap();
    assert!(progress::Progress::new(reader)
        .unwrap()
        .advance(reader, &index.converter(), || true)
        .is_none());
    assert!(
        store
            .get_bounded::<TantivyDocument>(0, 16_384, 16_384)
            .is_err(),
        "a tiny compressed block must not bypass the expanded-memory budget"
    );
    assert!(
        store.get::<TantivyDocument>(0).is_ok(),
        "normal reads retain the existing contract"
    );
    assert!(
        store
            .get_bounded::<TantivyDocument>(0, 16_384, 16_384)
            .is_err(),
        "an already cached block must also obey the observer budget"
    );
}

#[test]
fn geo_audit_store_document_budget_is_independent_of_block_budget() {
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    index
        .add_documents_simple(&[json!({"objectID":"large-doc", "payload":"x".repeat(65_536)})])
        .unwrap();
    let searcher = index.reader().searcher();
    let store = searcher.segment_readers()[0]
        .get_store_reader_bounded(0, 1_048_576)
        .unwrap();
    assert!(
        store
            .get_bounded::<TantivyDocument>(0, 1_048_576, 1024)
            .is_err(),
        "a permitted block must not bypass the per-document decode budget"
    );
}

#[test]
fn geo_audit_store_offset_index_is_bounded_before_open() {
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    index
        .add_documents_simple(&[json!({"objectID":"small"})])
        .unwrap();
    let searcher = index.reader().searcher();
    assert!(
        searcher.segment_readers()[0]
            .get_store_reader_bounded(0, 0)
            .is_err(),
        "offset-index bytes must be bounded before opening the store"
    );
}

pub(super) fn wait_for_certificate(index: &Index) {
    let searcher = index.reader().searcher();
    finish_enqueued_audits();
    assert!(
        searcher
            .segment_readers()
            .iter()
            .all(|reader| certificate(reader).is_some()),
        "background coverage missing"
    );
}

fn geo_ids(index: &Index, accelerated: bool, skip: bool) -> Vec<String> {
    use crate::query::geo::{AroundRadius, GeoParams, GeoPoint};
    let mut executor = crate::query::QueryExecutor::new(index.converter(), index.inner().schema())
        .with_geo(Some(GeoParams {
            around: Some(GeoPoint { lat: 0.0, lng: 0.0 }),
            around_radius: Some(AroundRadius::Meters(10)),
            ..Default::default()
        }));
    executor.geo_acceleration = accelerated;
    executor.geo_skip_candidate =
        skip || std::env::var_os("FLAPJACK_TEST_GEO_SKIP_CANDIDATE").is_some();
    executor
        .execute_with_facets(
            &index.reader().searcher(),
            Box::new(tantivy::query::AllQuery),
            None,
            &crate::query::executor::FacetSearchParams {
                sort: None,
                limit: 10,
                offset: 0,
                has_text_query: false,
                facet_requests: None,
                distinct_count: None,
            },
        )
        .unwrap()
        .documents
        .into_iter()
        .map(|hit| hit.document.id)
        .collect()
}

#[test]
fn geo_audit_query_uses_certified_cells_without_stored_candidate_reads() {
    if !own_audit_worker(
        module_path!(),
        "geo_audit_query_uses_certified_cells_without_stored_candidate_reads",
    ) {
        return;
    }
    let root = TempDir::new().unwrap();
    let index = legacy_index(root.path());
    legacy_documents(
        &index,
        &[
            json!({"objectID":"near", "_geoloc":{"lat":0,"lng":0}}),
            json!({"objectID":"far", "_geoloc":{"lat":45,"lng":90}}),
        ],
    );
    enqueue(index.geo_source());
    wait_for_certificate(&index);
    let expected = geo_ids(&index, false, false);
    assert_eq!(expected, ["near"]);
    QUERY_STATS.with(|stats| stats.set((0, 0, 0)));
    assert_eq!(
        geo_ids(&index, true, false),
        expected,
        "ordered IDs: certified eligibility differs from scan"
    );
    let (certified, decoded, pruned) = QUERY_STATS.with(|stats| stats.get());
    assert!(certified > 0, "the query must actually use its certificate");
    assert_eq!(
        decoded, 0,
        "certified eligibility must not decode stored records"
    );
    assert!(
        pruned > 0,
        "the cell cover must actually skip a nonlocal candidate"
    );
    // Hold the shared cache until the query answers: a blocking lookup cannot pass.
    std::thread::scope(|scope| {
        let cache = STATE.get().unwrap().cache.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let index = &index;
        let thread = scope.spawn(move || {
            send.send(geo_ids(index, true, false)).unwrap();
        });
        let answer = receive.recv_timeout(Duration::from_secs(1));
        drop(cache); // Release and join even on the deliberately blocking mutant.
        thread.join().unwrap();
        assert_eq!(
            answer.expect("a busy certificate cache must fall back without waiting"),
            expected
        );
    });
    assert_ne!(
        geo_ids(&index, true, true),
        expected,
        "ordered-id oracle must reject a real candidate-skipping mutation"
    );
}

pub(super) struct SettingGuard(Option<std::ffi::OsString>);
impl SettingGuard {
    pub(super) fn set(value: Option<&str>) -> Self {
        let old = std::env::var_os(SETTING);
        match value {
            Some(value) => std::env::set_var(SETTING, value),
            None => std::env::remove_var(SETTING),
        }
        Self(old)
    }
}
impl Drop for SettingGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var(SETTING, value),
            None => std::env::remove_var(SETTING),
        }
    }
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_page_default_does_not_decode_every_nearby_record() {
    if !own_audit_worker(
        module_path!(),
        "geo_page_default_does_not_decode_every_nearby_record",
    ) {
        return;
    }
    assert_geo_page_decode_bound(None, false, false, false);
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_page_certified_does_not_rank_every_nearby_record() {
    if !own_audit_worker(
        module_path!(),
        "geo_page_certified_does_not_rank_every_nearby_record",
    ) {
        return;
    }
    assert_geo_page_decode_bound(Some("1"), false, false, false);
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_page_pruning_preserves_earlier_custom_rank_and_distance_ties() {
    if !own_audit_worker(
        module_path!(),
        "geo_page_pruning_preserves_earlier_custom_rank_and_distance_ties",
    ) {
        return;
    }
    assert_geo_page_decode_bound(Some("1"), true, false, false);
    assert_geo_page_decode_bound(Some("1"), false, true, false);
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_ready_equal_distance_page_decodes_only_retained_hits() {
    if !own_audit_worker(
        module_path!(),
        "geo_ready_equal_distance_page_decodes_only_retained_hits",
    ) {
        return;
    }
    assert_geo_page_decode_bound(Some("1"), false, false, true);
    assert_geo_page_decode_bound(Some("1"), false, true, true);
}

fn assert_geo_page_decode_bound(
    setting: Option<&str>,
    custom_first: bool,
    bucketed: bool,
    tied: bool,
) {
    use crate::index::manager::GlobalRankingPlan;
    use crate::index::settings::IndexSettings;
    use crate::query::executor::FacetSearchParams;
    use crate::query::geo::{AroundRadius, GeoParams, GeoPoint};
    let _setting = SettingGuard::set(setting);
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let docs = (0..512)
        .map(|n| {
            json!({"objectID":format!("point_{n:04}"),
        "price":512-n,"payload":"irrelevant ".repeat(128),
        "_geoloc":{"lat":if tied { 45. + n as f64 * 1e-9 } else { n as f64 / 10000. },"lng":0}})
        })
        .collect::<Vec<_>>();
    index.add_documents_simple(&docs).unwrap();
    enqueue(index.geo_source());
    wait_for_certificate(&index);
    let settings = Arc::new(IndexSettings {
        ranking: Some(if custom_first {
            vec!["custom".into(), "geo".into()]
        } else {
            vec!["typo".into(), "geo".into(), "custom".into()]
        }),
        custom_ranking: Some(vec!["asc(price)".into()]),
        ..Default::default()
    });
    let geo = GeoParams {
        around: Some(GeoPoint { lat: 0., lng: 0. }),
        around_radius: Some(if tied {
            AroundRadius::Meters(6_000_000)
        } else {
            AroundRadius::Meters(100_000)
        }),
        around_precision: crate::query::geo::AroundPrecisionConfig {
            fixed: bucketed.then_some(100_000),
            ..Default::default()
        },
        ..Default::default()
    };
    // The independent converter excludes background-audit work from the count.
    let converter =
        Arc::new(DocumentConverter::new(index.schema(), &index.inner().schema()).unwrap());
    let mut plan = GlobalRankingPlan::basic("", &[], Some(&settings)).with_geo(Some(geo.clone()));
    if tied {
        let cache = Arc::new(crate::index::manager::RankingColumnsCache::default());
        let budget = crate::MemoryObserver::global();
        cache.build_unseen(index.reader(), &["price".into()], "geo-page", budget, None);
        plan = plan.with_column_cache(cache);
    }
    let executor = crate::QueryExecutor::new(converter.clone(), index.inner().schema())
        .with_settings(Some(settings))
        .with_geo(Some(geo))
        .with_global_ranking(Some(Arc::new(plan)));
    QUERY_STATS.with(|stats| stats.set((0, 0, 0)));
    let result = executor
        .execute_with_facets(
            &index.reader().searcher(),
            Box::new(tantivy::query::AllQuery),
            None,
            &FacetSearchParams {
                sort: None,
                limit: 20,
                offset: 7,
                has_text_query: false,
                facet_requests: None,
                distinct_count: None,
            },
        )
        .unwrap();
    assert_eq!(result.total, 512);
    assert_eq!(
        result
            .documents
            .iter()
            .map(|h| h.document.id.clone())
            .collect::<Vec<_>>(),
        (7..27)
            .map(|n| format!(
                "point_{:04}",
                if custom_first || bucketed { 511 - n } else { n }
            ))
            .collect::<Vec<_>>()
    );
    let (certified, stored, _) = QUERY_STATS.with(|stats| stats.get());
    assert!(
        certified > 0,
        "default geo page must use its verified coverage"
    );
    assert_eq!(stored, 0, "eligibility must not read every stored record");
    if !custom_first && !bucketed {
        assert!(
            converter.decoded_document_count()
                <= 27 * index.reader().searcher().segment_readers().len(),
            "ranking decoded {} records for a 27-record window",
            converter.decoded_document_count()
        );
    }
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_audit_explicit_off_then_default_open_and_reload_schedule_background_work() {
    if !own_audit_worker(
        module_path!(),
        "geo_audit_explicit_off_then_default_open_and_reload_schedule_background_work",
    ) {
        return;
    }
    let root = TempDir::new().unwrap();
    {
        let _off = SettingGuard::set(Some("0"));
        let index = Index::create_in_dir(root.path()).unwrap();
        index
            .add_documents_simple(&[json!({"objectID":"first", "_geoloc":{"lat":0,"lng":0}})])
            .unwrap();
        assert!(!enabled());
        assert!(index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .all(|reader| certificate(reader).is_none()));
    }
    let _on = SettingGuard::set(None);
    let index = Index::open(root.path()).unwrap();
    wait_for_certificate(&index);
    index
        .add_documents_simple(&[json!({"objectID":"second", "_geoloc":{"lat":45,"lng":90}})])
        .unwrap();
    wait_for_certificate(&index);
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_audit_corrupt_declared_array_is_refused_before_decoder_allocation_and_scans() {
    if !own_audit_worker(
        module_path!(),
        "geo_audit_corrupt_declared_array_is_refused_before_decoder_allocation_and_scans",
    ) {
        return;
    }
    use std::sync::atomic::{AtomicBool, Ordering};
    use tantivy::directory::{Directory, ManagedDirectory, MmapDirectory};
    use tantivy::schema::document::{DeserializeError, DocumentDeserialize, DocumentDeserializer};
    use tantivy::store::{Compressor, StoreWriter};
    use tantivy_common::{BinarySerializable, VInt};
    static ENTERED: AtomicBool = AtomicBool::new(false);
    struct AllocationCanary;
    impl DocumentDeserialize for AllocationCanary {
        fn deserialize<'de, D: DocumentDeserializer<'de>>(_: D) -> Result<Self, DeserializeError> {
            ENTERED.store(true, Ordering::SeqCst);
            Ok(Self)
        }
    }
    let _off = SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let store_name;
    let live;
    {
        let index = legacy_index(root.path());
        legacy_documents(
            &index,
            &[
                json!({"objectID":"deleted", "_geoloc":{"lat":0,"lng":0}}),
                json!({"objectID":"live", "_geoloc":{"lat":0,"lng":0}}),
            ],
        );
        let searcher = index.reader().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let segment = &searcher.segment_readers()[0];
        let store = segment.get_store_reader(0).unwrap();
        let first = store.get::<TantivyDocument>(0).unwrap();
        assert_eq!(
            index
                .converter()
                .from_tantivy(first, segment.schema(), String::new())
                .unwrap()
                .id,
            "deleted"
        );
        live = store.get_document_bytes(1).unwrap().to_vec();
        store_name =
            std::path::PathBuf::from(format!("{}.store", segment.segment_id().uuid_string()));
        let mut writer = index.writer().unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        writer.delete_term(tantivy::Term::from_field_text(
            index.inner().schema().get_field("_id").unwrap(),
            "deleted",
        ));
        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();
    }
    // Keep the same physical doc IDs, postings and delete bitset. Only the
    // deleted row's store bytes are corrupt; an exact live scan remains valid.
    let directory =
        ManagedDirectory::wrap(Box::new(MmapDirectory::open(root.path()).unwrap())).unwrap();
    directory.delete(&store_name).unwrap();
    let mut corrupt = Vec::new();
    VInt(1).serialize(&mut corrupt).unwrap();
    0u32.serialize(&mut corrupt).unwrap();
    corrupt.push(12); // Existing ARRAY_CODE, then an impossible container length.
    VInt(1u64 << 40).serialize(&mut corrupt).unwrap();
    assert!(corrupt.len() < 20);
    let mut writer = StoreWriter::new(
        directory.open_write(&store_name).unwrap(),
        Compressor::None,
        16384,
        false,
    )
    .unwrap();
    writer.store_bytes(&corrupt).unwrap();
    writer.store_bytes(&live).unwrap();
    writer.close().unwrap();
    drop(directory);
    let index = Index::open(root.path()).unwrap();
    let searcher = index.reader().searcher();
    let segment = &searcher.segment_readers()[0];
    assert_eq!((segment.max_doc(), segment.num_docs()), (2, 1));
    let store = segment.get_store_reader_bounded(0, INDEX_BYTES).unwrap();
    ENTERED.store(false, Ordering::SeqCst);
    assert!(
        store.get::<AllocationCanary>(0).is_ok(),
        "ordinary decoder path stays unchanged"
    );
    assert!(ENTERED.load(Ordering::SeqCst));
    ENTERED.store(false, Ordering::SeqCst);
    assert!(store.get_bounded::<AllocationCanary>(0, BLOCK_BYTES, DOCUMENT_BYTES).is_err(),
            "tiny bytes with a huge declared array must be refused before entering the allocating decoder");
    assert!(!ENTERED.load(Ordering::SeqCst));
    enqueue(index.geo_source());
    finish_enqueued_audits();
    assert!(
        STATE
            .get()
            .unwrap()
            .cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .any(|(id, coverage)| *id == key(segment) && coverage.is_none()),
        "background audit did not finish with a refusal"
    );
    assert!(certificate(segment).is_none());
    QUERY_STATS.with(|stats| stats.set((0, 0, 0)));
    assert_eq!(geo_ids(&index, true, false), ["live"]);
    let (certified, decoded, _) = QUERY_STATS.with(|stats| stats.get());
    assert_eq!(certified, 0);
    assert!(
        decoded > 0,
        "uncertified live segment must retain the exact scan"
    );
}

#[test]
fn geo_audit_expired_deadline_refuses_coverage() {
    // Other tests spawn children: an inherited flock can outlive the dropped writer until exec.
    if !own_audit_worker(
        module_path!(),
        "geo_audit_expired_deadline_refuses_coverage",
    ) {
        return;
    }
    let (_root, index) = merged_location_fixture(1, 1);
    let searcher = index.reader().searcher();
    let reader = &searcher.segment_readers()[0];
    assert!(audit(reader, &index.converter(), Instant::now()).is_none());
    assert!(audit(reader, &index.converter(), Deadline(None)).is_some());
}
