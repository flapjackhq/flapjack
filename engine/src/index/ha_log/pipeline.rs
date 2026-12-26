//! Immutable pipeline selection and generation-scoped worker failure state.
use super::*;

pub(super) const MAX_ADMISSION_WAITERS: usize = 4;

#[cfg(test)]
#[derive(Default)]
pub(super) struct IdleStages {
    polls: [std::sync::atomic::AtomicUsize; 2],
    parked: [std::sync::atomic::AtomicBool; 2],
}

#[cfg(test)]
struct IdleStageGuard<'a>(&'a std::sync::atomic::AtomicBool);

#[cfg(test)]
impl Drop for IdleStageGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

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

impl IndexUpload {
    pub(super) fn set_hold(&self, reason: String) {
        // The held fact is authoritative. Notify after releasing its lock so
        // both stages can observe any canonical hold on this exact generation.
        self.set_hold_cause(reason, false);
    }

    pub(super) fn set_hold_cause(&self, reason: String, superseded: bool) {
        let mut held = self.held.lock().unwrap();
        self.superseded.store(superseded, Ordering::Release);
        *held = Some(reason);
        drop(held);
        self.held_wake.notify_waiters();
    }
}

impl HaIndexContext {
    pub(crate) fn reserve_admission_waiter(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        self.upload
            .admission_waiters
            .try_acquire()
            .map_err(|_| FlapjackError::QueueFull)
    }

    /// The durable upload frontier, not an uncommitted append, wakes this
    /// captured registration. Notify keeps a permit across the idle transition.
    /// Wake the same uploader after NUMBERING publishes a durable frontier.
    /// This is not an APPLY completion or a task-publication notification.
    pub(crate) fn notify_numbered(&self) {
        self.upload.committed_wake.notify_one();
    }

    pub(crate) fn notify_committed(&self) {
        #[cfg(test)]
        {
            let observer = self
                .upload
                .on_committed_notification
                .lock()
                .unwrap()
                .clone();
            if let Some(observer) = observer {
                observer();
            }
        }
        self.upload.committed_wake.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn idle_stage_observation(&self) -> ([usize; 2], [bool; 2]) {
        let stages = &self.upload.idle_stages;
        (
            std::array::from_fn(|n| stages.polls[n].load(Ordering::Acquire)),
            std::array::from_fn(|n| stages.parked[n].load(Ordering::Acquire)),
        )
    }

    #[cfg(test)]
    pub(crate) async fn observe_idle_receive<F: std::future::Future>(
        &self,
        stage: usize,
        future: F,
    ) -> F::Output {
        let stages = &self.upload.idle_stages;
        let _guard = IdleStageGuard(&stages.parked[stage]);
        tokio::pin!(future);
        futures::future::poll_fn(|cx| {
            stages.polls[stage].fetch_add(1, Ordering::AcqRel);
            let result = future.as_mut().poll(cx);
            stages.parked[stage].store(result.is_pending(), Ordering::Release);
            result
        })
        .await
    }

    // A captured generation never clears its hold, so check stays Err after this returns.
    pub(crate) async fn pipeline_held(&self) {
        loop {
            let changed = self.upload.held_wake.notified();
            tokio::pin!(changed);
            // Subscribe before checking the fact, including a hold that landed
            // before this future's first poll. No idle polling timer is needed.
            changed.as_mut().enable();
            if self.pipeline_check().is_err() {
                return;
            }
            changed.await;
        }
    }

    /// Retirement stops admission before it joins owned work. A later stage
    /// failure must still wake replay and certify the failed captured owner;
    /// this Arc cannot hold a replacement registration's generation.
    pub(crate) fn fail_pipeline(&self, error: &FlapjackError) {
        // Propagate the checked fence without replacing its cause with a string.
        // A different stage failure still clears this retirement exception.
        if !matches!(error, FlapjackError::HaWriterSuperseded)
            || !self.upload.superseded.load(Ordering::Acquire)
        {
            self.hold(error);
        }
    }

    pub(super) fn inactive_error(&self, reason: &str) -> FlapjackError {
        if self.upload.superseded.load(Ordering::Acquire) {
            FlapjackError::HaWriterSuperseded
        } else {
            invalid(reason)
        }
    }

    pub(crate) fn pipeline_check(&self) -> Result<()> {
        if let Some(reason) = self
            .upload
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return Err(self.inactive_error(&format!("HA pipeline generation is held: {reason}")));
        }
        Ok(())
    }

    pub(crate) fn publish_applied(&self, through: u64) {
        self.upload.applied.store(through, Ordering::Release);
        self.upload.prune_confirmed(through);
    }
}
