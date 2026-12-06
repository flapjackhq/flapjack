//! Test 7, writer half: every writer stamps each record and marks one-word
//! leaves; the tags change no searchable path and no today's-path order.
use super::*;
use crate::index::tag_terms;
use serde_json::{json, Value};

/// The tenant holds records and every segment is stamped.
pub(crate) fn assert_fully_stamped(manager: &IndexManager, tenant: &str, writer: &str) {
    let index = manager.get_or_load(tenant).unwrap();
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    assert!(searcher.num_docs() > 0, "{writer}: no records");
    for reader in searcher.segment_readers() {
        assert!(
            tag_terms::segment_is_stamped(reader, exact).unwrap(),
            "{writer}: a segment of {} records is unstamped",
            reader.max_doc()
        );
    }
}

/// Stamp state of each non-empty segment, unstamped first.
pub(crate) fn segment_stamps(index: &crate::index::Index) -> Vec<bool> {
    index.reload().unwrap().build();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    let mut stamps: Vec<bool> = index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .filter(|reader| reader.max_doc() > 0)
        .map(|reader| tag_terms::segment_is_stamped(reader, exact).unwrap())
        .collect();
    stamps.sort();
    stamps
}

/// Writes `records` as an older engine would: same fields, no tag object.
pub(crate) fn write_unstamped(
    index: &crate::index::Index,
    records: &[Value],
    settings: Option<&IndexSettings>,
) {
    let mut writer = index.writer().unwrap();
    for record in records {
        let document = Document::from_json(record).unwrap();
        writer
            .add_document(
                index
                    .converter()
                    .to_tantivy_unstamped(&document, settings)
                    .unwrap(),
            )
            .unwrap();
    }
    writer.commit().unwrap();
    index.reload().unwrap().build();
}

fn records(prefix: &str) -> Vec<Value> {
    (0..6)
        .map(|i| json!({"objectID": format!("{prefix}{i}"), "title": format!("lamp {i}"), "group": "all"}))
        .collect()
}

#[tokio::test]
async fn index_and_write_queue_writers_stamp_every_record() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());

    manager.create_tenant("explicit").unwrap();
    let index = manager.get_or_load("explicit").unwrap();
    let mut writer = index.writer().unwrap();
    let docs = records("e")
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    index.add_documents(&mut writer, docs).unwrap();
    writer.commit().unwrap();
    assert_fully_stamped(&manager, "explicit", "Index::add_document");

    manager.create_tenant("simple").unwrap();
    manager
        .get_or_load("simple")
        .unwrap()
        .add_documents_simple(&records("s"))
        .unwrap();
    assert_fully_stamped(&manager, "simple", "Index::add_documents_simple");

    manager.create_tenant("queue").unwrap();
    let docs = records("q")
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    manager.add_documents_sync("queue", docs).await.unwrap();
    assert_fully_stamped(&manager, "queue", "write queue");
}

#[tokio::test]
async fn facet_rebuild_stamps_records_an_older_engine_wrote() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("facets").unwrap();
    let index = manager.get_or_load("facets").unwrap();
    write_unstamped(&index, &records("f"), None);
    assert_eq!(segment_stamps(&index), vec![false]);
    let task = manager
        .rebuild_facets(
            "facets",
            IndexSettings {
                attributes_for_faceting: vec!["group".into()],
                ..Default::default()
            },
        )
        .unwrap();
    manager.wait_for_facet_rebuild(&task.id).await.unwrap();
    // The rebuild deletes and re-adds every record: the live records now sit
    // in stamped segments; the old segment holds only deleted records.
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    let live: Vec<bool> = searcher
        .segment_readers()
        .iter()
        .filter(|reader| reader.num_docs() > 0)
        .map(|reader| tag_terms::segment_is_stamped(reader, exact).unwrap())
        .collect();
    assert!(
        !live.is_empty() && live.iter().all(|s| *s),
        "facet rebuild: {live:?}"
    );
}

