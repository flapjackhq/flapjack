//! Configuration-only copies keep the live record generation and writer.
use super::*;
use crate::index::manager::config::{IndexConfigurationKind, PreparedConfiguration};

impl IndexManager {
    /// Returns `None`, having changed nothing, whenever main's copy path must run.
    pub(super) fn copy_existing_configuration(
        &self,
        source: &str,
        destination: &str,
        scopes: &[String],
        authorized_links: Option<&[String]>,
    ) -> Result<Option<TaskInfo>> {
        // HA metadata retains its existing publication and replication owner.
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let source_path = self.base_path.join(source);
        let destination_path = self.base_path.join(destination);
        let source_exists = source_path.is_dir();
        let mut participants = vec![destination];
        if source_exists {
            participants.push(source);
        }
        participants.sort_unstable();
        // Take the exclusive admission fence main's copy takes on both indexes,
        // in name order, but only if it is free now. A write, settings task or
        // copy in flight holds or waits for it; then main's path runs and waits
        // as before. The fence does not advance the epoch, so nothing that
        // observed it before is failed by this attempt.
        let mut fences = Vec::with_capacity(participants.len());
        for name in participants {
            let target = PublicationTarget::new(name)?;
            match publication::try_fence_publication_admission(&self.base_path, &target).map_err(
                |error| {
                    FlapjackError::Io(format!(
                        "tenant quiesce admission fence failed for {name}: {error}"
                    ))
                },
            )? {
                Some(fence) => fences.push(fence),
                None => return Ok(None),
            }
        }
        if !destination_path.join("meta.json").is_file() {
            return Ok(None);
        }
        publication::reject_symlinked_managed_path(&source_path, "configuration source")?;
        publication::reject_symlinked_managed_path(&destination_path, "configuration destination")?;

        // Read and check the small selected resources before changing anything.
        // The fixed publication order is settings, rules, then synonyms.
        let mut prepared = Vec::new();
        for (scope, kind) in [
            ("settings", IndexConfigurationKind::Settings),
            ("rules", IndexConfigurationKind::Rules),
            ("synonyms", IndexConfigurationKind::Synonyms),
        ] {
            let name = kind.filename();
            if !scopes.iter().any(|selected| selected == scope) {
                continue;
            }
            let path = source_path.join(name);
            publication::reject_symlinked_managed_path(&path, "configuration resource")?;
            let bytes = if source_exists {
                match std::fs::read(path) {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                }
            } else {
                None
            };
            #[cfg(any(test, feature = "test-support"))]
            self.cache_load_checkpoint(source, &format!("{name}-read"));
            // A file this path cannot parse or validate goes to main's path,
            // which answers for it as before.
            let Ok(file) = PreparedConfiguration::new(kind, bytes) else {
                return Ok(None);
            };
            prepared.push(file);
        }

        if !self.publish_copied_configurations(destination, prepared, authorized_links)? {
            return Ok(None);
        }
        drop(fences);
        tracing::info!(
            source,
            destination,
            phase = "configuration_only",
            writer_wait_ms = 0,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "index copy timing"
        );
        let task = self.make_operation_task(source, destination)?;
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(destination, "configuration-copy-finished");
        Ok(Some(task))
    }
}
