//! Seeded native-writer model shared only by replacement caller tests.
use super::*;
use crate::index::partial_update::{PartialPatch, RecordPatches};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

fn logical_json(doc: Document) -> Value {
    assert!(
        !doc.fields.contains_key("_id"),
        "model fixture uses no ordinary _id attribute"
    );
    let id = doc.id.clone();
    let mut body = doc.to_json();
    body.as_object_mut().unwrap().remove("_id");
    body.as_object_mut()
        .unwrap()
        .insert("objectID".into(), json!(id));
    body
}

#[derive(Clone, Debug)]
enum Command {
    Save(String, Value),
    Patch(String, i64),
    Delete(String),
}

#[derive(Debug)]
pub struct ModelDelta {
    pub seed: u64,
    pub trace: Vec<(u64, String)>,
    effects: Vec<(String, Option<Value>)>,
    tasks: Vec<TaskInfo>,
}

impl ModelDelta {
    pub fn overlay(&self, mut staged: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
        for (id, body) in &self.effects {
            match body {
                Some(body) => {
                    staged.insert(id.clone(), body.clone());
                }
                None => {
                    staged.remove(id);
                }
            }
        }
        staged
    }
    pub fn assert_generation(
        &self,
        manager: &IndexManager,
        target: &str,
        expected: &BTreeMap<String, Value>,
    ) {
        let mut all: std::collections::BTreeSet<_> = expected.keys().cloned().collect();
        all.extend(self.effects.iter().map(|(id, _)| id.clone()));
        for id in all {
            let actual = manager.get_document(target, &id).unwrap().map(logical_json);
            assert_eq!(
                actual,
                expected.get(&id).cloned(),
                "seed={} trace={:?} id={id}",
                self.seed,
                self.trace
            );
        }
        assert_eq!(
            manager.tenant_durable_doc_count(target).unwrap(),
            expected.len() as u64,
            "seed={} trace={:?}",
            self.seed,
            self.trace
        );
    }
    pub fn assert_tasks(&self, path: &Path) {
        for task in &self.tasks {
            assert!(
                matches!(
                    crate::index::version_store::VersionStore::read_client_task(
                        path,
                        task.numeric_id
                    ),
                    crate::index::version_store::ClientTaskRead::Published(_)
                ),
                "seed={} task={} trace={:?}",
                self.seed,
                task.id,
                self.trace
            );
        }
    }
}

async fn issue(manager: &IndexManager, target: &str, command: &Command) -> TaskInfo {
    let task = match command {
        Command::Save(_, body) => manager
            .add_documents_durable(target, vec![Document::from_json(body).unwrap()])
            .await
            .unwrap(),
        Command::Delete(id) => manager
            .delete_documents_durable(target, vec![id.clone()])
            .await
            .unwrap(),
        Command::Patch(id, value) => manager
            .apply_document_changes_wait(
                target,
                vec![],
                vec![],
                vec![RecordPatches::new(
                    id,
                    vec![PartialPatch {
                        body: json!({"patched":value}).as_object().unwrap().clone(),
                        create_if_not_exists: true,
                        position: None,
                    }],
                )],
            )
            .await
            .unwrap(),
    };
    manager.wait_for_write_durable(&task.id).await.unwrap();
    assert_eq!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Succeeded
    );
    task
}

pub async fn exercise(
    manager: Arc<IndexManager>,
    target: &str,
    ids: &[&str],
    seed: u64,
) -> ModelDelta {
    let mut live = BTreeMap::new();
    for id in ids {
        if let Some(doc) = manager.get_document(target, id).unwrap() {
            live.insert((*id).to_owned(), logical_json(doc));
        }
    }
    let baseline = manager.get_oplog(target).unwrap().current_seq();
    let acknowledged = Arc::new(Mutex::new(Vec::new()));
    let mut workers = Vec::new();
    for lane in 0..4u64 {
        let (manager, target, ids, acknowledged) = (
            manager.clone(),
            target.to_string(),
            ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            acknowledged.clone(),
        );
        workers.push(tokio::spawn(async move {
            let mut random = seed ^ lane.wrapping_mul(0x9e3779b97f4a7c15);
            for _ in 0..16 {
                random = random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let id = ids[((random >> 20) as usize) % ids.len()].clone();
                let value = ((random >> 32) % 1000) as i64;
                let command = match random % 3 {
                    0 => Command::Save(
                        id.clone(),
                        json!({"objectID":id,"counter":value,"source":"model-save"}),
                    ),
                    1 => Command::Patch(id, value),
                    _ => Command::Delete(id),
                };
                let task = issue(&manager, &target, &command).await;
                acknowledged.lock().unwrap().push((task, command));
                tokio::task::yield_now().await;
            }
        }));
    }
    for worker in workers {
        worker.await.unwrap();
    }
    let command = Command::Save(
        ids[0].into(),
        json!({"objectID":ids[0],"counter":12345,"source":"model-final"}),
    );
    let task = issue(&manager, target, &command).await;
    acknowledged.lock().unwrap().push((task, command));
    let acknowledgements = acknowledged.lock().unwrap().clone();
    let mut pending: HashMap<_, _> = acknowledgements
        .iter()
        .map(|(task, command)| (task.id.clone(), command.clone()))
        .collect();
    let mut trace = Vec::new();
    let mut effects = Vec::new();
    for entry in manager
        .get_oplog(target)
        .unwrap()
        .read_since(baseline)
        .unwrap()
    {
        let task = entry
            .payload
            .get("_flapjack_task_id")
            .and_then(Value::as_str)
            .unwrap();
        let command = pending
            .remove(task)
            .unwrap_or_else(|| panic!("seed={seed} missing task {task}, trace={trace:?}"));
        let id = match command {
            Command::Save(id, body) => {
                live.insert(id.clone(), body);
                id
            }
            Command::Patch(id, value) => {
                let body = live
                    .entry(id.clone())
                    .or_insert_with(|| json!({"objectID":id}));
                body.as_object_mut()
                    .unwrap()
                    .insert("patched".into(), json!(value));
                id
            }
            Command::Delete(id) => {
                live.remove(&id);
                id
            }
        };
        effects.push((id.clone(), live.get(&id).cloned()));
        trace.push((entry.seq, task.to_string()));
    }
    assert!(
        pending.is_empty(),
        "seed={seed} unrecorded acknowledgements={pending:?} trace={trace:?}"
    );
    ModelDelta {
        seed,
        trace,
        effects,
        tasks: acknowledgements.into_iter().map(|(task, _)| task).collect(),
    }
}

