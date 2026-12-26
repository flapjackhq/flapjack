//! Browse and deleteByQuery are exact walks: they never read a search total,
//! read about one page of stored records per page, and keep their place
//! across commits and merges.
use super::*;
use crate::test_helpers::{body_json, send_json_request, TestStateBuilder};
use axum::http::{Method, StatusCode};
use axum::routing::post;
use axum::Router;
use flapjack::types::{Document, TaskStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use tempfile::TempDir;

const INDEX: &str = "exact";

fn app(state: &Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/1/indexes/:indexName/query",
            post(crate::handlers::search::search),
        )
        .route(
            "/1/indexes/:indexName/queries",
            post(crate::handlers::search::batch_search),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(crate::handlers::facets::search_facet_values),
        )
        .route("/1/indexes/:indexName/browse", post(browse_index))
        .route(
            "/1/indexes/:indexName/deleteByQuery",
            post(crate::handlers::objects::delete_by_query),
        )
        .with_state(Arc::clone(state))
}

fn record(n: usize) -> Document {
    let kind = if n.is_multiple_of(2) { "even" } else { "odd" };
    Document::from_json(&json!({"objectID": format!("r{n:05}"), "kind": kind, "n": n})).unwrap()
}

/// `count` records, committed in `commits` separate writes (one segment each).
async fn seeded(tmp: &TempDir, count: usize, commits: usize) -> Arc<AppState> {
    let state = TestStateBuilder::new(tmp).build_shared();
    state.manager.create_tenant(INDEX).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        attributes_for_faceting: vec!["kind".to_string()],
        ..Default::default()
    };
    settings
        .save(state.manager.base_path.join(INDEX).join("settings.json"))
        .unwrap();
    state.manager.invalidate_settings_cache(INDEX);
    let per_commit = count.div_ceil(commits);
    for start in (0..count).step_by(per_commit) {
        let docs = (start..count.min(start + per_commit)).map(record).collect();
        state.manager.add_documents_sync(INDEX, docs).await.unwrap();
    }
    state
}

async fn browse(app: &Router, body: Value) -> Value {
    let response = send_json_request(app, Method::POST, "/1/indexes/exact/browse", body).await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn ids(page: &Value) -> Vec<String> {
    page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap().to_string())
        .collect()
}

/// Every page of a browse, following cursors to the end, counting each id.
async fn browse_all(app: &Router, first: Value) -> (HashMap<String, usize>, Value) {
    let mut seen = HashMap::new();
    let mut page = browse(app, first).await;
    loop {
        for id in ids(&page) {
            *seen.entry(id).or_insert(0) += 1;
        }
        let Some(cursor) = page["cursor"].as_str().map(str::to_string) else {
            return (seen, page);
        };
        page = browse(app, json!({"cursor": cursor})).await;
    }
}

/// (a) An understated search total (what an estimating search may report)
/// must not end a browse early.
#[tokio::test]
async fn browse_returns_every_record_when_the_search_total_is_understated() {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 250, 1).await;
    let _understated = state.manager.understate_search_total_for_test(INDEX, 100);
    let app = app(&state);

    let (seen, first_page_total) = browse_all(&app, json!({"hitsPerPage": 50})).await;
    assert_eq!(seen.len(), 250, "every record must be browsed");
    assert!(seen.values().all(|&n| n == 1), "no record twice: {seen:?}");
    assert_eq!(first_page_total["nbHits"], 250);

    let (seen, _) = browse_all(&app, json!({"filters": "kind:even", "hitsPerPage": 40})).await;
    assert_eq!(seen.len(), 125, "every filtered record must be browsed");
}