#[tokio::test]
async fn oplog_recovery_stamps_replayed_records() {
    let temp = tempfile::TempDir::new().unwrap();
    let tenant = "replay";
    let path = temp.path().join(tenant);
    std::fs::create_dir_all(&path).unwrap();
    crate::index::Index::create(&path, crate::index::schema::Schema::builder().build()).unwrap();
    IndexSettings::default()
        .save(path.join("settings.json"))
        .unwrap();
    let operations: Vec<(String, Value)> = records("r")
        .into_iter()
        .map(|body| {
            (
                "upsert".to_string(),
                json!({"objectID": body["objectID"], "body": body}),
            )
        })
        .collect();
    crate::index::oplog::OpLog::open(&path.join("oplog"), tenant, "test_node")
        .unwrap()
        .append_batch(&operations)
        .unwrap();
    std::fs::write(path.join("committed_seq"), "0").unwrap();
    let manager = IndexManager::new(temp.path());
    assert_fully_stamped(&manager, tenant, "oplog recovery");
    assert_eq!(
        manager
            .search(tenant, "lamp", None, None, 10)
            .unwrap()
            .total,
        6
    );
}

/// A partial update (the stored record merged with the patch, then upserted,
/// as `partial_update_object` does) stamps a record an older engine wrote.
#[tokio::test]
async fn partial_update_stamps_a_record_an_older_engine_wrote() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("partial").unwrap();
    let index = manager.get_or_load("partial").unwrap();
    write_unstamped(&index, &records("p"), None);
    assert_eq!(segment_stamps(&index), vec![false]);
    let mut merged = Vec::new();
    for i in 0..6 {
        let id = format!("p{i}");
        let existing = manager.get_document("partial", &id).unwrap();
        let patch = json!({"group": "patched"});
        merged.push(
            crate::index::partial_update::merge_partial_update(
                existing,
                &id,
                patch.as_object().unwrap(),
                true,
            )
            .unwrap()
            .unwrap(),
        );
    }
    manager
        .add_documents_durable("partial", merged)
        .await
        .unwrap();
    assert_fully_stamped(&manager, "partial", "partial update");
    let patched = manager
        .get_document("partial", "p3")
        .unwrap()
        .unwrap()
        .to_json();
    assert_eq!(
        (patched["title"].clone(), patched["group"].clone()),
        (json!("lamp 3"), json!("patched"))
    );
}

/// Markers for a string, a one-element array and a nested leaf; none for two
/// words, a two-element array, empty text, punctuation only or a number.
/// Customer attributes named like the tag keys are ordinary leaves.
#[test]
fn markers_mark_exactly_the_one_word_leaves() {
    let temp = tempfile::TempDir::new().unwrap();
    let index = crate::index::Index::create_in_dir(temp.path()).unwrap();
    index
        .add_documents_simple(&[json!({
            "objectID": "m",
            "title": "Lamp",
            "tags": ["lamp"],
            "brand": {"name": "acme"},
            "two": "red lamp",
            "pair": ["lamp", "shade"],
            "empty": "",
            "punct": "-- ++",
            "count": 5,
            "\u{2}alone": "lamp",
            "\u{2}tags": "x",
        })])
        .unwrap();
    let searcher = index.reader().searcher();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    let reader = &searcher.segment_readers()[0];
    let terms = reader.inverted_index(exact).unwrap();
    let has = |path: &str, token: &str| {
        terms
            .terms()
            .get(tag_terms::marker_key(exact, path, token))
            .unwrap()
            .is_some()
    };
    for (path, token) in [
        ("title", "lamp"),
        ("tags", "lamp"),
        ("brand\u{1}name", "acme"),
        ("\u{2}alone", "lamp"),
        ("\u{2}tags", "x"),
    ] {
        assert!(has(path, token), "marker missing for {path:?}");
    }
    for (path, token) in [
        ("two", "red"),
        ("two", "lamp"),
        ("pair", "lamp"),
        ("title", "Lamp"),
    ] {
        assert!(
            !has(path, token),
            "unexpected marker for {path:?} {token:?}"
        );
    }
    // Exactly five integer terms under the marker object, one stamp.
    // Dictionary keys are the JSON path, segments joined by U+0001.
    let mut prefix = tag_terms::ALONE_KEY.as_bytes().to_vec();
    prefix.push(1);
    let mut stream = terms.terms().range().ge(&prefix).into_stream().unwrap();
    let mut markers = 0;
    while stream.advance() && stream.key().starts_with(&prefix) {
        markers += 1;
    }
    assert_eq!(markers, 5);
    assert!(tag_terms::segment_is_stamped(reader, exact).unwrap());
}

