//! Standard replicas use the existing drain, staging, and publication owners.
use super::*;
use crate::index::manager::settings_tasks::SettingsTaskRecord;

#[cfg(any(test, feature = "test-support"))]
static COPY_PAUSES: once_cell::sync::Lazy<DashMap<PathBuf, Arc<ReplicaPopulationPause>>> =
    once_cell::sync::Lazy::new(DashMap::new);

#[cfg(any(test, feature = "test-support"))]
pub struct ReplicaPopulationPause {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-support"))]
impl ReplicaPopulationPause {
    pub async fn reached(&self) {
        self.reached.notified().await;
    }
}

impl IndexManager {
    #[cfg(any(test, feature = "test-support"))]
    pub fn pause_replica_population_for_test(&self) -> Arc<ReplicaPopulationPause> {
        let pause = Arc::new(ReplicaPopulationPause {
            reached: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        });
        COPY_PAUSES.insert(self.base_path.clone(), pause.clone());
        pause
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn resume_replica_population_for_test(&self) {
        if let Some((_, pause)) = COPY_PAUSES.remove(&self.base_path) {
            pause.resume.notify_one();
        }
    }
    /// Copy every newly linked standard replica before publishing the topology.
    /// Admission fences drain earlier writes and prevent a snapshot/link gap.
    /// Keep the primary reader alive: searches continue on its committed data.
    pub async fn populate_standard_replicas<F>(
        &self,
        primary: &str,
        replicas: &[String],
        epochs: &[(String, publication::PublicationEpoch)],
        task_id: i64,
        publish_topology: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<()> + Send,
    {
        validate_index_name(primary)?;
        if !epochs.iter().any(|(name, _)| name == primary) {
            return Err(FlapjackError::InvalidQuery(
                "uncaptured replica source".into(),
            ));
        }
        let mut epochs = epochs.to_vec();
        epochs.sort_by(|left, right| left.0.cmp(&right.0));
        let mut fences = Vec::new();
        for (name, epoch) in &epochs {
            validate_index_name(name)?;
            if self.base_path.join(name).join("meta.json").exists() {
                self.get_or_load(name)?;
            }
            let target = PublicationTarget::new(name.as_str())?;
            let fence = self
                .fence_quiesce_publication_admission(name, target.clone(), false)
                .await?;
            let current = read_publication_epoch(&self.base_path, &target)
                .map_err(|error| FlapjackError::Io(error.to_string()))?;
            if current != *epoch {
                return Err(FlapjackError::Io(format!(
                    "index {name} changed while replica settings were queued"
                )));
            }
            self.drain_until_no_live_writer(name).await?;
            fences.push(fence);
        }
        for replica in replicas {
            if !epochs.iter().any(|(name, _)| name == replica) || replica == primary {
                return Err(FlapjackError::InvalidQuery(
                    "uncaptured replica target".into(),
                ));
            }
            self.populate_one_standard_replica(primary, replica, task_id)
                .await?;
        }
        // Settings and primary links become durable before write admission opens.
        publish_topology()?;
        drop(fences);
        Ok(())
    }

    async fn populate_one_standard_replica(
        &self,
        primary: &str,
        replica: &str,
        task_id: i64,
    ) -> Result<()> {
        let target = PublicationTarget::new(replica)?;
        let transaction = PublicationTransactionId::new(format!(
            "snapshot_settings_{}",
            uuid::Uuid::new_v4().simple()
        ))?;
        SettingsTaskRecord::add_publication(
            &self.base_path,
            task_id,
            target.clone(),
            transaction.clone(),
        )?;
        let publication = PreStagedPublication::prepare_with_transaction_id(
            &self.base_path,
            target,
            transaction,
        )?;
        let work = self
            .base_path
            .join(".settings_tasks")
            .join(format!("work-{task_id}"))
            .join(uuid::Uuid::new_v4().to_string());
        crate::index::utils::ensure_private_directory(work.parent().unwrap())?;
        crate::index::utils::ensure_private_directory(&work)?;
        let result = self
            .stage_replica_records(primary, replica, &work, &publication.paths().staging)
            .await;
        if let Err(error) = result {
            publication.abort()?;
            std::fs::remove_dir_all(&work)?;
            return Err(error);
        }
        let journal = publication
            .activate()
            .map_err(pre_staged_activation_error)?;
        self.adopt_snapshot_publication(&journal)?;
        self.clear_tenant_runtime_state(&replica.to_string());
        std::fs::remove_dir_all(work)?;
        Ok(())
    }

    async fn stage_replica_records(
        &self,
        primary: &str,
        replica: &str,
        work: &Path,
        staging: &Path,
    ) -> Result<()> {
        let source = self.base_path.join(primary);
        let destination = self.base_path.join(replica);
        let source_settings = IndexSettings::load(source.join("settings.json"))?;
        let existing = destination.join("meta.json").exists();
        let mut settings = if existing {
            if destination.join("settings.json").exists() {
                IndexSettings::load(destination.join("settings.json"))?
            } else {
                IndexSettings::default()
            }
        } else {
            source_settings.clone()
        };
        settings.primary = Some(primary.into());
        settings.replicas = None;
        let staged = work.join("replica");
        let staged_copy = staged.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            copy_dir_recursive(&source, &staged_copy)?;
            if destination.exists() {
                for resource in ["synonyms.json", "rules.json"] {
                    let path = staged_copy.join(resource);
                    if destination.join(resource).exists() {
                        std::fs::copy(destination.join(resource), path)?;
                    } else if path.exists() {
                        std::fs::remove_file(path)?;
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|error| FlapjackError::Io(error.to_string()))??;
        #[cfg(any(test, feature = "test-support"))]
        {
            let pause = COPY_PAUSES
                .get(&self.base_path)
                .map(|pause| Arc::clone(&pause));
            if let Some(pause) = pause {
                pause.reached.notify_one();
                pause.resume.notified().await;
            }
        }
        // Open the staging writer with destination tokenization settings too.
        settings.save(staged.join("settings.json"))?;
        if existing {
            // Reuse the ordered facet rebuild against a private staging manager.
            // Its worker/admission files never enter the published index tree.
            let manager = IndexManager::new(work);
            let task = manager.rebuild_facets("replica", settings.clone())?;
            let result = manager.wait_for_facet_rebuild(&task.id).await;
            let drain = manager.drain_all_write_queues().await;
            result?;
            drain?;
        }
        std::fs::rename(staged, staging)?;
        Ok(())
    }
}
