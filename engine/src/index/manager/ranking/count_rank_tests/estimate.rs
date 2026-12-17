//! Count-limit controls. The tags path is the exact reference; limits never
//! depend on the requested page. Browse/delete remain exact cursor guards.
use super::*;
use crate::types::Document;
use std::ops::Range;
use std::sync::Arc;

const SAMPLE: Limits = Limits {
    work: 9_000_000,
    matches: 500,
    entries: 8_000_000,
    chunk: 128,
};

fn record(i: usize, matched: bool) -> Value {
    json!({"objectID":format!("r{i:07}"),"title":if matched {"amber cobalt"} else if i.is_multiple_of(2) {"amber"} else {"cobalt"},"rank":i,"matched":u8::from(matched)})
}

/// Stream fixtures into explicit closed segments, without a second JSON corpus
/// in memory. One writer, no merges: doc order and sample gaps are deterministic.
fn seeded(
    settings: IndexSettings,
    parts: &[Range<usize>],
    make: impl Fn(usize) -> Value,
) -> (tempfile::TempDir, Arc<IndexManager>) {
    let tmp = tempfile::TempDir::new().unwrap();
    let m = IndexManager::new(tmp.path());
    m.create_tenant("t").unwrap();
    settings.save(tmp.path().join("t/settings.json")).unwrap();
    m.invalidate_settings_cache("t");
    let index = m.get_or_load("t").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 1_000_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for range in parts {
        for i in range.clone() {
            writer
                .add_document(
                    index
                        .converter()
                        .to_tantivy(&Document::from_json(&make(i)).unwrap(), Some(&settings))
                        .unwrap(),
                )
                .unwrap();
        }
        writer.commit().unwrap();
    }
    writer.wait_merging_threads().unwrap();
    index.reload().unwrap().build();
    let mut actual: Vec<_> = index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .map(|s| s.num_docs())
        .collect();
    actual.sort_unstable();
    let mut expected: Vec<_> = parts.iter().map(|p| p.len() as u32).collect();
    expected.sort_unstable();
    assert_eq!(
        actual, expected,
        "the sample controls require these exact segment boundaries"
    );
    (tmp, m)
}

fn sampled(
    m: &IndexManager,
    query: &str,
    opts: &SearchOptions<'_>,
    limits: Limits,
) -> SearchResult {
    super::super::count_rank::SAMPLE_WORK.with(|x| x.set([0; 3]));
    with_limits(limits, || run(m, query, opts)).0
}
fn work() -> [u64; 3] {
    super::super::count_rank::SAMPLE_WORK.with(std::cell::Cell::get)
}
fn estimated(result: &SearchResult, exact: usize, percent: usize) {
    assert!(
        !result.exhaustive_nb_hits,
        "a stopped count must be flagged: {:?}",
        result.tag_report
    );
    assert!(
        result.total.abs_diff(exact) * 100 <= exact * percent,
        "estimated{} versus exact{exact}",
        result.total
    );
}
fn approximate(result: &SearchResult, exact: usize, percent: usize) {
    estimated(result, exact, percent);
    assert_eq!(
        first(result).builds,
        0,
        "sampling must not build all-match tags"
    );
}
fn options() -> SearchOptions<'static> {
    SearchOptions {
        limit: 20,
        ..Default::default()
    }
}

#[tokio::test]
async fn estimates_200000_of_600000_and_ranks_fewer_than_2000_records() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..600_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    let result = sampled(&m, "amber cobalt", &options(), Limits::DESIGN);
    let ranked = work()[2];
    let reference = tags_only(&m, "amber cobalt", &options()).0;
    approximate(&result, 200_000, 10);
    assert_eq!(ids(&result), ids(&reference));
    assert!(ranked > 0 && ranked < 2_000, "full keys ranked: {ranked}");
}

#[tokio::test]
async fn best_static_record_in_an_uncounted_chunk_is_first() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        let mut r = record(i, i.is_multiple_of(3));
        if i == 600 {
            r["rank"] = json!(1_000_000);
        }
        r
    });
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    approximate(&result, 10_667, 10);
    assert_eq!(result.documents[0].document.id, "r0000600");
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
}

#[tokio::test]
async fn twenty_five_joint_matches_remain_exact_after_entry_limit() {
    let settings = IndexSettings {
        pagination_limited_to: 1,
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i.is_multiple_of(1280))
    });
    let result = sampled(
        &m,
        "amber cobalt",
        &options(),
        Limits {
            entries: 512,
            ..SAMPLE
        },
    );
    assert_eq!(result.total, 25);
    assert!(result.exhaustive_nb_hits);
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    assert!(first(&result).count_entries >= 512);
}

#[tokio::test]
async fn a_contiguous_half_keeps_the_estimate_within_twenty_percent() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i < 16_000)
    });
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    approximate(&result, 16_000, 20);
}

#[tokio::test]
async fn reversed_half_range_uses_charged_column_reads_across_rounds() {
    let settings = IndexSettings {
        attributes_for_faceting: vec!["filterOnly(tenant)".into()],
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, std::slice::from_ref(&(0..32_000)), |i| {
        let mut r = record(i, true);
        r["tenant"] = json!(if i.is_multiple_of(2) {
            "allowed"
        } else {
            "other"
        });
        r["rating"] = if i.is_multiple_of(2) {
            json!(i)
        } else {
            json!(i as f64 + 0.5)
        };
        r
    });
    let filter = Filter::And(vec![
        Filter::Equals {
            field: "tenant".into(),
            value: FieldValue::Text("allowed".into()),
        },
        Filter::LessThan {
            field: "rating".into(),
            value: FieldValue::Float(16_000.0),
        },
    ]);
    let opts = SearchOptions {
        filter: Some(&filter),
        ..options()
    };
    let result = sampled(&m, "amber cobalt", &opts, SAMPLE);
    let charged = work();
    approximate(&result, 8_000, 10);
    assert_eq!(ids(&result), ids(&tags_only(&m, "amber cobalt", &opts).0));
    assert!(result
        .documents
        .iter()
        .all(|d| d.document.fields["rank"].as_integer().unwrap() < 16_000
            && d.document.fields["tenant"].as_text() == Some("allowed")));
    assert!(
        charged[1] > 1_000,
        "numeric reads must be counted: {charged:?}"
    );
    assert!(
        charged[0] <= SAMPLE.work,
        "sample-walk work exceeded its budget: {charged:?}"
    );
    assert!(first(&result).walk_rounds > 1);
}

