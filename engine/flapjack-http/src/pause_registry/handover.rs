//! Disabled foundation for a planned fence. No route or environment flag enables it.
use super::*;

#[cfg(test)]
thread_local! { static FORBID_NEW_RECORD_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct StorageBinding {
    pub backend_endpoint: String,
    pub account: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct LocalDescriptor {
    pub engine_id: String,
    pub registration_generation: u64,
    pub data_root: String,
    pub host_id: String,
    pub boot_id: String,
    pub runtime_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct AttemptBinding {
    pub protocol_version: u32,
    pub purpose: String,
    pub attempt_id: String,
    pub shared_incarnation: String,
    pub logical_index: String,
    pub log_identity: String,
    pub storage: StorageBinding,
    pub local: LocalDescriptor,
    pub membership_epoch: u64,
    pub admitted_engines: Vec<String>,
    pub old_writer: String,
    pub old_promotion_number: u64,
    pub new_writer: String,
    pub new_promotion_number: u64,
}

const MAX_RECORD_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntentState {
    Incomplete,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IncompleteIntent {
    pub(super) state: IntentState,
    binding: AttemptBinding,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PlannedRecord {
    schema_version: u32,
    kind: String,
    transaction_id: String,
    active: bool,
    handover: IncompleteIntent,
}

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

fn validate_binding(binding: &AttemptBinding, data_root: &Path) -> std::io::Result<()> {
    let strings = [
        &binding.purpose,
        &binding.attempt_id,
        &binding.shared_incarnation,
        &binding.logical_index,
        &binding.log_identity,
        &binding.storage.backend_endpoint,
        &binding.storage.account,
        &binding.storage.region,
        &binding.storage.bucket,
        &binding.local.engine_id,
        &binding.local.host_id,
        &binding.local.boot_id,
        &binding.local.runtime_id,
        &binding.old_writer,
        &binding.new_writer,
    ];
    if strings
        .into_iter()
        .chain(binding.admitted_engines.iter())
        .any(|s| s.is_empty() || s.len() > 2048 || s.chars().any(char::is_control))
        || binding.storage.prefix.len() > 4096
        || binding.storage.prefix.chars().any(char::is_control)
        || binding.local.data_root.len() > 4096
        || binding.protocol_version != 1
        || binding.purpose != "planned_writer_handover"
        || uuid::Uuid::parse_str(&binding.shared_incarnation).is_err()
        || binding.local.registration_generation == 0
        || binding.membership_epoch == 0
        || binding.old_promotion_number == 0
        || binding.new_promotion_number <= binding.old_promotion_number
        || binding.old_writer == binding.new_writer
        || binding.admitted_engines.len() != 2
        || !binding.admitted_engines.contains(&binding.old_writer)
        || !binding.admitted_engines.contains(&binding.new_writer)
        || !binding.admitted_engines.contains(&binding.local.engine_id)
    {
        return Err(invalid("invalid planned fence binding"));
    }
    validate_transaction_id(&binding.attempt_id)
        .map_err(|_| invalid("invalid planned fence attempt identifier"))?;
    if Path::new(&binding.local.data_root).canonicalize()? != data_root.canonicalize()? {
        return Err(invalid("planned fence data root differs"));
    }
    Ok(())
}

fn decode(bytes: &[u8], expected: &AttemptBinding) -> std::io::Result<PersistedGlobalFence> {
    #[cfg(test)]
    FORBID_NEW_RECORD_READ.with(|forbidden| {
        assert!(
            !forbidden.get(),
            "disabled path entered the new record decoder"
        )
    });
    // Strict typed decoding preserves duplicate-field rejection at every level.
    // A legacy record carries no handover outcome and is never upgraded here.
    let record = match serde_json::from_slice::<PlannedRecord>(bytes) {
        Ok(record) => record,
        Err(_) => {
            let legacy = serde_json::from_slice(bytes).map_err(std::io::Error::other)?;
            validate_persisted_fence(&legacy)?;
            return Ok(legacy);
        }
    };
    if record.schema_version != 2
        || record.kind != GLOBAL_FENCE_KIND
        || !record.active
        || record.transaction_id != expected.attempt_id
        || record.handover.binding != *expected
    {
        return Err(invalid("unsupported or mismatched planned fence record"));
    }
    Ok(PersistedGlobalFence {
        schema_version: 2,
        kind: record.kind,
        transaction_id: record.transaction_id,
        active: true,
        handover: Some(record.handover),
    })
}

impl GlobalMutationFence {
    /// Not wired to startup or any route. The later protocol supplies attested
    /// local expectations; this foundation checks their exact saved binding.
    pub(crate) fn open_handover_foundation(
        data_root: &Path,
        expected: &AttemptBinding,
    ) -> std::io::Result<Self> {
        validate_binding(expected, data_root)?;
        Self::open_with(data_root, Some(MAX_RECORD_BYTES), |bytes| {
            decode(bytes, expected)
        })
    }

    /// Persists only INCOMPLETE/HOLD, never settles or returns a completion proof.
    /// A repeated incomplete attempt re-syncs the same intent, never an effect.
    pub(crate) async fn begin_handover_foundation(
        &self,
        binding: &AttemptBinding,
    ) -> Result<(), MutationFenceError> {
        validate_binding(binding, &self.data_root)?;
        let mut state = self.state.write().await;
        if let Some(record) = state.as_ref() {
            match &record.handover {
                Some(intent) if intent.binding == *binding => {}
                Some(_) => return Err(MutationFenceError::Conflict),
                None if record.active => return Err(MutationFenceError::Conflict),
                None => {}
            }
        }
        let record = PersistedGlobalFence {
            schema_version: 2,
            kind: GLOBAL_FENCE_KIND.into(),
            transaction_id: binding.attempt_id.clone(),
            active: true,
            handover: Some(IncompleteIntent {
                state: IntentState::Incomplete,
                binding: binding.clone(),
            }),
        };
        let payload = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        if payload.len() + 1 > MAX_RECORD_BYTES {
            return Err(invalid("planned fence record exceeds its byte limit").into());
        }
        // Even an error after rename/before directory sync must retain the
        // in-memory hold. Retrying re-syncs it; restart validates disk or fails.
        *state = Some(record);
        persist_fence(&self.state_path, state.as_ref().unwrap())?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "handover_tests.rs"]
mod tests;
