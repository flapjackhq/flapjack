//! Durable local membership; the live index map is the runtime owner.
use super::*;

pub const REGISTRY_FILE: &str = ".ha-indexes.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexRegistration {
    pub tenant_id: String,
    pub identity: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub snapshots: bool,
}

impl IndexRegistration {
    pub fn validate(&self) -> Result<()> {
        crate::validate_index_name(&self.tenant_id)?;
        if self.identity.is_empty()
            || self.identity.len() > 128
            || !self
                .identity
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(invalid(
                "index identity must be a safe nonempty path component",
            ));
        }
        validate_prefix(&self.prefix)?;
        if self.bucket.is_empty()
            || !self
                .bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || self.region.is_empty()
            || !self
                .region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid(
                "bucket and region must be nonempty safe components",
            ));
        }
        validate_prefix(&self.bucket)
            .map_err(|_| invalid("bucket must be a safe path component"))?;
        Ok(())
    }

    fn same_index(&self, other: &Self) -> bool {
        self.tenant_id == other.tenant_id
            && self.identity == other.identity
            && self.bucket == other.bucket
            && self.region == other.region
            && self.prefix == other.prefix
    }

    pub(super) fn matches_engine(&self, config: &HaLogConfig) -> bool {
        self.bucket == config.s3.bucket_name
            && self.region == config.s3.region
            && self.prefix == config.prefix
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredRegistration {
    pub configuration: IndexRegistration,
    pub generation: String,
    #[serde(default = "registration_time")]
    pub registered_at_ms: i64,
}

fn registration_time() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registry {
    pub format: u32,
    pub indexes: BTreeMap<String, StoredRegistration>,
    #[serde(default)]
    pub suppressed_bootstrap: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retired_identities: BTreeSet<(String, String)>,
    #[serde(default)]
    pub remote_put_tracking_complete: bool,
}

impl Registry {
    fn empty() -> Self {
        Self {
            format: 1,
            indexes: BTreeMap::new(),
            suppressed_bootstrap: BTreeSet::new(),
            retired_identities: BTreeSet::new(),
            remote_put_tracking_complete: true,
        }
    }

    pub(super) fn save(&self, base: &Path) -> Result<()> {
        atomic_write(&base.join(REGISTRY_FILE), &serde_json::to_vec(self)?)?;
        Ok(())
    }
}

impl HaLogConfig {
    /// Share transport only when the destination is unchanged. Credentials are
    /// still loaded per request, and traffic counters remain engine-wide.
    pub(super) fn for_registration(&self, registration: &IndexRegistration) -> Self {
        let mut config = self.clone();
        if !registration.matches_engine(self) {
            config.pool = Arc::new(std::sync::OnceLock::new());
        }
        config.s3.bucket_name = registration.bucket.clone();
        config.s3.region = registration.region.clone();
        config.prefix = registration.prefix.clone();
        config.identities = BTreeMap::from([(
            registration.tenant_id.clone(),
            registration.identity.clone(),
        )]);
        config.startup_registry = None;
        config
    }

    /// Startup restore uses the same destination derivation as live membership.
    pub fn startup_index_config(&self, tenant: &str) -> Result<Self> {
        self.startup_registry
            .as_ref()
            .and_then(|registry| registry.indexes.get(tenant))
            .map(|stored| self.for_registration(&stored.configuration))
            .ok_or_else(|| invalid("startup registration was not prepared"))
    }

    /// Called before startup restore. Explicit local removals suppress stale
    /// bootstrap entries until a new POST; new bootstrap names still work.
    pub fn prepare_registrations(&mut self, base: &Path) -> Result<()> {
        self.attempt_root = Some(base.to_owned());
        if self.startup_registry.is_some() {
            return Ok(());
        }
        let mut registry = match std::fs::read(base.join(REGISTRY_FILE)) {
            Ok(bytes) => serde_json::from_slice::<Registry>(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Registry::empty(),
            Err(e) => return Err(e.into()),
        };
        if registry.format != 1 {
            return Err(invalid("unsupported registration format"));
        }
        let snapshots = std::env::var("FLAPJACK_SNAPSHOT_INTERVAL")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|s| s > 0);
        for (tenant, identity) in &self.identities {
            if registry.suppressed_bootstrap.contains(tenant)
                || registry
                    .retired_identities
                    .contains(&(tenant.clone(), identity.clone()))
            {
                continue;
            }
            if let Some(existing) = registry.indexes.get(tenant) {
                if existing.configuration.identity != *identity {
                    return Err(invalid(
                        "bootstrap identity conflicts with persisted registration",
                    ));
                }
            } else {
                registry.indexes.insert(
                    tenant.clone(),
                    StoredRegistration {
                        generation: uuid::Uuid::new_v4().to_string(),
                        registered_at_ms: registration_time(),
                        configuration: IndexRegistration {
                            tenant_id: tenant.clone(),
                            identity: identity.clone(),
                            bucket: self.s3.bucket_name.clone(),
                            region: self.s3.region.clone(),
                            prefix: self.prefix.clone(),
                            snapshots,
                        },
                    },
                );
            }
        }
        let mut identities = BTreeSet::new();
        for (tenant, stored) in &registry.indexes {
            let config = &stored.configuration;
            config.validate()?;
            if config.tenant_id != *tenant
                || uuid::Uuid::parse_str(&stored.generation).is_err()
                || !identities.insert(config.identity.clone())
                || registry.suppressed_bootstrap.contains(tenant)
            {
                return Err(invalid(
                    "invalid persisted registration identity or generation",
                ));
            }
        }
        registry.save(base)?;
        self.identities = registry
            .indexes
            .iter()
            .filter(|(name, stored)| {
                !registry
                    .retired_identities
                    .contains(&((*name).clone(), stored.configuration.identity.clone()))
            })
            .map(|(name, stored)| (name.clone(), stored.configuration.identity.clone()))
            .collect();
        self.startup_registry = Some(registry);
        Ok(())
    }
}

pub enum RegistrationOutcome {
    Created(HaIndexContext),
    Existing,
    Conflict(&'static str),
    Busy,
}

#[derive(Clone)]
pub struct HaIndexContext {
    pub(super) upload: Arc<IndexUpload>,
}

impl HaIndexContext {
    pub fn generation(&self) -> uuid::Uuid {
        self.upload.generation
    }
    pub fn config(&self) -> &HaLogConfig {
        &self.upload.config
    }
    pub fn registration(&self) -> IndexRegistration {
        self.upload.registration.read().unwrap().clone()
    }
    pub fn stopped(&self) -> bool {
        self.upload.stopped.load(Ordering::Acquire)
    }
    pub fn fail(&self, error: impl std::fmt::Display) {
        if self.stopped() {
            return;
        }
        self.hold(error);
    }

    pub(super) fn hold(&self, error: impl std::fmt::Display) {
        self.upload.invalidate_end();
        self.upload.writable.store(false, Ordering::Release);
        *self.upload.held.lock().unwrap() = Some(error.to_string());
    }
}

impl HaLog {
    /// Memory-only readiness count, including held copies without a folder.
    pub fn held_index_count(&self) -> usize {
        self.contexts()
            .iter()
            .filter(|(_, upload)| {
                upload
                    .held
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            })
            .count()
    }

    pub fn contains_index(&self, tenant: &str) -> bool {
        self.indexes.read().unwrap().contains_key(tenant)
    }

    pub fn index_context(&self, tenant: &str) -> Option<HaIndexContext> {
        self.indexes
            .read()
            .unwrap()
            .get(tenant)
            .cloned()
            .map(|upload| HaIndexContext { upload })
    }

    pub(super) fn owns_context(&self, context: &HaIndexContext) -> bool {
        let tenant = context.registration().tenant_id;
        self.indexes
            .read()
            .unwrap()
            .get(&tenant)
            .is_some_and(|current| Arc::ptr_eq(current, &context.upload))
    }

    pub(super) fn index_upload(&self, tenant: &str) -> Result<Arc<IndexUpload>> {
        self.index_context(tenant)
            .map(|c| c.upload)
            .ok_or_else(|| FlapjackError::TenantNotFound(tenant.to_owned()))
    }

    pub(super) fn contexts(&self) -> Vec<(String, Arc<IndexUpload>)> {
        self.indexes
            .read()
            .unwrap()
            .iter()
            .map(|(t, u)| (t.clone(), Arc::clone(u)))
            .collect()
    }

    pub(super) fn registry_snapshot(&self) -> Registry {
        Registry {
            format: 1,
            indexes: self
                .contexts()
                .into_iter()
                .map(|(name, upload)| {
                    (
                        name,
                        StoredRegistration {
                            configuration: upload.registration.read().unwrap().clone(),
                            generation: upload.generation.to_string(),
                            registered_at_ms: upload.registered_at_ms.load(Ordering::Relaxed),
                        },
                    )
                })
                .collect(),
            suppressed_bootstrap: self.suppressed_bootstrap.lock().unwrap().clone(),
            retired_identities: self.retired_identities.lock().unwrap().clone(),
            remote_put_tracking_complete: self.remote_put_tracking_complete,
        }
    }

    pub async fn register_index(
        &self,
        manager: &Arc<IndexManager>,
        request: IndexRegistration,
    ) -> Result<RegistrationOutcome> {
        request.validate()?;
        validate_user_provided_settings(&manager.base_path.join(&request.tenant_id))?;
        let _serial = self.registration_gate.lock().await;
        if self.retirement_in_progress(&request.tenant_id, &request.identity) {
            return Ok(RegistrationOutcome::Busy);
        }
        let _views = manager.ha_replica_guard()?;
        if manager.ha_replica_name_claimed(&request.tenant_id)? {
            return Ok(RegistrationOutcome::Conflict(
                "name belongs to an HA replica view",
            ));
        }
        if self
            .retired_identities
            .lock()
            .unwrap()
            .contains(&(request.tenant_id.clone(), request.identity.clone()))
        {
            return Ok(RegistrationOutcome::Conflict("HA identity is retired"));
        }
        if let Some(context) = self.index_context(&request.tenant_id) {
            if context.stopped() {
                return Ok(RegistrationOutcome::Busy);
            }
            if !context.registration().same_index(&request) {
                return Ok(RegistrationOutcome::Conflict(
                    "identity and storage of a registered index are immutable",
                ));
            }
            let mut registry = self.registry_snapshot();
            registry
                .indexes
                .get_mut(&request.tenant_id)
                .unwrap()
                .configuration
                .snapshots = request.snapshots;
            registry.save(&manager.base_path)?;
            context.upload.registration.write().unwrap().snapshots = request.snapshots;
            return Ok(RegistrationOutcome::Existing);
        }
        if self
            .contexts()
            .iter()
            .any(|(_, u)| u.registration.read().unwrap().identity == request.identity)
        {
            return Ok(RegistrationOutcome::Conflict(
                "identity is already registered to another index",
            ));
        }
        let generation = uuid::Uuid::new_v4();
        let registered_at_ms = registration_time();
        let mut registry = self.registry_snapshot();
        registry.suppressed_bootstrap.remove(&request.tenant_id);
        registry.indexes.insert(
            request.tenant_id.clone(),
            StoredRegistration {
                configuration: request.clone(),
                generation: generation.to_string(),
                registered_at_ms,
            },
        );
        registry.save(&manager.base_path)?;
        let upload = Arc::new(IndexUpload::new(&self.config, request.clone(), generation));
        upload
            .registered_at_ms
            .store(registered_at_ms, Ordering::Relaxed);
        self.suppressed_bootstrap
            .lock()
            .unwrap()
            .remove(&request.tenant_id);
        self.indexes
            .write()
            .unwrap()
            .insert(request.tenant_id, Arc::clone(&upload));
        Ok(RegistrationOutcome::Created(HaIndexContext { upload }))
    }

    pub(super) async fn forget_registration(
        &self,
        manager: &IndexManager,
        context: &HaIndexContext,
    ) -> Result<()> {
        let _serial = self.registration_gate.lock().await;
        let registration = context.registration();
        if !self.owns_context(context) {
            return Err(invalid("registration changed during local removal"));
        }
        let mut registry = self.registry_snapshot();
        registry.indexes.remove(&registration.tenant_id);
        registry
            .suppressed_bootstrap
            .insert(registration.tenant_id.clone());
        registry.save(&manager.base_path)?;
        self.suppressed_bootstrap
            .lock()
            .unwrap()
            .insert(registration.tenant_id.clone());
        self.indexes
            .write()
            .unwrap()
            .remove(&registration.tenant_id);
        Ok(())
    }
}