#[tokio::test]
async fn count_only_first_second_and_deep_pages_share_the_estimate() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    let mut results = Vec::new();
    for (limit, offset) in [(20, 0), (0, 0), (20, 20), (20, 60)] {
        let result = sampled(
            &m,
            "amber cobalt",
            &SearchOptions {
                limit,
                offset,
                ..Default::default()
            },
            SAMPLE,
        );
        approximate(&result, 10_667, 10);
        results.push(result);
    }
    for r in &results {
        assert_eq!((r.total, r.exhaustive_nb_hits), (results[0].total, false));
    }
    let first_ids = ids(&results[0]);
    assert!(ids(&results[2]).iter().all(|id| !first_ids.contains(id)));
    assert!(results[1].documents.is_empty());
    for (r, offset) in [(&results[0], 0), (&results[2], 20), (&results[3], 60)] {
        assert_eq!(
            ids(r),
            ids(&tags_only(
                &m,
                "amber cobalt",
                &SearchOptions {
                    offset,
                    ..options()
                }
            )
            .0)
        );
    }
}

#[tokio::test]
async fn browse_cursor_returns_every_match_once_under_sample_limits() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..12_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    let (mut after, mut known, mut all) = (None, None, Vec::new());
    with_limits(SAMPLE, || loop {
        let page = m
            .browse_page(
                "t",
                "amber cobalt",
                &options(),
                (after.as_deref(), 317),
                known,
            )
            .unwrap();
        assert_eq!(page.count, 4_000);
        known = Some(page.count);
        all.extend(page.documents.iter().map(|d| d.id.clone()));
        if !page.more {
            break;
        }
        after = page.documents.last().map(|d| d.id.clone());
    });
    let expected: Vec<_> = (0..12_000)
        .filter(|i| i % 3 == 0)
        .map(|i| format!("r{i:07}"))
        .collect();
    assert_eq!(all, expected);
}

#[tokio::test]
async fn delete_by_query_exact_cursor_leaves_zero_matches_under_sample_limits() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..12_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    let filter = Filter::Equals {
        field: "matched".into(),
        value: FieldValue::Integer(1),
    };
    let ids = with_limits(SAMPLE, || {
        m.matching_object_ids("t", &filter, None).unwrap().unwrap()
    });
    assert_eq!(ids.len(), 4_000);
    m.delete_documents_sync("t", ids).await.unwrap();
    let result = m
        .search_with_options("t", "amber cobalt", &options())
        .unwrap();
    assert_eq!(result.total, 0);
    assert_eq!(
        m.search_with_options("t", "", &options()).unwrap().total,
        8_000
    );
}

#[tokio::test]
async fn first_letter_over_many_lists_returns_a_full_bounded_page() {
    let (_tmp, m) = seeded(
        custom("rank"),
        std::slice::from_ref(&(0..32_000)),
        |i| json!({"objectID":format!("r{i:07}"),"title":format!("amber{}",i%64),"description":format!("artist{}",i%64),"rank":i}),
    );
    let result = sampled(&m, "a", &options(), SAMPLE);
    approximate(&result, 32_000, 10);
    assert_eq!(result.documents.len(), 20);
    let charged = work();
    assert!(charged[0] > 0 && charged[0] <= SAMPLE.work, "{charged:?}");
    assert_eq!(ids(&result), ids(&tags_only(&m, "a", &options()).0));
}

#[tokio::test]
async fn a_proven_fit_count_opens_no_extra_lists() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..20_000)), |i| {
        record(i, i >= 19_975)
    });
    CAPTURE.with(|x| *x.borrow_mut() = Some(Vec::new()));
    let result = sampled(&m, "amber cobalt", &options(), Limits::DESIGN);
    let lists: u64 = planned(&m).iter().map(|p| p.1).sum();
    assert!(result.exhaustive_nb_hits);
    assert_eq!(result.total, 25);
    assert!(
        first(&result).count_opens <= 2 * lists,
        "{lists} lists: {:?}",
        first(&result)
    );
}

#[tokio::test]
async fn selective_thousand_candidates_finish_despite_large_planned_entries() {
    let settings = IndexSettings {
        searchable_attributes: Some((0..8).map(|i| format!("text{i}")).collect()),
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, std::slice::from_ref(&(0..32_000)), |i| {
        let mut r = record(i, true);
        for k in 0..8 {
            r[format!("text{k}")] = json!("amber cobalt");
        }
        r["selected"] = json!(u8::from(i < 1_000));
        r
    });
    let filter = Filter::Equals {
        field: "selected".into(),
        value: FieldValue::Integer(1),
    };
    let opts = SearchOptions {
        filter: Some(&filter),
        ..options()
    };
    CAPTURE.with(|x| *x.borrow_mut() = Some(Vec::new()));
    let drove = FILTER_DROVE.with(std::cell::Cell::get);
    let result = sampled(
        &m,
        "amber cobalt",
        &opts,
        Limits {
            matches: 100_000,
            entries: 100_000,
            ..SAMPLE
        },
    );
    let captured = CAPTURE.with(|x| x.borrow_mut().take()).unwrap();
    let entries: u64 = captured[0].0.iter().map(|state| state.matching()).sum();
    assert!(
        entries > 100_000,
        "planned entries {entries} must exceed the limit"
    );
    assert!(
        FILTER_DROVE.with(std::cell::Cell::get) > drove,
        "the selective filter must drive the count"
    );
    assert_eq!(
        first(&result).ranked_all,
        1,
        "the count must finish, rather than use an exact fallback"
    );
    assert_eq!(result.total, 1_000);
    assert!(result.exhaustive_nb_hits);
    assert_eq!(ids(&result), ids(&tags_only(&m, "amber cobalt", &opts).0));
    assert!(first(&result).count_entries < 100_000);
}

#[tokio::test]
async fn unequal_segments_keep_their_own_sample_fractions() {
    let (_tmp, m) = seeded(custom("rank"), &[0..5_000, 5_000..605_000], |i| {
        record(i, i < 5_000)
    });
    // The short segment is one fully counted chunk; the long segment has
    // sixty-four. A shared 1/8 multiplier would inflate 5,000 to 40,000.
    let result = sampled(
        &m,
        "amber cobalt",
        &options(),
        Limits {
            chunk: 5_000,
            ..SAMPLE
        },
    );
    estimated(&result, 5_000, 20);
    assert_eq!(result.total, 5_000);
    assert!(
        first(&result).builds > 0,
        "the unproved suffix must fall back"
    );
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
}