pub fn staged(values: impl IntoIterator<Item = Value>) -> BTreeMap<String, Value> {
    values
        .into_iter()
        .map(|value| (value["objectID"].as_str().unwrap().to_string(), value))
        .collect()
}

/// Real segment rotation/retention, with a small deterministic native delta.
pub fn trim_current_tail(manager: &IndexManager, target: &str) {
    let oplog = manager.get_oplog(target).unwrap();
    let through = oplog.current_seq();
    oplog.rotate_segment_for_test().unwrap();
    oplog.truncate_before(through + 1).unwrap();
    assert!(oplog.read_since(0).unwrap().is_empty());
}

/// Isolate a replacement cut in its own real native segment for retention tests.
pub fn rotate_current_tail(manager: &IndexManager, target: &str) {
    manager
        .get_oplog(target)
        .unwrap()
        .rotate_segment_for_test()
        .unwrap();
}

/// Hold the existing commit seam while an HTTP caller reaches a replacement drain.
#[cfg(feature = "fault-injection")]
pub fn before_http_commit(target: &str, hook: Arc<dyn Fn(&str) + Send + Sync>) -> impl Drop + Send {
    crate::index::write_queue::set_before_tantivy_commit_hook_for_test(target, hook)
}

/// The drain has closed admission to this queue but its admitted worker is live.
pub fn http_queue_is_draining(manager: &IndexManager, target: &str) -> bool {
    !manager.write_queues.contains_key(target) && manager.write_task_handles.contains_key(target)
}

/// Own an unconsumed channel at the existing admission seam. Only HTTP
/// regression tests use this; durable task/admission handling remains real.
pub struct HttpQueueHold {
    manager: Arc<IndexManager>,
    target: String,
    original: crate::index::write_queue::WriteQueue,
    receiver: Option<tokio::sync::mpsc::Receiver<crate::index::write_queue::WriteOp>>,
}

impl HttpQueueHold {
    /// Forward the held, genuinely admitted operation to its original worker.
    pub async fn resume_admitted(&mut self) {
        assert!(self.try_resume_admitted().await);
    }

    /// A baseline importer may already have stopped its worker after one wait.
    pub async fn try_resume_admitted(&mut self) -> bool {
        let operation = self.receiver.as_mut().unwrap().recv().await.unwrap();
        self.original.send(operation).await.is_ok()
    }

    #[cfg(any(test, feature = "fault-injection"))]
    pub fn stop_unapplied_worker(&mut self) {
        self.receiver.take();
        assert!(self.manager.abort_tenant_write_task_for_test(&self.target));
    }
}

impl Drop for HttpQueueHold {
    fn drop(&mut self) {
        if let Some(mut queue) = self.manager.write_queues.get_mut(&self.target) {
            queue.sender = self.original.clone();
        }
    }
}

pub fn hold_http_queue(manager: &Arc<IndexManager>, target: &str, full: bool) -> HttpQueueHold {
    let index = manager.get_or_load(target).unwrap();
    manager.get_or_create_write_queue(target, &index).unwrap();
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    if full {
        sender
            .try_send(crate::index::write_queue::WriteOp {
                task_id: "capacity-only-never-admitted".into(),
                actions: Vec::new(),
            })
            .unwrap();
    }
    let original = {
        let mut queue = manager.write_queues.get_mut(target).unwrap();
        std::mem::replace(&mut queue.sender, sender)
    };
    HttpQueueHold {
        manager: Arc::clone(manager),
        target: target.to_owned(),
        original,
        receiver: Some(receiver),
    }
}
