//! Metadata plans shared by writer application, follower replay and bare restore.
use super::*;
use crate::index::rules::{Rule, RuleStore};
use crate::index::settings::IndexSettings;
use crate::index::synonyms::{Synonym, SynonymStore};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetadataAction {
    pub operation: String,
    pub payload: serde_json::Value,
    pub replay: Option<OpLogEntry>,
    #[serde(default)]
    pub client: Option<ClientTask>,
}

impl MetadataAction {
    /// A replayed certificate travels with adjacent record rows, not as a
    /// metadata barrier. Fresh metadata still uses the serial barrier owner.
    pub(crate) fn replayed_task_complete(&self) -> bool {
        self.operation == "task_complete" && self.replay.is_some()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientTask {
    pub id: String,
    pub number: i64,
}

pub fn is_metadata(operation: &str) -> bool {
    matches!(
        operation,
        "settings"
            | "task_complete"
            | "replace_stage_vectors"
            | "replace_commit"
            | "clear_index"
            | "save_rule"
            | "save_rules"
            | "delete_rule"
            | "clear_rules"
            | "save_synonym"
            | "save_synonyms"
            | "delete_synonym"
            | "clear_synonyms"
    )
}

pub(crate) enum Plan {
    TaskComplete,
    Clear,
    ReplaceStage(super::replace_stage::Stage),
    ReplaceCommit(super::replace_commit::Commit),
    Settings(Box<IndexSettings>),
    Rules(RuleStore),
    Synonyms(SynonymStore),
}

impl Plan {
    pub(crate) fn prior_stage_sequence(&self, path: &Path, replay: bool) -> Result<Option<u64>> {
        match (self, replay) {
            (Self::ReplaceCommit(commit), false) => match commit.admission(path)? {
                super::replace_stage::Admission::Append => Ok(None),
                super::replace_stage::Admission::Duplicate(sequence) => Ok(Some(sequence)),
            },
            (Self::ReplaceStage(stage), false) => match stage.admission(path)? {
                super::replace_stage::Admission::Append => Ok(None),
                super::replace_stage::Admission::Duplicate(sequence) => Ok(Some(sequence)),
            },
            _ => Ok(None),
        }
    }

    pub(crate) fn prepare(
        path: &Path,
        operation: &str,
        payload: &serde_json::Value,
    ) -> Result<Self> {
        let id = || {
            payload
                .get("objectID")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid("metadata delete has no objectID"))
        };
        Ok(match operation {
            "task_complete" => {
                if task_numbers::TaskFrame::read(payload)?
                    .is_none_or(|frame| frame.ordinal != 0 || frame.total != 1 || !frame.eligible)
                {
                    return Err(invalid("invalid no-effect task certificate"));
                }
                Self::TaskComplete
            }
            "replace_stage_vectors" => {
                let stage: super::replace_stage::Stage = serde_json::from_value(payload.clone())?;
                stage.validate()?;
                Self::ReplaceStage(stage)
            }
            "replace_commit" => {
                let commit: super::replace_commit::Commit =
                    serde_json::from_value(payload.clone())?;
                commit.validate()?;
                Self::ReplaceCommit(commit)
            }
            "clear_index" => Self::Clear,
            "settings" => {
                let settings: IndexSettings = serde_json::from_value(payload.clone())?;
                if settings.primary.is_some() {
                    return Err(invalid("replica settings are unavailable on HA indexes"));
                }
                super::validate_user_provided_embedders(&settings)?;
                settings
                    .validate_embedders()
                    .map_err(FlapjackError::InvalidQuery)?;
                let primary = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| invalid("invalid primary path"))?;
                Self::Settings(Box::new(super::replica_views::normalize_settings(
                    primary, settings,
                )?))
            }
            "save_rule" | "save_rules" | "delete_rule" | "clear_rules" => {
                let file = path.join("rules.json");
                let mut store = if operation == "clear_rules"
                    || payload.get("clearExisting").and_then(|v| v.as_bool()) == Some(true)
                {
                    RuleStore::new()
                } else if file.exists() {
                    RuleStore::load(&file)?
                } else {
                    RuleStore::new()
                };
                match operation {
                    "save_rule" => store.insert(serde_json::from_value::<Rule>(payload.clone())?),
                    "save_rules" => {
                        for value in payload
                            .get("rules")
                            .and_then(|v| v.as_array())
                            .ok_or_else(|| invalid("rule batch has no rules"))?
                        {
                            store.insert(serde_json::from_value::<Rule>(value.clone())?);
                        }
                    }
                    "delete_rule" => {
                        store.remove(id()?);
                    }
                    _ => {}
                }
                Self::Rules(store)
            }
            "save_synonym" | "save_synonyms" | "delete_synonym" | "clear_synonyms" => {
                let file = path.join("synonyms.json");
                let mut store = if operation == "clear_synonyms"
                    || payload.get("replace").and_then(|v| v.as_bool()) == Some(true)
                {
                    SynonymStore::new()
                } else if file.exists() {
                    SynonymStore::load(&file)?
                } else {
                    SynonymStore::new()
                };
                match operation {
                    "save_synonym" => {
                        store.insert(serde_json::from_value::<Synonym>(payload.clone())?)
                    }
                    "save_synonyms" => {
                        for value in payload
                            .get("synonyms")
                            .and_then(|v| v.as_array())
                            .ok_or_else(|| invalid("synonym batch has no synonyms"))?
                        {
                            store.insert(serde_json::from_value::<Synonym>(value.clone())?);
                        }
                    }
                    "delete_synonym" => {
                        store.remove(id()?);
                    }
                    _ => {}
                }
                Self::Synonyms(store)
            }
            _ => return Err(invalid("unknown metadata operation")),
        })
    }

