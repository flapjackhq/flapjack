//! A move the HTTP layer acknowledges with a pending task and finishes in the
//! background. It reuses the ordinary move publication; the durable task record
//! is the replayed settings-task checkpoint (`.settings_tasks/<id>.json`).
use super::*;
use crate::index::manager::settings_tasks::SettingsTaskRecord;

/// How far a pending move has come, as its HTTP answer needs to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveSignal {
    /// Accepted; the job has not yet fenced both indexes.
    Pending,
    /// Both indexes are fenced and drained: a write sent now is refused.
    Fenced,
    /// The move's final task status is durable.
    Ended,
}

/// Finished move records (and their request ids) are kept this long.
const FINISHED_MOVE_RETENTION: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

pub(super) struct PendingMove {
    pub(super) task_id: i64,
    pub(super) authorized_links: Option<Vec<String>>,
    pub(super) signal: Option<Arc<tokio::sync::watch::Sender<MoveSignal>>>,
}

struct MoveRequest {
    task_id: i64,
    source: String,
    destination: String,
    signal: tokio::sync::watch::Receiver<MoveSignal>,
}

/// `requestId` -> the one move it names, and when each finished move ended.
/// Loaded from the durable records once (startup, after replay), then kept in
/// step with them, so accepting a move never scans the record directory.
#[derive(Default)]
pub(crate) struct MoveRequests {
    loaded: bool,
    by_request: HashMap<String, MoveRequest>,
    finished: Vec<FinishedMove>,
}

struct FinishedMove {
    finished_at_ms: u64,
    task_id: i64,
    request_id: Option<String>,
}

fn now_ms(now: std::time::SystemTime) -> u64 {
    now.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The answer to an accepted move request.
pub struct AcceptedMove {
    pub task_id: i64,
    pub signal: tokio::sync::watch::Receiver<MoveSignal>,
    /// Set only for the request that created the record: it runs the job.
    pub job: Option<MoveJob>,
}

pub struct MoveJob {
    pub record: SettingsTaskRecord,
    pub signal: Arc<tokio::sync::watch::Sender<MoveSignal>>,
}

impl AcceptedMove {
    /// Resolve once the move has fenced both indexes or has ended.
    pub async fn answerable(mut signal: tokio::sync::watch::Receiver<MoveSignal>) {
        while *signal.borrow_and_update() == MoveSignal::Pending {
            if signal.changed().await.is_err() {
                return;
            }
        }
    }
}

fn move_intent_field<'a>(record: &'a SettingsTaskRecord, name: &str) -> Option<&'a str> {
    (record.intent["operation"] == "move")
        .then(|| record.intent[name].as_str())
        .flatten()
}

fn move_link_scope(record: &SettingsTaskRecord) -> Option<Vec<String>> {
    match record.intent.get("linkAuthorizedNames") {
        Some(serde_json::Value::Null) => None,
        Some(names) => Some(serde_json::from_value(names.clone()).unwrap_or_default()),
        None => Some(Vec::new()),
    }
}

