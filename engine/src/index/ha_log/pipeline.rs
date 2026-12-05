//! Immutable pipeline selection and generation-scoped worker failure state.
use super::*;

pub(crate) fn pipeline_from_env() -> Result<bool> {
    match std::env::var("FLAPJACK_HA_PIPELINE").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("") | Ok("0") => Ok(false),
        Ok("1") => Ok(true),
        _ => Err(invalid("FLAPJACK_HA_PIPELINE must be 0 or 1")),
    }
}

fn has_provider_embedders(settings: &crate::index::settings::IndexSettings) -> bool {
    settings.embedders.as_ref().is_some_and(|embedders| {
        embedders.values().any(|config| {
            !config.is_null()
                && config
                    .get("source")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("userProvided")
                    != "userProvided"
        })
    })
}

pub(crate) fn validate_user_provided_embedders(
    settings: &crate::index::settings::IndexSettings,
) -> Result<()> {
    if has_provider_embedders(settings) {
        return Err(invalid("HA indexes require userProvided embedders"));
    }
    Ok(())
}

pub(super) fn has_provider_settings(path: &Path) -> Result<bool> {
    let file = path.join("settings.json");
    match std::fs::symlink_metadata(&file) {
        Ok(_) => Ok(has_provider_embedders(
            &crate::index::settings::IndexSettings::load(file)?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn validate_user_provided_settings(path: &Path) -> Result<()> {
    if has_provider_settings(path)? {
        return Err(invalid("HA indexes require userProvided embedders"));
    }
    Ok(())
}

impl HaLogConfig {
    /// Hand a refused isolated restore to its registration's existing hold state
    /// when startup builds the live generations. No failed tree is published.
    pub fn hold_startup_index(&mut self, tenant: &str, reason: impl std::fmt::Display) {
        self.startup_holds.insert(tenant.into(), reason.to_string());
    }

    pub fn startup_is_held(&self, tenant: &str) -> bool {
        self.startup_holds.contains_key(tenant)
    }

    pub fn pipeline_enabled(&self) -> bool {
        self.pipeline
    }

    /// Bare restore has no serving registration yet. Bind its isolated queue
    /// to a private generation, with the same fail/hold and join semantics.
    pub fn prepare_replay_queue(&self, manager: &Arc<IndexManager>, tenant: &str) -> Result<()> {
        let oplog = manager.get_or_create_oplog_result(tenant)?;
        if oplog.ha_index_context().is_some() {
            return Ok(());
        }
        validate_user_provided_settings(&manager.base_path.join(tenant)).map_err(|error| {
            FlapjackError::IndexPaused(format!("HA restore settings refused: {error}"))
        })?;
        let config = self;
        let registration = IndexRegistration {
            tenant_id: tenant.into(),
            identity: config
                .identities
                .get(tenant)
                .ok_or_else(|| invalid("restore identity missing"))?
                .clone(),
            bucket: config.s3.bucket_name.clone(),
            region: config.s3.region.clone(),
            prefix: config.prefix.clone(),
            snapshots: false,
        };
        let context = HaIndexContext {
            upload: Arc::new(IndexUpload::new(self, registration, uuid::Uuid::new_v4())),
        };
        context.publish_applied(oplog.committed_seq()?.unwrap_or(0));
        oplog.enable_ha_append_checks()?;
        oplog.bind_ha_pipeline(context);
        Ok(())
    }
}

impl HaIndexContext {
    /// Retirement stops admission before it joins owned work. A later stage
    /// failure must still wake replay and certify the failed captured owner;
    /// this Arc cannot hold a replacement registration's generation.
    pub(crate) fn fail_pipeline(&self, error: impl std::fmt::Display) {
        self.hold(error);
    }

    pub(crate) fn pipeline_check(&self) -> Result<()> {
        if let Some(reason) = self
            .upload
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return Err(invalid(format!("HA pipeline generation is held: {reason}")));
        }
        Ok(())
    }

    pub(crate) fn publish_applied(&self, through: u64) {
        self.upload.applied.store(through, Ordering::Release);
        self.upload.prune_confirmed(through);
    }
}