/// (a) An understated search total must not make deleteByQuery delete too
/// few records: every match goes, every other record stays.
#[tokio::test]
async fn delete_by_query_deletes_every_match_when_the_search_total_is_understated() {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 3000, 1).await;
    let _understated = state.manager.understate_search_total_for_test(INDEX, 1000);

    let response = send_json_request(
        &app(&state),
        Method::POST,
        "/1/indexes/exact/deleteByQuery",
        json!({"filters": "kind:even"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = body_json(response).await["taskID"].as_i64().unwrap();
    for _ in 0..500 {
        if state
            .manager
            .get_task(&task.to_string())
            .is_ok_and(|task| task.status == TaskStatus::Succeeded)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let left: Vec<usize> = (0..3000)
        .filter(|&n| {
            let id = format!("r{n:05}");
            state.manager.get_document(INDEX, &id).unwrap().is_some()
        })
        .collect();
    assert!(
        left.iter().all(|n| n % 2 == 1),
        "{} matching records were left",
        left.iter().filter(|n| *n % 2 == 0).count()
    );
    assert_eq!(left.len(), 1500, "every non-matching record must stay");
}

/// (b) Page 50 of a 5,000-record browse reads about one page of stored
/// records, not the 50 pages before it.
#[tokio::test(flavor = "current_thread")]
async fn browse_page_fifty_reads_about_one_page_of_stored_records() {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 5000, 5).await;
    let app = app(&state);

    let mut page = browse(&app, json!({"hitsPerPage": 100})).await;
    for _ in 2..50 {
        let cursor = page["cursor"].as_str().unwrap().to_string();
        page = browse(&app, json!({"cursor": cursor})).await;
    }
    let cursor = page["cursor"].as_str().unwrap().to_string();
    let before = flapjack::query::executor::stored_records_read_on_this_thread();
    let last = browse(&app, json!({"cursor": cursor})).await;
    let read = flapjack::query::executor::stored_records_read_on_this_thread() - before;

    assert_eq!(ids(&last).len(), 100);
    assert!(
        last.get("cursor").is_none(),
        "page 50 is the last and leaves out cursor: {last}"
    );
    assert!(
        read <= 200,
        "page 50 read {read} stored records; one page is 100"
    );
}

fn doc(id: &str, kind: &str) -> Document {
    Document::from_json(&json!({"objectID": id, "kind": kind})).unwrap()
}

/// (c) Between two pages, records are deleted from those already returned,
/// added before and between them and after the cursor, committed and force
/// merged. A cursor that resumed at an offset would skip or repeat; this
/// one returns every record that existed for the whole browse exactly once.
async fn keeps_its_place_across_writes(filters: Option<&str>, hits_per_page: usize) {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 600, 3).await;
    let app = app(&state);
    let matches = |n: usize| filters.is_none() || n.is_multiple_of(2);

    let mut first_body = json!({"hitsPerPage": hits_per_page});
    if let Some(filters) = filters {
        first_body["filters"] = json!(filters);
    }
    let first = browse(&app, first_body).await;
    let mut seen: HashMap<String, usize> = HashMap::new();
    for id in ids(&first) {
        *seen.entry(id).or_insert(0) += 1;
    }
    let returned: Vec<String> = ids(&first);
    let deleted: Vec<String> = returned[..returned.len() / 2].to_vec();
    state
        .manager
        .delete_documents_sync(INDEX, deleted.clone())
        .await
        .unwrap();
    let added = (0..30)
        .map(|n| doc(&format!("a{n:03}"), "even"))
        .chain(returned.iter().map(|id| doc(&format!("{id}x"), "even")))
        .chain((600..650).map(record))
        .collect();
    state
        .manager
        .add_documents_sync(INDEX, added)
        .await
        .unwrap();
    state.manager.compact_index_sync(INDEX).await.unwrap();

    let cursor = first["cursor"].as_str().unwrap().to_string();
    let (rest, _) = browse_all(&app, json!({"cursor": cursor})).await;
    for (id, n) in rest {
        *seen.entry(id).or_insert(0) += n;
    }
    let repeated: Vec<_> = seen.iter().filter(|(_, &n)| n > 1).collect();
    assert!(repeated.is_empty(), "repeated: {repeated:?}");
    let skipped: Vec<_> = (0..600)
        .filter(|&n| matches(n))
        .map(|n| format!("r{n:05}"))
        .filter(|id| !deleted.contains(id) && !seen.contains_key(id))
        .collect();
    assert!(skipped.is_empty(), "skipped: {skipped:?}");
}

/// Pages of 20 out of 600 matches: each page walks the objectID dictionary.
#[tokio::test]
async fn browse_keeps_its_place_across_writes_before_between_and_after_it() {
    keeps_its_place_across_writes(None, 20).await;
}

/// Pages of 100 out of 300 matches: the walk runs out of budget (300 / 8
/// steps) and each page takes the rest from the matches themselves.
#[tokio::test]
async fn filtered_browse_keeps_its_place_across_writes_before_between_and_after_it() {
    keeps_its_place_across_writes(Some("kind:even"), 100).await;
}

mod restriction_forms {
    use super::*;
    use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
    use axum::{body::Body, http::Request};
    use std::time::Duration;
    use tower::ServiceExt;

    fn documents() -> Vec<Document> {
        serde_json::from_str::<Vec<Value>>(r#"[
            {"objectID":"a","title":"needle","description":"other","era":"'90s","-price":10,"brand":"Adidas","price":1,"_tags":["sale","archive","a","b"],"_geoloc":{"lat":0,"lng":0}},
            {"objectID":"b","title":"other","description":"needle","era":"90s","brand":"Nike","price":1,"_tags":["sale","sale,archive","(a,b)","a\"b"],"_geoloc":{"lat":0,"lng":0}},
            {"objectID":"c","era":"90s'","brand":"Adidas","price":9,"_tags":["sale"],"_geoloc":{"lat":10,"lng":0}},
            {"objectID":"d","era":" 90s","brand":"Adidas","price":1,"_tags":["archive"],"_geoloc":{"lat":20,"lng":0}},
            {"objectID":"e","era":"90s ","brand":"Adidas","price":3,"_tags":["sale","'90s"," sale ","null","123","true"],"_geoloc":{"lat":0.001,"lng":0}}
        ]"#).unwrap().iter().map(|v|Document::from_json(v).unwrap()).collect()
    }

    fn cases() -> Vec<(Value, Vec<String>)> {
        serde_json::from_str(r#"[
            [{"facetFilters":["era:'90s"]},["a"]],
            [{"facetFilters":"era:'90s"},["a"]],
            [{"facetFilters":["era:90s'"]},["c"]],
            [{"facetFilters":"era:90s'"},["c"]],
            [{"facetFilters":["era:90s "]},["e"]],
            [{"facetFilters":"era:90s "},["e"]],
            [{"facetFilters":["era: 90s "]},[]],
            [{"facetFilters":"era: 90s "},[]],
            [{"facetFilters":["era:-'90s"]},["b","c","d","e"]],
            [{"facetFilters":["era:-\\-90s"]},["a","b","c","d","e"]],
            [{"facetFilters":["brand:'90s"]},[]],
            [{"facetFilters":"[\"era:'90s\"]"},["a"]],
            [{"tagFilters":"sale,archive"},["a"]],
            [{"tagFilters":"(a,b)"},["a"]],
            [{"tagFilters":"sale,(a,b)"},["a"]],
            [{"tagFilters":"[\"sale\"]"},["a","b","c","e"]],
            [{"tagFilters":"-sale"},["d"]],
            [{"tagFilters":["-sale"]},["d"]],
            [{"tagFilters":"\\-sale"},[]],
            [{"tagFilters":["\\-sale"]},[]],
            [{"numericFilters":["price:1 TO 3"]},["a","b","d","e"]],
            [{"filters":"brand:Nike OR price>=9","facetFilters":["brand:Adidas"]},["c"]],
            [{"filters":"(brand:Adidas OR brand:Nike) AND NOT (price>3)","facetFilters":[["brand:Adidas","brand:Nike"]],"tagFilters":["sale"]},["a","b","e"]],
            [{"filters":"((brand:Adidas AND (price<2 OR price>=9)) OR brand:Nike) AND NOT (_tags:archive)","numericFilters":["price>=0"]},["b","c"]],
            [{"numericFilters":[["price<2","price>=9"],"price<=3"]},["a","b","d"]],
            [{"filters":"era:\"'90s\""},["a"]],
            [{"facetFilters":["era: 90s"]},["d"]],
            [{"facetFilters":["brand:-Nike"],"tagFilters":["sale"]},["a","c","e"]],
            [{"tagFilters":["sale,archive"]},["b"]],
            [{"filters":"brand:Adidas"},["a","c","d","e"]],
            [{"filters":"price<3.5"},["a","b","d","e"]],
            [{"facetFilters":["brand:Adidas"]},["a","c","d","e"]],
            [{"filters":"price<=3","facetFilters":["brand:Adidas"]},["a","d","e"]],
            [{"numericFilters":["price<=3"]},["a","b","d","e"]],
            [{"filters":"brand:Adidas","numericFilters":["price<=3"]},["a","d","e"]],
            [{"tagFilters":["sale"]},["a","b","c","e"]],
            [{"tagFilters":["'90s"]},["e"]],
            [{"tagFilters":"null"},["e"]],
            [{"tagFilters":"123"},["e"]],
            [{"tagFilters":"true"},["e"]],
            [{"tagFilters":[" sale "]},["e"]],
            [{"numericFilters":["price<3.5"]},["a","b","d","e"]],
            [{"filters":"brand:Adidas","tagFilters":["sale"]},["a","c","e"]],
            [{"filters":"price>=0","facetFilters":["brand:Adidas"],"numericFilters":["price<=3"],"tagFilters":["sale"]},["a","e"]]
        ]"#).unwrap()
    }

    fn refused() -> Vec<(Value, String)> {
        let mut cases = vec![
            (json!({"unexpectedField":true}), "unexpectedField".into()),
            (
                json!({"facetFilters":["brand:Adidas",false]}),
                "facetFilters".into(),
            ),
            (
                json!({"numericFilters":["price<=3","bad"]}),
                "numericFilters".into(),
            ),
            (json!({"tagFilters":["sale",null]}), "tagFilters".into()),
        ];
        for atom in ["era:\"90s", "era:90s\"", "era:\"90s\""] {
            cases.push((json!({"facetFilters":[atom]}), "facetFilters".into()));
            cases.push((json!({"facetFilters":atom}), "facetFilters".into()));
        }
        cases.push((json!({"tagFilters":["a\"b"]}), "tagFilters".into()));
        for (atom, field) in [("a..b>1", "a..b"), ("price..amount>=0", "price..amount")] {
            cases.push((json!({"numericFilters":[atom]}), field.into()));
        }

        cases.push((
            json!({"numericFilters":vec!["price>=0";1001]}),
            "maximum".into(),
        ));
        cases.push((
            json!({"filters":format!("{}brand:Adidas", "NOT ".repeat(11))}),
            "nesting".into(),
        ));
        // Each serialization check has a distinct counterexample: a field
        // the legacy reader cannot name, and a combined string beyond its depth.
        cases.push((
            json!({"numericFilters":["-price>0"]}),
            "numericFilters".into(),
        ));
        cases.push((json!({"filters":format!("{}price>0{}", "(".repeat(64), ")".repeat(64)), "numericFilters":["price>=0"]}), "filters".into()));
        for (field, value) in [
            ("aroundLatLng", json!("0,0")),
            ("aroundRadius", json!(1000)),
            ("insideBoundingBox", json!([[1, -1, -1, 1]])),
            ("insidePolygon", json!([[-1, -1, -1, 1, 1, 1, 1, -1]])),
        ] {
            cases.push((json!({field:value}), field.into()));
        }
        cases
    }

    fn left(state: &Arc<AppState>) -> Vec<String> {
        ["a", "b", "c", "d", "e"]
            .into_iter()
            .filter(|id| state.manager.get_document(INDEX, id).unwrap().is_some())
            .map(str::to_string)
            .collect()
    }

    pub(super) async fn published(state: &Arc<AppState>, id: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let task = state.manager.get_task(id).unwrap();
                assert!(!matches!(task.status, TaskStatus::Failed(_)), "{task:?}");
                if task.status == TaskStatus::Succeeded
                    && state
                        .manager
                        .ha_log()
                        .is_none_or(|log| log.task_published(&task).unwrap())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("restriction fixture task must publish");
    }

    async fn seed(state: &Arc<AppState>) {
        let task = state
            .manager
            .add_documents_durable(INDEX, documents())
            .await
            .unwrap();
        published(state, &task.id).await;
    }

    #[derive(Clone, Copy)]
    enum Part {
        All,
        Matches(usize),
        Refusals(usize),
        Browse,
        Intervals,
        Worker,
        Precision(usize, usize),
    }

    async fn exercise(state: &Arc<AppState>, part: Part) {
        if let Part::Precision(kind, shard) = part {
            super::numeric_precision_tests::exercise(state, kind, Some(shard)).await;
            return;
        }
        if matches!(part, Part::Intervals) {
            interval_cases(state).await;
            return;
        }
        if matches!(part, Part::Worker) {
            queued_malformed_delete_is_refused_by_worker(state).await;
            return;
        }
        let app = app(state);
        let mut failures = Vec::new();
        seed(state).await;
        let (unfiltered, _) = browse_all(&app, json!({"hitsPerPage":1})).await;
        assert_eq!(unfiltered.len(), 5, "unrestricted browse remains unchanged");
        let mut requests = cases();
        requests.push((
            json!({"numericFilters":vec!["price>=0";1000]}),
            ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        ));
        for (_, (request, expected)) in requests.into_iter().enumerate().filter(|(i, _)| {
            matches!(part, Part::All) || matches!(part, Part::Matches(shard) if i % 3 == shard)
        }) {
            exercise_matching_request(state, &app, request, expected, &mut failures).await;
        }

        if matches!(part, Part::All | Part::Refusals(_)) {
            exercise_refusals(state, &app, &mut failures, part).await;
        }
        if matches!(part, Part::All | Part::Browse) {
            exercise_browse_options(state, &app, &mut failures).await;
        }
        assert!(
            failures.is_empty(),
            "restriction predicates were dropped:\n{}",
            failures.join("\n")
        );
    }

    async fn exercise_matching_request(
        state: &Arc<AppState>,
        app: &Router,
        request: Value,
        expected: Vec<String>,
        failures: &mut Vec<String>,
    ) {
        seed(state).await;
        // Cursor continuation must keep every original restriction, even
        // if a later body tries to replace it with a wider predicate.
        for encoded in [false, true] {
            let mut body = request.clone();
            body["hitsPerPage"] = json!(1);
            if encoded {
                body = json!({"params":url::form_urlencoded::Serializer::new(String::new()).extend_pairs(body.as_object().unwrap().iter().map(|(k,v)|(k,v.as_str().map(str::to_string).unwrap_or_else(||v.to_string())))).finish()});
            }
            let mut seen = HashMap::new();
            let mut page = browse(app, body).await;
            loop {
                for id in ids(&page) {
                    *seen.entry(id).or_insert(0usize) += 1;
                }
                let Some(cursor) = page["cursor"].as_str().map(str::to_string) else {
                    break;
                };
                page=browse(app,json!({"cursor":cursor,"filters":"price>=0","facetFilters":["brand:Nike"],"numericFilters":["price>=9"],"tagFilters":["archive"]})).await;
            }
            assert!(
                seen.values().all(|count| *count == 1),
                "no repeated IDs across pages"
            );
            let mut got: Vec<_> = seen.keys().cloned().collect();
            got.sort();
            if got != expected {
                failures.push(format!(
                    "browse encoded={encoded} {request}: expected {expected:?}, got {got:?}"
                ));
            }
        }
        let before = state.manager.get_oplog(INDEX).unwrap().current_seq();
        let response = send_json_request(
            app,
            Method::POST,
            "/1/indexes/exact/deleteByQuery",
            request.clone(),
        )
        .await;
        let status = response.status();
        let body = body_json(response).await;
        if status == StatusCode::OK {
            published(state, &body["taskID"].as_i64().unwrap().to_string()).await;
        }
        let expected_left: Vec<_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .filter(|id| !expected.iter().any(|wanted| wanted == id))
            .map(str::to_string)
            .collect();
        let got = left(state);
        if status != StatusCode::OK || got != expected_left {
            failures.push(format!("delete {request}: expected 200 and records {expected_left:?}, got {status} records {got:?}, message {}",body["message"]));
        }
        if state.manager.ha_log().is_some() && status == StatusCode::OK {
            let rows = state
                .manager
                .get_oplog(INDEX)
                .unwrap()
                .read_committed_since(before)
                .unwrap()
                .ops;
            let mut deleted: Vec<_> = rows
                .iter()
                .filter(|row| row.op_type == "delete")
                .map(|row| row.payload["objectID"].as_str().unwrap().to_string())
                .collect();
            deleted.sort();
            if deleted != expected {
                failures.push(format!(
                    "HA delete rows {request}: expected {expected:?}, got {deleted:?}"
                ));
            }
            let copy = TempDir::new().unwrap();
            let follower = TestStateBuilder::new(&copy).build_shared();
            configure(&follower);
            let history = state
                .manager
                .get_oplog(INDEX)
                .unwrap()
                .read_committed_since(0)
                .unwrap()
                .ops;
            follower
                .manager
                .replay_ha_entries(INDEX, &history)
                .await
                .unwrap();
            if left(&follower) != expected_left {
                failures.push(format!(
                    "unchanged log reader replay {request}: expected {expected_left:?}, got {:?}",
                    left(&follower)
                ));
            }
        }
    }

    async fn exercise_refusals(
        state: &Arc<AppState>,
        app: &Router,
        failures: &mut Vec<String>,
        part: Part,
    ) {
        for (_, (restriction, field)) in refused().into_iter().enumerate().filter(|(i, _)| {
            matches!(part, Part::All) || matches!(part, Part::Refusals(shard) if i % 3 == shard)
        }) {
            for combined in [false, true] {
                seed(state).await;
                let mut body = restriction.clone();
                if combined {
                    body["filters"] = json!(body
                        .get("filters")
                        .and_then(Value::as_str)
                        .map_or_else(|| "price>=0".to_string(), |s| format!("({s}) AND price>=0")));
                }
                for (route, encode) in [
                    ("browse", false),
                    ("browse", true),
                    ("deleteByQuery", false),
                ] {
                    check_refusal(state, app, &body, &field, (route, encode), failures).await;
                }
                if left(state) != ["a", "b", "c", "d", "e"] {
                    failures.push(format!("refused {body} deleted records: {:?}", left(state)));
                }
            }
        }
        if matches!(part, Part::Refusals(1 | 2)) {
            return;
        }
        exercise_unconfigured_preflight(state, app, failures).await;
        for body in [
            json!({}),
            json!({"facetFilters":[],"numericFilters":[],"tagFilters":[]}),
        ] {
            seed(state).await;
            let before_seq = state.manager.get_oplog(INDEX).unwrap().current_seq();
            let before_tasks = state.manager.tenant_tasks_snapshot_for_test(INDEX).len();
            let response = send_json_request(
                app,
                Method::POST,
                "/1/indexes/exact/deleteByQuery",
                body.clone(),
            )
            .await;
            if state.manager.get_oplog(INDEX).unwrap().current_seq() != before_seq
                || state.manager.tenant_tasks_snapshot_for_test(INDEX).len() != before_tasks
            {
                failures.push(format!(
                    "empty restriction {body} created a task or log row"
                ));
            }
            if response.status() != StatusCode::BAD_REQUEST
                || left(state) != ["a", "b", "c", "d", "e"]
            {
                failures.push(format!("empty restriction {body} must not delete"));
            }
        }
    }

    async fn check_refusal(
        state: &Arc<AppState>,
        app: &Router,
        body: &Value,
        field: &str,
        (route, encode): (&str, bool),
        failures: &mut Vec<String>,
    ) {
        let before_seq = state.manager.get_oplog(INDEX).unwrap().current_seq();
        let before_tasks = state.manager.tenant_tasks_snapshot_for_test(INDEX).len();
        let response = send_json_request(
            app,
            Method::POST,
            &format!("/1/indexes/exact/{route}"),
            if encode { encoded(body) } else { body.clone() },
        )
        .await;
        let status = response.status();
        let response = body_json(response).await;
        if let Some(task) = response["taskID"].as_i64() {
            published(state, &task.to_string()).await;
        }
        let message = response["message"].as_str().unwrap_or_default();
        assert_eq!(
            mutation_counts(state),
            (before_seq, before_tasks),
            "refused {route} {body} must create neither a task nor a log row"
        );
        assert_eq!(
            left(state),
            ["a", "b", "c", "d", "e"],
            "refused {route} {body} must preserve every record"
        );
        let accepted_ids = if route == "browse" && field == "unexpectedField" {
            Some(vec!["a", "b", "c", "d", "e"])
        } else if route == "browse" && encode && body["tagFilters"] == json!("[\"sale\"]") {
            Some(vec!["a", "b", "c", "e"])
        } else {
            None
        };
        if let Some(expected) = accepted_ids {
            if status != StatusCode::OK || ids(&response) != expected {
                failures.push(format!("{route} encoded={encode} {body}: expected 200 IDs {expected:?}, got {status} {response}"));
            }
        } else if status != StatusCode::BAD_REQUEST || !message.contains(field) {
            failures.push(format!(
                            "{route} encoded={encode} {body}: expected 400 naming {field}, got {status}: {message}"
                        ));
        }
    }

    async fn raw_body(app: &Router, route: &str, body: String) -> axum::response::Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/1/indexes/exact/{route}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn check_raw_refusal(
        state: &Arc<AppState>,
        app: &Router,
        route: &str,
        body: String,
        field: &str,
        failures: &mut Vec<String>,
    ) {
        let before = mutation_counts(state);
        let response = raw_body(app, route, body.clone()).await;
        let status = response.status();
        let response = body_json(response).await;
        assert_eq!(
            mutation_counts(state),
            before,
            "raw refusal created a task/log row: {body}"
        );
        assert_eq!(
            left(state),
            ["a", "b", "c", "d", "e"],
            "raw refusal deleted records: {body}"
        );
        if status != StatusCode::BAD_REQUEST
            || !response["message"]
                .as_str()
                .is_some_and(|message| message.contains(field))
        {
            failures.push(format!(
                "raw body refusal missed {field}: {route} {body}, got {status} {response}"
            ));
        }
    }

    async fn exercise_body_names(
        state: &Arc<AppState>,
        app: &Router,
        cursor: &str,
        failures: &mut Vec<String>,
    ) {
        for (field, first, second) in [
            ("filters", json!("price>3"), json!("price>=0")),
            (
                "params",
                json!("restrictSearchableAttributes=title"),
                json!(""),
            ),
            (
                "restrictSearchableAttributes",
                json!(["title"]),
                Value::Null,
            ),
            (
                "facetFilters",
                json!(["brand:Nike"]),
                json!(["brand:Adidas"]),
            ),
            ("numericFilters", json!(["price>3"]), json!(["price>=0"])),
            ("tagFilters", json!(["archive"]), json!(["sale"])),
            ("page", json!(1), json!(0)),
            ("query", json!("needle"), json!("")),
            ("hitsPerPage", json!(1), json!(2)),
            ("attributesToRetrieve", json!(["title"]), json!(["*"])),
            ("similarQuery", json!("needle"), Value::Null),
            ("aroundLatLng", json!("0,0"), Value::Null),
            ("aroundLatLngViaIP", json!(true), json!(false)),
            ("aroundRadius", json!(1000), Value::Null),
            ("insideBoundingBox", json!([[1, -1, -1, 1]]), Value::Null),
            (
                "insidePolygon",
                json!([[-1, -1, -1, 1, 1, 1, 1, -1]]),
                Value::Null,
            ),
            ("offset", json!(0), Value::Null),
            ("length", json!(1), Value::Null),
            ("cursor", json!(cursor), json!(cursor)),
        ] {
            for continuation in [false, true] {
                let suffix = if continuation {
                    format!(",\"cursor\":{}", json!(cursor))
                } else {
                    String::new()
                };
                let body = format!(
                    "{{\"query\":\"needle\",{field:?}:{first},{field:?}:{second}{suffix}}}"
                );
                check_raw_refusal(state, app, "browse", body, field, failures).await;
            }
            let body = format!("{{{field:?}:{first},{field:?}:{second}}}");
            check_raw_refusal(state, app, "deleteByQuery", body, field, failures).await;
        }
        for continuation in [false, true] {
            let suffix = if continuation {
                format!(",\"cursor\":{}", json!(cursor))
            } else {
                String::new()
            };
            let response=raw_body(app,"browse",format!("{{\"query\":\"needle\",\"unknown\":true,\"unknown\":null,\"Filters\":1,\"Filters\":2{suffix}}}")).await;
            let status = response.status();
            let response = body_json(response).await;
            let expected = if continuation {
                vec!["b"]
            } else {
                vec!["a", "b"]
            };
            assert_eq!(
                status,
                StatusCode::OK,
                "unknown repeated browse names stay ignored"
            );
            assert_eq!(
                ids(&response),
                expected,
                "unknown repeated browse names changed IDs"
            );
        }
    }

    async fn exercise_unconfigured_preflight(
        state: &Arc<AppState>,
        app: &Router,
        failures: &mut Vec<String>,
    ) {
        let settings = flapjack::index::settings::IndexSettings {
            attributes_for_faceting: vec!["era".into()],
            ..Default::default()
        };
        settings
            .save(state.manager.base_path.join(INDEX).join("settings.json"))
            .unwrap();
        state.manager.invalidate_settings_cache(INDEX);
        for (body, field) in [
            (json!({"filters":"author..name:Ann"}), "author..name"),
            (
                json!({"facetFilters":["brand:Adidas"],"numericFilters":["price..amount>=0"]}),
                "price..amount",
            ),
            (
                json!({"filters":"brand:Adidas AND price..amount>=0"}),
                "price..amount",
            ),
            (
                json!({"filters":format!("brand:Adidas AND {}price>=0","NOT ".repeat(10))}),
                "filters cannot be applied safely to this exact operation",
            ),
            (
                json!({"filters":format!("brand:Adidas AND {}(price>=0)","NOT ".repeat(10))}),
                "nesting",
            ),
            (
                json!({"facetFilters":["brand:Adidas"],"numericFilters":vec!["price>=0";1000]}),
                "maximum",
            ),
        ] {
            for route in ["browse", "deleteByQuery"] {
                check_raw_refusal(state, app, route, body.to_string(), field, failures).await;
            }
        }
        configure(state);
    }

    fn encoded(body: &Value) -> Value {
        json!({"params":url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(body.as_object().unwrap().iter().map(|(k,v)|
                (k,v.as_str().map(str::to_string).unwrap_or_else(||v.to_string())))).finish()})
    }

    fn mutation_counts(state: &Arc<AppState>) -> (u64, usize) {
        (
            state.manager.get_oplog(INDEX).unwrap().current_seq(),
            state.manager.tenant_tasks_snapshot_for_test(INDEX).len(),
        )
    }

    async fn exercise_browse_options(
        state: &Arc<AppState>,
        app: &Router,
        failures: &mut Vec<String>,
    ) {
        seed(state).await;
        let first = browse(app, json!({"hitsPerPage":1})).await;
        let cursor = first["cursor"].as_str().unwrap();
        let before = mutation_counts(state);
        for (field, value) in [
            ("restrictSearchableAttributes", json!(["title"])),
            ("similarQuery", json!("needle")),
            ("aroundLatLng", json!("0,0")),
            ("aroundLatLngViaIP", json!(true)),
            ("aroundRadius", json!(1000)),
            ("insideBoundingBox", json!([[1, -1, -1, 1]])),
            ("insidePolygon", json!([[-1, -1, -1, 1, 1, 1, 1, -1]])),
            ("offset", json!(0)),
            ("length", json!(1)),
            ("page", json!(1)),
        ] {
            for continuation in [false, true] {
                let mut body = json!({"query":"needle",field:value});
                if continuation {
                    body["cursor"] = json!(cursor);
                }
                for body in [body.clone(), encoded(&body)] {
                    let response = send_json_request(
                        app,
                        Method::POST,
                        "/1/indexes/exact/browse",
                        body.clone(),
                    )
                    .await;
                    let status = response.status();
                    let response = body_json(response).await;
                    if status != StatusCode::BAD_REQUEST
                        || !response["message"]
                            .as_str()
                            .is_some_and(|s| s.contains(field))
                    {
                        failures.push(format!("unsupported browse {body}: expected named 400 for {field}, got {status} {response}"));
                    }
                    assert_eq!(
                        mutation_counts(state),
                        before,
                        "browse refusal {body} mutated tasks/log"
                    );
                    assert_eq!(
                        left(state),
                        ["a", "b", "c", "d", "e"],
                        "browse refusal {body} changed records"
                    );
                }
            }
        }
        exercise_body_names(state, app, cursor, failures).await;
        exercise_browse_controls(app, cursor, failures).await;
        assert_eq!(
            mutation_counts(state),
            before,
            "all browse controls preserve task/log counts"
        );
        assert_eq!(
            left(state),
            ["a", "b", "c", "d", "e"],
            "all browse controls preserve records"
        );
    }

    async fn exercise_browse_controls(app: &Router, cursor: &str, failures: &mut Vec<String>) {
        let controls = [
            json!({"typoTolerance":false}),
            json!({"typoTolerance":true}),
            json!({"ignorePlurals":["en"]}),
            json!({"removeStopWords":["en"]}),
            json!({"queryLanguages":["en"]}),
            json!({"naturalLanguages":["en"]}),
            json!({"enableSynonyms":false}),
            json!({"queryType":"prefixNone"}),
            json!({"aroundPrecision":100}),
            json!({"minimumAroundRadius":1000}),
            json!({"page":0}),
            json!({"synonyms":false}),
            json!({"minWordSizefor1Typo":2}),
            json!({"allowTyposOnNumericTokens":false}),
            json!({"disableTypoToleranceOnAttributes":["title"]}),
            json!({"unexpectedField":{"ignored":true}}),
            json!({"ignorePlurals":{"ignored":"as on main"}}),
        ];
        for control in controls {
            let mut body = control;
            body["query"] = json!("needle");
            for body in [body.clone(), encoded(&body)] {
                let response =
                    send_json_request(app, Method::POST, "/1/indexes/exact/browse", body.clone())
                        .await;
                let status = response.status();
                let response = body_json(response).await;
                if status != StatusCode::OK || ids(&response) != ["a", "b"] {
                    failures.push(format!(
                        "accepted browse control {body}: expected [a,b], got {status} {response}"
                    ));
                }
            }
            let mut continuation = body;
            continuation["cursor"] = json!(cursor);
            for body in [continuation.clone(), encoded(&continuation)] {
                let response =
                    send_json_request(app, Method::POST, "/1/indexes/exact/browse", body.clone())
                        .await;
                let status = response.status();
                let response = body_json(response).await;
                if status != StatusCode::OK || ids(&response) != ["b"] {
                    failures.push(format!("accepted browse cursor control {body}: expected [b], got {status} {response}"));
                }
            }
        }
        for continuation in [false, true] {
            let mut body = json!({"query":"needle","aroundLatLngViaIP":false});
            if continuation {
                body["cursor"] = json!(cursor);
            }
            let response =
                send_json_request(app, Method::POST, "/1/indexes/exact/browse", body).await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "inactive body IP control remains accepted"
            );
            assert_eq!(
                ids(&body_json(response).await),
                if continuation {
                    vec!["b"]
                } else {
                    vec!["a", "b"]
                }
            );
            for (params, field) in [
                ("restrictSearchableAttributes=title", "restrictSearchableAttributes"),
                ("restrictSearchableAttributes=title,description", "restrictSearchableAttributes"),
                ("restrictSearchableAttributes=", "restrictSearchableAttributes"),
                ("restrictSearchableAttributes=null", "restrictSearchableAttributes"),
                ("restrictSearchableAttributes=%5B%22title%22%5D&restrictSearchableAttributes=title", "restrictSearchableAttributes"),
                ("similarQuery=null", "similarQuery"),
                ("aroundLatLng=", "aroundLatLng"),
                ("aroundLatLngViaIP=false", "aroundLatLngViaIP"),
                ("aroundLatLngViaIP=true&aroundLatLngViaIP=false", "aroundLatLngViaIP"),
                ("aroundRadius=unreadable", "aroundRadius"),
                ("insideBoundingBox=null", "insideBoundingBox"),
                ("insidePolygon=", "insidePolygon"),
                ("offset=unreadable", "offset"),
                ("length=null", "length"),
                ("page=1&page=0", "page"),
                ("page=unreadable", "page"),
            ] {
                let mut body = json!({"params":format!("query=needle&{params}")});
                if continuation { body["cursor"] = json!(cursor); }
                let response = send_json_request(app, Method::POST, "/1/indexes/exact/browse", body.clone()).await;
                let status = response.status();
                let response = body_json(response).await;
                if status != StatusCode::BAD_REQUEST || !response["message"].as_str().is_some_and(|s|s.contains(field)) {
                    failures.push(format!("raw browse name {body}: expected named 400 for {field}, got {status} {response}"));
                }
            }
        }
    }

    fn configure(state: &Arc<AppState>) {
        state.manager.create_tenant(INDEX).unwrap();
        let settings = flapjack::index::settings::IndexSettings {
            attributes_for_faceting: vec!["brand".into(), "era".into()],
            ..Default::default()
        };
        settings
            .save(state.manager.base_path.join(INDEX).join("settings.json"))
            .unwrap();
        state.manager.invalidate_settings_cache(INDEX);
    }

    #[tokio::test]
    async fn browse_and_delete_preserve_each_restriction_without_ha() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        configure(&state);
        exercise(&state, Part::All).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_and_delete_preserve_each_restriction_with_ha_log() {
        exercise_ha(Part::Matches(0)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_and_delete_restrictions_ha_matches_second() {
        exercise_ha(Part::Matches(1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_and_delete_restrictions_ha_matches_third() {
        exercise_ha(Part::Matches(2)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_and_delete_restrictions_ha_refusals_first() {
        exercise_ha(Part::Refusals(0)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_and_delete_restrictions_ha_refusals_second() {
        exercise_ha(Part::Refusals(1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_and_delete_restrictions_ha_refusals_third() {
        exercise_ha(Part::Refusals(2)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn browse_restrictions_ha_options() {
        exercise_ha(Part::Browse).await;
    }

    #[tokio::test]
    async fn numeric_intervals_and_scalar_literals_keep_exact_ids() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        configure(&state);
        interval_cases(&state).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn numeric_intervals_and_scalar_literals_keep_exact_ids_in_ha_groups() {
        exercise_ha(Part::Intervals).await;
    }

    fn interval_documents() -> Vec<Document> {
        [
            json!({"objectID":"a","price":[0,10],"tenant":" -staff","_tags":[" sale "]}),
            json!({"objectID":"b","price":3,"tenant":"customer","_tags":["sale"]}),
            json!({"objectID":"c","price":3.5,"tenant":"staff","_tags":["archive"]}),
            json!({"objectID":"d","price":[-2.5,1.25],"tenant":"staff","_tags":[" sale "]}),
            json!({"objectID":"e","price":[3,9.5],"tenant":"customer","_tags":["sale"]}),
            json!({"objectID":"f","price":9,"tenant":"staff","_tags":["archive"]}),
        ]
        .iter()
        .map(|row| Document::from_json(row).unwrap())
        .collect()
    }

    fn interval_left(state: &Arc<AppState>) -> Vec<String> {
        ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .filter(|id| state.manager.get_document(INDEX, id).unwrap().is_some())
            .map(str::to_string)
            .collect()
    }

    async fn seed_intervals(state: &Arc<AppState>) {
        let task = state
            .manager
            .add_documents_durable(INDEX, interval_documents())
            .await
            .unwrap();
        published(state, &task.id).await;
    }

    async fn interval_cases(state: &Arc<AppState>) {
        let settings = flapjack::index::settings::IndexSettings {
            attributes_for_faceting: vec!["tenant".into()],
            ..Default::default()
        };
        settings
            .save(state.manager.base_path.join(INDEX).join("settings.json"))
            .unwrap();
        state.manager.invalidate_settings_cache(INDEX);
        let app = app(state);
        let mut failures = Vec::new();
        for (request, expected) in [
            (
                json!({"numericFilters":"price:1 TO 5"}),
                vec!["b", "c", "d", "e"],
            ),
            (json!({"numericFilters":["price:3 TO 3"]}), vec!["b", "e"]),
            (json!({"numericFilters":["price:5 TO 1"]}), vec![]),
            (
                json!({"numericFilters":[" price : -2.5 TO 1 "]}),
                vec!["a", "d"],
            ),
            (
                json!({"numericFilters":["price:-2 TO 1.5"]}),
                vec!["a", "d"],
            ),
            (json!({"numericFilters":["price:0 TO 0"]}), vec!["a"]),
            (json!({"filters":"price:-2.5 TO 1"}), vec!["a", "d"]),
            (
                json!({"numericFilters":["price:1.5 TO 5"]}),
                vec!["b", "c", "e"],
            ),
            (
                json!({"numericFilters":["price:-2.5 TO 1.25"]}),
                vec!["a", "d"],
            ),
            (
                json!({"numericFilters":[["price:1 TO 5","price<-3"]]}),
                vec!["b", "c", "d", "e"],
            ),
            (
                json!({"numericFilters":"[\"price:1 TO 5\"]"}),
                vec!["b", "c", "d", "e"],
            ),
            (
                json!({"numericFilters":"(price:1 TO 5)"}),
                vec!["b", "c", "d", "e"],
            ),
            (json!({"facetFilters":"tenant: -staff"}), vec!["a"]),
            (json!({"tagFilters":" sale "}), vec!["a", "d"]),
        ] {
            seed_intervals(state).await;
            for body in [request.clone(), encoded(&request)] {
                let is_encoded = body_is_encoded(&body);
                let response =
                    send_json_request(&app, Method::POST, "/1/indexes/exact/query", body).await;
                let status = response.status();
                let response = body_json(response).await;
                assert_eq!(status, StatusCode::OK, "{request}: {response}");
                let mut got = ids(&response);
                got.sort();
                if got != expected {
                    failures.push(format!(
                        "search {request}: expected {expected:?}, got {got:?}"
                    ));
                }
                let mut paged = request.clone();
                paged["hitsPerPage"] = json!(1);
                let body = if is_encoded { encoded(&paged) } else { paged };
                let (seen, _) = browse_all(&app, body).await;
                assert!(
                    seen.values().all(|count| *count == 1),
                    "repeated browse IDs: {seen:?}"
                );
                let mut got: Vec<_> = seen.into_keys().collect();
                got.sort();
                if got != expected {
                    failures.push(format!(
                        "browse {request}: expected {expected:?}, got {got:?}"
                    ));
                }
            }
            let before = state.manager.get_oplog(INDEX).unwrap().current_seq();
            let response = send_json_request(
                &app,
                Method::POST,
                "/1/indexes/exact/deleteByQuery",
                request.clone(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response).await;
            published(state, &body["taskID"].as_i64().unwrap().to_string()).await;
            let remaining: Vec<_> = ["a", "b", "c", "d", "e", "f"]
                .into_iter()
                .filter(|id| !expected.contains(id))
                .map(str::to_string)
                .collect();
            if interval_left(state) != remaining {
                failures.push(format!(
                    "delete {request}: expected remaining {remaining:?}, got {:?}",
                    interval_left(state)
                ));
            }
            if state.manager.ha_log().is_some() {
                let log = state.manager.get_oplog(INDEX).unwrap();
                let mut removed: Vec<_> = log
                    .read_committed_since(before)
                    .unwrap()
                    .ops
                    .into_iter()
                    .filter(|op| op.op_type == "delete")
                    .map(|op| op.payload["objectID"].as_str().unwrap().to_string())
                    .collect();
                removed.sort();
                if removed != expected {
                    failures.push(format!(
                        "group delete {request}: expected {expected:?}, got {removed:?}"
                    ));
                }
                let tmp = TempDir::new().unwrap();
                let follower = TestStateBuilder::new(&tmp).build_shared();
                configure(&follower);
                follower
                    .manager
                    .replay_ha_entries(INDEX, &log.read_committed_since(0).unwrap().ops)
                    .await
                    .unwrap();
                assert_eq!(
                    interval_left(&follower),
                    interval_left(state),
                    "group replay changed IDs"
                );
            }
        }
        interval_rule_and_keys(state, &app, &mut failures).await;
        assert!(
            failures.is_empty(),
            "interval or scalar atom changed IDs:\n{}",
            failures.join("\n")
        );
    }

    fn body_is_encoded(body: &Value) -> bool {
        body.get("params").is_some()
    }

    async fn interval_rule_and_keys(
        state: &Arc<AppState>,
        app: &Router,
        failures: &mut Vec<String>,
    ) {
        seed_intervals(state).await;
        std::fs::write(state.manager.base_path.join(INDEX).join("rules.json"),json!([{"objectID":"interval","conditions":[{"context":"interval"}],"consequence":{"params":{"numericFilters":["price:1 TO 5"]}}}]).to_string()).unwrap();
        state.manager.invalidate_rules_cache(INDEX);
        for secured in [None, Some(false), Some(true)] {
            let body = if secured.is_none() {
                json!({"ruleContexts":["interval"]})
            } else {
                json!({"numericFilters":["price>=-100"]})
            };
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/1/indexes/exact/query")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let params = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("numericFilters", &json!(["price:1 TO 5"]).to_string())
                .finish();
            if secured == Some(true) {
                request
                    .extensions_mut()
                    .insert(crate::auth::SecuredKeyRestrictions::from_params(&params).unwrap());
            }
            if secured == Some(false) {
                request.extensions_mut().insert(serde_json::from_value::<crate::auth::ApiKey>(json!({"hash":"fixture","salt":"fixture","createdAt":0,"acl":["search"],"queryParameters":params})).unwrap());
            }
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut got = ids(&body_json(response).await);
            got.sort();
            if got != ["b", "c", "d", "e"] {
                failures.push(format!(
                    "rule/key secured={secured:?}: expected [b,c,d,e], got {got:?}"
                ));
            }
        }
    }

    #[tokio::test]
    async fn valid_unconfigured_facets_browse_and_delete_nothing() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        configure(&state);
        let app = app(&state);
        let request = json!({"filters":"brand:Adidas AND price>=0"});
        for configured in [false, true] {
            let settings = flapjack::index::settings::IndexSettings {
                attributes_for_faceting: if configured {
                    vec!["era".into(), "brand".into()]
                } else {
                    vec!["era".into()]
                },
                ..Default::default()
            };
            settings
                .save(state.manager.base_path.join(INDEX).join("settings.json"))
                .unwrap();
            state.manager.invalidate_settings_cache(INDEX);
            seed(&state).await;
            let response = browse(&app, request.clone()).await;
            assert_eq!(
                ids(&response),
                if configured {
                    vec!["a", "c", "d", "e"]
                } else {
                    vec![]
                },
                "unconfigured browse must match nothing: {response}"
            );
            let response = send_json_request(
                &app,
                Method::POST,
                "/1/indexes/exact/deleteByQuery",
                request.clone(),
            )
            .await;
            let status = response.status();
            let response = body_json(response).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            published(&state, &response["taskID"].as_i64().unwrap().to_string()).await;
            assert_eq!(
                left(&state),
                if configured {
                    vec!["b"]
                } else {
                    vec!["a", "b", "c", "d", "e"]
                },
                "unconfigured delete changed records: {response}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn queued_malformed_delete_keeps_worker_validation() {
        exercise_ha(Part::Worker).await;
    }

    async fn queued_malformed_delete_is_refused_by_worker(state: &Arc<AppState>) {
        let settings = flapjack::index::settings::IndexSettings {
            attributes_for_faceting: vec!["era".into()],
            ..Default::default()
        };
        settings
            .save(state.manager.base_path.join(INDEX).join("settings.json"))
            .unwrap();
        state.manager.invalidate_settings_cache(INDEX);
        seed(state).await;
        let before = state.manager.get_oplog(INDEX).unwrap().current_seq();
        // Bypass HTTP preflight to protect the queued action's own compiler.
        let task = state
            .manager
            .admit_ha_document_actions(
                INDEX,
                vec![flapjack::index::write_queue::WriteAction::DeleteByQuery {
                    filter: "brand:Adidas AND price..amount>=0".into(),
                    max_matches: 1000,
                }],
            )
            .await
            .unwrap();
        let admitted_tasks = state.manager.tenant_tasks_snapshot_for_test(INDEX).len();
        let message = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match state.manager.get_task(&task.id).unwrap().status {
                    TaskStatus::Failed(message) => break message,
                    TaskStatus::Succeeded => {
                        panic!("queued malformed delete was accepted by worker")
                    }
                    _ => tokio::time::sleep(Duration::from_millis(2)).await,
                }
            }
        })
        .await
        .expect("queued malformed delete must settle");
        assert!(
            message.contains("price..amount"),
            "worker lost field refusal: {message}"
        );
        assert_eq!(
            state.manager.get_oplog(INDEX).unwrap().current_seq(),
            before,
            "worker refusal appended a log row"
        );
        assert_eq!(
            state.manager.tenant_tasks_snapshot_for_test(INDEX).len(),
            admitted_tasks,
            "worker refusal created another task"
        );
        assert_eq!(
            left(state),
            ["a", "b", "c", "d", "e"],
            "worker refusal changed records"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn signed_numeric_precision_ha_oracle_0() {
        exercise_ha(Part::Precision(0, 0)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn signed_numeric_precision_ha_oracle_1() {
        exercise_ha(Part::Precision(0, 1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn signed_numeric_precision_ha_oracle_2() {
        exercise_ha(Part::Precision(0, 2)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn signed_numeric_precision_ha_oracle_3() {
        exercise_ha(Part::Precision(0, 3)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn nonnegative_integer_numeric_precision_ha_oracle_0() {
        exercise_ha(Part::Precision(1, 0)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn nonnegative_integer_numeric_precision_ha_oracle_1() {
        exercise_ha(Part::Precision(1, 1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn nonnegative_integer_numeric_precision_ha_oracle_2() {
        exercise_ha(Part::Precision(1, 2)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn nonnegative_integer_numeric_precision_ha_oracle_3() {
        exercise_ha(Part::Precision(1, 3)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn decimal_numeric_precision_ha_oracle_0() {
        exercise_ha(Part::Precision(2, 0)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn decimal_numeric_precision_ha_oracle_1() {
        exercise_ha(Part::Precision(2, 1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn decimal_numeric_precision_ha_oracle_2() {
        exercise_ha(Part::Precision(2, 2)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn decimal_numeric_precision_ha_oracle_3() {
        exercise_ha(Part::Precision(2, 3)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn mixed_numeric_precision_ha_oracle_0() {
        exercise_ha(Part::Precision(3, 0)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn mixed_numeric_precision_ha_oracle_1() {
        exercise_ha(Part::Precision(3, 1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn mixed_numeric_precision_ha_oracle_2() {
        exercise_ha(Part::Precision(3, 2)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn mixed_numeric_precision_ha_oracle_3() {
        exercise_ha(Part::Precision(3, 3)).await;
    }

    async fn exercise_ha(part: Part) {
        tokio::task::spawn_blocking(move || {
            let _env = ENV_MUTEX.lock().unwrap();
            tokio::runtime::Handle::current().block_on(async {
                let server = crate::ha_log::snapshot_capture_tests::store().await;
                let _guards = [
                    EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
                    EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1"),
                    EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete"),
                    EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
                    EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri()),
                    EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
                    EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
                    EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
                    EnvVarRestoreGuard::set(
                        "FLAPJACK_HA_INDEX_IDENTITIES",
                        r#"{"exact":"restriction-log"}"#,
                    ),
                ];
                let tmp = TempDir::new().unwrap();
                let state = TestStateBuilder::new(&tmp).build_shared();
                configure(&state);
                let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
                    .unwrap()
                    .unwrap();
                config.prepare_registrations(tmp.path()).unwrap();
                state.manager.enable_ha_log(config).await.unwrap();
                assert!(state.manager.ha_log().unwrap().config.pipeline_enabled());
                assert!(state
                    .manager
                    .ha_log()
                    .unwrap()
                    .promote(&state.manager, INDEX, 1)
                    .await
                    .unwrap());
                exercise(&state, part).await;
                let puts = server
                    .received_requests()
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|r| r.method.as_str() == "PUT" && r.url.path().contains("/log/"))
                    .count();
                assert!(puts > 0, "must exercise the persisted HA log");
                state.manager.graceful_shutdown().await;
            });
        })
        .await
        .unwrap();
    }
}

#[path = "numeric_precision_tests.rs"]
mod numeric_precision_tests;

#[tokio::test]
async fn numeric_browse_cursor_keeps_the_legacy_comparison_text() {
    use base64::Engine;
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 3, 1).await;
    let app = app(&state);
    let first = browse(&app, json!({"filters":"n>=0","hitsPerPage":1})).await;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(first["cursor"].as_str().unwrap())
        .unwrap();
    let context: Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(context["filters"], "n>=0");
    // 1.0.41 compiles this integer comparison to _json_filter.n:[0 TO *].
    let index = state.manager.get_or_load(INDEX).unwrap();
    let parser = tantivy::query::QueryParser::for_index(index.inner(), Vec::new());
    let legacy = parser.parse_query("_json_filter.n:[0 TO *]").unwrap();
    let count = index
        .reader()
        .searcher()
        .search(legacy.as_ref(), &tantivy::collector::Count)
        .unwrap();
    let (seen, _) = browse_all(&app, json!({"filters":"n>=0","hitsPerPage":1})).await;
    let mut actual: Vec<_> = seen.into_keys().collect();
    actual.sort();
    assert_eq!(actual, ["r00000", "r00001", "r00002"]);
    assert_eq!(count, actual.len());
}