/// The tags reach `_json_exact` only: searchable paths, totals and order are
/// those of the same records written without them. Scores are not compared:
/// D5, the tag terms raise the field's average length, which changes each
/// `_json_exact` term score by a factor that depends on its frequency.
#[tokio::test]
async fn tags_change_no_searchable_path_or_order() {
    let corpus: Vec<Value> = (0..30)
        .map(|i| {
            let title = ["lamp", "red lamp", "lamp shade", "harbour", "lamps"][i % 5];
            let brand = ["acme", "zeta lamp"][i % 2];
            json!({
                "objectID": format!("c{i:02}"),
                "title": title,
                "body": format!("reading lamp number {i}"),
                "brand": {"name": brand},
            })
        })
        .collect();
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("with").unwrap();
    manager.create_tenant("without").unwrap();
    let docs = corpus
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    manager.add_documents_sync("with", docs).await.unwrap();
    write_unstamped(&manager.get_or_load("without").unwrap(), &corpus, None);
    let with = manager.get_or_load("with").unwrap();
    let without = manager.get_or_load("without").unwrap();
    with.invalidate_searchable_paths_cache();
    without.invalidate_searchable_paths_cache();
    assert_eq!(with.searchable_paths(), without.searchable_paths());
    for query in ["lamp", "lam", "lamb", "red lamp", "acme", "zeta", "harbor"] {
        let a = manager.search("with", query, None, None, 30).unwrap();
        let b = manager.search("without", query, None, None, 30).unwrap();
        let view = |r: &crate::types::SearchResult| -> Vec<String> {
            r.documents.iter().map(|d| d.document.id.clone()).collect()
        };
        assert_eq!(a.total, b.total, "{query}");
        assert_eq!(view(&a), view(&b), "{query}");
    }
}

/// A merge of a stamped and an unstamped segment reads as unstamped.
#[tokio::test]
async fn merge_with_an_unstamped_segment_is_unstamped() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("merge").unwrap();
    let index = manager.get_or_load("merge").unwrap();
    write_unstamped(&index, &records("u"), None);
    let docs = records("n")
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    manager.add_documents_sync("merge", docs).await.unwrap();
    assert_eq!(segment_stamps(&index), vec![false, true]);
    manager.compact_index_sync("merge").await.unwrap();
    assert_eq!(segment_stamps(&index), vec![false]);
    assert_eq!(
        manager
            .search("merge", "lamp", None, None, 20)
            .unwrap()
            .total,
        12
    );
}

/// HA settings recovery (`ha_recovery.rs`) re-adds every record through the
/// stamping writer, including records an older engine wrote unstamped.
#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial]
async fn ha_settings_recovery_stamps_records_an_older_engine_wrote() {
    use crate::index::oplog::{OpLog, OpLogOperation, OpLogOrigin};
    struct Flag(Option<std::ffi::OsString>);
    impl Drop for Flag {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("FLAPJACK_HA_S3_LOG", value),
                None => std::env::remove_var("FLAPJACK_HA_S3_LOG"),
            }
        }
    }
    let _flag = Flag(std::env::var_os("FLAPJACK_HA_S3_LOG"));
    std::env::set_var("FLAPJACK_HA_S3_LOG", "1");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    std::fs::create_dir(&path).unwrap();
    let index = Arc::new(
        crate::index::Index::create(&path, crate::index::schema::Schema::builder().build())
            .unwrap(),
    );
    IndexSettings::default()
        .save(path.join("settings.json"))
        .unwrap();
    write_unstamped(&index, &records("h"), None);
    assert_eq!(segment_stamps(&index), vec![false]);
    std::fs::write(path.join(crate::index::ha_log::STATE_FILE), b"{}").unwrap();
    let requested = IndexSettings {
        attributes_for_faceting: vec!["group".into()],
        ..Default::default()
    };
    let observed = chrono::Utc::now().timestamp_millis() + 600_000;
    let mut payload = serde_json::to_value(requested).unwrap();
    crate::index::ha_log::task_numbers::TaskFrame {
        number: observed,
        ordinal: 0,
        total: 1,
        eligible: true,
    }
    .insert(&mut payload)
    .unwrap();
    let oplog = OpLog::open(&path.join("oplog"), "docs", "local-node").unwrap();
    oplog
        .append_operations_for_task(
            "settings-rebuild",
            vec![OpLogOperation::replicated(
                "settings",
                payload,
                OpLogOrigin::new(1, "local-node"),
            )],
        )
        .unwrap();
    drop(oplog);
    let manager = IndexManager::new_with_node_id(root.path(), "local-node");
    manager
        .next_task_numeric_id
        .store(observed, std::sync::atomic::Ordering::Release);
    manager.recover_from_oplog("docs", &index, &path).unwrap();
    index.reload().unwrap().build();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    let live: Vec<bool> = index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .filter(|reader| reader.num_docs() > 0)
        .map(|reader| tag_terms::segment_is_stamped(reader, exact).unwrap())
        .collect();
    assert!(
        !live.is_empty() && live.iter().all(|s| *s),
        "HA settings recovery: {live:?}"
    );
    manager.graceful_shutdown().await;
}

