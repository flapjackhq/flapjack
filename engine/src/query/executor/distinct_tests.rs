use super::*;
use crate::index::settings::IndexSettings;
use crate::types::Document;
use crate::IndexManager;
use serde_json::{json, Value};
use tantivy::query::AllQuery;

/// An index of `segments`, one commit each, every one holding `records`.
fn index_with_segments(segments: &[Vec<Value>]) -> (tempfile::TempDir, Arc<crate::index::Index>) {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("t").unwrap();
    let index = manager.get_or_load("t").unwrap();
    let settings = IndexSettings::default();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    for records in segments {
        for body in records {
            let doc = Document::from_json(body).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        }
        writer.commit().unwrap();
    }
    index.reload().unwrap().build();
    (temp, index)
}

fn count(index: &crate::index::Index, groups: &Arc<DistinctGroups>) -> usize {
    let searcher = index.reader().searcher();
    searcher
        .search(
            &AllQuery,
            &GroupCountCollector::new(Arc::clone(groups), searcher.segment_readers().len()),
        )
        .unwrap()
}

/// Two segments holding the same 100 string keys and the same 5,000 number
/// keys: exactly 5,100 groups under room to spare. With room for the term
/// bits and one segment's lists only, the count is an upper bound, flagged.
#[tokio::test]
async fn count_past_the_cap_is_an_upper_bound_and_flagged() {
    let segment = |tag: &str| -> Vec<Value> {
        (0..100)
            .map(|i| json!({"objectID": format!("{tag}s{i}"), "key": format!("k{i:03}")}))
            .chain((0..5000).map(|i| json!({"objectID": format!("{tag}n{i}"), "key": 10_000 + i})))
            .collect()
    };
    let (_temp, index) = index_with_segments(&[segment("a"), segment("b")]);
    assert_eq!(index.reader().searcher().segment_readers().len(), 2);

    let roomy = DistinctGroups::with_cap("key", GROUP_BYTES_CAP);
    assert_eq!(count(&index, &roomy), 5_100);
    assert!(roomy.exhaustive());

    // Term bits (two words per segment) plus 8 KiB: each number list stops
    // at its first 1,024 slots and the rest count one each.
    let capped = DistinctGroups::with_cap("key", 32 + 8 * 1024);
    let total = count(&index, &capped);
    assert!(total > 5_100, "an upper bound past the cap: {total}");
    assert!(!capped.exhaustive());
    // A segment whose hashes were refused gives its number list back.
    assert_eq!(capped.held_bytes(), 0);
}

#[test]
fn only_an_integers_own_decimal_text_is_canonical() {
    for (text, value) in [
        ("0", Some(0)),
        ("7", Some(7)),
        ("-7", Some(-7)),
        ("9223372036854775807", Some(i64::MAX)),
        ("-9223372036854775808", Some(i64::MIN)),
        ("007", None),
        ("-0", None),
        ("+7", None),
        ("-", None),
        ("", None),
        (" 7", None),
        ("7.0", None),
        ("9223372036854775808", None),
        ("-9223372036854775809", None),
        ("99999999999999999999", None),
    ] {
        assert_eq!(canonical_integer(text.as_bytes()), value, "{text:?}");
    }
}

/// A number list grows by doubling (5,000 numbers sit in 8,192 slots), but
/// once hashed it holds only its 5,000 values. Two such segments fit a cap
/// that the first segment's spare room would overrun while the second one
/// collects (about 132 KB with the spare room, about 107 KB without it).
#[tokio::test]
async fn a_hashed_number_list_gives_back_its_spare_room() {
    let segment = |tag: &str| -> Vec<Value> {
        (0..100)
            .map(|i| json!({"objectID": format!("{tag}s{i}"), "key": format!("k{i:03}")}))
            .chain((0..5000).map(|i| json!({"objectID": format!("{tag}n{i}"), "key": 10_000 + i})))
            .collect()
    };
    let (_temp, index) = index_with_segments(&[segment("a"), segment("b")]);
    let groups = DistinctGroups::with_cap("key", 120_000);
    assert_eq!(count(&index, &groups), 5_100);
    assert!(groups.exhaustive(), "peak {}", groups.peak_bytes());
}

/// 5,000 distinct numbers in one segment: the list is full at 4,096 slots
/// (32 KiB). Doubling to 8,192 (64 KiB) passes a 60,000-byte cap, but
/// 6,144 slots (48 KiB) fit, so the count stays exact.
#[tokio::test]
async fn a_number_list_that_cannot_double_grows_by_what_fits() {
    let records: Vec<Value> = (0..5000)
        .map(|i| json!({"objectID": format!("n{i}"), "key": 10_000 + i}))
        .collect();
    let (_temp, index) = index_with_segments(&[records]);
    let groups = DistinctGroups::with_cap("key", 60_000);
    assert_eq!(count(&index, &groups), 5_000);
    assert!(groups.exhaustive(), "peak {}", groups.peak_bytes());
}

#[test]
fn group_top_keeps_each_groups_best_hit_and_the_best_groups() {
    let mut top = GroupTop::new(2);
    for (group, hit) in [
        ("a", 5),
        ("b", 4),
        ("a", 3),
        ("c", 6),
        ("c", 1),
        ("b", 2),
        ("a", 9),
    ] {
        if top.admits(&hit) {
            top.offer(group, hit);
        }
    }
    assert_eq!(top.into_sorted_vec(), vec![(1, "c"), (2, "b")]);
}

/// Hits arriving ever better (records written in rank order) pass through
/// many compactions; groups keep their best hit, and a group whose hits were
/// all cut earlier comes back when it improves.
#[test]
fn group_top_follows_a_stream_of_ever_better_hits() {
    let mut top = GroupTop::new(3);
    for hit in (0..1000u32).rev() {
        top.offer(hit % 7, hit);
    }
    assert_eq!(top.into_sorted_vec(), vec![(0, 0), (1, 1), (2, 2)]);

    // 300 offers: the first compaction comes at 256 and keeps 100 and 101.
    let mut top = GroupTop::new(2);
    for hit in 100..400u32 {
        top.offer(hit % 5, hit);
    }
    top.offer(4, 1);
    assert!(!top.admits(&150));
    assert_eq!(top.into_sorted_vec(), vec![(1, 4), (100, 0)]);
}

/// Past the map budget each string key is decoded on its own, at most
/// `PER_HIT_DECODES` per segment; later integer strings stay strings and
/// the count is flagged.
#[tokio::test]
async fn per_hit_decodes_stop_at_the_cap_and_flag_the_count() {
    let past = 100;
    let records: Vec<Value> = (0..130)
        .map(|i| json!({"objectID": format!("n{i}"), "key": i}))
        .chain(
            (0..PER_HIT_DECODES + past)
                .map(|i| json!({"objectID": format!("s{i}"), "key": i.to_string()})),
        )
        .collect();
    let (_temp, index) = index_with_segments(&[records]);
    let searcher = index.reader().searcher();
    let reader = &searcher.segment_readers()[0];
    // No room at all: the integer-term map is refused.
    let groups = DistinctGroups::with_cap("key", 0);
    let mut keys = HitKeys::open(reader, 0, &groups).unwrap();
    let (mut numbers, mut strings) = (0, 0);
    for doc in 0..reader.max_doc() {
        match keys.read(doc).unwrap() {
            LocalKey::Number(_) => numbers += 1,
            LocalKey::Term(_) => strings += 1,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(keys.decodes(), PER_HIT_DECODES);
    assert_eq!((numbers, strings), (130 + PER_HIT_DECODES, past));
    assert!(!groups.exhaustive());
}
