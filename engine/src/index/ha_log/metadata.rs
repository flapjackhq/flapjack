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
    Settings(Box<IndexSettings>),
    Rules(RuleStore),
    Synonyms(SynonymStore),
}

impl Plan {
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
            "clear_index" => Self::Clear,
            "settings" => {
                let settings: IndexSettings = serde_json::from_value(payload.clone())?;
                if settings.replicas.is_some() || settings.primary.is_some() {
                    return Err(invalid("replica settings are unavailable on HA indexes"));
                }
                settings
                    .validate_embedders()
                    .map_err(FlapjackError::InvalidQuery)?;
                Self::Settings(Box::new(settings))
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
            Self::Clear => return Err(invalid("clear requires the ordered document writer")),
            Self::Settings(settings) => {
                settings.save(path.join("settings.json"))?;
                manager.invalidate_settings_cache(tenant);
                manager.invalidate_facet_cache(tenant);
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