/// D5: the stamp and markers are `_json_exact` terms, so they raise that
/// field's token total and its BM25 length average. A word that is not a
/// prefix (here `lamp ` with its trailing space) is scored on `_json_exact`,
/// so its score moves slightly. Order does not change (ties break by record
/// id). Under relevancyStrictness a record whose score sits within that shift
/// of the cut can be kept by one binary and dropped by the other; in this
/// case none does. Pinned: same total and hits, scores within 0.1%.
#[tokio::test]
async fn strictness_cut_is_unchanged_while_tags_shift_scores_slightly() {
    const FILLER: [&str; 7] = ["red", "shade", "brass", "desk", "tall", "oak", "small"];
    let corpus: Vec<Value> = (0..300)
        .map(|i| {
            let title = std::iter::repeat_n("lamp", 1 + i % 3)
                .chain(FILLER.iter().copied().take(i % 7))
                .collect::<Vec<_>>()
                .join(" ");
            json!({"objectID": format!("s{i:03}"), "title": title, "pop": i,
                   "a1": "x", "a2": "y", "a3": "z", "a4": "w", "a5": "v"})
        })
        .collect();
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    let settings = IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    for tenant in ["with", "without"] {
        manager.create_tenant(tenant).unwrap();
        let path = temp.path().join(tenant).join("settings.json");
        settings.save(path).unwrap();
        manager.invalidate_settings_cache(tenant);
    }
    let docs = corpus
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    manager.add_documents_sync("with", docs).await.unwrap();
    let without = manager.get_or_load("without").unwrap();
    write_unstamped(&without, &corpus, Some(&settings));
    let options = crate::index::SearchOptions {
        limit: 300,
        relevancy_strictness: Some(90),
        ..Default::default()
    };
    let a = manager
        .search_with_options("with", "lamp ", &options)
        .unwrap();
    let b = manager
        .search_with_options("without", "lamp ", &options)
        .unwrap();
    let hits = |r: &crate::types::SearchResult| -> Vec<(String, f32)> {
        r.documents
            .iter()
            .map(|d| (d.document.id.clone(), d.score))
            .collect()
    };
    let (a, b) = ((a.total, hits(&a)), (b.total, hits(&b)));
    assert_eq!(a.0, 300);
    assert_eq!(b.0, 300);
    assert!(
        !a.1.is_empty() && a.1.len() < 300,
        "the cut drops some records"
    );
    let ids = |hits: &[(String, f32)]| hits.iter().map(|h| h.0.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&a.1), ids(&b.1));
    let shifts: Vec<f32> =
        a.1.iter()
            .zip(&b.1)
            .map(|(x, y)| (x.1 - y.1).abs() / y.1)
            .collect();
    assert!(
        shifts.iter().any(|shift| *shift > 0.0),
        "the tags move scores"
    );
    assert!(shifts.iter().all(|shift| *shift < 1e-3), "{shifts:?}");
}