impl IndexManager {
    /// Durably accept one ordinary move, or return the move an earlier request
    /// with the same `request_id` started. Check and insert happen under one
    /// mutex, so two simultaneous first requests share one record and one job.
    pub fn accept_pending_move(
        &self,
        source: &str,
        destination: &str,
        require_source: bool,
        request_id: Option<&str>,
        authorized_links: Option<&[String]>,
    ) -> Result<AcceptedMove> {
        validate_index_name(source)?;
        validate_index_name(destination)?;
        if source == destination {
            return Err(FlapjackError::InvalidQuery(
                "Source and destination index names must differ".into(),
            ));
        }
        // The floor read opens the source's store: never under the
        // engine-wide move mutex, which every move request waits on.
        self.raise_task_floor_for_index(source);
        let mut requests = self.move_requests.lock().unwrap();
        self.load_move_requests_locked(&mut requests)?;
        self.prune_finished_moves_locked(&mut requests, std::time::SystemTime::now());
        if let Some(request_id) = request_id {
            if let Some(existing) = requests.by_request.get(request_id) {
                if existing.source != source || existing.destination != destination {
                    return Err(FlapjackError::InvalidQuery(
                        "requestId was already used for a different move".into(),
                    ));
                }
                // The admission snapshot and receipt insertion can race. Check
                // the original finite scope again under the same receipt mutex.
                if let Some(authorized) = authorized_links {
                    let record = SettingsTaskRecord::read(
                        &self
                            .base_path
                            .join(".settings_tasks")
                            .join(format!("{}.json", existing.task_id)),
                    )?;
                    if move_link_scope(&record).is_none_or(|original| {
                        original.iter().any(|name| !authorized.contains(name))
                    }) {
                        return Err(FlapjackError::Forbidden(
                            "Invalid Application-ID or API key".into(),
                        ));
                    }
                }
                return Ok(AcceptedMove {
                    task_id: existing.task_id,
                    signal: existing.signal.clone(),
                    job: None,
                });
            }
        }
        let record = self.accept_recoverable_task(
            source,
            serde_json::json!({
                "operation": "move",
                "source": source,
                "destination": destination,
                "requireSource": require_source,
                "requestId": request_id,
                "linkAuthorizedNames": authorized_links,
            }),
        )?;
        let (sender, receiver) = tokio::sync::watch::channel(MoveSignal::Pending);
        if let Some(request_id) = request_id {
            requests.by_request.insert(
                request_id.to_string(),
                MoveRequest {
                    task_id: record.task.numeric_id,
                    source: source.into(),
                    destination: destination.into(),
                    signal: receiver.clone(),
                },
            );
        }
        Ok(AcceptedMove {
            task_id: record.task.numeric_id,
            signal: receiver,
            job: Some(MoveJob {
                record,
                signal: Arc::new(sender),
            }),
        })
    }

    /// The task of the move accepted under `request_id` whose source is
    /// `source`, if any. Takes only the request map's mutex, which is never
    /// held across a fence, drain or copy: an accept holds it for one record
    /// write, a prune for its expired-record removals. Changes nothing.
    pub fn accepted_move_task(&self, source: &str, request_id: &str) -> Result<Option<i64>> {
        let mut requests = self.move_requests.lock().unwrap();
        self.load_move_requests_locked(&mut requests)?;
        Ok(requests
            .by_request
            .get(request_id)
            .filter(|accepted| accepted.source == source)
            .map(|accepted| accepted.task_id))
    }

    /// Finite link scope retained with a MOVE receipt; never the original key.
    pub fn accepted_move_link_names(&self, source: &str, request_id: &str) -> Result<Vec<String>> {
        let Some(task_id) = self.accepted_move_task(source, request_id)? else {
            return Ok(Vec::new());
        };
        let record = SettingsTaskRecord::read(
            &self
                .base_path
                .join(".settings_tasks")
                .join(format!("{task_id}.json")),
        )?;
        move_link_scope(&record)
            .ok_or_else(|| FlapjackError::Forbidden("Invalid Application-ID or API key".into()))
    }

    /// Startup, after replay: remove expired finished moves and index the rest
    /// by request id.
    pub fn load_move_requests(&self) -> Result<()> {
        let mut requests = self.move_requests.lock().unwrap();
        requests.loaded = false;
        self.load_move_requests_locked(&mut requests)?;
        self.prune_finished_moves_locked(&mut requests, std::time::SystemTime::now());
        Ok(())
    }

    /// Startup under the release write fence: index request ids from the
    /// records already read and change nothing (no replay, no pruning).
    pub fn index_move_requests(&self, records: &[SettingsTaskRecord]) {
        let mut requests = self.move_requests.lock().unwrap();
        Self::fill_move_requests(&mut requests, records);
    }

    /// Write a move's final status and remember when it finished, for the
    /// 24-hour retention.
    pub fn finish_pending_move(
        &self,
        record: &SettingsTaskRecord,
        status: TaskStatus,
    ) -> Result<()> {
        self.finish_recovered_settings_task(record, status)?;
        self.note_move_finished(record);
        Ok(())
    }

