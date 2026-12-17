use super::*;
use crate::index::manager::ranking::prepared::{FAIL_ID_READS, ID_READS};
use crate::index::manager::ranking::tagged_route_tests::ids;
use crate::index::SearchOptions;
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;

const IDS: [&str; 9] = ["a", "aa", "é", "z", "éa", "東京", "a\0", "😀", "éé"];

fn fixture(
    unique: bool,
) -> (
    tempfile::TempDir,
    Arc<IndexManager>,
    FastRankingComputer,
    Searcher,
) {
    let tmp = tempfile::TempDir::new().unwrap();
    let m = IndexManager::new(tmp.path());
    m.create_tenant("t").unwrap();
    let settings = crate::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        custom_ranking: Some(vec!["desc(rank)".into()]),
        ..Default::default()
    };
    settings.save(tmp.path().join("t/settings.json")).unwrap();
    m.invalidate_settings_cache("t");
    let index = m.get_or_load("t").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 15_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for part in 0..3 {
        for (i, id) in IDS.iter().enumerate().skip(part * 3).take(3) {
            let doc = Document::from_json(
                &json!({"objectID":id,"title":"lamp","rank":if unique { i } else { 0 }}),
            )
            .unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        }
        writer.commit().unwrap();
    }
    writer.wait_merging_threads().unwrap();
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 3);
    let plan = Arc::new(
        GlobalRankingPlan::basic("", &["title".into()], Some(&settings))
            .with_column_cache(Arc::clone(&index.ranking_columns)),
    );
    let computer = FastRankingComputer::prepare(
        plan,
        &searcher,
        &index.converter(),
        &index.inner().schema(),
        None,
    )
    .unwrap()
    .unwrap();
    (tmp, m, computer, searcher)
}

fn keys(computer: &FastRankingComputer, searcher: &Searcher) -> Vec<(GlobalRankKey, DocAddress)> {
    let mut keys = Vec::new();
    for (ord, reader) in searcher.segment_readers().iter().enumerate() {
        let mut ranker = computer.segment_sort_key_computer(reader).unwrap();
        for doc in 0..reader.max_doc() {
            let local = ranker.segment_sort_key(doc, 0.0);
            keys.push((
                ranker.convert_segment_sort_key(local),
                DocAddress::new(ord as u32, doc),
            ));
        }
    }
    keys
}

fn reads() -> usize {
    ID_READS.with(std::cell::Cell::get)
}
fn reset() {
    ID_READS.with(|n| n.set(0));
}

#[tokio::test]
async fn lazy_ids_skip_reads_for_untied_keys() {
    let (_tmp, _m, c, s) = fixture(true);
    reset();
    let mut keys = keys(&c, &s);
    assert_eq!(
        reads(),
        0,
        "offering a global key must not decode its objectID"
    );
    keys.sort_by(|a, b| b.cmp(a));
    c.check_errors().unwrap();
    assert_eq!(reads(), 0, "unequal preceding criteria never need IDs");
}

#[tokio::test]
async fn lazy_ids_same_segment_compare_existing_ordinals() {
    let (_tmp, _m, c, s) = fixture(false);
    reset();
    let mut keys = keys(&c, &s);
    keys.truncate(3);
    keys.sort_by(|a, b| b.cmp(a));
    assert_eq!(reads(), 0, "same-segment ID ties use dictionary ordinals");
    let source = SegmentIds::open(&s.segment_readers()[0]).unwrap().unwrap();
    let actual: Vec<_> = keys
        .iter()
        .map(|(_, a)| source.get(a.doc_id).unwrap())
        .collect();
    let mut expected = actual.clone();
    expected.sort_by(|a, b| b.cmp(a));
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn lazy_ids_cross_segment_ties_read_each_key_once() {
    let (_tmp, _m, c, s) = fixture(false);
    let keys = keys(&c, &s);
    reset();
    assert_ne!(keys[0].1.segment_ord, keys[3].1.segment_ord);
    for _ in 0..10 {
        let _ = keys[0].0.cmp(&keys[3].0);
    }
    assert_eq!(reads(), 2, "two tied cross-segment keys decode once each");
    let clone = keys[0].0.clone();
    assert_eq!(clone.cmp(&keys[3].0), keys[0].0.cmp(&keys[3].0));
    assert_eq!(reads(), 2, "cloning an already resolved key keeps its memo");
    c.check_errors().unwrap();
}

#[tokio::test]
async fn lazy_ids_unicode_prefix_ties_keep_exact_offset_page() {
    let (_tmp, m, c, _s) = fixture(false);
    let options = SearchOptions {
        limit: 4,
        offset: 2,
        ..Default::default()
    };
    let fast = m.search_with_options("t", "", &options).unwrap();
    let exact = m
        .search_with_options(
            "t",
            "",
            &SearchOptions {
                requires_todays_ranking: true,
                ..options
            },
        )
        .unwrap();
    let mut expected = IDS.to_vec();
    expected.sort_by(|a, b| b.cmp(a));
    assert_eq!(ids(&fast), expected[2..6]);
    assert_eq!(
        crate::index::manager::ranking::count_rank_tests::page(&fast),
        crate::index::manager::ranking::count_rank_tests::page(&exact)
    );
    c.check_errors().unwrap();
}

struct FailedReads;
impl FailedReads {
    fn new() -> Self {
        FAIL_ID_READS.with(|f| f.set(true));
        Self
    }
}
impl Drop for FailedReads {
    fn drop(&mut self) {
        FAIL_ID_READS.with(|f| f.set(false));
    }
}

#[tokio::test]
async fn lazy_ids_deferred_failure_reaches_ranking_error_channel() {
    let (_tmp, m, c, s) = fixture(false);
    let keys = keys(&c, &s);
    reset();
    let _fail = FailedReads::new();
    for _ in 0..2 {
        let _ = keys[0].0.cmp(&keys[3].0);
    }
    let error = c
        .check_errors()
        .expect_err("a deferred lookup must fail the query");
    assert!(error.to_string().contains("injected objectID read failure"));
    assert_eq!(reads(), 1, "the first failure forbids all further ID reads");
    let error = m
        .search_with_options(
            "t",
            "",
            &SearchOptions {
                limit: 4,
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("injected objectID read failure"));
}

#[tokio::test]
async fn lazy_ids_failed_decode_keeps_total_order() {
    let (_tmp, _m, c, s) = fixture(false);
    let keys = keys(&c, &s);
    let a = keys
        .iter()
        .position(|(_, d)| {
            SegmentIds::open(&s.segment_readers()[d.segment_ord as usize])
                .unwrap()
                .unwrap()
                .get(d.doc_id)
                .unwrap()
                == "😀"
        })
        .unwrap();
    {
        let _fail = FailedReads::new();
        keys[a].0.id.value();
    }
    let before = reads();
    for (x, _) in &keys {
        for (y, _) in &keys {
            assert_eq!(x.cmp(y), y.cmp(x).reverse());
            for (z, _) in &keys {
                if x > y && y > z {
                    assert!(x > z, "failed ID comparison must stay transitive");
                }
            }
        }
    }
    let mut sorted = keys.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert!(sorted.windows(2).all(|p| p[0] >= p[1]));
    assert_eq!(
        reads(),
        before,
        "latched failure forbids all later ID decodes"
    );
    assert!(c.check_errors().is_err());
}
