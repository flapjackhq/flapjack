use super::*;
use std::sync::atomic::Ordering;

pub(super) async fn published(n: &Node, number: i64) {
    let id = number.to_string();
    n.state.manager.wait_for_write_durable(&id).await.unwrap();
    assert!(n
        .state
        .manager
        .ha_log()
        .unwrap()
        .task_published(&n.state.manager.get_task(&id).unwrap())
        .unwrap());
}
async fn send(n: &Node, method: Method, path: &str, id: &str, body: Value) -> (StatusCode, Value) {
    let answer = raw_method(n, method, path, Some(id), body).await;
    if answer.0.is_success() {
        published(n, answer.1["taskID"].as_i64().unwrap()).await;
    }
    answer
}
pub(super) async fn eviction(n: &Node) {
    let first = patch(n, "evicted").await;
    assert_eq!(first.0, StatusCode::OK);
    let before = count(n);
    for start in (0..1024).step_by(32) {
        let mut group = tokio::task::JoinSet::new();
        for i in start..start + 32 {
            let n = n.clone();
            let body = json!({"requests":[{"action":"addObject",
                "body":{"objectID":format!("later-{i}"),"n":i}}]});
            group.spawn(async move { call(&n, BATCH, None, body).await });
        }
        while let Some(answer) = group.join_next().await {
            assert_eq!(answer.unwrap().0, StatusCode::OK);
        }
    }
    assert!(n
        .state
        .manager
        .get_task(&first.1["taskID"].to_string())
        .is_err());
    assert_eq!(
        raw_call(n, PATCH, Some("evicted"), increment()).await,
        first,
        "durable reply must survive task eviction"
    );
    assert_eq!(count(n), before);
}
pub(super) fn indexed(n: &Node) -> u64 {
    n.state
        .usage_counters
        .get("docs")
        .map_or(0, |c| c.documents_indexed_total.load(Ordering::Relaxed))
}
pub(super) async fn put(n: &Node) -> (StatusCode, Value) {
    send(
        n,
        Method::PUT,
        "/1/indexes/docs/counter",
        "before-log",
        json!({"count":12}),
    )
    .await
}
fn normalized(mut body: Value) -> Value {
    let fields = body.as_object_mut().unwrap();
    assert!(fields["taskID"].as_i64().is_some());
    fields.insert("taskID".into(), json!(0));
    for (key, value) in fields.iter_mut() {
        if key.ends_with("At") {
            chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap();
            *value = json!("<timestamp>");
        }
    }
    body
}
async fn seed(n: &Node) {
    assert_eq!(
        call(
            n,
            BATCH,
            None,
            json!({"requests":[
        {"action":"addObject","body":{"objectID":"counter","count":0}},
        {"action":"addObject","body":{"objectID":"shape","count":0}}]})
        )
        .await
        .0,
        StatusCode::OK
    );
}
pub(super) async fn answers(n: &Node) {
    let cases = json!([
        {"method":"POST","path":BATCH,"body":{"requests":[{"action":"addObject","body":{"objectID":"shape","count":1}}]}},
        {"method":"POST","path":"/1/indexes/docs","body":{"title":"automatic"}},
        {"method":"PUT","path":"/1/indexes/docs/shape","body":{"count":1}},
        {"method":"POST","path":PATCH,"body":increment()},
        {"method":"DELETE","path":"/1/indexes/docs/shape","body":{}},
        {"method":"POST","path":"/1/indexes/docs/deleteByQuery","body":{"filters":"count = 0"}}
    ]);
    for (i, case) in cases.as_array().unwrap().iter().enumerate() {
        let method = Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap();
        let path = case["path"].as_str().unwrap();
        let body = case["body"].clone();
        seed(n).await;
        let reference = {
            let _off = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "0");
            send(n, method.clone(), path, "reference", body.clone()).await
        };
        seed(n).await;
        let id = format!("answer-{i}");
        let captured = send(n, method.clone(), path, &id, body.clone()).await;
        assert!(reference.0.is_success(), "{method} {path}: {reference:?}");
        assert_eq!(captured.0, reference.0, "{method} {path}");
        assert_eq!(
            normalized(captured.1.clone()),
            normalized(reference.1),
            "{method} {path}"
        );
        assert_eq!(send(n, method, path, &id, body).await, captured);
    }
}
pub(super) async fn bulk(n: &Node) {
    let before = n.state.manager.tenant_durable_doc_count("docs").unwrap();
    for generated in [false, true] {
        let requests: Vec<_> = (0..10_000)
            .map(|i| {
                let body = if generated {
                    json!({"n":i})
                } else {
                    json!({"objectID":format!("{i:036}"),"n":i})
                };
                json!({"action":"addObject","body":body})
            })
            .collect();
        let body = json!({"requests":requests});
        let id = if generated {
            "generated-bulk"
        } else {
            "explicit-bulk"
        };
        let first = call(n, BATCH, Some(id), body.clone()).await;
        assert_eq!(
            first.0,
            StatusCode::OK,
            "accepted bulk size must fit its receipt"
        );
        assert_eq!(first.1["objectIDs"].as_array().unwrap().len(), 10_000);
        assert_eq!(call(n, BATCH, Some(id), body).await, first);
        let log = n.state.manager.get_existing_oplog("docs").unwrap().unwrap();
        let ledger = flapjack::index::ha_log::task_numbers::retry_results::Ledger::load(
            &log,
            &n.state.manager.base_path.join("docs"),
            log.committed_seq().unwrap().unwrap(),
        )
        .unwrap();
        let record = ledger
            .entries
            .values()
            .find(|(_, r)| r.number == first.1["taskID"].as_i64().unwrap())
            .unwrap();
        assert_eq!(record.1.ids.len(), if generated { 10_000 } else { 0 });
    }
    assert_eq!(
        n.state.manager.tenant_durable_doc_count("docs").unwrap(),
        before + 20_000
    );
}