    fn note_move_finished(&self, record: &SettingsTaskRecord) {
        self.move_requests
            .lock()
            .unwrap()
            .finished
            .push(FinishedMove {
                finished_at_ms: now_ms(std::time::SystemTime::now()),
                task_id: record.task.numeric_id,
                request_id: move_intent_field(record, "requestId").map(str::to_string),
            });
    }

    /// Show a published move's terminal record to task reads. Called after the
    /// replication row is appended: a search right after `published` must not
    /// meet the destination's oplog still being finalized.
    pub async fn show_published_move(&self, task_id: i64) -> Result<()> {
        #[cfg(feature = "test-support")]
        self.move_test_step(MoveTestStep::ShowPublished).await;
        let record = SettingsTaskRecord::read(
            &self
                .base_path
                .join(".settings_tasks")
                .join(format!("{task_id}.json")),
        )?;
        self.restore_settings_task(&record);
        Ok(())
    }

    /// Remove finished move records (and request ids) finished before `now`
    /// minus 24 hours. Callers use the current time; tests pass a later one.
    pub fn prune_finished_moves_at(&self, now: std::time::SystemTime) -> Result<()> {
        let mut requests = self.move_requests.lock().unwrap();
        self.load_move_requests_locked(&mut requests)?;
        self.prune_finished_moves_locked(&mut requests, now);
        Ok(())
    }

    fn load_move_requests_locked(&self, requests: &mut MoveRequests) -> Result<()> {
        if requests.loaded {
            return Ok(());
        }
        Self::fill_move_requests(requests, &self.settings_task_records()?);
        Ok(())
    }

    fn fill_move_requests(requests: &mut MoveRequests, records: &[SettingsTaskRecord]) {
        requests.by_request.clear();
        requests.finished.clear();
        for record in records {
            if let Some(finished_at_ms) = record.intent["finishedAtMs"].as_u64() {
                if record.intent["operation"] == "move"
                    && Self::is_task_terminal(&record.task.status)
                {
                    requests.finished.push(FinishedMove {
                        finished_at_ms,
                        task_id: record.task.numeric_id,
                        request_id: move_intent_field(record, "requestId").map(str::to_string),
                    });
                }
            }
            let Some(request_id) = move_intent_field(record, "requestId") else {
                continue;
            };
            // Replay has already run: a record still pending here (startup
            // under the release write fence) answers at once with its task.
            let (_, signal) =
                tokio::sync::watch::channel(if Self::is_task_terminal(&record.task.status) {
                    MoveSignal::Ended
                } else {
                    MoveSignal::Pending
                });
            requests.by_request.insert(
                request_id.to_string(),
                MoveRequest {
                    task_id: record.task.numeric_id,
                    source: move_intent_field(record, "source")
                        .unwrap_or_default()
                        .into(),
                    destination: move_intent_field(record, "destination")
                        .unwrap_or_default()
                        .into(),
                    signal,
                },
            );
        }
        requests.loaded = true;
    }

    fn prune_finished_moves_locked(&self, requests: &mut MoveRequests, now: std::time::SystemTime) {
        let cutoff = now.checked_sub(FINISHED_MOVE_RETENTION).map_or(0, now_ms);
        // Only the expired entries' files are touched: no directory scan.
        let mut kept = Vec::with_capacity(requests.finished.len());
        for finished in std::mem::take(&mut requests.finished) {
            if finished.finished_at_ms > cutoff {
                kept.push(finished);
                continue;
            }
            let path = self
                .base_path
                .join(".settings_tasks")
                .join(format!("{}.json", finished.task_id));
            // A file already gone (per-tenant task retention) is not an error.
            // Any other error must not refuse moves or startup: the entry and
            // its request id stay, and the next prune tries again.
            if let Err(error) = crate::index::utils::durable_remove_file(&path) {
                tracing::warn!(%error, path = %path.display(), "expired move record not removed; kept for the next prune");
                kept.push(finished);
            } else if let Some(request_id) = finished.request_id {
                requests.by_request.remove(&request_id);
            }
        }
        requests.finished = kept;
    }

