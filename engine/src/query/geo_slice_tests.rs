use super::*;
use crate::index::Index;
use serde_json::json;
pub(super) fn fixture() -> (tempfile::TempDir, Index) {
    let root = tempfile::TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let docs = (0..64).map(|id| json!({"objectID":id.to_string(),"_geoloc":[{"lat":id,"lng":0},{"lat":0,"lng":0}]})).collect::<Vec<_>>();
    index.add_documents_simple(&docs).unwrap();
    (root, index)
}
pub(super) fn bytes(c: &Coverage) -> Vec<u8> {
    let points = c
        .points
        .iter()
        .map(|(a, b)| (a.to_bits(), b.to_bits()))
        .collect::<Vec<_>>();
    serde_json::to_vec(&(&c.docs, &c.offsets, points)).unwrap()
}

#[test]
fn geo_slices_retain_progress_and_match_one_pass_bytes() {
    assert_eq!(AUDIT_TIME, Duration::from_secs(10));
    let (_root, index) = fixture();
    for reader in index.reader().searcher().segment_readers() {
        let exact = audit(reader, &index.converter(), Deadline(None)).unwrap();
        let mut state = progress::Progress::new(reader).unwrap();
        let mut slices = 0;
        loop {
            let mut units = 0;
            let done = state
                .advance(reader, &index.converter(), || {
                    units += 1;
                    units <= 13
                })
                .unwrap();
            slices += 1;
            assert!(state.coverage.bytes() <= SEGMENT_BYTES);
            assert!(state.dictionary_bytes_for_test() <= SEGMENT_BYTES);
            assert!(units <= 14, "slice budget");
            if done {
                break;
            }
            assert!(slices < 1024, "progress lost");
        }
        assert!(slices > 2);
        assert_eq!(
            state.advance(reader, &index.converter(), || false),
            Some(false)
        );
        assert_eq!(bytes(&state.coverage), bytes(&exact));
    }
}
#[test]
fn geo_pending_slice_keeps_scan_fallback_and_never_waits_for_cache() {
    let (_root, index) = fixture();
    let searcher = index.reader().searcher();
    let reader = &searcher.segment_readers()[0];
    let mut progress = progress::Progress::new(reader).unwrap();
    assert_eq!(
        progress.advance(reader, &index.converter(), || false),
        Some(false)
    );
    enqueue(index.geo_source());
    let state = STATE.get().unwrap();
    let _cache = state.cache.lock().unwrap();
    assert!(certificate(reader).is_none(), "search waits");
}

thread_local! { pub(super) static BEFORE_QUEUE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) }; }
pub(super) fn before_enqueue() {
    let call = BEFORE_QUEUE.with(|h| h.borrow_mut().take());
    if let Some(call) = call {
        call();
    }
}
#[test]
fn geo_immutable_proof_covers_delete_clear_and_reload() {
    let (_root, index) = fixture();
    let request = Request {
        source: Arc::downgrade(index.geo_source()),
        owner: Owner::new(index.geo_source()),
        readers: index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .map(key)
            .collect(),
        progress: None,
        _metadata: None,
    };
    let searcher = index.reader().searcher();
    let reader = &searcher.segment_readers()[0];
    let mut p = progress::Progress::new(reader).unwrap();
    assert_eq!(request.advance(reader, &mut p, || false), Some(false));
    index.writer().unwrap().run::<[_; 0]>([]).unwrap();
    assert_eq!(request.advance(reader, &mut p, || true), Some(true));
    let exact = audit(reader, &index.converter(), Deadline(None)).unwrap();
    assert_eq!(bytes(&p.coverage), bytes(&exact));
    let mut writer = index.writer().unwrap();
    let _status = writer.is_merging();
    writer.delete_term(Term::from_field_text(
        index.inner().schema().get_field("_id").unwrap(),
        "0",
    ));
    writer.delete_all_documents().unwrap();
    writer.run::<[_; 0]>([]).unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(request.advance(reader, &mut p, || true), Some(true));
    assert_eq!(bytes(&p.coverage), bytes(&exact));
}

#[test]
fn geo_unsupported_proof_is_not_retried_as_backpressure() {
    let state = State::default();
    assert!(matches!(state.proof(|| None), Some(None)));
    assert_eq!(state.budget.available_permits(), PENDING_BYTES);
}
