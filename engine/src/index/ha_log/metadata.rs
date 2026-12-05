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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientTask {
    pub id: String,
    pub number: i64,
}

pub fn is_metadata(operation: &str) -> bool {
    matches!(
        operation,
        "settings"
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
    pub fn enqueue_ha_metadata(
        &self,
        tenant: &str,
        operation: &str,
        payload: serde_json::Value,
    ) -> Result<crate::types::TaskInfo> {
        if !is_metadata(operation) {
            return Err(invalid("unsupported metadata admission"));
        }
        self.ha_log()
            .ok_or_else(|| invalid("HA metadata is disabled"))?
            .admit(tenant)?;
        let index = self.get_or_load(tenant)?;
        self.admit_ha_metadata_action(
            tenant,
            &index,
            MetadataAction {
                operation: operation.into(),
                payload,
                replay: None,
                client: None,
            },
        )
    }
}

impl IndexManager {
    pub fn enqueue_ha_settings_metadata(
        &self,
        tenant: &str,
        payload: serde_json::Value,
        client_id: &str,
    ) -> Result<crate::types::TaskInfo> {
        let log = self.ha_log().ok_or(FlapjackError::WriteAckTimeout)?;
        let generation = log.admission_generation(tenant)?;
        let client = self.get_task(client_id)?;
        if client.ha_registration_generation != Some(generation) {
            return Err(FlapjackError::WriteAckTimeout);
        }
        let index = self.get_or_load(tenant)?;
        self.admit_ha_metadata_action(
            tenant,
            &index,
            MetadataAction {
                operation: "settings".into(),
                payload,
                replay: None,
                client: Some(ClientTask {
                    id: client.id,
                    number: client.numeric_id,
                }),
            },
        )
    }
}