    /// True only when this move never attempted activation, or every recorded
    /// attempt was fully rolled back. Missing or unreadable evidence proves
    /// nothing; a committed move must never be reported as unchanged.
    pub fn pending_move_failure_is_unchanged(&self, task_id: i64) -> bool {
        let check = || -> Result<bool> {
            let record = SettingsTaskRecord::read(
                &self
                    .base_path
                    .join(".settings_tasks")
                    .join(format!("{task_id}.json")),
            )?;
            let destination = move_intent_field(&record, "destination")
                .ok_or_else(|| FlapjackError::Io("missing move destination".into()))?;
            if record.intent["committed"] == true {
                return Ok(false);
            }
            Ok(record
                .publication_journals_for_target(&self.base_path, destination)?
                .iter()
                .all(|journal| journal.phase == PublicationPhase::RolledBack))
        };
        check().unwrap_or(false)
    }

    /// Run (or, after a restart, finish) the move recorded under `task_id`.
    ///
    /// `signal` turns `Fenced` once both indexes are fenced and drained. The
    /// destination keeps its own analytics and query-suggestion sidecars; the
    /// source's are removed with the source.
    pub async fn move_index_for_task(
        &self,
        source: &str,
        destination: &str,
        require_source: bool,
        task_id: i64,
        signal: Option<Arc<tokio::sync::watch::Sender<MoveSignal>>>,
    ) -> Result<()> {
        validate_index_name(source)?;
        validate_index_name(destination)?;
        let record = SettingsTaskRecord::read(
            &self
                .base_path
                .join(".settings_tasks")
                .join(format!("{task_id}.json")),
        )?;
        if record.tenant != source
            || move_intent_field(&record, "source") != Some(source)
            || move_intent_field(&record, "destination") != Some(destination)
        {
            return Err(FlapjackError::Io("move task endpoint mismatch".into()));
        }
        let committed = if record.intent["committed"] == true {
            true
        } else {
            let journals = record.publication_journals_for_target(&self.base_path, destination)?;
            if journals.iter().any(|journal| {
                !matches!(
                    journal.phase,
                    PublicationPhase::Committed | PublicationPhase::RolledBack
                )
            }) {
                return Err(FlapjackError::Io(
                    "move publication outcome is unresolved".into(),
                ));
            }
            journals
                .iter()
                .any(|journal| journal.phase == PublicationPhase::Committed)
        };
        let src_path = self.base_path.join(source);
        if committed {
            // Activation committed before a restart: only the source removal
            // can be outstanding. Never copy again over later destination state.
            // Reachable from a crash between the commit journal and the terminal
            // record, during which the dead process held both fences: nothing
            // can have recreated the source name since.
            let mut retired_source = None;
            if src_path.exists() {
                match self.remove_replayed_move_source(source, destination).await {
                    Ok(retired) => retired_source = Some(retired),
                    Err(error) => {
                        tracing::warn!(%error, source, "move committed; source left behind")
                    }
                }
                self.clear_tenant_runtime_state(&source.to_string());
            }
            self.publish_pending_move_or_abort(task_id).await;
            self.erase_moved_source(source, retired_source);
            return Ok(());
        }
        if !src_path.exists() {
            if require_source {
                return Err(FlapjackError::TenantNotFound(source.to_string()));
            }
            self.publish_pending_move_or_abort(task_id).await;
            return Ok(());
        }
        // On success the record was made terminal before the fences dropped.
        match self
            .move_index_with_publication(
                source,
                destination,
                PublicationArtifactMode::MoveWithSource,
                None,
                None,
                Some(PendingMove {
                    task_id,
                    signal,
                    authorized_links: move_link_scope(&record),
                }),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(FlapjackError::TenantNotFound(name)) if name == source && !require_source => {
                self.publish_pending_move_or_abort(task_id).await;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

impl IndexManager {
    /// Returns the retired source tree; the caller erases it once this
    /// function's fence is released.
    async fn remove_replayed_move_source(
        &self,
        source: &str,
        destination: &str,
    ) -> Result<PathBuf> {
        let _quiesce = self.quiesce_tenant(&source.to_string()).await?;
        let transaction = PublicationTransactionId::new(format!(
            "move_cleanup_{}",
            uuid::Uuid::new_v4().simple()
        ))?;
        PublicationArtifactPlan::for_move(
            &self.base_path,
            &self.publication_analytics_config(),
            source,
            &PublicationTarget::new(destination)?,
            &transaction,
        )?
        .remove_source()?;
        self.retire_moved_source(source, true)
    }

    /// Take a moved source out of the live namespace through index
    /// retirement (one rename under its load lock). The caller still holds
    /// the move's fences and erases the returned tree after releasing them.
    fn retire_moved_source(&self, source: &str, record_name: bool) -> Result<PathBuf> {
        let retired = self.retire_live_index(&source.to_string(), record_name, "move-source")?;
        // Durability only: the live name is already gone for every reader.
        if let Err(error) = crate::index::manager::retired_indexes::sync_rename(&self.base_path) {
            tracing::error!(%error, source, "retirement fsync failed after move");
        }
        Ok(retired)
    }

    /// Erase a moved source's retired tree, once the move's fences are released.
    pub(super) fn erase_moved_source(&self, source: &str, retired: Option<PathBuf>) {
        if let Some(retired) = retired {
            self.erase_retired_index(source, "move-source", retired, || Ok(()));
        }
    }

    /// Retire a moved source after activation committed and return its
    /// retired tree. For a pending move, the destination already holds the
    /// moved records, so the task ends published: a source that cannot be
    /// retired is left behind (the API's cleanup DELETE of its temp index
    /// removes it) and nothing is returned.
    pub(super) async fn remove_moved_source(
        &self,
        source: &str,
        pending: Option<&PendingMove>,
        artifacts: Option<&PublicationArtifactPlan>,
    ) -> Result<Option<PathBuf>> {
        let Some(pending) = pending else {
            if let Some(artifacts) = artifacts {
                artifacts.remove_source()?;
            }
            return self.retire_moved_source(source, false).map(Some);
        };
        let retired = match self
            .remove_committed_move_source(source, pending.task_id, artifacts)
            .await
        {
            Ok(retired) => Some(retired),
            Err(error) => {
                tracing::warn!(%error, source, "move committed; source left behind");
                None
            }
        };
        self.publish_pending_move_or_abort(pending.task_id).await;
        Ok(retired)
    }

    /// Make a pending move's record terminal (`published`) while its fences
    /// are still held. A record that cannot be written ends the process, so
    /// the next start replays the move before any write is accepted.
    async fn publish_pending_move_or_abort(&self, task_id: i64) {
        #[cfg(feature = "test-support")]
        self.move_test_step(MoveTestStep::BeforeTaskRecord).await;
        let path = self
            .base_path
            .join(".settings_tasks")
            .join(format!("{task_id}.json"));
        // Durable only: task reads see it once the job calls
        // `show_published_move`; a restart reads it from the record.
        if let Err(error) = SettingsTaskRecord::read(&path).and_then(|record| {
            SettingsTaskRecord::checkpoint_status(&path, TaskStatus::Succeeded)?;
            self.note_move_finished(&record);
            Ok(())
        }) {
            tracing::error!(%error, task_id, "move record not written; aborting while fenced");
            std::process::abort();
        }
    }

    /// After a pending move's activation committed: mark the record, then
    /// remove the sidecars and retire the source. The caller ends the task
    /// published whatever this returns.
    async fn remove_committed_move_source(
        &self,
        source: &str,
        task_id: i64,
        artifacts: Option<&PublicationArtifactPlan>,
    ) -> Result<PathBuf> {
        #[cfg(feature = "test-support")]
        self.move_test_step(MoveTestStep::BeforeCommitMark).await;
        // From here a restart finishes by removing the source, never by
        // copying again or by reporting a missing source as a failure. A mark
        // that cannot be written ends the process while the fences are held:
        // the next start reads this move's bound committed journal.
        if let Err(error) = SettingsTaskRecord::mark_move_committed(&self.base_path, task_id) {
            tracing::error!(%error, task_id, "move commit mark not written; aborting while fenced");
            std::process::abort();
        }
        #[cfg(feature = "test-support")]
        self.move_test_step(MoveTestStep::BeforeSourceRemoval).await;
        if let Some(artifacts) = artifacts {
            artifacts.remove_source()?;
        }
        // The source name is held as after an HTTP DELETE, recorded while
        // the source quiesce still fences creation (see `delete_tenant`).
        self.retire_moved_source(source, true)
    }
}

/// Named stops in a pending move. Each simulates process loss (`Panic`) or
/// holds the job (`Pause`) so tests can act while it runs.
#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveTestStep {
    BeforeFences,
    Staged,
    Publication(PublicationFaultPoint),
    BeforeCommitMark,
    BeforeSourceRemoval,
    BeforeTaskRecord,
    /// After the fences are released, before the job ends.
    AfterFences,
    /// As task reads are about to show a move `published`.
    ShowPublished,
}

#[cfg(feature = "test-support")]
#[derive(Default)]
pub struct MoveTestPause {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[cfg(feature = "test-support")]
impl MoveTestPause {
    pub async fn reached(&self) {
        self.reached.notified().await;
    }
    pub fn resume(&self) {
        self.resume.notify_one();
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
pub enum MoveTestAction {
    Panic,
    Pause(Arc<MoveTestPause>),
    /// Run a test's own action (for example, make the next write fail).
    Run(Arc<dyn Fn() + Send + Sync>),
}

#[cfg(feature = "test-support")]
static MOVE_TEST_HOOKS: once_cell::sync::Lazy<DashMap<PathBuf, (MoveTestStep, MoveTestAction)>> =
    once_cell::sync::Lazy::new(DashMap::new);

#[cfg(feature = "test-support")]
impl IndexManager {
    pub fn set_move_test_hook(&self, step: MoveTestStep, action: MoveTestAction) {
        MOVE_TEST_HOOKS.insert(self.base_path.clone(), (step, action));
    }

    /// Move every remembered move finish time `age` into the past.
    pub fn age_finished_moves_for_test(&self, age: std::time::Duration) {
        for finished in &mut self.move_requests.lock().unwrap().finished {
            finished.finished_at_ms = finished
                .finished_at_ms
                .saturating_sub(age.as_millis() as u64);
        }
    }

    pub fn move_test_hook_pending(&self) -> bool {
        MOVE_TEST_HOOKS.contains_key(&self.base_path)
    }

    /// One-shot: a hook fires once, so the restarted process replays cleanly.
    pub async fn move_test_step(&self, step: MoveTestStep) {
        let Some((_, (_, action))) =
            MOVE_TEST_HOOKS.remove_if(&self.base_path, |_, hook| hook.0 == step)
        else {
            return;
        };
        match action {
            MoveTestAction::Panic => panic!("simulated process loss at {step:?}"),
            MoveTestAction::Pause(pause) => {
                pause.reached.notify_one();
                // Bounded so a test that fails while paused still shuts its
                // runtime down instead of hanging on the blocked job.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    pause.resume.notified(),
                )
                .await;
            }
            MoveTestAction::Run(action) => action(),
        }
    }

    /// A publication step's hook: `Panic` simulates process loss at that
    /// checkpoint; `Run` runs the test's action there (for example, hold the
    /// publication between its two renames).
    pub(super) fn take_move_publication_test_hook(
        &self,
    ) -> Option<(PublicationFaultPoint, MoveTestAction)> {
        let (_, (step, action)) = MOVE_TEST_HOOKS.remove_if(&self.base_path, |_, hook| {
            matches!(
                hook,
                (
                    MoveTestStep::Publication(_),
                    MoveTestAction::Panic | MoveTestAction::Run(_)
                )
            )
        })?;
        match step {
            MoveTestStep::Publication(point) => Some((point, action)),
            _ => None,
        }
    }
}