#[tokio::test]
async fn a_segment_with_zero_sample_matches_can_hold_the_first_hit() {
    let (_tmp, m) = seeded(custom("rank"), &[0..32_000, 32_000..64_000], |i| {
        let mut r = record(
            i,
            if i < 32_000 {
                i.is_multiple_of(3)
            } else {
                i == 32_600
            },
        );
        if i >= 32_000 {
            r["rank"] = json!(if i == 32_600 { 1_000_000 } else { 0 });
        }
        r
    });
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    approximate(&result, 10_668, 20);
    assert_eq!(result.documents[0].document.id, "r0032600");
}

#[tokio::test]
async fn fewer_sample_matches_than_pagination_cap_stays_exact_for_deep_pages() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i >= 31_500)
    });
    for offset in [0, 60] {
        let opts = SearchOptions {
            offset,
            ..options()
        };
        let result = sampled(
            &m,
            "amber cobalt",
            &opts,
            Limits {
                entries: 512,
                ..SAMPLE
            },
        );
        assert!(result.exhaustive_nb_hits);
        assert_eq!(result.total, 500);
        assert_eq!(ids(&result), ids(&tags_only(&m, "amber cobalt", &opts).0));
        assert!(first(&result).count_entries >= 512);
    }
}

#[tokio::test]
async fn an_unproved_budget_stop_uses_an_exact_full_page() {
    let settings = IndexSettings {
        pagination_limited_to: 100,
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i < 2_000)
    });
    let result = sampled(
        &m,
        "amber cobalt",
        &options(),
        Limits {
            work: 500_000,
            matches: 200,
            ..SAMPLE
        },
    );
    // This deliberately narrow run can alias the count. Its untested
    // suffix cannot prove page order, so use the exact page collector while
    // preserving the estimate and its non-exhaustive flag.
    assert!(!result.exhaustive_nb_hits);
    assert!(
        first(&result).builds > 0,
        "the unproved suffix must fall back"
    );
    assert_eq!(result.documents.len(), 20);
    assert!(result
        .documents
        .iter()
        .all(|d| d.document.fields["matched"].as_integer() == Some(1)));
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    assert_eq!(
        first(&result).stop_budget,
        0,
        "no sampled page was accepted"
    );

    // If even the reserved page cannot fit, use the exact collector while
    // retaining the query's estimate/flags, as with a cold static order.
    let too_small = sampled(
        &m,
        "amber cobalt",
        &options(),
        Limits {
            work: 1_000,
            matches: 200,
            ..SAMPLE
        },
    );
    assert!(
        work()[0] <= 1_000,
        "the page fill exceeded its budget: {:?}",
        work()
    );
    assert_eq!(
        (too_small.total, too_small.exhaustive_nb_hits),
        (result.total, false)
    );
    assert_eq!(too_small.documents.len(), 20);
    assert!(
        first(&too_small).builds > 0,
        "the exact collector must answer this page"
    );
    assert_eq!(
        ids(&too_small),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
}

/// A small last segment still needs enough rank opens and keys to contribute
/// its best page. A share based only on record count can stop after sixteen.
#[tokio::test]
async fn a_small_last_segment_keeps_its_exact_twenty_best_matches() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..602_000], |i| {
        record(i, true)
    });
    let result = sampled(&m, "amber cobalt", &options(), Limits::DESIGN);
    let charged = work();
    approximate(&result, 602_000, 10);
    let expected: Vec<_> = (601_980..602_000)
        .rev()
        .map(|i| format!("r{i:07}"))
        .collect();
    assert_eq!(ids(&result), expected);
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    assert!(
        charged[0] <= super::super::count_rank::WALK_WORK,
        "{charged:?}"
    );
}

/// Exhausting one sparse segment must not stop the other segment's walk.
#[tokio::test]
async fn a_sparse_small_segment_does_not_stop_the_large_segments_page() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..605_000], |i| {
        let mut r = record(i, i.is_multiple_of(50));
        if i >= 600_000 {
            r["rank"] = json!(0);
        }
        r
    });
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    let charged = work();
    let walked = super::super::walk::WALKED.with(|x| x.borrow().clone());
    approximate(&result, 12_100, 20);
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0),
        "walked {walked:?}"
    );
    assert!(charged[0] <= SAMPLE.work, "{charged:?}");
}

#[tokio::test]
async fn a_selective_filter_is_a_proven_fit_without_extra_list_opens() {
    let (_tmp, m) = seeded(
        IndexSettings {
            attributes_for_faceting: vec!["filterOnly(tenant)".into()],
            ..custom("rank")
        },
        std::slice::from_ref(&(0..8_000)),
        |i| {
            let mut r = record(i, true);
            r["tenant"] = json!(if i < 50 { "allowed" } else { "other" });
            r
        },
    );
    let filter = Filter::Equals {
        field: "tenant".into(),
        value: FieldValue::Text("allowed".into()),
    };
    let opts = SearchOptions {
        filter: Some(&filter),
        ..options()
    };
    CAPTURE.with(|x| *x.borrow_mut() = Some(Vec::new()));
    // Fifty matches cannot need T marking; one open per word list and
    // one filter scorer is the full forward-pass allowance.
    let result = sampled(&m, "amber cobalt", &opts, SAMPLE);
    let lists: u64 = planned(&m).iter().map(|p| p.1).sum();
    assert_eq!(result.total, 50);
    assert_eq!(
        first(&result).counted,
        1,
        "this must exercise the routed count"
    );
    assert!(result.exhaustive_nb_hits);
    assert_eq!(ids(&result), ids(&tags_only(&m, "amber cobalt", &opts).0));
    assert!(
        first(&result).count_opens <= lists + 1,
        "{lists} lists: {:?}",
        first(&result)
    );
    let count_only = sampled(
        &m,
        "amber cobalt",
        &SearchOptions {
            limit: 0,
            filter: Some(&filter),
            ..Default::default()
        },
        SAMPLE,
    );
    assert_eq!(count_only.total, result.total);
    assert!(count_only.documents.is_empty() && count_only.exhaustive_nb_hits);
    assert_eq!(first(&count_only).counted, 1);
    assert!(
        first(&count_only).count_opens <= lists + 1,
        "{:?}",
        first(&count_only)
    );
}

#[tokio::test]
async fn a_head_only_count_never_estimates_a_clustered_import() {
    let settings = IndexSettings {
        pagination_limited_to: 100,
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, std::slice::from_ref(&(0..32_000)), |i| {
        record(i, !(1_000..24_000).contains(&i))
    });
    let result = sampled(
        &m,
        "amber cobalt",
        &options(),
        Limits {
            entries: 1_000,
            matches: 200,
            ..SAMPLE
        },
    );
    assert_eq!(result.total, 9_000, "a head slice is not a spread estimate");
    assert!(result.exhaustive_nb_hits);
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
}

