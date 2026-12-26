use super::slice_tests::{bytes, fixture, BEFORE_QUEUE};
use super::tests::{legacy_documents, legacy_index};
use super::*;
use crate::index::Index;
use serde_json::json;
fn owns(r: &Request, index: &Index) -> bool {
    r.source.ptr_eq(&Arc::downgrade(index.geo_source()))
}
fn flat(state: &State, reader: &SegmentReader) -> Option<Proof> {
    state.proof(|| Progress::flat(reader)).flatten()
}
fn queued_slices(mode: &str) {
    assert_eq!(AUDIT_TIME, Duration::from_secs(10));
    let fixtures: Vec<_> = (0..12)
        .map(|_| {
            let root = tempfile::tempdir().unwrap();
            let index = legacy_index(root.path());
            // These clock slices exercise the stored-record audit, not proven columns.
            legacy_documents(
                &index,
                &[json!({"objectID":"multi","_geoloc":[{"lat":1,"lng":2},{"lat":3,"lng":4}]})],
            );
            drop(index);
            let index = Index::open(root.path()).unwrap();
            index
                .writer()
                .unwrap()
                .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
            (root, index)
        })
        .collect();
    let state = State::default();
    let readers: Vec<_> = fixtures
        .iter()
        .map(|(_, i)| i.reader().searcher().segment_readers()[0].clone())
        .collect();
    for (_, index) in &fixtures {
        state.enqueue(index.geo_source());
    }
    if mode == "flat" {
        let mut queue = state.pending.lock().unwrap();
        let request = queue
            .iter_mut()
            .find(|r| owns(r, &fixtures[0].1))
            .expect("first index lost");
        request.progress = Some((key(&readers[0]), flat(&state, &readers[0]).unwrap()));
    }
    let document =
        crate::types::Document::from_json(&json!({"objectID":"tick","_geoloc":{"lat":1,"lng":2}}))
            .unwrap();
    let converter = fixtures[0].1.converter();
    let raw = converter.to_tantivy(&document, None).unwrap();
    let (mut next, mut seconds, mut turns) = (None, 0, [0; 12]);
    while !readers.iter().all(|r| {
        state
            .cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .any(|(k, c)| *k == key(r) && c.is_some())
    }) {
        let request = next
            .take()
            .or_else(|| state.pending.lock().unwrap().pop_front())
            .expect("queue lost an index");
        let owner = fixtures
            .iter()
            .position(|(_, i)| owns(&request, i))
            .unwrap();
        let index = &fixtures[owner].1;
        let writer_index = if mode == "writes" {
            &fixtures[0].1
        } else {
            index
        };
        let mut writer = writer_index.writer().unwrap();
        if mode == "noop" {
            writer.run::<[_; 0]>([]).unwrap();
        }
        let deadline = seconds + AUDIT_TIME.as_secs();
        let request = state
            .turn(request, || {
                seconds += 1;
                if mode == "writes" {
                    writer.add_document(raw.clone()).unwrap();
                }
                seconds < deadline
            })
            .unwrap();
        if mode == "writes" {
            writer.commit().unwrap();
        }
        drop(writer);
        if mode == "writes" {
            fixtures[0].1.reload().unwrap().build();
        }
        if mode != "noop" {
            for (_, current) in &fixtures {
                state.enqueue(current.geo_source());
            }
        }
        let paused = request.progress.is_some();
        if let Some((_, p)) = &request.progress {
            assert!(
                p.data.coverage.bytes() <= SEGMENT_BYTES
                    && p.data.dictionary_bytes_for_test() <= SEGMENT_BYTES
            );
        }
        next = state.schedule(request);
        if paused {
            assert!(!owns(next.as_ref().expect("second index's turn"), index));
            assert!(state
                .pending
                .lock()
                .unwrap()
                .iter()
                .any(|r| owns(r, index) && r.progress.is_some()));
        }
        turns[owner] += 1;
        assert!(
            turns.iter().sum::<usize>() < 128,
            "merge discarded partial progress"
        );
    }
    assert!(seconds > AUDIT_TIME.as_secs() && turns.iter().all(|n| *n > 1));
    for (n, reader) in readers.iter().enumerate() {
        let cache = state.cache.lock().unwrap();
        let actual = cache
            .entries
            .iter()
            .find(|(k, _)| *k == key(reader))
            .unwrap()
            .1
            .as_ref()
            .unwrap();
        let exact = if mode == "flat" && n == 0 {
            audit_flat(reader, &fixtures[n].1.converter(), Deadline(None))
        } else {
            audit(reader, &fixtures[n].1.converter(), Deadline(None))
        }
        .unwrap();
        assert_eq!(bytes(actual), bytes(&exact));
    }
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_progress_survives_one_write_per_clock_second() {
    queued_slices("writes");
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_progress_noop_without_reload_still_certifies() {
    queued_slices("noop");
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_flat_multipoint_document_resumes_inside_the_record() {
    queued_slices("flat");
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_twelve_indexes_certify_after_restart_and_rotate() {
    queued_slices("restart");
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_review_concurrent_reload_keeps_the_latest_reader() {
    let (_root, index) = fixture();
    let state = State::default();
    state.enqueue(index.geo_source());
    let mut queue = state.pending.lock().unwrap();
    std::thread::scope(|scope| {
        let (arrived, ready) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let old = scope.spawn(|| {
            BEFORE_QUEUE.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    arrived.send(()).unwrap();
                    let _ = gate.recv();
                }))
            });
            state.enqueue(index.geo_source());
        });
        ready.recv_timeout(AUDIT_TIME).unwrap();
        index
            .add_documents_simple(&[json!({"objectID":"new","_geoloc":{"lat":5,"lng":6}})])
            .unwrap();
        queue[0].readers = index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .map(key)
            .collect();
        release.send(()).unwrap();
        drop(queue);
        old.join().unwrap();
    });
    let expected: Vec<_> = index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .map(key)
        .collect();
    let mut request = state.pending.lock().unwrap().pop_front().unwrap();
    assert_eq!(request.readers, expected);
    while !request.readers.is_empty() {
        request = state.turn(request, || true).unwrap();
    }
    assert!(expected.iter().all(|id| state
        .cache
        .lock()
        .unwrap()
        .entries
        .iter()
        .any(|(k, c)| k == id && c.is_some())));
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_flat_completed_proof_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let index = legacy_index(root.path());
    legacy_documents(
        &index,
        &[json!({"objectID":"multi","_geoloc":[{"lat":1,"lng":2},{"lat":3,"lng":4}]})],
    );
    for reader in index.reader().searcher().segment_readers() {
        let exact = audit_flat(reader, &index.converter(), Deadline(None)).unwrap();
        let mut p = progress::Progress::flat(reader).unwrap();
        let mut slices = 0;
        loop {
            let mut units = 0;
            let done = p
                .advance(reader, &index.converter(), || {
                    units += 1;
                    units <= 3
                })
                .unwrap();
            slices += 1;
            if done {
                break;
            }
            assert!(slices < 128, "lost point/level progress");
            assert!(p.coverage.bytes() <= SEGMENT_BYTES);
        }
        assert!(slices > 2);
        assert_eq!(bytes(&p.coverage), bytes(&exact));
        assert_eq!(p.advance(reader, &index.converter(), || true), Some(true));
        assert_eq!(bytes(&p.coverage), bytes(&exact), "idempotent completion");
    }
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_pending_proofs_have_one_total_budget() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let indexes: Vec<_> = (0..12).map(|_| fixture()).collect();
    let state = State::default();
    for (_, index) in &indexes {
        state.enqueue(index.geo_source());
        let mut q = state.pending.lock().unwrap();
        let r = q.iter_mut().find(|r| owns(r, index)).unwrap();
        let reader = index.reader().searcher().segment_readers()[0].clone();
        r.progress = flat(&state, &reader).map(|p| (key(&reader), p));
    }
    let (root, index) = &indexes[0];
    let owners: Vec<_> = (0..2100)
        .map(|id| {
            let path = root.path().join(id.to_string());
            let owner = Source::new(&path, index.reader(), &index.converter());
            state.enqueue(&owner);
            owner
        })
        .collect();
    let q = state.pending.lock().unwrap();
    let retained =
        q.len() * REQUEST_BYTES + q.iter().filter(|r| r.progress.is_some()).count() * PROOF_BYTES;
    assert_eq!(retained + state.budget.available_permits(), PENDING_BYTES);
    assert_eq!(q[0].owner.id, index.geo_source().id, "index forgotten");
    assert!(q[0].progress.is_none(), "oldest partial was not restarted");
    assert_eq!(owners.len(), 2100);
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_pending_closed_index_releases_its_readers() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let (_root, index) = fixture();
    let converter = Arc::downgrade(&index.converter());
    let state = State::default();
    state.enqueue(index.geo_source());
    drop(index);
    assert!(
        converter.upgrade().is_none(),
        "closed index retained by pending audit"
    );
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_reopen_coalesces_by_index_identity() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let (root, original) = fixture();
    let state = State::default();
    state.enqueue(original.geo_source());
    let reopened = Index::open(root.path()).unwrap();
    state.enqueue(reopened.geo_source());
    assert_eq!(
        state.pending.lock().unwrap().len(),
        1,
        "reopen duplicated the index audit"
    );
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_capacity_eviction_leaves_the_worker_idle() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let indexes: Vec<_> = (0..65).map(|_| fixture()).collect();
    let state = State::default();
    for (_, index) in &indexes {
        state.enqueue(index.geo_source());
    }
    let mut next = None;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..65 {
        let r = next
            .take()
            .or_else(|| state.pending.lock().unwrap().pop_front())
            .unwrap();
        next = state.schedule(state.turn(r, || true).unwrap());
        seen.extend(
            state
                .cache
                .lock()
                .unwrap()
                .entries
                .iter()
                .filter(|(_, c)| c.is_some())
                .map(|(k, _)| *k),
        );
    }
    assert_eq!(seen.len(), 65);
    assert_eq!(state.cache.lock().unwrap().entries.len(), 64);
    assert!(next.is_none(), "capacity eviction requeued unchanged data");
    assert!(state.pending.lock().unwrap().is_empty());
    let (root, dead) = fixture();
    state.enqueue(dead.geo_source());
    let pos = state
        .pending
        .lock()
        .unwrap()
        .iter()
        .position(|r| r.source.ptr_eq(&Arc::downgrade(dead.geo_source())))
        .unwrap();
    let r = state.pending.lock().unwrap().remove(pos).unwrap();
    let keys = || {
        state
            .cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|(k, _)| *k)
            .collect::<Vec<_>>()
    };
    let before = keys();
    drop(dead);
    assert!(state.turn(r, || true).is_none());
    assert_eq!(before, keys());
    assert!(
        state.pending.lock().unwrap().is_empty(),
        "dead request woke live owners"
    );
    drop(root);
}
fn uncertified_fixture() -> (tempfile::TempDir, Index) {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let fixture = fixture();
    assert!(fixture
        .1
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .all(|r| certificate(r).is_none()));
    fixture
}
fn assert_global_certificate(index: &Index) {
    super::tests::wait_for_certificate(index);
    for r in index.reader().searcher().segment_readers() {
        assert_eq!(
            bytes(&certificate(r).unwrap()),
            bytes(&audit(r, &index.converter(), Deadline(None)).unwrap())
        );
    }
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_open_alone_reaches_the_global_worker() {
    if !super::tests::own_audit_worker(module_path!(), "geo_open_alone_reaches_the_global_worker") {
        return;
    }
    let (root, index) = uncertified_fixture();
    drop(index);
    let _on = super::tests::SettingGuard::set(Some("1"));
    let index = Index::open(root.path()).unwrap();
    assert_global_certificate(&index);
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_reload_alone_reaches_the_global_worker() {
    if !super::tests::own_audit_worker(module_path!(), "geo_reload_alone_reaches_the_global_worker")
    {
        return;
    }
    let (_root, index) = uncertified_fixture();
    let _on = super::tests::SettingGuard::set(Some("1"));
    index.reload().unwrap().build();
    assert_global_certificate(&index);
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_tenant_load_alone_reaches_the_global_worker() {
    if !super::tests::own_audit_worker(
        module_path!(),
        "geo_tenant_load_alone_reaches_the_global_worker",
    ) {
        return;
    }
    let (root, index) = uncertified_fixture();
    drop(index);
    let _on = super::tests::SettingGuard::set(Some("1"));
    let index = Index::open_with_languages_indexed_separators_and_keep_diacritics(
        root.path(),
        crate::index::get_global_budget(),
        &[],
        &[],
        "",
        &[],
    )
    .unwrap();
    assert_global_certificate(&index);
}
fn paused_segments(
    flat_mode: bool,
    located: bool,
) -> (
    tempfile::TempDir,
    Index,
    State,
    Request,
    SegmentReader,
    SegmentReader,
) {
    let root = tempfile::tempdir().unwrap();
    let index = legacy_index(root.path());
    index
        .writer()
        .unwrap()
        .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let docs = (0..16)
        .map(|n| {
            let mut doc = json!({"objectID":format!("a-{n}")});
            if located {
                doc["_geoloc"] = json!({"lat":-11,"lng":-12});
            }
            doc
        })
        .collect::<Vec<_>>();
    legacy_documents(&index, &docs);
    let ids = index.inner().searchable_segment_ids().unwrap();
    index.writer().unwrap().merge(&ids).wait().unwrap();
    index.reload().unwrap().build();
    let a = index.reader().searcher().segment_readers()[0].clone();
    legacy_documents(
        &index,
        &[
            json!({"objectID":"b-0","_geoloc":{"lat":11,"lng":12}}),
            json!({"objectID":"b-1","_geoloc":{"lat":21,"lng":22}}),
        ],
    );
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 2);
    let b = searcher
        .segment_readers()
        .iter()
        .find(|r| r.segment_id() != a.segment_id())
        .unwrap()
        .clone();
    let state = State::default();
    state.enqueue(index.geo_source());
    let mut request = state.pending.lock().unwrap().pop_front().unwrap();
    request.readers = vec![key(&a), key(&b)];
    let mut p = state
        .proof(|| {
            if flat_mode {
                Progress::flat(&a)
            } else {
                Progress::new(&a)
            }
        })
        .flatten()
        .unwrap();
    let mut steps = 0;
    assert_eq!(
        p.data.advance(&a, &index.converter(), || {
            steps += 1;
            steps <= if flat_mode && located { 89 } else { 9 }
        }),
        Some(false)
    );
    let scanned = if flat_mode {
        p.data.coverage.offsets.len()
    } else {
        p.data.coverage.docs.len()
    };
    assert_eq!(scanned, 8);
    assert!(scanned > b.max_doc() as usize && scanned < a.max_doc() as usize);
    request.progress = Some((key(&a), p));
    (root, index, state, request, a, b)
}
fn remove_a(index: &Index, count: usize) {
    let mut writer = index.writer().unwrap();
    for n in 0..count {
        writer.delete_term(Term::from_field_text(
            index.inner().schema().get_field("_id").unwrap(),
            &format!("a-{n}"),
        ));
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_stale_reader_key_keeps_the_paused_segment() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    for flat_mode in [false, true] {
        for enqueued in [false, true] {
            let (_root, index, state, request, a, b) = paused_segments(flat_mode, false);
            remove_a(&index, 1);
            let current = index.reader().searcher();
            let reader = current
                .segment_readers()
                .iter()
                .find(|r| r.segment_id() == a.segment_id())
                .unwrap();
            assert_ne!(key(reader), key(&a));
            // Selected request stays stale, both before and after the enqueue.
            if enqueued {
                state.enqueue(index.geo_source());
            }
            let mut units = 0;
            let request = state
                .turn(request, || {
                    units += 1;
                    units <= 3
                })
                .unwrap();
            let (saved, p) = request.progress.as_ref().expect("A's partial disappeared");
            assert_eq!(*saved, key(reader), "stale key discarded A's proof");
            let scanned = if flat_mode {
                p.data.coverage.offsets.len()
            } else {
                p.data.coverage.docs.len()
            };
            assert_eq!(scanned, 10, "A restarted instead of continuing");
            let mut units = 0;
            let request = state
                .turn(request, || {
                    units += 1;
                    units <= 11
                })
                .unwrap();
            assert!(request.progress.is_none());
            let cache = state.cache.lock().unwrap();
            let actual = cache
                .entries
                .iter()
                .find(|(k, _)| *k == key(reader))
                .expect("stale key prevented A certification")
                .1
                .as_ref()
                .unwrap();
            let exact = if flat_mode {
                audit_flat(reader, &index.converter(), Deadline(None))
            } else {
                audit(reader, &index.converter(), Deadline(None))
            }
            .unwrap();
            assert_eq!(bytes(actual), bytes(&exact));
            drop(cache);
            let request = state.turn(request, || true).unwrap();
            assert!(request.progress.is_none());
            let cache = state.cache.lock().unwrap();
            let actual = cache
                .entries
                .iter()
                .find(|(k, _)| *k == key(&b))
                .unwrap()
                .1
                .as_ref()
                .unwrap();
            let exact = audit(&b, &index.converter(), Deadline(None)).unwrap();
            assert_eq!(bytes(actual), bytes(&exact));
            for id in 0..b.max_doc() {
                assert_eq!(actual.locations(id), exact.locations(id));
            }
        }
    }
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_selected_reader_discards_another_segments_partial() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    for flat_mode in [false, true] {
        let (_root, index, state, mut request, a, b) = paused_segments(flat_mode, false);
        request.prepare_reader(&a);
        assert!(request.progress.is_some(), "same segment lost progress");
        request.prepare_reader(&b);
        assert!(
            request.progress.is_none(),
            "selected reader retained another segment's proof"
        );
        assert_eq!(
            state.budget.available_permits(),
            PENDING_BYTES - REQUEST_BYTES
        );
        request.readers = vec![key(&b)];
        let request = state.turn(request, || true).unwrap();
        assert!(request.progress.is_none());
        let cache = state.cache.lock().unwrap();
        let actual = cache
            .entries
            .iter()
            .find(|(k, _)| *k == key(&b))
            .unwrap()
            .1
            .as_ref()
            .unwrap();
        assert_eq!(
            bytes(actual),
            bytes(&audit(&b, &index.converter(), Deadline(None)).unwrap())
        );
    }
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_vanished_segment_releases_its_partial_before_any_next_reader() {
    // Own the process so another test's fork cannot retain a fixture writer's flock.
    if !super::tests::own_audit_worker(
        module_path!(),
        "geo_vanished_segment_releases_its_partial_before_any_next_reader",
    ) {
        return;
    }
    let _off = super::tests::SettingGuard::set(Some("0"));
    let (_root, index, state, mut request, a, _b) = paused_segments(false, false);
    request.readers = vec![key(&a)]; // A request captured before B was published.
    let ids = index.inner().searchable_segment_ids().unwrap();
    index.writer().unwrap().merge(&ids).wait().unwrap();
    index.reload().unwrap().build();
    assert!(index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .all(|r| r.segment_id() != a.segment_id()));
    let request = state.turn(request, || true).unwrap();
    assert!(
        request.progress.is_none(),
        "vanished segment retained its partial proof"
    );
    assert_eq!(
        state.budget.available_permits(),
        PENDING_BYTES - REQUEST_BYTES
    );
}
#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_delete_opstamp_keeps_partial_segment_progress() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    for flat_mode in [false, true] {
        let (_root, index, state, mut request, a, _b) = paused_segments(flat_mode, true);
        let mut previous = key(&a);
        for count in 1..=2 {
            remove_a(&index, count);
            let reader = index
                .reader()
                .searcher()
                .segment_readers()
                .iter()
                .find(|r| r.segment_id() == a.segment_id())
                .unwrap()
                .clone();
            assert_ne!(key(&reader), previous);
            previous = key(&reader);
            state.enqueue(index.geo_source());
            assert!(state.schedule(request).is_none());
            request = state.pending.lock().unwrap().pop_front().unwrap();
            let mut units = 0;
            // Continuation fits; restarting the whole scan does not.
            let limit = match (count, flat_mode) {
                (1, false) => 3,
                (1, true) => 16,
                (_, false) => 165,
                (_, true) => 155,
            };
            request = state
                .turn(request, || {
                    units += 1;
                    units <= limit
                })
                .unwrap();
            if count == 1 {
                let (saved, p) = request.progress.as_ref().expect("partial proof lost");
                assert_eq!(*saved, key(&reader), "current opstamp not stored");
                let scanned = if flat_mode {
                    p.data.coverage.offsets.len()
                } else {
                    p.data.coverage.docs.len()
                };
                assert_eq!(scanned, 10, "delete opstamp restarted the stored scan");
            } else {
                let cache = state.cache.lock().unwrap();
                let actual = cache
                    .entries
                    .iter()
                    .find(|(k, _)| *k == key(&reader))
                    .expect("A never certified")
                    .1
                    .as_ref()
                    .unwrap();
                let exact = if flat_mode {
                    audit_flat(&reader, &index.converter(), Deadline(None))
                } else {
                    audit(&reader, &index.converter(), Deadline(None))
                }
                .unwrap();
                assert_eq!(bytes(actual), bytes(&exact));
            }
        }
    }
}