    /// Called while the canonical append receipt owns publication and finalization.
    pub(crate) fn apply(&self, manager: &IndexManager, tenant: &str) -> Result<()> {
        let path = manager.base_path.join(tenant);
        match self {
            Self::TaskComplete => {}
            Self::Clear | Self::ReplaceCommit(_) => {
                return Err(invalid("operation requires the ordered document writer"))
            }
            Self::ReplaceStage(_) => {
                return Err(invalid("replacement stage requires row coordinates"))
            }
            Self::Settings(settings) => {
                manager.apply_ha_replica_settings(tenant, settings)?;
            }
            Self::Rules(store) => {
                store.save(&path.join("rules.json"))?;
                manager.invalidate_rules_cache(tenant);
            }
            Self::Synonyms(store) => {
                store.save(path.join("synonyms.json"))?;
                manager.invalidate_synonyms_cache(tenant);
            }
        }
        Ok(())
    }

    pub(crate) fn apply_entry(
        &self,
        manager: &IndexManager,
        tenant: &str,
        sequence: u64,
    ) -> Result<()> {
        match self {
            Self::ReplaceStage(stage) => stage.apply_at(&manager.base_path.join(tenant), sequence),
            _ => self.apply(manager, tenant),
        }
    }
}

impl IndexManager {
    /// The existing per-index write worker is the metadata lock and effect owner.
    pub async fn enqueue_ha_metadata(
        &self,
        tenant: &str,
        operation: &str,
        payload: serde_json::Value,
        expected_generation: Option<uuid::Uuid>,
    ) -> Result<crate::types::TaskInfo> {
        if !is_metadata(operation) {
            return Err(invalid("unsupported metadata admission"));
        }
        let log = self
            .ha_log()
            .ok_or_else(|| invalid("HA metadata is disabled"))?;
        let generation = match expected_generation {
            Some(generation) => {
                log.validate_admission_generation(tenant, generation)?;
                generation
            }
            None => log.admission_generation(tenant)?,
        };
        let index = self.get_or_load(tenant)?;
        self.admit_ha_metadata_action_wait(
            tenant,
            &index,
            MetadataAction {
                operation: operation.into(),
                payload,
                replay: None,
                client: None,
            },
            Some(generation),
        )
        .await
    }
}

impl IndexManager {
    /// Admission owned by a background replacement job already acknowledged.
    pub async fn enqueue_ha_accepted_metadata(
        &self,
        tenant: &str,
        operation: &str,
        payload: serde_json::Value,
        generation: uuid::Uuid,
    ) -> Result<crate::types::TaskInfo> {
        let deadline = self
            .ha_log()
            .ok_or(FlapjackError::WriteAckTimeout)?
            .write_deadline();
        retry_accepted_admission(deadline, || {
            self.enqueue_ha_metadata(tenant, operation, payload.clone(), Some(generation))
        })
        .await
    }

    pub async fn enqueue_ha_settings_metadata(
        &self,
        tenant: &str,
        payload: serde_json::Value,
        client_id: &str,
    ) -> Result<crate::types::TaskInfo> {
        let log = self.ha_log().ok_or(FlapjackError::WriteAckTimeout)?;
        let deadline = log.write_deadline();
        let generation = log.admission_generation(tenant)?;
        let client = self.get_task(client_id)?;
        if client.ha_registration_generation != Some(generation) {
            return Err(FlapjackError::WriteAckTimeout);
        }
        let index = self.get_or_load(tenant)?;
        let action = MetadataAction {
            operation: "settings".into(),
            payload,
            replay: None,
            client: Some(ClientTask {
                id: client.id,
                number: client.numeric_id,
            }),
        };
        retry_accepted_admission(deadline, || {
            self.admit_ha_metadata_action_wait(tenant, &index, action.clone(), Some(generation))
        })
        .await
    }
}

/// The accepted background owner retains one budget across pre-admission retries.
async fn retry_accepted_admission<F, Fut>(
    deadline: tokio::time::Instant,
    mut admit: F,
) -> Result<crate::types::TaskInfo>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<crate::types::TaskInfo>>,
{
    tokio::time::timeout_at(deadline, async {
        loop {
            match admit().await {
                Err(FlapjackError::QueueFull) => {
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                result => return result,
            }
        }
    })
    .await
    .map_err(|_| FlapjackError::WriteAckTimeout)?
}