#[tokio::test]
async fn a_short_partly_covered_segment_gets_spread_chunks_not_just_its_head() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..632_768], |i| {
        record(i, (600_000..604_096).contains(&i) || i >= 628_672)
    });
    let result = sampled(
        &m,
        "amber cobalt",
        &options(),
        Limits {
            chunk: 4_096,
            ..SAMPLE
        },
    );
    approximate(&result, 8_192, 20);
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
}

#[tokio::test]
async fn a_deleted_match_in_a_skipped_range_never_enters_the_page() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    m.delete_documents_sync("t", vec!["r0031998".into()])
        .await
        .unwrap();
    let index = m.get_or_load("t").unwrap();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 1);
    assert!(searcher.segment_readers()[0].is_deleted(31_998));
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    approximate(&result, 10_666, 10);
    assert_eq!(result.documents[0].document.id, "r0031995");
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
}

#[tokio::test]
async fn prefix_and_typo_membership_match_the_real_query_outside_counted_ranges() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    for query in ["amber cob", "ambeer cobalt"] {
        let result = sampled(&m, query, &options(), SAMPLE);
        let charged = work();
        approximate(&result, 10_667, 10);
        assert_eq!(result.documents[0].document.id, "r0031998", "{query}");
        assert_eq!(
            ids(&result),
            ids(&tags_only(&m, query, &options()).0),
            "{query}"
        );
        assert!(
            charged[0] > 0 && charged[0] <= SAMPLE.work,
            "{query}: {charged:?}"
        );
    }
}

/// Natural first-keystroke queries have much wider word lists than the local
/// fixed-vocabulary benchmark. An aborted unproved walk must use an exact
/// page, rather than hiding missing high-ranked records behind an estimate.
#[tokio::test]
async fn an_unproved_wide_prefix_uses_an_exact_page_with_the_estimate() {
    let parts: Vec<_> = (0..8).map(|n| n * 4_000..(n + 1) * 4_000).collect();
    let fields = [
        "title",
        "description",
        "brand",
        "material",
        "collection",
        "category",
    ];
    let settings = IndexSettings {
        custom_ranking: None,
        searchable_attributes: Some(fields.map(String::from).to_vec()),
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, &parts, |i| {
        // One-letter planning unions two-letter prefixes, not whole words.
        // Vary the SECOND letter on six paths, as on the natural corpus.
        let word = format!("a{}lpine", char::from(b'a' + (i % 26) as u8));
        let mut row = json!({"objectID":format!("r{i:07}"), "rank":i});
        for field in fields {
            row[field] = json!(word);
        }
        row
    });
    CAPTURE.with(|x| *x.borrow_mut() = Some(Vec::new()));
    let result = sampled(&m, "a", &options(), SAMPLE);
    // Short-prefix position lists survive a tag fallback; the matching
    // plans themselves are consumed when those tags are built.
    let lists: u64 = planned(&m).iter().map(|p| p.2).sum();
    assert!(
        lists >= 1_000,
        "the prefix fixture must have genuinely wide matching lists: {lists}"
    );
    estimated(&result, 32_000, 10);
    assert_eq!(result.documents.len(), 20);
    assert_eq!(ids(&result), ids(&tags_only(&m, "a", &options()).0));
    let report = first(&result);
    assert!(report.builds > 0, "the unproved prefix must fall back");
    assert_eq!(
        report.stop_top + report.stop_proved + report.stop_budget,
        0,
        "no sampled page was accepted: {report:?}"
    );
}

/// The configured formula is already known while rank arrays are prepared;
/// its first customer query must not start another whole-segment sort.
#[tokio::test]
async fn the_configured_static_order_is_ready_before_the_first_sampled_query() {
    let (_tmp, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32_000)), |i| {
        record(i, i.is_multiple_of(3))
    });
    super::super::count_rank::SAMPLE_WORK.with(|x| x.set([0; 3]));
    let result = with_limits(SAMPLE, || run_once(&m, "amber cobalt", &options())).0;
    approximate(&result, 10_667, 10);
    assert_eq!(result.documents[0].document.id, "r0031998");
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    assert!(work()[0] > 0 && work()[0] <= SAMPLE.work);
}

/// A small newer segment holds the best records. Exhausting its probe/key
/// allowance must not silently omit the rest of that segment's first page.
#[tokio::test]
async fn an_aborted_sparse_newer_segment_keeps_the_exact_first_page() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..605_000], |i| {
        record(i, i.is_multiple_of(50))
    });
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    let walked = super::super::walk::WALKED.with(|walked| walked.borrow().clone());
    assert!(
        walked.iter().any(|walk| walk.aborted && walk.full_page),
        "the best segment must abort while the held page is full: {walked:?}"
    );
    assert!(
        walked.iter().any(|walk| {
            !walk.aborted
                && walk.walked < u64::from(walk.max_doc)
                && walk.sample_work.is_some_and(|(spent, limit)| spent < limit)
        }),
        "the other segment must be beaten with unused allowance: {walked:?}"
    );
    let reference = tags_only(&m, "amber cobalt", &options()).0;
    assert_eq!(ids(&result), ids(&reference));
    assert!(result
        .documents
        .iter()
        .all(|d| d.document.id.as_str() >= "r0600000"));
    assert!(!result.exhaustive_nb_hits);
    assert!(
        first(&result).builds > 0,
        "an unproved aborted segment must use the exact page collector"
    );
    let count_only = sampled(
        &m,
        "amber cobalt",
        &SearchOptions {
            limit: 0,
            ..Default::default()
        },
        SAMPLE,
    );
    assert_eq!(
        (result.total, result.exhaustive_nb_hits),
        (count_only.total, count_only.exhaustive_nb_hits)
    );
}

/// A sparse segment starts above the sampled page, aborts, then loses to the
/// better records found by the other segment. It cannot veto their proof.
#[tokio::test]
async fn a_beaten_aborted_segment_does_not_force_other_segments_to_spend_the_budget() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..605_000], |i| {
        let mut row = record(i, i.is_multiple_of(50));
        if i >= 600_000 {
            row["rank"] = json!(550_000);
        }
        row
    });
    super::super::count_rank::membership::PROBES.with(|probes| probes.set(0));
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    let probes = super::super::count_rank::membership::PROBES.with(std::cell::Cell::get);
    let charged = work();
    let walked = super::super::walk::WALKED.with(|walked| walked.borrow().clone());
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    approximate(&result, 12_100, 20);
    eprintln!(
        "beaten-segment probes={probes} work={charged:?} walked={walked:?} report={:?}",
        first(&result)
    );
    assert!(
        probes > 0 && probes <= 5_000,
        "unnecessary probes: {probes}"
    );
    // Ranking the sampled top bucket is unchanged (1,518 keys here).
    // Bound the extra keys from the walk, rather than that fixed work.
    let walked_keys: u64 = walked.iter().map(|walk| walk.ranked).sum();
    assert!(
        walked_keys > 0 && walked_keys <= 128,
        "unnecessary walk keys: {walked_keys}"
    );
    assert!(charged[2] <= 1_700, "unnecessary total keys: {charged:?}");
    assert!(
        charged[0] <= 3_000_000,
        "unnecessary charged work: {charged:?}"
    );
    assert!(
        walked.iter().any(|walk| walk.aborted),
        "this control must actually abort"
    );
    assert_eq!(first(&result).stop_proved, 1);
}

/// A segment below the sampled heap is skipped before it consumes any allowance.
#[tokio::test]
async fn a_beaten_segment_is_skipped_before_its_allowance_runs_out() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..605_000], |i| {
        let mut row = record(i, i.is_multiple_of(50));
        if i >= 600_000 {
            row["rank"] = json!(0);
        }
        row
    });
    super::super::count_rank::membership::PROBES.with(|probes| probes.set(0));
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    let probes = super::super::count_rank::membership::PROBES.with(std::cell::Cell::get);
    let charged = work();
    let walked = super::super::walk::WALKED.with(|walked| walked.borrow().clone());
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    approximate(&result, 12_100, 20);
    eprintln!(
        "beaten-segment probes={probes} work={charged:?} walked={walked:?} report={:?}",
        first(&result)
    );
    assert!(
        probes > 0 && probes <= 5_000,
        "unnecessary probes: {probes}"
    );
    // Ranking the sampled top bucket is unchanged (1,518 keys here).
    // Bound the extra keys from the walk, rather than that fixed work.
    let walked_keys: u64 = walked.iter().map(|walk| walk.ranked).sum();
    assert!(
        walked_keys > 0 && walked_keys <= 128,
        "unnecessary walk keys: {walked_keys}"
    );
    assert!(charged[2] <= 1_700, "unnecessary total keys: {charged:?}");
    assert!(
        charged[0] <= 3_000_000,
        "unnecessary charged work: {charged:?}"
    );
    assert!(
        walked.iter().all(|walk| !walk.aborted),
        "this segment should be skipped before it aborts"
    );
    assert_eq!(first(&result).stop_proved, 1);
}

/// A successful controlled startup charge consumes a segment's lowered
/// allowance exactly, leaving its best records untested with no abort flag.
#[tokio::test]
async fn an_exact_budget_landing_cannot_publish_an_unproved_best_segment() {
    let (_tmp, m) = seeded(custom("rank"), &[0..600_000, 600_000..605_000], |i| {
        record(i, i.is_multiple_of(50))
    });
    super::super::walk::SAMPLE_LIMIT.with(|limit| limit.set(Some((5_000, 1))));
    let result = sampled(&m, "amber cobalt", &options(), SAMPLE);
    super::super::walk::SAMPLE_LIMIT.with(|limit| limit.set(None));
    let walked = super::super::walk::WALKED.with(|walked| walked.borrow().clone());
    let small = walked.iter().find(|walk| walk.max_doc == 5_000).unwrap();
    let (spent, limit) = small.sample_work.unwrap();
    eprintln!("exact-budget-landing: {walked:?}");
    assert_eq!(
        spent, limit,
        "the control must land exactly on the allowance"
    );
    assert!(
        !small.explicit_aborted,
        "no failed charge may set the abort flag"
    );
    assert!(small.full_page, "the held page must already be full");
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    assert!(
        small.aborted,
        "an untested remainder at the limit is aborted"
    );
    assert!(
        first(&result).builds > 0,
        "the unproved best segment must use the exact page collector"
    );
    assert!(!result.exhaustive_nb_hits);
}

fn fallback_reason_count(reason: &str) -> u64 {
    crate::query::executor::gather_query_phase_metric_families()
        .iter()
        .filter(|family| family.get_name() == "flapjack_search_collector_fallback_total")
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            metric
                .get_label()
                .iter()
                .any(|label| label.get_name() == "reason" && label.get_value() == reason)
        })
        .map(|metric| metric.get_counter().get_value() as u64)
        .sum()
}

#[tokio::test]
async fn fallback_reasons_report_a_cold_order_without_changing_the_page() {
    let (_tmp, m) = seeded(
        IndexSettings {
            pagination_limited_to: 100,
            ..custom("rank")
        },
        std::slice::from_ref(&(0..32_000)),
        |i| record(i, true),
    );
    // The saved descending order is eagerly prepared by UnbuiltRanks::build.
    // A request override uses the same columns in the as-yet-unsorted direction.
    let settings = IndexSettings {
        custom_ranking: Some(vec!["asc(rank)".into()]),
        pagination_limited_to: 100,
        ..custom("rank")
    };
    let opts = SearchOptions {
        settings_override: Some(&settings),
        ..options()
    };
    let before = fallback_reason_count("static_order_unready");
    let (result, _) = with_limits(SAMPLE, || run_once(&m, "amber cobalt", &opts));
    assert!(
        first(&result).builds > 0,
        "the cold order must use the collector"
    );
    assert_eq!(ids(&result), ids(&tags_only(&m, "amber cobalt", &opts).0));
    assert!(
        fallback_reason_count("static_order_unready") > before,
        "the real cold-order fallback must be labelled"
    );
}

#[tokio::test]
async fn fallback_reasons_report_a_page_reservation_over_the_allowance() {
    let (_tmp, m) = seeded(
        IndexSettings {
            pagination_limited_to: 100,
            ..custom("rank")
        },
        std::slice::from_ref(&(0..32_000)),
        |i| record(i, true),
    );
    // The saved default order was prepared by the fixture's real reload build.
    let before = fallback_reason_count("reserve_over_share");
    let (result, _) = with_limits(Limits { work: 1, ..SAMPLE }, || {
        run_once(&m, "amber cobalt", &options())
    });
    assert!(first(&result).builds > 0);
    assert!(!result.exhaustive_nb_hits);
    assert_eq!(
        ids(&result),
        ids(&tags_only(&m, "amber cobalt", &options()).0)
    );
    assert!(
        fallback_reason_count("reserve_over_share") > before,
        "page-reserve fallback must have its own reason"
    );
}

#[tokio::test]
async fn fallback_reasons_report_facets_for_text_and_filtered_empty_queries() {
    let (_tmp, m) = fixture(IndexSettings {
        attributes_for_faceting: vec!["brand".into()], ..custom("rank")
    }, (0..1_000).map(|i| json!({"objectID":format!("r{i:07}"),"title":"amber cobalt","rank":i,"brand":"acme"})).collect()).await;
    let facets = [crate::types::FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    // An unfiltered empty query can use the precomputed facet table without
    // collecting anything. The nightly's costly row has an effective filter.
    let filter = Filter::GreaterThan {
        field: "rank".into(),
        value: FieldValue::Integer(-1),
    };
    for query in ["amber cobalt", ""] {
        let before = fallback_reason_count("facet_bypass");
        let result = m
            .search_with_options(
                "t",
                query,
                &SearchOptions {
                    facets: Some(&facets),
                    filter: Some(&filter),
                    ..options()
                },
            )
            .unwrap();
        assert_eq!(
            ids(&result),
            (980..1_000)
                .rev()
                .map(|i| format!("r{i:07}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(result.total, 1_000);
        assert_eq!(result.facets["brand"][0].count, 1_000);
        assert!(
            fallback_reason_count("facet_bypass") > before,
            "facet bypass must be labelled for {query:?}"
        );
    }
}

fn r21d_walk(m: &IndexManager, limits: Limits, limit: usize) -> SearchResult {
    use super::super::count_rank::{NO_TOP, PROBE_LIVE, WALK};
    PROBE_LIVE.with(|v| v.set((0, 0, 0)));
    NO_TOP.with(|v| v.set(true));
    WALK.with(|v| v.set(true));
    let out = sampled(
        m,
        "amber cobalt",
        &SearchOptions { limit, ..options() },
        limits,
    );
    NO_TOP.with(|v| v.set(false));
    WALK.with(|v| v.set(false));
    out
}

#[tokio::test]
async fn r21d_finished_segments_release_their_probes() {
    let parts: Vec<_> = (0..20).map(|n| n * 8..(n + 1) * 8).collect();
    let paths: Vec<_> = (0..20).map(|n| format!("text{n}")).collect();
    let settings = IndexSettings {
        searchable_attributes: Some(paths.clone()),
        ..custom("rank")
    };
    let (_t, m) = seeded(settings, &parts, |i| {
        let mut row = record(i, i % 8 == 7);
        for path in &paths {
            row[path] = row["title"].clone();
        }
        row
    });
    let before = super::super::walk::RANKER_OPENS.with(std::cell::Cell::get);
    // One match per segment is exhausted by page fill. Wide plans exceed
    // this unchanged budget; this tests finished probes, not needed probes.
    let out = r21d_walk(
        &m,
        Limits {
            work: 80_000,
            ..Limits::DESIGN
        },
        20,
    );
    assert_eq!(
        super::super::walk::RANKER_OPENS.with(std::cell::Cell::get) - before,
        20
    );
    let walks = super::super::walk::WALKED.with(|v| v.borrow().clone());
    assert_eq!(walks.len(), 20);
    assert!(walks.iter().all(|w| w.ranked == 1));
    let (live, peak, _) = super::super::count_rank::PROBE_LIVE.with(std::cell::Cell::get);
    assert_eq!(out.total, 20);
    assert_eq!(live, 0);
    assert_eq!(
        peak, 1,
        "completed segment rankers must leave before the next opens"
    );
}
#[tokio::test]
async fn r21d_no_proximity_opens_no_frequency_lists() {
    let mut settings = custom("rank");
    settings.ranking = Some(
        ["typo", "words", "attribute", "exact", "custom"]
            .map(str::to_owned)
            .into(),
    );
    let (_t, m) = seeded(settings, std::slice::from_ref(&(0..4096)), |i| {
        record(i, true)
    });
    let out = r21d_walk(
        &m,
        Limits {
            work: 100_000,
            ..Limits::DESIGN
        },
        20,
    );
    let (_, peak, frequencies) = super::super::count_rank::PROBE_LIVE.with(std::cell::Cell::get);
    assert!(first(&out).walk_rounds > 0 && peak > 0);
    assert_eq!(
        frequencies, 0,
        "ranking without proximity must use Basic postings"
    );
}
#[tokio::test]
async fn r21d_sampled_walk_charges_only_actual_opens() {
    use super::super::walk::{OPEN_CHARGES, RANKER_OPENS};
    let (_t, m) = seeded(custom("rank"), std::slice::from_ref(&(0..32000)), |i| {
        record(i, true)
    });
    OPEN_CHARGES.with(|v| v.set(0));
    RANKER_OPENS.with(|v| v.set(0));
    let out = r21d_walk(&m, SAMPLE, 200);
    assert!(!out.exhaustive_nb_hits && first(&out).walk_rounds > 1);
    assert_eq!(
        OPEN_CHARGES.with(std::cell::Cell::get),
        RANKER_OPENS.with(std::cell::Cell::get)
    );
}

#[tokio::test]
async fn completed_count_with_budget_stopped_page_is_not_exhaustive() {
    let (_tmp, manager) = seeded(
        custom("rank"),
        std::slice::from_ref(&(0..4096)),
        |i| json!({"objectID":format!("bounded{i:06}"),"title":"gaming gap mechanical gap keyboard gap rgb", "rank":i}),
    );
    let opts = options();
    let limits = Limits {
        work: 40_000,
        ..Limits::DESIGN
    };
    let result = with_limits(limits, || {
        super::super::count_rank::WALK.with(|v| v.set(true));
        let out = run(&manager, "gaming mechanical keyboard rgb", &opts).0;
        super::super::count_rank::WALK.with(|v| v.set(false));
        out
    });
    assert_eq!(result.total, 4096, "the count completed exactly");
    assert_eq!(
        first(&result).stop_budget,
        1,
        "exercise an unproved bounded page"
    );
    assert!(
        !result.exhaustive_nb_hits,
        "a complete count must not hide the page cutoff"
    );
    assert_eq!(result.documents.len(), 20);
    let exact = tags_only(&manager, "gaming mechanical keyboard rgb", &opts).0;
    assert_eq!(exact.total, result.total);
    assert!(exact.exhaustive_nb_hits);
    assert_eq!(
        ids(&result),
        ids(&exact),
        "the flag fix must not change the selected page"
    );
    assert!(
        result.exhaustive_facets_count,
        "no facet count was truncated"
    );
}

#[tokio::test]
async fn global_frontier_keeps_exact_pages_behind_nonmatching_static_prefixes() {
    // Eight segments and 4% matches, the 1M fixture's shape at 1/32 scale.
    // Nonmatches sort before all matching records: a density-priced record
    // quota expires before the first useful candidate, despite cheap M tests.
    let parts: Vec<_> = (0..8).map(|i| i * 4096..(i + 1) * 4096).collect();
    let (_tmp, manager) = seeded(custom("rank"), &parts, |i| {
        json!({"objectID":format!("frontier{i:06}"),"title":if i%25==0 {
            "gaming gap mechanical gap keyboard gap rgb"
        } else { "gaming other accessory" },"rank":if i%25==0 {(i*7919)%100003} else {1_000_000+i}})
    });
    let opts = options();
    let limits = Limits {
        work: 600_000,
        ..Limits::DESIGN
    };
    super::super::count_rank::WALK.with(|v| v.set(true));
    let out = with_limits(limits, || {
        run(&manager, "gaming mechanical keyboard rgb", &opts)
    })
    .0;
    super::super::count_rank::WALK.with(|v| v.set(false));
    let exact = tags_only(&manager, "gaming mechanical keyboard rgb", &opts).0;
    assert_eq!(out.total, exact.total);
    assert_eq!(
        ids(&out),
        ids(&exact),
        "do not accept a flagged subset as an exact page"
    );
}

#[tokio::test]
async fn text_candidates_keep_the_wireless_page_behind_better_static_ranks() {
    // Eight segments, 1/6 membership and rare short-distance array matches:
    // the wireless page's 1M shape, scaled to 32k with the same work cap.
    let parts: Vec<_> = (0..8).map(|i| i * 4096..(i + 1) * 4096).collect();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into(), "tags".into()]),
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, &parts, |i| {
        let best = i % 96 == 0;
        json!({"objectID":format!("quality{i:06}"),"title":"speaker",
            "description":if best {"audio speaker"} else if i%6==0 {
                "wireless a b c d e f g audio"
            } else {"audio accessory"},
            "tags":if best {vec!["spatial-audio","premium","4k","wireless"]} else {vec!["accessory"]},
            "rank":if best {(i*7919)%100003} else {1_000_000+i}})
    });
    let opts = options();
    let limits = Limits {
        work: 600_000,
        ..Limits::DESIGN
    };
    super::super::count_rank::WALK.with(|v| v.set(true));
    let out = with_limits(limits, || run(&m, "wireless audio", &opts)).0;
    super::super::count_rank::WALK.with(|v| v.set(false));
    let exact = tags_only(&m, "wireless audio", &opts).0;
    assert_eq!(out.total, exact.total);
    assert_eq!(
        ids(&out),
        ids(&exact),
        "an exhaustive flag cannot excuse a different page"
    );
}

#[tokio::test]
async fn a_text_source_smaller_than_the_page_keeps_fill_funded() {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into(), "tags".into()]),
        ..custom("rank")
    };
    let parts: Vec<_> = (0..2).map(|i| i * 65536..(i + 1) * 65536).collect();
    let (_tmp, m) = seeded(settings, &parts, |i| {
        json!({
            "objectID":format!("fill{i:06}"), "title":"speaker",
            "description":if (64536..65535).contains(&i) {"wireless a b c d e f g audio"} else {"audio accessory"},
            "tags":if i==65535 {vec!["spatial-audio","premium","4k","wireless"]} else {vec!["accessory"]},
            "rank":if (64536..65536).contains(&i) {-(i as i64)} else {1_000_000+i as i64}
        })
    });
    let limits = Limits {
        work: 300_000,
        ..Limits::DESIGN
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let child = std::thread::spawn(move || {
        super::super::count_rank::WALK.with(|v| v.set(true));
        let out = with_limits(limits, || super::run(&m, "wireless audio", &options())).0;
        tx.send(out).unwrap();
    });
    let out = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("text priority must not spend the page-fill reserve");
    child.join().unwrap();
    assert_eq!(out.total, 1000);
    assert_eq!(out.documents.len(), 20);
    assert!(!out.exhaustive_nb_hits);
}

#[tokio::test]
async fn speed_global_batches_amortize_position_rewinds() {
    let parts: Vec<_> = (0..3).map(|i| i * 8192..(i + 1) * 8192).collect();
    let (_tmp, m) = seeded(custom("rank"), &parts, |i| {
        json!({
            "objectID":format!("batch{i:06}"),
            "title":if i%3==0 {"amber gap cobalt gap ivory gap moss"} else {"amber accessory"},
            "rank":(i*7919)%100003
        })
    });
    let opts = options();
    super::super::count_rank::WALK.with(|v| v.set(true));
    let out = with_limits(
        Limits {
            work: 1_200_000,
            ..Limits::DESIGN
        },
        || run(&m, "amber cobalt ivory moss", &opts),
    )
    .0;
    super::super::count_rank::WALK.with(|v| v.set(false));
    let exact = tags_only(&m, "amber cobalt ivory moss", &opts).0;
    assert_eq!(ids(&out), ids(&exact));
    assert_eq!(out.total, exact.total);
    assert!(
        first(&out).walk_rounds <= 30,
        "position resets must be amortized: {:?}",
        first(&out)
    );
}

#[tokio::test]
async fn speed_exact_facet_page_uses_attainable_text_tiers() {
    use crate::types::{FacetRequest, FieldValue, Filter};
    let parts: Vec<_> = (0..3).map(|i| i * 2000..(i + 1) * 2000).collect();
    let settings = IndexSettings {
        attributes_for_faceting: vec!["brand".into(), "keep".into()],
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, &parts, |i| {
        json!({
            "objectID":format!("tier{i:06}"),"title":if i==0 {"amber"} else {"amber textile"},
            "rank":i%19,"keep":u8::from(i!=0),"brand":if i%2==0 {"A"} else {"B"}
        })
    });
    let filter = Filter::Equals {
        field: "keep".into(),
        value: FieldValue::Integer(1),
    };
    let facets = [FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    let opts = SearchOptions {
        limit: 20,
        offset: 7,
        filter: Some(&filter),
        facets: Some(&facets),
        exact_on_single_word_query: Some("attribute"),
        ..Default::default()
    };
    let limits = Limits {
        work: 200_000,
        ..Limits::DESIGN
    };
    with_limits(limits, || m.search_with_options("t", "amber", &opts)).unwrap();
    super::settle();
    m.facet_cache.clear();
    super::super::fast::KEY_ROWS.with(|v| v.set(0));
    let before = m.facet_collection_calls_for_test("t");
    let out = with_limits(limits, || m.search_with_options("t", "amber", &opts)).unwrap();
    let collected = m.facet_collection_calls_for_test("t") - before;
    let ranked = super::super::fast::KEY_ROWS.with(std::cell::Cell::get);
    m.facet_cache.clear();
    let exact = m
        .search_with_options(
            "t",
            "amber",
            &SearchOptions {
                requires_todays_ranking: true,
                ..opts
            },
        )
        .unwrap();
    super::super::walk_tests::r21e_same_page_and_facets(&out, &exact);
    assert!(
        ranked < 500,
        "exact facets must not rank all matches: keys={ranked}, collected={collected}"
    );
    assert_eq!(
        collected, 0,
        "use exact membership intersections instead of per-record ordinal collection"
    );
}

#[tokio::test]
async fn speed2_losing_candidates_skip_positions() {
    let parts: Vec<_> = (0..3).map(|i| i * 2048..(i + 1) * 2048).collect();
    let (_tmp, m) = seeded(custom("rank"), &parts, |i| {
        // A nonmatching exact-token decoy makes the exactness floor better
        // than every prefix match. Thus every segment spends its walk work,
        // regardless of random segment order; an early proof cannot hide
        // the unpruned reads this test must observe.
        let title = if i.is_multiple_of(2048) {
            "azure series"
        } else {
            "amber azureline series"
        };
        json!({"objectID":format!("loser{:06}", 6144-i),
            "title":title, "rank":6144-i/4})
    });
    let opts = SearchOptions {
        offset: 7,
        limit: 20,
        ..options()
    };
    let limits = Limits {
        work: 400_000,
        ..Limits::DESIGN
    };
    super::super::count_rank::WALK.with(|v| v.set(true));
    // Warm the immutable order, not the query's position state.
    with_limits(limits, || run(&m, "amber azure", &opts));
    super::settle();
    super::super::fast::ALL_KEYS.with(|v| v.set(true));
    super::super::tagged_proximity::POSITION_WORK.with(|v| v.set((0, 0)));
    let unpruned = with_limits(limits, || run(&m, "amber azure", &opts)).0;
    let original_reads = super::super::tagged_proximity::POSITION_WORK.with(std::cell::Cell::get);
    super::super::fast::ALL_KEYS.with(|v| v.set(false));
    super::super::tagged_proximity::POSITION_WORK.with(|v| v.set((0, 0)));
    let out = with_limits(limits, || run(&m, "amber azure", &opts)).0;
    let reads = super::super::tagged_proximity::POSITION_WORK.with(std::cell::Cell::get);
    super::super::count_rank::WALK.with(|v| v.set(false));
    let exact = tags_only(&m, "amber azure", &opts).0;
    assert_eq!(out.total, exact.total);
    assert_eq!(
        ids(&out),
        ids(&exact),
        "ties and a nonzero offset stay exact"
    );
    assert!(
        first(&out).walked > 100,
        "exercise candidates beyond the held page"
    );
    // Query execution retains at least LOW_HIT_WINDOW, even for a smaller page.
    let held = (opts.offset + opts.limit).max(super::super::LOW_HIT_WINDOW) as u64;
    assert!(
        original_reads.0 + original_reads.1 > 3 * held * 2,
        "the unpruned production path must expose the extra reads: {original_reads:?}"
    );
    assert_eq!(ids(&unpruned), ids(&out));
    assert_eq!(unpruned.exhaustive_nb_hits, out.exhaustive_nb_hits);
    assert_eq!(
        unpruned.exhaustive_facets_count,
        out.exhaustive_facets_count
    );
    assert!(
        reads.0 + reads.1 <= 3 * held * 2,
        "losing candidates must not read positions: before={original_reads:?}, after={reads:?}"
    );
}

#[tokio::test]
async fn speed2_redundant_tag_lists_do_not_seek() {
    let parts: Vec<_> = (0..2).map(|i| i * 4096..(i + 1) * 4096).collect();
    let settings = IndexSettings {
        searchable_attributes: Some(
            ["title", "description", "category", "notes", "tags"]
                .map(String::from)
                .to_vec(),
        ),
        ..custom("rank")
    };
    let (_tmp, m) = seeded(settings, &parts, |i| {
        json!({"objectID":format!("seek{i:06}"),"rank":i%17,
            "title":"amber azure", "description":"amber azure",
            "category":"amber azure", "notes":"amber azure", "tags":["amber azure"]})
    });
    let opts = SearchOptions {
        offset: 7,
        limit: 20,
        ..options()
    };
    let limits = Limits {
        work: 750_000,
        ..Limits::DESIGN
    };
    super::super::count_rank::WALK.with(|v| v.set(true));
    // Isolate tag seeks from optimistic-key position pruning.
    super::super::fast::ALL_KEYS.with(|v| v.set(true));
    with_limits(limits, || run(&m, "amber azure", &opts));
    super::settle();
    let out = with_limits(limits, || run(&m, "amber azure", &opts)).0;
    super::super::fast::ALL_KEYS.with(|v| v.set(false));
    super::super::count_rank::WALK.with(|v| v.set(false));
    let exact = tags_only(&m, "amber azure", &opts).0;
    assert_eq!(out.total, exact.total);
    assert_eq!(ids(&out), ids(&exact));
    assert!(first(&out).probe_seeks > 0);
    assert!(
        first(&out).probe_seeks < 1500,
        "lists that cannot change a tag must not seek: {:?}",
        first(&out)
    );
}

#[tokio::test]
async fn speed2_pair_frontier_checks_proof_before_overshooting() {
    let parts: Vec<_> = (0..8).map(|i| i * 8192..(i + 1) * 8192).collect();
    let (_tmp, m) = seeded(custom("rank"), &parts, |i| {
        json!({"objectID":format!("pair{i:06}"),
            "title":if i%6==0 {"amber azure"} else {"amber"},
            "rank":if i%6==0 {0} else {1_000_000}})
    });
    let opts = SearchOptions {
        limit: 20,
        offset: 7,
        ..options()
    };
    let limits = Limits {
        work: 1_000_000,
        ..Limits::DESIGN
    };
    super::super::count_rank::WALK.with(|v| v.set(true));
    super::super::fast::ALL_KEYS.with(|v| v.set(true));
    with_limits(limits, || run(&m, "amber azure", &opts));
    super::settle();
    super::super::fast::KEY_ROWS.with(|v| v.set(0));
    let out = with_limits(limits, || run(&m, "amber azure", &opts)).0;
    let ranked = super::super::fast::KEY_ROWS.with(std::cell::Cell::get);
    super::super::fast::ALL_KEYS.with(|v| v.set(false));
    super::super::count_rank::WALK.with(|v| v.set(false));
    let exact = tags_only(&m, "amber azure", &opts).0;
    assert_eq!(out.total, exact.total);
    assert_eq!(ids(&out), ids(&exact));
    assert_eq!(first(&out).stop_proved, 1);
    assert!(out.exhaustive_nb_hits);
    assert!(
        ranked <= 2 * super::super::LOW_HIT_WINDOW,
        "a two-word frontier should check its proof before doubling past the page: {ranked}"
    );
}
