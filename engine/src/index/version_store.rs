use rusqlite::{params, types::ValueRef, Connection, OptionalExtension, Row};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Tenant-generation directory containing the durable replication version database
/// and any SQLite companion files created beside it.
pub const VERSION_STORE_DIR: &str = "version_store";

const VERSION_STORE_DATABASE: &str = "versions.sqlite3";

/// Newest client task numbers an index keeps rows for (task read design rule 8).
pub(crate) const CLIENT_TASK_KEEP: usize = 200_000;

/// Client task rows inserted between two trims.
pub(crate) const CLIENT_TASK_TRIM_EVERY: usize = 20_000;

/// How many client task rows an index keeps, and how often a commit trims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ClientTaskBound {
    pub keep: usize,
    pub every: usize,
}

impl Default for ClientTaskBound {
    fn default() -> Self {
        Self {
            keep: CLIENT_TASK_KEEP,
            every: CLIENT_TASK_TRIM_EVERY,
        }
    }
}

/// SQLite virtual-machine steps the client task statements took, per store
/// file: a test reads how many rows a commit walked.
#[cfg(test)]
pub(crate) static CLIENT_TASK_VM_STEPS: once_cell::sync::Lazy<dashmap::DashMap<PathBuf, i64>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

/// How long a task read waits for the store before answering `notPublished`.
/// The stock client polls again within about 200 ms, so waiting longer buys nothing.
pub(crate) const CLIENT_TASK_READ_BUSY: std::time::Duration = std::time::Duration::from_millis(200);

/// How long issuing an index's first id waits for its store. A busy store
/// issues the id without a floor and the next id reads it again.
pub(crate) const CLIENT_TASK_FLOOR_BUSY: std::time::Duration = std::time::Duration::from_millis(50);

/// What the id floor learned from an index's client task table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClientTaskFloor {
    /// Read: the highest stored number, or none (no store, table or row).
    Read(Option<i64>),
    /// Busy or failing: no floor for this id; read again for the next one.
    Retry,
}

/// One finished eligible write: its client number and its last oplog row.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClientTaskRow {
    pub number: i64,
    pub last_seq: u64,
}

/// Answer of the restart-safe task read for one (index folder, number).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientTaskRead {
    /// Native effects finished. Ordinary task reads can publish from this row;
    /// HA also requires applied and confirmed coverage of its source sequence.
    Published(u64),
    /// No retained row (or no folder, store or table) for this number.
    Unknown,
    /// The store could not answer in time or failed: ask again.
    Busy,
}

impl VersionStore {
    /// Read one client task row without creating anything: no file, no table.
    /// Runs on a blocking thread on its own connection.
    pub fn read_client_task(tenant_path: &Path, number: i64) -> ClientTaskRead {
        let path = Self::database_path(tenant_path);
        if !path.is_file() {
            return ClientTaskRead::Unknown;
        }
        // Not SQLITE_OPEN_READ_ONLY: a read-only handle cannot roll back a
        // journal a crash left behind. No CREATE flag, and no schema statement.
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let result = Connection::open_with_flags(&path, flags).and_then(|connection| {
            connection.busy_timeout(CLIENT_TASK_READ_BUSY)?;
            connection
                .query_row(
                    "SELECT last_seq FROM client_tasks WHERE number = ?1",
                    [number],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
        });
        match result {
            Ok(Some(last_seq)) => ClientTaskRead::Published(u64::try_from(last_seq).unwrap_or(0)),
            Ok(None) => ClientTaskRead::Unknown,
            Err(error) if is_missing_client_table(&error) => ClientTaskRead::Unknown,
            Err(_) => ClientTaskRead::Busy,
        }
    }

    /// Highest client task number stored for an index, for the id floor.
    /// Never creates anything, and waits at most `CLIENT_TASK_FLOOR_BUSY`.
    pub(crate) fn max_client_task(tenant_path: &Path) -> ClientTaskFloor {
        let path = Self::database_path(tenant_path);
        if !path.is_file() {
            return ClientTaskFloor::Read(None);
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let result = Connection::open_with_flags(&path, flags).and_then(|connection| {
            connection.busy_timeout(CLIENT_TASK_FLOOR_BUSY)?;
            connection.query_row("SELECT MAX(number) FROM client_tasks", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
        });
        match result {
            Ok(highest) => ClientTaskFloor::Read(highest),
            Err(error) if is_missing_client_table(&error) => ClientTaskFloor::Read(None),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "client task floor unreadable");
                ClientTaskFloor::Retry
            }
        }
    }
}

impl VersionStore {
    /// Snapshot only bounded task certificates, never object-version history.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn snapshot_client_tasks(
        tenant_path: &Path,
        contents: u64,
    ) -> Result<Vec<ClientTaskRow>> {
        Self::snapshot_client_tasks_limited(tenant_path, contents, CLIENT_TASK_KEEP)
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn snapshot_client_tasks_limited(
        tenant_path: &Path,
        contents: u64,
        keep: usize,
    ) -> Result<Vec<ClientTaskRow>> {
        let path = Self::database_path(tenant_path);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(path, flags)?;
        connection.busy_timeout(CLIENT_TASK_READ_BUSY)?;
        let mut statement = connection.prepare(
            "SELECT number, last_seq FROM client_tasks WHERE last_seq > 0 AND last_seq <= ?1 ORDER BY number DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(
            params![
                i64::try_from(contents).unwrap_or(i64::MAX),
                keep.min(CLIENT_TASK_KEEP) as i64
            ],
            |row| {
                Ok(ClientTaskRow {
                    number: row.get(0)?,
                    last_seq: row.get::<_, i64>(1)? as u64,
                })
            },
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Record finished client tasks of an HA engine (rows a native APPLY
    /// commit finished) in one synced transaction, trimmed as an
    /// ordinary commit is.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn record_client_tasks(tenant_path: &Path, rows: &[ClientTaskRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        Self::open(tenant_path)?
            .apply_receipts_and_tasks_with_hook(
                &[],
                &[],
                rows,
                Some(ClientTaskBound::default()),
                |_| Ok(()),
            )
            .map(drop)
    }
}

fn is_missing_client_table(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(_, Some(message)) if message.starts_with("no such table"))
}

#[derive(Debug, Error)]
pub enum VersionStoreError {
    #[error("failed to prepare version-store directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("version-store SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("version-store injected failure: {0}")]
    Injected(String),
    #[error("ambiguous replication version proof: {0}")]
    AmbiguousProof(String),
}

pub type Result<T> = std::result::Result<T, VersionStoreError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionRecord {
    pub timestamp_ms: u64,
    pub node_id: String,
    pub tombstone: bool,
    pub oplog_seq: u64,
    pub origin_seq: Option<u64>,
    pub effect_digest: Option<[u8; 32]>,
}

/// Semantic ordering between one incoming replication effect and durable proof.
///
/// Base LWW tuples order first. Equal base tuples are comparable only when both
/// sides carry complete source sequence and effect proof; equal source sequence
/// is exact only for the same tombstone and digest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VersionProofComparison {
    Newer,
    Older,
    Exact,
    Ambiguous,
}

/// Accepted clear headers already replayed by one private replacement prefix.
/// Transient context only: no durable receipt or ordering rule is added.
#[derive(Default)]
pub(crate) struct ReplacementClearStamps {
    cut: Option<crate::index::oplog::OpLogReceipt>,
    clears: BTreeMap<String, BTreeSet<(u64, u64)>>,
}

impl ReplacementClearStamps {
    pub(crate) fn at_cut(cut: Option<&crate::index::oplog::OpLogReceipt>) -> Self {
        Self {
            cut: cut.cloned(),
            clears: BTreeMap::new(),
        }
    }

    fn remember(&mut self, receipt: &crate::index::oplog::OpLogReceipt) {
        self.clears
            .entry(receipt.node_id.clone())
            .or_default()
            .insert((
                receipt.timestamp_ms,
                receipt.origin_seq.unwrap_or(receipt.seq),
            ));
    }

    fn contains(&self, id: &str, record: &VersionRecord, native: bool) -> bool {
        record.tombstone
            && record.effect_digest == Some(crate::index::oplog::delete_effect_digest(id))
            && record.origin_seq.is_some_and(|origin| {
                (native
                    && self.cut.as_ref().is_some_and(|cut| {
                        cut.node_id == record.node_id
                            && cut.timestamp_ms == record.timestamp_ms
                            && cut.origin_seq.unwrap_or(cut.seq) == origin
                    }))
                    || self
                        .clears
                        .get(&record.node_id)
                        .is_some_and(|stamps| stamps.contains(&(record.timestamp_ms, origin)))
            })
    }

    /// A receipt replaces content in log order, but cannot lower native proof.
    /// Receiving a native effect establishes this id in the destination even
    /// when it was absent when the private prefix was first prepared.
    fn record_version(
        &self,
        id: &str,
        incoming: VersionRecord,
        native: Option<&VersionRecord>,
        previous: Option<&VersionRecord>,
    ) -> Result<VersionRecord> {
        let cut = self
            .cut
            .as_ref()
            .map(|cut| VersionRecord::cleared_over(id, cut, native));
        let trusted = previous.filter(|previous| self.contains(id, previous, true));
        let mut floor = incoming.clone();
        for candidate in native.into_iter().chain(cut.as_ref()).chain(trusted) {
            floor = floor.retaining_floor(candidate)?;
        }
        if floor == incoming {
            Ok(incoming)
        } else {
            Ok(floor.erased_with_seq(incoming.oplog_seq))
        }
    }

    fn cleared_version(
        &self,
        id: &str,
        receipt: &crate::index::oplog::OpLogReceipt,
        native: Option<&VersionRecord>,
        previous: Option<&VersionRecord>,
    ) -> VersionRecord {
        let floor = VersionRecord::cleared_over(id, receipt, native);
        match previous {
            Some(previous)
                if self.contains(id, previous, native.is_some())
                    && previous.compare_replication_proof(&floor)
                        == VersionProofComparison::Newer =>
            {
                VersionRecord::cleared_over(id, receipt, Some(previous))
            }
            _ => floor,
        }
    }
}

impl VersionRecord {
    pub(crate) fn cleared_at(object_id: &str, receipt: &crate::index::oplog::OpLogReceipt) -> Self {
        Self::new(receipt.timestamp_ms, &receipt.node_id, true, receipt.seq).with_origin_proof(
            receipt.origin_seq.unwrap_or(receipt.seq),
            crate::index::oplog::delete_effect_digest(object_id),
        )
    }

    /// A replacement retains a later native ordering barrier and the complete
    /// source fingerprint of the erased effect. A staged-only record uses the
    /// clear's stamp instead.
    pub(crate) fn cleared_over(
        object_id: &str,
        receipt: &crate::index::oplog::OpLogReceipt,
        previous: Option<&Self>,
    ) -> Self {
        let deleted = Self::cleared_at(object_id, receipt);
        let Some(previous) = previous else {
            return deleted;
        };
        if (previous.timestamp_ms, previous.node_id.as_str())
            >= (deleted.timestamp_ms, deleted.node_id.as_str())
            && (previous.origin_seq.is_none() || previous.effect_digest.is_none())
        {
            // No source coordinate can be invented for an opaque legacy row.
            // Retain its fail-closed proof exactly as a live clear does.
            return previous.clone();
        }
        if previous.compare_replication_proof(&deleted) == VersionProofComparison::Newer
            || (
                previous.timestamp_ms,
                &previous.node_id,
                previous.origin_seq,
            ) == (deleted.timestamp_ms, &deleted.node_id, deleted.origin_seq)
        {
            return previous.erased_with_seq(receipt.seq);
        }
        deleted
    }

    fn erased_with_seq(&self, seq: u64) -> Self {
        if self.origin_seq.is_none() || self.effect_digest.is_none() {
            return self.clone();
        }
        Self {
            tombstone: true,
            oplog_seq: seq,
            ..self.clone()
        }
    }

    fn retaining_floor(self, floor: &Self) -> Result<Self> {
        // The actual ordered effect owns the body at an identical complete
        // origin. A speculative erasure must not erase that effect again.
        if self.origin_seq.is_some()
            && self.effect_digest.is_some()
            && (
                self.timestamp_ms,
                &self.node_id,
                self.origin_seq,
                self.effect_digest,
            ) == (
                floor.timestamp_ms,
                &floor.node_id,
                floor.origin_seq,
                floor.effect_digest,
            )
        {
            return Ok(self);
        }
        match floor.compare_replication_proof(&self) {
            VersionProofComparison::Newer => Ok(floor.clone()),
            VersionProofComparison::Older | VersionProofComparison::Exact => Ok(self),
            VersionProofComparison::Ambiguous
                if floor.origin_seq.is_none() || floor.effect_digest.is_none() =>
            {
                Ok(floor.clone())
            }
            VersionProofComparison::Ambiguous
                if self.origin_seq.is_none() || self.effect_digest.is_none() =>
            {
                Ok(self)
            }
            VersionProofComparison::Ambiguous => Err(VersionStoreError::AmbiguousProof(
                "conflicting replacement record floor".into(),
            )),
        }
    }

    pub fn new(
        timestamp_ms: u64,
        node_id: impl Into<String>,
        tombstone: bool,
        oplog_seq: u64,
    ) -> Self {
        Self {
            timestamp_ms,
            node_id: node_id.into(),
            tombstone,
            oplog_seq,
            origin_seq: None,
            effect_digest: None,
        }
    }

    pub fn with_origin_proof(mut self, origin_seq: u64, effect_digest: [u8; 32]) -> Self {
        self.origin_seq = Some(origin_seq);
        self.effect_digest = Some(effect_digest);
        self
    }

    fn with_origin_evidence(
        mut self,
        origin_seq: Option<u64>,
        effect_digest: Option<[u8; 32]>,
    ) -> Self {
        self.origin_seq = origin_seq;
        self.effect_digest = effect_digest;
        self
    }

    pub fn compare_replication_proof(&self, other: &Self) -> VersionProofComparison {
        match (self.timestamp_ms, self.node_id.as_str())
            .cmp(&(other.timestamp_ms, other.node_id.as_str()))
        {
            std::cmp::Ordering::Greater => VersionProofComparison::Newer,
            std::cmp::Ordering::Less => VersionProofComparison::Older,
            std::cmp::Ordering::Equal => match (
                self.origin_seq,
                self.effect_digest,
                other.origin_seq,
                other.effect_digest,
            ) {
                (
                    Some(candidate_seq),
                    Some(candidate_digest),
                    Some(existing_seq),
                    Some(existing_digest),
                ) => match candidate_seq.cmp(&existing_seq) {
                    std::cmp::Ordering::Greater => VersionProofComparison::Newer,
                    std::cmp::Ordering::Less => VersionProofComparison::Older,
                    std::cmp::Ordering::Equal if candidate_digest == existing_digest => {
                        // Erasing an effect retains its fingerprint, so its
                        // exact body cannot return after a replacement.
                        match (self.tombstone, other.tombstone) {
                            (false, true) => VersionProofComparison::Older,
                            (true, false) => VersionProofComparison::Newer,
                            _ => VersionProofComparison::Exact,
                        }
                    }
                    std::cmp::Ordering::Equal => VersionProofComparison::Ambiguous,
                },
                _ => VersionProofComparison::Ambiguous,
            },
        }
    }

    fn with_oplog_seq(&self, oplog_seq: u64) -> Self {
        Self {
            timestamp_ms: self.timestamp_ms,
            node_id: self.node_id.clone(),
            tombstone: self.tombstone,
            oplog_seq,
            origin_seq: self.origin_seq,
            effect_digest: self.effect_digest,
        }
    }
}

/// Return whether the candidate conflict tuple strictly supersedes the existing tuple.
///
/// All durable writes and transient replication admission use this owner so
/// equal tuples are handled consistently.
pub fn tuple_is_strictly_newer(candidate: (u64, &str), existing: (u64, &str)) -> bool {
    candidate > existing
}

/// Durable per-object replication version state owned by one tenant generation.
pub struct VersionStore {
    connection: Connection,
}

impl VersionStore {
    pub fn database_path(tenant_generation_path: &Path) -> PathBuf {
        tenant_generation_path
            .join(VERSION_STORE_DIR)
            .join(VERSION_STORE_DATABASE)
    }

    pub fn open(tenant_generation_path: &Path) -> Result<Self> {
        let path = Self::database_path(tenant_generation_path);
        std::fs::create_dir_all(
            path.parent()
                .expect("version-store database path always has a parent"),
        )?;
        let connection = Connection::open(path)?;
        // `object_versions` remains the sole conflict owner. The task table is
        // transient crash evidence that prevents a B6 admission retry after its
        // oplog segment has already been reclaimed.
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS object_versions (
                object_id TEXT PRIMARY KEY NOT NULL,
                timestamp_ms BLOB NOT NULL,
                node_id TEXT NOT NULL,
                tombstone INTEGER NOT NULL,
                oplog_seq BLOB NOT NULL,
                origin_seq BLOB,
                effect_digest BLOB
            );
            CREATE TABLE IF NOT EXISTS finalized_write_tasks (
                task_id TEXT PRIMARY KEY NOT NULL
            );
            CREATE TABLE IF NOT EXISTS client_tasks (
                number INTEGER PRIMARY KEY,
                last_seq INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS client_task_trim (
                id INTEGER PRIMARY KEY CHECK (id = 0),
                since_trim INTEGER NOT NULL
            );",
        )?;
        ensure_nullable_column(&connection, "origin_seq", "BLOB")?;
        ensure_nullable_column(&connection, "effect_digest", "BLOB")?;
        Ok(Self { connection })
    }

    /// Insert an unseen object or replace its row only for a strictly newer
    /// proven `(timestamp_ms, node_id, origin_seq)` tuple. Base tuples still
    /// order independently; equal legacy tuples do not silently replace.
    pub fn upsert(&self, object_id: &str, version: &VersionRecord) -> Result<bool> {
        self.upsert_with_equal_tuple_replacement(object_id, version, false)
    }

    /// Atomically apply the object-version evidence produced by one committed
    /// oplog receipt batch. Empty batches and config-only receipts are explicit
    /// no-ops because they contain no per-object conflict state.
    pub fn apply_receipts(&self, receipts: &[crate::index::oplog::OpLogReceipt]) -> Result<usize> {
        self.apply_receipts_with_hook(receipts, |_| Ok(()))
    }

    pub(crate) fn apply_receipts_with_hook(
        &self,
        receipts: &[crate::index::oplog::OpLogReceipt],
        after_receipt_statement: impl FnMut(usize) -> Result<()>,
    ) -> Result<usize> {
        self.apply_receipts_and_tasks_with_hook(receipts, &[], &[], None, after_receipt_statement)
    }

    /// Apply one committed batch in one transaction: object versions, the
    /// finalized-admission evidence, and one `client_tasks` row per finished
    /// record-write task (a row means published: the task read after a restart
    /// answers from it). With `bound`, the store counts the rows it inserted
    /// since its last trim and trims to `bound.keep` in the commit that brings
    /// the count to `bound.every`: no commit walks the table otherwise.
    pub(crate) fn apply_receipts_and_tasks_with_hook(
        &self,
        receipts: &[crate::index::oplog::OpLogReceipt],
        finalized_task_ids: &[&str],
        client_tasks: &[ClientTaskRow],
        bound: Option<ClientTaskBound>,
        mut after_receipt_statement: impl FnMut(usize) -> Result<()>,
    ) -> Result<usize> {
        if finalized_task_ids.is_empty()
            && client_tasks.is_empty()
            && !receipts.iter().any(|receipt| receipt.object_id.is_some())
        {
            return Ok(0);
        }

        let transaction = self.connection.unchecked_transaction()?;
        for task_id in finalized_task_ids {
            transaction.execute(
                "INSERT OR IGNORE INTO finalized_write_tasks (task_id) VALUES (?1)",
                [task_id],
            )?;
        }
        // VM steps of the client task statements: what a test counts as rows walked.
        let mut steps = 0_i64;
        let vm_steps = |statement: &rusqlite::Statement<'_>| {
            i64::from(statement.get_status(rusqlite::StatementStatus::VmStep))
        };
        if !client_tasks.is_empty() {
            let mut insert = transaction.prepare(
                "INSERT OR REPLACE INTO client_tasks (number, last_seq) VALUES (?1, ?2)",
            )?;
            for row in client_tasks {
                insert.execute(params![
                    row.number,
                    i64::try_from(row.last_seq).unwrap_or(i64::MAX)
                ])?;
            }
            steps += vm_steps(&insert);
        }
        if let Some(bound) = bound.filter(|_| !client_tasks.is_empty()) {
            // The count lives beside the rows, so a queue start or a restart
            // never walks the table to learn whether a trim is due.
            let mut count = transaction.prepare(
                "INSERT INTO client_task_trim (id, since_trim) VALUES (0, ?1)
                 ON CONFLICT (id) DO UPDATE SET since_trim = since_trim + excluded.since_trim
                 RETURNING since_trim",
            )?;
            let since: i64 = count.query_row([client_tasks.len() as i64], |row| row.get(0))?;
            steps += vm_steps(&count);
            if since >= i64::try_from(bound.every).unwrap_or(i64::MAX) {
                // Numbers in one table only grow (the allocator floor), so the
                // lowest are the oldest.
                let mut trim = transaction.prepare(
                    "DELETE FROM client_tasks WHERE number <= (
                        SELECT number FROM client_tasks ORDER BY number DESC LIMIT 1 OFFSET ?1
                    )",
                )?;
                trim.execute([i64::try_from(bound.keep).unwrap_or(i64::MAX)])?;
                steps += vm_steps(&trim);
                transaction.execute(
                    "UPDATE client_task_trim SET since_trim = 0 WHERE id = 0",
                    [],
                )?;
            }
        }
        #[cfg(test)]
        if let Some(path) = transaction.path() {
            *CLIENT_TASK_VM_STEPS.entry(PathBuf::from(path)).or_default() += steps;
        }
        #[cfg(not(test))]
        let _ = steps;
        let mut changed_rows = 0;
        let mut receipt_statement_count = 0;
        for receipt in receipts {
            let Some(object_id) = receipt.object_id.as_deref() else {
                continue;
            };
            let version = VersionRecord::new(
                receipt.timestamp_ms,
                &receipt.node_id,
                receipt.is_tombstone,
                receipt.seq,
            )
            .with_origin_evidence(receipt.origin_seq, receipt.effect_digest);
            let changed = match read_version_record(&transaction, object_id)? {
                Some(existing) => match version.compare_replication_proof(&existing) {
                    VersionProofComparison::Newer => {
                        execute_version_upsert(&transaction, object_id, &version, false)?
                    }
                    VersionProofComparison::Older | VersionProofComparison::Exact => false,
                    VersionProofComparison::Ambiguous => {
                        return Err(VersionStoreError::AmbiguousProof(format!(
                            "object {object_id} has conflicting equal origin evidence"
                        )));
                    }
                },
                None => execute_version_upsert(&transaction, object_id, &version, false)?,
            };
            changed_rows += usize::from(changed);
            receipt_statement_count += 1;
            after_receipt_statement(receipt_statement_count)?;
        }
        #[cfg(all(feature = "s3-snapshots", any(test, feature = "fault-injection")))]
        if !client_tasks.is_empty() {
            task_sync_checkpoint()?;
        }
        transaction.commit()?;
        Ok(changed_rows)
    }

    pub(crate) fn contains_finalized_task(&self, task_id: &str) -> Result<bool> {
        self.connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM finalized_write_tasks WHERE task_id = ?1
                )",
                [task_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub(crate) fn remove_finalized_tasks(&self, task_ids: &[&str]) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        for task_id in task_ids {
            transaction.execute(
                "DELETE FROM finalized_write_tasks WHERE task_id = ?1",
                [task_id],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn clear_finalized_tasks(&self) -> Result<()> {
        self.connection
            .execute("DELETE FROM finalized_write_tasks", [])?;
        Ok(())
    }

    fn upsert_with_equal_tuple_replacement(
        &self,
        object_id: &str,
        version: &VersionRecord,
        replace_equal_tuple: bool,
    ) -> Result<bool> {
        execute_version_upsert(&self.connection, object_id, version, replace_equal_tuple)
    }

    pub fn get(&self, object_id: &str) -> Result<Option<VersionRecord>> {
        read_version_record(&self.connection, object_id)
    }

    /// Merge destination-generation evidence into a staged generation.
    ///
    /// The newer proven conflict tuple wins. Exactly equal proof takes the destination row
    /// because `oplog_seq` belongs to the destination oplog's local sequence
    /// domain, which replacement publication installs alongside this store. Any
    /// staged-winning row is restamped at the replacement watermark for the same
    /// destination-local reason.
    pub fn merge_destination_evidence(
        &self,
        destination: &Self,
        staged_winner_oplog_seq: u64,
    ) -> Result<()> {
        self.merge_evidence(destination, staged_winner_oplog_seq, false, None)
    }

    /// Atomically align ordered replacement effects and the destination's
    /// retained task history. Staging's own task numbers are never public.
    pub(crate) fn merge_replacement_evidence(
        &self,
        destination: &Self,
        watermark: u64,
        cut: Option<&crate::index::oplog::OpLogReceipt>,
    ) -> Result<()> {
        self.merge_evidence(destination, watermark, true, cut)
    }

    /// Apply newly replayed ordered effects. Record and clear receipts use canonical
    /// destination floors; record-only batches still visit only changed ids.
    pub(crate) fn apply_replacement_prefix_receipts(
        &self,
        destination_path: &Path,
        receipts: &[crate::index::oplog::OpLogReceipt],
        clear_stamps: &mut ReplacementClearStamps,
    ) -> Result<()> {
        let native = Self::native_replacement_floor(destination_path, receipts)?;
        let transaction = self.connection.unchecked_transaction()?;
        Self::apply_replacement_receipts_transaction(
            &transaction,
            receipts,
            native.as_ref(),
            clear_stamps,
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn native_replacement_floor(
        destination_path: &Path,
        receipts: &[crate::index::oplog::OpLogReceipt],
    ) -> Result<Option<Self>> {
        if receipts.is_empty() {
            return Ok(None);
        }
        // Like task reads, open an existing file without CREATE or schema work.
        // A retired destination must not be recreated by private preparation.
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(Self::database_path(destination_path), flags)?;
        Ok(Some(Self { connection }))
    }

    fn apply_replacement_receipts_transaction(
        transaction: &rusqlite::Transaction<'_>,
        receipts: &[crate::index::oplog::OpLogReceipt],
        native: Option<&Self>,
        clear_stamps: &mut ReplacementClearStamps,
    ) -> Result<()> {
        for receipt in receipts {
            if let Some(id) = &receipt.object_id {
                let version = VersionRecord::new(
                    receipt.timestamp_ms,
                    &receipt.node_id,
                    receipt.is_tombstone,
                    receipt.seq,
                )
                .with_origin_evidence(receipt.origin_seq, receipt.effect_digest);
                let canonical = native.map(|native| native.get(id)).transpose()?.flatten();
                let previous = read_version_record(transaction, id)?;
                let version = clear_stamps.record_version(
                    id,
                    version,
                    canonical.as_ref(),
                    previous.as_ref(),
                )?;
                // This is an ordered effect, never an LWW contender. The
                // existing upsert helper only permits equal-tuple replacement;
                // remove this private row in the same transaction first.
                transaction
                    .prepare_cached("DELETE FROM object_versions WHERE object_id=?1")?
                    .execute([id])?;
                execute_version_upsert(transaction, id, &version, true)?;
            } else {
                // A clear is prepared outside admission. The final owner sends
                // a late clear back through that preparation pass instead.
                clear_stamps.remember(receipt);
                let mut select =
                    transaction.prepare("SELECT object_id,tombstone FROM object_versions")?;
                let ids = select
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(select);
                for (id, tombstone) in ids {
                    let previous = native
                        .expect("clear receipts require the canonical destination")
                        .get(&id)?;
                    let erased = if tombstone {
                        read_version_record(transaction, &id)?
                    } else {
                        None
                    };
                    let version = clear_stamps.cleared_version(
                        &id,
                        receipt,
                        previous.as_ref(),
                        erased.as_ref(),
                    );
                    transaction
                        .prepare_cached("DELETE FROM object_versions WHERE object_id=?1")?
                        .execute([&id])?;
                    execute_version_upsert(transaction, &id, &version, true)?;
                }
            }
        }
        Ok(())
    }

    /// One set-based task copy at the final watermark, using the current live
    /// database rather than a connection that could name a retired generation.
    /// Preparing once per table avoids a statement compilation for every row.
    pub(crate) fn finish_replacement_evidence(
        &self,
        destination_path: &Path,
        watermark: u64,
        receipts: &[crate::index::oplog::OpLogReceipt],
        clear_stamps: &mut ReplacementClearStamps,
    ) -> Result<()> {
        if receipts.iter().any(|receipt| receipt.object_id.is_none()) {
            return Err(VersionStoreError::AmbiguousProof(
                "clear requires private prefix preparation".into(),
            ));
        }
        let native = Self::native_replacement_floor(destination_path, receipts)?;
        self.connection.execute(
            "ATTACH DATABASE ?1 AS replacement_destination",
            [Self::database_path(destination_path)
                .to_string_lossy()
                .as_ref()],
        )?;
        let result = (|| -> Result<()> {
            let transaction = self.connection.unchecked_transaction()?;
            Self::apply_replacement_receipts_transaction(
                &transaction,
                receipts,
                native.as_ref(),
                clear_stamps,
            )?;
            transaction.execute("DELETE FROM client_tasks", [])?;
            transaction.prepare_cached("INSERT INTO client_tasks(number,last_seq) SELECT number,last_seq FROM replacement_destination.client_tasks WHERE last_seq>=0 AND last_seq<=?1")?
                .execute([i64::try_from(watermark).unwrap_or(i64::MAX)])?;
            transaction.execute("DELETE FROM client_task_trim", [])?;
            transaction.prepare_cached("INSERT INTO client_task_trim(id,since_trim) SELECT id,since_trim FROM replacement_destination.client_task_trim")?.execute([])?;
            transaction.execute("DELETE FROM finalized_write_tasks", [])?;
            transaction.prepare_cached("INSERT INTO finalized_write_tasks(task_id) SELECT task_id FROM replacement_destination.finalized_write_tasks")?.execute([])?;
            transaction.commit()?;
            Ok(())
        })();
        // Cached statements can retain an attached database's schema.
        self.connection.flush_prepared_statement_cache();
        let detach = self
            .connection
            .execute("DETACH DATABASE replacement_destination", []);
        result?;
        detach?;
        Ok(())
    }

    fn merge_evidence(
        &self,
        destination: &Self,
        staged_winner_oplog_seq: u64,
        overlay: bool,
        cut: Option<&crate::index::oplog::OpLogReceipt>,
    ) -> Result<()> {
        let staged_coordinate = if overlay {
            cut.map_or(0, |cut| cut.seq)
        } else {
            staged_winner_oplog_seq
        };
        let mut destination_versions = destination.read_all()?;
        let mut merged_versions = BTreeMap::new();

        // Resolve every semantic conflict before opening the write transaction.
        // An ambiguous row therefore cannot restamp any unrelated staged row.
        for (object_id, staged_record) in self.read_all()? {
            let winner = match destination_versions.remove(&object_id) {
                // This proof erases the old native effect; the copied body stays staged.
                Some(native) if overlay => match cut {
                    Some(cut) => VersionRecord::cleared_over(&object_id, cut, Some(&native)),
                    None => staged_record.with_oplog_seq(staged_coordinate),
                },
                Some(destination_record) => {
                    match staged_record.compare_replication_proof(&destination_record) {
                        VersionProofComparison::Newer => {
                            staged_record.with_oplog_seq(staged_coordinate)
                        }
                        VersionProofComparison::Older | VersionProofComparison::Exact => {
                            destination_record
                        }
                        VersionProofComparison::Ambiguous => {
                            return Err(VersionStoreError::AmbiguousProof(format!(
                                "object {object_id} differs at an equal origin tuple"
                            )));
                        }
                    }
                }
                None => staged_record.with_oplog_seq(staged_coordinate),
            };
            merged_versions.insert(object_id, winner);
        }
        if overlay {
            if let Some(cut) = cut {
                for (id, previous) in destination_versions {
                    merged_versions.insert(
                        id.clone(),
                        VersionRecord::cleared_over(&id, cut, Some(&previous)),
                    );
                }
            }
            // A zero cut proves an originally empty destination. Its current
            // rows all belong to the window and are restored by ordered replay.
        } else {
            merged_versions.extend(destination_versions);
        }

        let tasks = if overlay {
            let mut read=destination.connection.prepare("SELECT number,last_seq FROM client_tasks WHERE last_seq >= 0 AND last_seq <= ?1 ORDER BY number DESC")?;
            let rows = read.query_map(
                params![i64::try_from(staged_winner_oplog_seq).unwrap_or(i64::MAX)],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let trim_progress: Option<i64> = if overlay {
            destination
                .connection
                .query_row(
                    "SELECT since_trim FROM client_task_trim WHERE id = 0",
                    [],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            None
        };
        let finalized = if overlay {
            let mut read = destination
                .connection
                .prepare("SELECT task_id FROM finalized_write_tasks")?;
            let rows = read.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let transaction = self.connection.unchecked_transaction()?;
        if overlay {
            // The complete winner map was certified above; an ordinary LWW
            // upsert here would silently undo the ordered overlay.
            transaction.execute("DELETE FROM object_versions", [])?;
            transaction.execute("DELETE FROM client_tasks", [])?;
            transaction.execute("DELETE FROM client_task_trim", [])?;
            transaction.execute("DELETE FROM finalized_write_tasks", [])?;
            if let Some(progress) = trim_progress {
                transaction.execute(
                    "INSERT INTO client_task_trim(id,since_trim) VALUES(0,?1)",
                    [progress],
                )?;
            }
            for (number, last_seq) in tasks {
                transaction.execute(
                    "INSERT INTO client_tasks(number,last_seq) VALUES (?1,?2)",
                    params![number, last_seq],
                )?;
            }
            for task in finalized {
                transaction.execute(
                    "INSERT INTO finalized_write_tasks(task_id) VALUES (?1)",
                    [task],
                )?;
            }
        }
        for (object_id, record) in merged_versions {
            execute_version_upsert(&transaction, &object_id, &record, true)?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Resolve every legacy NULL proof from one strict retained-oplog inventory.
    pub(crate) fn resolve_legacy_proofs_from_retained_entries(
        &self,
        retained: &BTreeMap<u64, crate::index::oplog::OpLogEntry>,
    ) -> Result<usize> {
        let mut resolved = Vec::new();
        for (object_id, record) in self.read_all()? {
            match (record.origin_seq, record.effect_digest) {
                (Some(_), Some(_)) => continue,
                (Some(_), None) | (None, Some(_)) => {
                    return Err(VersionStoreError::AmbiguousProof(format!(
                        "object {object_id} has partial origin proof"
                    )));
                }
                (None, None) => {}
            }
            let entry = retained
                .get(&record.oplog_seq)
                .ok_or_else(|| missing_retained_proof(&object_id))?;
            let expected_op = if record.tombstone { "delete" } else { "upsert" };
            if entry.op_type != expected_op
                || entry.timestamp_ms != record.timestamp_ms
                || entry.node_id != record.node_id
                || crate::index::oplog::payload_object_id(&entry.payload).as_deref()
                    != Some(object_id.as_str())
            {
                return Err(missing_retained_proof(&object_id));
            }
            let origin_seq = crate::index::oplog::replication_origin_seq(&entry.payload)
                .map_err(|error| retained_proof_error(&object_id, error))?
                .ok_or_else(|| missing_retained_proof(&object_id))?;
            let effect_digest =
                crate::index::oplog::operation_effect_digest(&entry.op_type, &entry.payload)
                    .ok_or_else(|| missing_retained_proof(&object_id))?;
            resolved.push((
                object_id,
                record.with_origin_proof(origin_seq, effect_digest),
            ));
        }
        if resolved.is_empty() {
            return Ok(0);
        }
        let transaction = self.connection.unchecked_transaction()?;
        for (object_id, record) in &resolved {
            let timestamp_ms = encode_u64(record.timestamp_ms);
            let oplog_seq = encode_u64(record.oplog_seq);
            let origin_seq = encode_u64(
                record
                    .origin_seq
                    .expect("resolved legacy proof always has an origin sequence"),
            );
            let effect_digest = record
                .effect_digest
                .expect("resolved legacy proof always has an effect digest");
            let changed = transaction.execute(
                "UPDATE object_versions SET origin_seq = ?1, effect_digest = ?2
                 WHERE object_id = ?3
                   AND timestamp_ms = ?4
                   AND node_id = ?5
                   AND tombstone = ?6
                   AND oplog_seq = ?7
                   AND origin_seq IS NULL
                   AND effect_digest IS NULL",
                params![
                    origin_seq.as_slice(),
                    effect_digest.as_slice(),
                    object_id,
                    timestamp_ms.as_slice(),
                    record.node_id,
                    record.tombstone,
                    oplog_seq.as_slice(),
                ],
            )?;
            if changed != 1 {
                return Err(VersionStoreError::AmbiguousProof(format!(
                    "object {object_id} changed during legacy proof resolution"
                )));
            }
        }
        transaction.commit()?;
        Ok(resolved.len())
    }

    fn read_all(&self) -> Result<BTreeMap<String, VersionRecord>> {
        let mut rows = self.connection.prepare(
            "SELECT object_id, timestamp_ms, node_id, tombstone, oplog_seq,
                    origin_seq, effect_digest
             FROM object_versions",
        )?;
        let versions = rows.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row_to_version_record(row, 1)?))
        })?;
        let mut records = BTreeMap::new();
        for version in versions {
            let (object_id, record) = version?;
            records.insert(object_id, record);
        }
        Ok(records)
    }
}

fn retained_proof_error(object_id: &str, error: impl std::fmt::Display) -> VersionStoreError {
    VersionStoreError::AmbiguousProof(format!(
        "object {object_id} retained oplog proof is unreadable: {error}"
    ))
}

fn missing_retained_proof(object_id: &str) -> VersionStoreError {
    VersionStoreError::AmbiguousProof(format!(
        "object {object_id} has legacy NULL proof without exact retained oplog evidence"
    ))
}

fn read_version_record(connection: &Connection, object_id: &str) -> Result<Option<VersionRecord>> {
    connection
        .query_row(
            "SELECT timestamp_ms, node_id, tombstone, oplog_seq,
                    origin_seq, effect_digest
             FROM object_versions
             WHERE object_id = ?1",
            [object_id],
            |row| row_to_version_record(row, 0),
        )
        .optional()
        .map_err(Into::into)
}

fn execute_version_upsert(
    connection: &Connection,
    object_id: &str,
    version: &VersionRecord,
    replace_equal_tuple: bool,
) -> Result<bool> {
    let timestamp_ms = encode_u64(version.timestamp_ms);
    let oplog_seq = encode_u64(version.oplog_seq);
    let origin_seq = version.origin_seq.map(encode_u64);
    let changed = connection.execute(
        "INSERT INTO object_versions (
            object_id, timestamp_ms, node_id, tombstone, oplog_seq,
            origin_seq, effect_digest
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(object_id) DO UPDATE SET
            timestamp_ms = excluded.timestamp_ms,
            node_id = excluded.node_id,
            tombstone = excluded.tombstone,
            oplog_seq = excluded.oplog_seq,
            origin_seq = excluded.origin_seq,
            effect_digest = excluded.effect_digest
        WHERE excluded.timestamp_ms > object_versions.timestamp_ms
            OR (
                excluded.timestamp_ms = object_versions.timestamp_ms
                AND (
                    excluded.node_id > object_versions.node_id
                    OR (
                        excluded.node_id = object_versions.node_id
                        AND (
                            (
                                excluded.origin_seq IS NOT NULL
                                AND object_versions.origin_seq IS NOT NULL
                                AND excluded.origin_seq > object_versions.origin_seq
                            )
                            OR (
                                ?8
                                AND (
                                    (
                                        excluded.origin_seq IS NULL
                                        AND object_versions.origin_seq IS NULL
                                    )
                                    OR excluded.origin_seq = object_versions.origin_seq
                                )
                            )
                        )
                    )
                )
            )",
        params![
            object_id,
            timestamp_ms.as_slice(),
            version.node_id,
            version.tombstone,
            oplog_seq.as_slice(),
            origin_seq.as_ref().map(|value| value.as_slice()),
            version.effect_digest.as_ref().map(|value| value.as_slice()),
            replace_equal_tuple
        ],
    )?;
    Ok(changed == 1)
}

fn encode_u64(value: u64) -> [u8; 8] {
    value.to_be_bytes()
}

fn row_to_version_record(
    row: &Row<'_>,
    first_field_index: usize,
) -> rusqlite::Result<VersionRecord> {
    Ok(VersionRecord {
        timestamp_ms: decode_u64(row, first_field_index)?,
        node_id: row.get(first_field_index + 1)?,
        tombstone: row.get(first_field_index + 2)?,
        oplog_seq: decode_u64(row, first_field_index + 3)?,
        origin_seq: decode_optional_u64(row, first_field_index + 4)?,
        effect_digest: decode_optional_digest(row, first_field_index + 5)?,
    })
}

fn ensure_nullable_column(connection: &Connection, name: &str, sql_type: &str) -> Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(object_versions)")?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for column in columns {
        if column? == name {
            return Ok(());
        }
    }
    drop(statement);
    connection.execute(
        &format!("ALTER TABLE object_versions ADD COLUMN {name} {sql_type}"),
        [],
    )?;
    Ok(())
}

fn decode_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    match row.get_ref(index)? {
        ValueRef::Blob(bytes) if bytes.len() == 8 => Ok(u64::from_be_bytes(
            bytes.try_into().expect("length checked"),
        )),
        ValueRef::Integer(value) if value >= 0 => Ok(value as u64),
        value => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            value.data_type(),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "version-store u64 value must be an 8-byte blob or non-negative integer",
            )),
        )),
    }
}

fn decode_optional_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) if bytes.len() == 8 => Ok(Some(u64::from_be_bytes(
            bytes.try_into().expect("length checked"),
        ))),
        ValueRef::Integer(value) if value >= 0 => Ok(Some(value as u64)),
        value => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            value.data_type(),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "version-store optional u64 value must be NULL, an 8-byte blob, or a non-negative integer",
            )),
        )),
    }
}

fn decode_optional_digest(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<[u8; 32]>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) if bytes.len() == 32 => {
            Ok(Some(bytes.try_into().expect("length checked")))
        }
        value => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            value.data_type(),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "version-store effect digest must be NULL or a 32-byte blob",
            )),
        )),
    }
}

/// A fault-build-only handoff while the client-task transaction is awaiting its
/// commit. Tests arm it after seeding the index and always release it in cleanup.
#[cfg(all(feature = "s3-snapshots", any(test, feature = "fault-injection")))]
fn task_sync_checkpoint() -> Result<()> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_TASK_SYNC_GATE") else {
        return Ok(());
    };
    let path = PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return Ok(());
    }
    std::fs::write(
        path.with_extension("reached"),
        b"task transaction before commit",
    )?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !path.with_extension("release").exists() {
        if std::time::Instant::now() >= deadline {
            return Err(VersionStoreError::Injected(
                "task sync checkpoint not released".into(),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{VersionRecord, VersionStore};
    use crate::index::oplog::OpLogReceipt;
    use tempfile::TempDir;

    #[test]
    fn revision_version_store_publication_uses_full_sync() {
        let root = tempfile::tempdir().unwrap();
        let store = VersionStore::open(root.path()).unwrap();
        let synchronous: i64 = store
            .connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        let journal: String = store
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2);
        assert_eq!(journal, "delete");
    }

    fn assert_record(store: &VersionStore, expected: &VersionRecord) {
        assert_eq!(
            store.get("object-1").unwrap().as_ref(),
            Some(expected),
            "stored row must exactly match the winning tuple and its metadata"
        );
    }

    fn receipt(
        seq: u64,
        object_id: Option<&str>,
        timestamp_ms: u64,
        node_id: &str,
        is_tombstone: bool,
    ) -> OpLogReceipt {
        OpLogReceipt {
            seq,
            object_id: object_id.map(str::to_string),
            timestamp_ms,
            node_id: node_id.to_string(),
            is_tombstone,
            origin_seq: object_id.map(|_| seq),
            effect_digest: object_id.map(|_| [seq as u8; 32]),
        }
    }

    #[test]
    fn receipt_batch_is_atomic_and_rolls_back_all_rows_on_error() {
        let temp_dir = TempDir::new().unwrap();
        let store = VersionStore::open(temp_dir.path()).unwrap();
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER reject_second_receipt
                 BEFORE INSERT ON object_versions
                 WHEN NEW.object_id = 'reject-me'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected receipt failure');
                 END;",
            )
            .unwrap();

        let result = store.apply_receipts(&[
            receipt(1, Some("would-be-partial"), 1000, "node-a", false),
            receipt(2, Some("reject-me"), 2000, "node-b", true),
        ]);

        assert!(
            result.is_err(),
            "the injected second-row failure must surface"
        );
        assert_eq!(
            store.get("would-be-partial").unwrap(),
            None,
            "the first row must roll back with the failed receipt transaction"
        );
        assert_eq!(store.get("reject-me").unwrap(), None);
    }

    #[test]
    fn replacement_base_tombstones_destination_only_records_at_the_cut() {
        let staged_dir = TempDir::new().unwrap();
        let live_dir = TempDir::new().unwrap();
        let staged = VersionStore::open(staged_dir.path()).unwrap();
        let live = VersionStore::open(live_dir.path()).unwrap();
        live.upsert(
            "old_generation",
            &VersionRecord::new(100, "source", false, 1).with_origin_proof(1, [1; 32]),
        )
        .unwrap();
        staged
            .merge_replacement_evidence(&live, 2, Some(&receipt(2, None, 200, "source", true)))
            .unwrap();
        let removed = staged.get("old_generation").unwrap().unwrap();
        assert!(
            removed.tombstone,
            "a replaced-away body must not keep live conflict evidence"
        );
        assert_eq!(removed.oplog_seq, 2);
        assert_eq!(
            removed,
            VersionRecord::new(200, "source", true, 2).with_origin_proof(
                2,
                crate::index::oplog::delete_effect_digest("old_generation")
            )
        );
        assert!(
            !staged
                .upsert(
                    "old_generation",
                    &VersionRecord::new(150, "source", false, 3).with_origin_proof(3, [3; 32])
                )
                .unwrap(),
            "a pre-cut delivery must not resurrect the removed record"
        );
        assert!(
            staged
                .upsert(
                    "old_generation",
                    &VersionRecord::new(300, "source", false, 4).with_origin_proof(4, [4; 32])
                )
                .unwrap(),
            "a newer replicated write can create the record again"
        );
    }

    #[test]
    fn identical_receipt_batch_replay_is_idempotent() {
        let temp_dir = TempDir::new().unwrap();
        let store = VersionStore::open(temp_dir.path()).unwrap();
        let receipts = [
            receipt(7, Some("object-1"), 7000, "node-a", false),
            receipt(8, Some("object-2"), 8000, "node-b", true),
        ];

        assert_eq!(store.apply_receipts(&receipts).unwrap(), 2);
        assert_eq!(store.apply_receipts(&receipts).unwrap(), 0);
        assert_eq!(
            store.get("object-1").unwrap(),
            Some(VersionRecord::new(7000, "node-a", false, 7).with_origin_proof(7, [7; 32]))
        );
        assert_eq!(
            store.get("object-2").unwrap(),
            Some(VersionRecord::new(8000, "node-b", true, 8).with_origin_proof(8, [8; 32]))
        );
    }

    #[test]
    fn empty_and_config_only_receipt_batches_are_explicit_noops() {
        let temp_dir = TempDir::new().unwrap();
        let store = VersionStore::open(temp_dir.path()).unwrap();

        assert_eq!(store.apply_receipts(&[]).unwrap(), 0);
        assert_eq!(
            store
                .apply_receipts(&[receipt(1, None, 1000, "node-a", false)])
                .unwrap(),
            0
        );
        assert!(
            store.read_all().unwrap().is_empty(),
            "receipts without an object ID must not fabricate version rows"
        );
    }

    #[test]
    fn version_store_replaces_row_only_for_strictly_newer_tuple() {
        let temp_dir = TempDir::new().unwrap();
        let store = VersionStore::open(temp_dir.path()).unwrap();
        let initial = VersionRecord::new(100, "node-b", false, 7);
        assert!(store.upsert("object-1", &initial).unwrap());
        assert_record(&store, &initial);

        let newer_timestamp = VersionRecord::new(101, "node-a", true, 8);
        assert!(store.upsert("object-1", &newer_timestamp).unwrap());
        assert_record(&store, &newer_timestamp);

        let older_timestamp = VersionRecord::new(99, "node-z", false, 9);
        assert!(!store.upsert("object-1", &older_timestamp).unwrap());
        assert_record(&store, &newer_timestamp);

        let higher_node_id = VersionRecord::new(101, "node-z", false, 10);
        assert!(store.upsert("object-1", &higher_node_id).unwrap());
        assert_record(&store, &higher_node_id);

        let lower_node_id = VersionRecord::new(101, "node-y", true, 11);
        assert!(!store.upsert("object-1", &lower_node_id).unwrap());
        assert_record(&store, &higher_node_id);

        let identical_tuple_different_metadata = VersionRecord::new(101, "node-z", true, 12);
        assert!(!store
            .upsert("object-1", &identical_tuple_different_metadata)
            .unwrap());
        assert_record(&store, &higher_node_id);
    }

    #[test]
    fn version_store_rows_survive_reopen() {
        let temp_dir = TempDir::new().unwrap();
        let first = VersionRecord::new(42, "node-a", false, 3);
        let second = VersionRecord::new(84, "node-b", true, 9);

        {
            let store = VersionStore::open(temp_dir.path()).unwrap();
            assert!(store.upsert("object-1", &first).unwrap());
            assert!(store.upsert("object-2", &second).unwrap());
        }

        let reopened = VersionStore::open(temp_dir.path()).unwrap();
        assert_eq!(reopened.get("object-1").unwrap(), Some(first));
        assert_eq!(reopened.get("object-2").unwrap(), Some(second));
        assert_eq!(reopened.get("missing").unwrap(), None);
    }

    #[test]
    fn replication_origin_proof_old_schema_rows_migrate_with_null_proof() {
        let temp_dir = TempDir::new().unwrap();
        let database_path = VersionStore::database_path(temp_dir.path());
        std::fs::create_dir_all(database_path.parent().unwrap()).unwrap();
        let legacy_connection = rusqlite::Connection::open(&database_path).unwrap();
        legacy_connection
            .execute_batch(
                "CREATE TABLE object_versions (
                    object_id TEXT PRIMARY KEY NOT NULL,
                    timestamp_ms BLOB NOT NULL,
                    node_id TEXT NOT NULL,
                    tombstone INTEGER NOT NULL,
                    oplog_seq BLOB NOT NULL
                );",
            )
            .unwrap();
        legacy_connection
            .execute(
                "INSERT INTO object_versions (
                    object_id, timestamp_ms, node_id, tombstone, oplog_seq
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    "legacy-object",
                    42_u64.to_be_bytes().as_slice(),
                    "legacy-node",
                    false,
                    7_u64.to_be_bytes().as_slice()
                ],
            )
            .unwrap();
        drop(legacy_connection);

        let store = VersionStore::open(temp_dir.path()).unwrap();
        let columns = store
            .connection
            .prepare("PRAGMA table_info(object_versions)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(columns.iter().any(|column| column == "origin_seq"));
        assert!(columns.iter().any(|column| column == "effect_digest"));

        let proof = store
            .connection
            .query_row(
                "SELECT origin_seq, effect_digest
                 FROM object_versions
                 WHERE object_id = 'legacy-object'",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<Vec<u8>>>(0)?,
                        row.get::<_, Option<Vec<u8>>>(1)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(proof, (None, None));
        let legacy = store.get("legacy-object").unwrap().unwrap();
        assert_eq!(legacy.origin_seq, None);
        assert_eq!(legacy.effect_digest, None);
    }

    #[test]
    fn replication_origin_proof_higher_source_seq_wins_equal_base_tuple() {
        let temp_dir = TempDir::new().unwrap();
        let store = VersionStore::open(temp_dir.path()).unwrap();
        let lower = VersionRecord::new(100, "node-a", false, 1).with_origin_proof(40, [0x40; 32]);
        let higher = VersionRecord::new(100, "node-a", true, 2).with_origin_proof(41, [0x41; 32]);

        assert!(store.upsert("object-1", &lower).unwrap());
        assert!(store.upsert("object-1", &higher).unwrap());
        assert!(!store.upsert("object-1", &lower).unwrap());
        assert_eq!(store.get("object-1").unwrap(), Some(higher));
    }

    #[test]
    fn replication_origin_proof_destination_restamp_preserves_source_proof() {
        let staged_dir = TempDir::new().unwrap();
        let destination_dir = TempDir::new().unwrap();
        let staged = VersionStore::open(staged_dir.path()).unwrap();
        let destination = VersionStore::open(destination_dir.path()).unwrap();
        let staged_newer =
            VersionRecord::new(100, "node-a", false, 3).with_origin_proof(9, [0x55; 32]);
        let destination_older =
            VersionRecord::new(100, "node-a", true, 7).with_origin_proof(8, [0x44; 32]);
        assert!(staged.upsert("object-1", &staged_newer).unwrap());
        assert!(destination.upsert("object-1", &destination_older).unwrap());

        staged.merge_destination_evidence(&destination, 99).unwrap();

        assert_eq!(
            staged.get("object-1").unwrap(),
            Some(staged_newer.with_oplog_seq(99))
        );
    }

    #[test]
    fn replication_origin_proof_generation_merge_rejects_ambiguous_equal_proof_atomically() {
        let cases = [
            (
                VersionRecord::new(100, "node-a", false, 1).with_origin_proof(17, [0x11; 32]),
                VersionRecord::new(100, "node-a", true, 9).with_origin_proof(17, [0x22; 32]),
                "tombstone and digest mismatch",
            ),
            (
                VersionRecord::new(100, "node-a", false, 1),
                VersionRecord::new(100, "node-a", false, 9).with_origin_proof(17, [0x11; 32]),
                "legacy staged proof against proven destination",
            ),
            (
                VersionRecord::new(100, "node-a", false, 1).with_origin_proof(17, [0x11; 32]),
                VersionRecord::new(100, "node-a", false, 9),
                "proven staged proof against legacy destination",
            ),
        ];

        for (staged_conflict, destination_conflict, case) in cases {
            let staged_dir = TempDir::new().unwrap();
            let destination_dir = TempDir::new().unwrap();
            let staged = VersionStore::open(staged_dir.path()).unwrap();
            let destination = VersionStore::open(destination_dir.path()).unwrap();
            let staged_would_restamp =
                VersionRecord::new(300, "node-z", false, 2).with_origin_proof(30, [0x30; 32]);
            let destination_older =
                VersionRecord::new(299, "node-z", true, 8).with_origin_proof(29, [0x29; 32]);

            assert!(staged.upsert("conflict", &staged_conflict).unwrap());
            assert!(staged
                .upsert("would-restamp", &staged_would_restamp)
                .unwrap());
            assert!(destination
                .upsert("conflict", &destination_conflict)
                .unwrap());
            assert!(destination
                .upsert("would-restamp", &destination_older)
                .unwrap());

            let error = staged
                .merge_destination_evidence(&destination, 99)
                .expect_err("ambiguous equal proof must refuse generation publication");

            assert!(
                error.to_string().contains("ambiguous"),
                "{case} must produce an explicit ambiguity error: {error}"
            );
            assert_eq!(
                staged.get("conflict").unwrap(),
                Some(staged_conflict),
                "{case} must leave the conflicting staged row unchanged"
            );
            assert_eq!(
                staged.get("would-restamp").unwrap(),
                Some(staged_would_restamp),
                "{case} must fail before restamping any other staged row"
            );
        }
    }

    #[test]
    fn replication_origin_proof_generation_merge_accepts_exact_proof_and_restamps() {
        let staged_dir = TempDir::new().unwrap();
        let destination_dir = TempDir::new().unwrap();
        let staged = VersionStore::open(staged_dir.path()).unwrap();
        let destination = VersionStore::open(destination_dir.path()).unwrap();
        let exact_staged =
            VersionRecord::new(100, "node-a", false, 1).with_origin_proof(17, [0x11; 32]);
        let exact_destination =
            VersionRecord::new(100, "node-a", false, 9).with_origin_proof(17, [0x11; 32]);
        let staged_newer =
            VersionRecord::new(300, "node-z", false, 2).with_origin_proof(30, [0x30; 32]);
        let destination_older =
            VersionRecord::new(299, "node-z", true, 8).with_origin_proof(29, [0x29; 32]);

        assert!(staged.upsert("exact", &exact_staged).unwrap());
        assert!(staged.upsert("staged-newer", &staged_newer).unwrap());
        assert!(destination.upsert("exact", &exact_destination).unwrap());
        assert!(destination
            .upsert("staged-newer", &destination_older)
            .unwrap());

        staged.merge_destination_evidence(&destination, 99).unwrap();

        assert_eq!(staged.get("exact").unwrap(), Some(exact_destination));
        assert_eq!(
            staged.get("staged-newer").unwrap(),
            Some(staged_newer.with_oplog_seq(99))
        );
    }

    #[test]
    fn version_store_preserves_unsigned_timestamp_and_oplog_seq_boundaries() {
        let temp_dir = TempDir::new().unwrap();
        let store = VersionStore::open(temp_dir.path()).unwrap();
        let max_signed = i64::MAX as u64;
        let past_signed = max_signed + 1;
        let signed_boundary = VersionRecord::new(max_signed, "node-a", false, max_signed);
        let unsigned_boundary = VersionRecord::new(past_signed, "node-b", true, past_signed);

        assert!(store.upsert("signed-boundary", &signed_boundary).unwrap());
        assert!(store
            .upsert("unsigned-boundary", &unsigned_boundary)
            .unwrap());

        assert_eq!(store.get("signed-boundary").unwrap(), Some(signed_boundary));
        assert_eq!(
            store.get("unsigned-boundary").unwrap(),
            Some(unsigned_boundary)
        );
    }

    #[test]
    fn destination_alignment_uses_newest_tuple_and_destination_metadata_for_equal_tuple() {
        let staged_dir = TempDir::new().unwrap();
        let destination_dir = TempDir::new().unwrap();
        let staged = VersionStore::open(staged_dir.path()).unwrap();
        let destination = VersionStore::open(destination_dir.path()).unwrap();

        let staged_equal =
            VersionRecord::new(100, "node-a", false, 1).with_origin_proof(10, [0x10; 32]);
        let destination_equal =
            VersionRecord::new(100, "node-a", false, 9).with_origin_proof(10, [0x10; 32]);
        let staged_newer =
            VersionRecord::new(200, "node-z", false, 2).with_origin_proof(20, [0x20; 32]);
        let destination_older =
            VersionRecord::new(199, "node-z", true, 10).with_origin_proof(19, [0x19; 32]);
        let staged_older =
            VersionRecord::new(300, "node-a", false, 3).with_origin_proof(30, [0x30; 32]);
        let destination_newer =
            VersionRecord::new(300, "node-b", true, 11).with_origin_proof(31, [0x31; 32]);
        let staged_only =
            VersionRecord::new(400, "node-a", false, 4).with_origin_proof(40, [0x40; 32]);
        let destination_only =
            VersionRecord::new(500, "node-a", true, 12).with_origin_proof(50, [0x50; 32]);

        for (object_id, record) in [
            ("equal", &staged_equal),
            ("staged-newer", &staged_newer),
            ("destination-newer", &staged_older),
            ("staged-only", &staged_only),
        ] {
            assert!(staged.upsert(object_id, record).unwrap());
        }
        for (object_id, record) in [
            ("equal", &destination_equal),
            ("staged-newer", &destination_older),
            ("destination-newer", &destination_newer),
            ("destination-only", &destination_only),
        ] {
            assert!(destination.upsert(object_id, record).unwrap());
        }

        staged.merge_destination_evidence(&destination, 99).unwrap();

        assert_eq!(staged.get("equal").unwrap(), Some(destination_equal));
        assert_eq!(
            staged.get("staged-newer").unwrap(),
            Some(staged_newer.with_oplog_seq(99))
        );
        assert_eq!(
            staged.get("destination-newer").unwrap(),
            Some(destination_newer)
        );
        assert_eq!(
            staged.get("staged-only").unwrap(),
            Some(staged_only.with_oplog_seq(99))
        );
        assert_eq!(
            staged.get("destination-only").unwrap(),
            Some(destination_only)
        );
    }

    /// A crash mid-commit leaves a hot journal beside a database file holding
    /// uncommitted pages. The task read opens without create but read-write,
    /// so it rolls the journal back and answers from the last committed state.
    #[test]
    fn task_read_rolls_back_a_journal_a_crash_left_and_answers_from_the_last_commit() {
        use super::{ClientTaskRead, ClientTaskRow};
        let journal =
            |db: &std::path::Path| std::path::PathBuf::from(format!("{}-journal", db.display()));
        let live = tempfile::tempdir().unwrap();
        VersionStore::open(live.path())
            .unwrap()
            .apply_receipts_and_tasks_with_hook(
                &[],
                &[],
                &[ClientTaskRow {
                    number: 7,
                    last_seq: 0,
                }],
                None,
                |_| Ok(()),
            )
            .unwrap();
        let db = VersionStore::database_path(live.path());
        let committed = std::fs::read(&db).unwrap();

        // A commit in flight whose pages already spilled into the database.
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer
            .execute_batch("PRAGMA cache_size = 1; BEGIN IMMEDIATE; DELETE FROM client_tasks;")
            .unwrap();
        for number in 1_000..3_000_i64 {
            writer
                .execute(
                    "INSERT INTO client_tasks (number, last_seq) VALUES (?1, 0)",
                    [number],
                )
                .unwrap();
        }
        // The crash image: both files as they are mid-commit.
        let crashed = tempfile::tempdir().unwrap();
        let crashed_db = VersionStore::database_path(crashed.path());
        std::fs::create_dir_all(crashed_db.parent().unwrap()).unwrap();
        std::fs::copy(&db, &crashed_db).unwrap();
        std::fs::copy(journal(&db), journal(&crashed_db)).unwrap();
        writer.execute_batch("ROLLBACK").unwrap();
        assert_ne!(
            std::fs::read(&crashed_db).unwrap(),
            committed,
            "fixture: the crash image must hold uncommitted pages"
        );

        assert_eq!(
            VersionStore::read_client_task(crashed.path(), 7),
            ClientTaskRead::Published(0)
        );
        assert_eq!(
            VersionStore::read_client_task(crashed.path(), 1_000),
            ClientTaskRead::Unknown
        );
        assert!(
            std::fs::metadata(journal(&crashed_db)).map_or(true, |meta| meta.len() == 0),
            "the read left the journal hot"
        );
    }
}

#[cfg(test)]
mod replacement_overlay_tests {
    use super::*;
    use crate::index::oplog::OpLogReceipt;
    fn effect(seq: u64, id: Option<&str>, deleted: bool) -> OpLogReceipt {
        OpLogReceipt {
            seq,
            object_id: id.map(str::to_string),
            timestamp_ms: 1000 + seq,
            node_id: "destination".into(),
            is_tombstone: deleted,
            origin_seq: Some(seq),
            effect_digest: id.map(|_| [seq as u8; 32]),
        }
    }
    fn seed(stage: &VersionStore, destination: &VersionStore) {
        stage
            .upsert(
                "same",
                &VersionRecord::new(u64::MAX, "staging", false, 1).with_origin_proof(1, [1; 32]),
            )
            .unwrap();
        stage
            .connection
            .execute(
                "INSERT INTO client_tasks(number,last_seq) VALUES (999,1)",
                [],
            )
            .unwrap();
        destination
            .connection
            .execute(
                "INSERT INTO client_tasks(number,last_seq) VALUES (42,2)",
                [],
            )
            .unwrap();
        destination
            .connection
            .execute(
                "INSERT INTO finalized_write_tasks(task_id) VALUES ('real-task')",
                [],
            )
            .unwrap();
        stage
            .connection
            .execute(
                "INSERT INTO finalized_write_tasks(task_id) VALUES ('private-task')",
                [],
            )
            .unwrap();
    }
    #[test]
    fn all_retained_tasks_and_trim_progress_survive_replacement() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        {
            let tx = destination.connection.unchecked_transaction().unwrap();
            let mut insert = tx
                .prepare("INSERT INTO client_tasks(number,last_seq) VALUES(?1,?2)")
                .unwrap();
            for seq in 1..=CLIENT_TASK_KEEP as i64 + 1 {
                insert.execute(params![1_000_000 + seq, seq]).unwrap();
            }
            drop(insert);
            tx.execute("INSERT INTO client_tasks(number,last_seq) VALUES (7,0)", [])
                .unwrap();
            tx.execute(
                "INSERT INTO client_task_trim(id,since_trim) VALUES(0,1)",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        stage
            .merge_replacement_evidence(&destination, CLIENT_TASK_KEEP as u64 + 1, None)
            .unwrap();
        assert_eq!(
            VersionStore::read_client_task(a.path(), 1_000_001),
            ClientTaskRead::Published(1),
            "replacement must not trim a row the destination still retains"
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 7),
            ClientTaskRead::Published(0),
            "replacement must keep a completed task with an empty effect prefix"
        );
        assert_eq!(
            stage
                .connection
                .query_row(
                    "SELECT since_trim FROM client_task_trim WHERE id=0",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1,
            "repeated replacements must not reset the native trim schedule"
        );
    }
    #[test]
    fn older_destination_receipt_overrides_future_staging_and_keeps_only_destination_tasks() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        seed(&stage, &destination);
        stage
            .merge_replacement_evidence(&destination, 2, Some(&effect(1, None, true)))
            .unwrap();
        stage
            .apply_replacement_prefix_receipts(
                b.path(),
                &[effect(2, Some("same"), false)],
                &mut ReplacementClearStamps::at_cut(Some(&effect(1, None, true))),
            )
            .unwrap();
        let winner = stage.get("same").unwrap().unwrap();
        assert_eq!(winner.timestamp_ms, 1002);
        assert_eq!(winner.origin_seq, Some(2));
        assert_eq!(winner.effect_digest, Some([2; 32]));
        assert!(
            stage
                .upsert(
                    "same",
                    &VersionRecord::new(1003, "destination", false, 3)
                        .with_origin_proof(3, [3; 32])
                )
                .unwrap(),
            "next ordinary write must not be blocked by staging's discarded future stamp"
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 42),
            ClientTaskRead::Published(2)
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 999),
            ClientTaskRead::Unknown
        );
        assert_eq!(
            stage
                .connection
                .query_row("SELECT task_id FROM finalized_write_tasks", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "real-task"
        );
    }
    #[test]
    fn clear_and_later_write_install_ordered_tombstone_and_live_proofs() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        seed(&stage, &destination);
        stage
            .merge_replacement_evidence(&destination, 4, Some(&effect(1, None, true)))
            .unwrap();
        stage
            .apply_replacement_prefix_receipts(
                b.path(),
                &[
                    effect(2, Some("same"), false),
                    effect(3, None, false),
                    effect(4, Some("later"), false),
                ],
                &mut ReplacementClearStamps::at_cut(Some(&effect(1, None, true))),
            )
            .unwrap();
        let deleted = stage.get("same").unwrap().unwrap();
        assert!(deleted.tombstone);
        assert_eq!(deleted.origin_seq, Some(3));
        assert_eq!(
            deleted.effect_digest,
            Some(crate::index::oplog::delete_effect_digest("same"))
        );
        assert!(!stage.get("later").unwrap().unwrap().tombstone);
    }
    #[test]
    fn replacement_untouched_staged_body_carries_the_native_cut_floor() {
        for tombstone in [false, true] {
            let a = tempfile::TempDir::new().unwrap();
            let b = tempfile::TempDir::new().unwrap();
            let stage = VersionStore::open(a.path()).unwrap();
            let destination = VersionStore::open(b.path()).unwrap();
            let staged = VersionRecord::new(10, "staged", false, 1).with_origin_proof(1, [10; 32]);
            stage.upsert("untouched", &staged).unwrap();
            destination
                .upsert(
                    "untouched",
                    &VersionRecord::new(1000, "destination", tombstone, 2)
                        .with_origin_proof(2, [20; 32]),
                )
                .unwrap();
            stage
                .merge_replacement_evidence(&destination, 3, Some(&effect(3, None, true)))
                .unwrap();
            let actual = stage.get("untouched").unwrap().unwrap();
            assert_eq!(
                actual.timestamp_ms, 1003,
                "native cut floor; tombstone={tombstone}"
            );
            assert!(
                actual.tombstone,
                "this proof marks erasure of the pre-cut native effect, not the copied body"
            );
            assert_eq!(actual.node_id, "destination");
            assert_eq!(actual.origin_seq, Some(3));
            assert_eq!(
                actual.effect_digest,
                Some(crate::index::oplog::delete_effect_digest("untouched"))
            );
            assert_eq!(actual.oplog_seq, 3);
        }
    }

    #[test]
    fn replacement_cut_tombstone_rejects_delayed_peer_rows_after_restart() {
        for old_tuple in [(1500, "peer"), (1001, "z-peer")] {
            let a = tempfile::tempdir().unwrap();
            let b = tempfile::tempdir().unwrap();
            let stage = VersionStore::open(a.path()).unwrap();
            let destination = VersionStore::open(b.path()).unwrap();
            let old = VersionRecord::new(old_tuple.0, old_tuple.1, false, 1)
                .with_origin_proof(900, [9; 32]);
            destination.upsert("removed", &old).unwrap();
            let cut = effect(1, None, true);
            stage
                .merge_replacement_evidence(&destination, 1, Some(&cut))
                .unwrap();
            drop(stage);
            let stage = VersionStore::open(a.path()).unwrap();
            let tombstone = stage.get("removed").unwrap().unwrap();
            assert!(tombstone.tombstone);
            assert_eq!(
                (tombstone.timestamp_ms, tombstone.node_id.as_str()),
                old_tuple
            );
            assert_eq!(tombstone.oplog_seq, cut.seq);
            let delayed =
                VersionRecord::new(1001, "peer", false, 2).with_origin_proof(899, [8; 32]);
            assert_eq!(
                delayed.compare_replication_proof(&tombstone),
                VersionProofComparison::Older
            );
            assert_eq!(
                old.compare_replication_proof(&tombstone),
                VersionProofComparison::Older,
                "exact redelivery of the erased effect is already applied"
            );
        }
    }

    #[test]
    fn replacement_cut_exact_redelivery_does_not_reject_an_independent_receipt() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        let previous = VersionRecord::new(3000, "peer", false, 1).with_origin_proof(91, [9; 32]);
        destination.upsert("removed", &previous).unwrap();
        stage
            .merge_replacement_evidence(&destination, 1, Some(&effect(1, None, true)))
            .unwrap();
        drop(stage);
        let stage = VersionStore::open(a.path()).unwrap();
        let barrier = stage.get("removed").unwrap().unwrap();
        let retry = OpLogReceipt {
            seq: 3,
            object_id: Some("removed".into()),
            timestamp_ms: 3000,
            node_id: "peer".into(),
            is_tombstone: false,
            origin_seq: Some(91),
            effect_digest: Some([9; 32]),
        };
        assert_eq!(
            stage
                .apply_receipts(&[effect(2, Some("independent"), false), retry.clone()])
                .unwrap(),
            1
        );
        assert_eq!(stage.get("removed").unwrap(), Some(barrier));
        assert!(stage.get("independent").unwrap().is_some());
        let mut conflicting = retry.clone();
        conflicting.effect_digest = Some([8; 32]);
        assert!(
            stage.apply_receipts(&[conflicting]).is_err(),
            "a different body at the same source coordinate is still ambiguous"
        );
        let mut later = retry;
        later.seq = 4;
        later.origin_seq = Some(92);
        later.effect_digest = Some([7; 32]);
        assert_eq!(stage.apply_receipts(&[later]).unwrap(), 1);
        assert_eq!(
            stage.get("removed").unwrap(),
            Some(VersionRecord::new(3000, "peer", false, 4).with_origin_proof(92, [7; 32]))
        );
    }
    #[test]
    fn replacement_cut_legacy_row_does_not_leave_a_partial_origin_proof() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        destination
            .upsert("removed", &VersionRecord::new(3000, "peer", false, 1))
            .unwrap();
        let cut = effect(1, None, true);
        stage
            .merge_replacement_evidence(&destination, 1, Some(&cut))
            .unwrap();
        drop(stage);
        let stage = VersionStore::open(a.path()).unwrap();
        let barrier = stage.get("removed").unwrap().unwrap();
        assert_eq!(barrier, VersionRecord::new(3000, "peer", false, 1));
        assert!(
            stage
                .resolve_legacy_proofs_from_retained_entries(&BTreeMap::new())
                .is_err(),
            "missing evidence stays unsupported rather than inventing a clear origin"
        );
    }
    #[test]
    fn replacement_tail_clear_never_lowers_retained_peer_stamp() {
        let stage_root = tempfile::tempdir().unwrap();
        let live_root = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(stage_root.path()).unwrap();
        let live = VersionStore::open(live_root.path()).unwrap();
        let accepted = VersionRecord::new(2000, "node-b", false, 5).with_origin_proof(5, [5; 32]);
        live.upsert("removed", &accepted).unwrap();
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 1000;
        cut.node_id = "node-a".into();
        let mut clear_stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        let retained = stage.get("removed").unwrap().unwrap();
        assert!(retained.tombstone);
        assert_eq!(
            (retained.timestamp_ms, retained.node_id.as_str()),
            (2000, "node-b")
        );

        let mut clear = effect(7, None, true);
        clear.timestamp_ms = 1100;
        clear.node_id = "node-a".into();
        stage
            .apply_replacement_prefix_receipts(live_root.path(), &[clear], &mut clear_stamps)
            .unwrap();
        drop(stage);
        let stage = VersionStore::open(stage_root.path()).unwrap();
        let cleared = stage.get("removed").unwrap().unwrap();
        assert!(cleared.tombstone);
        assert_eq!(
            (cleared.timestamp_ms, cleared.node_id.as_str()),
            (2000, "node-b"),
            "a later native clear must not lower the retained accepted-write barrier"
        );
        assert_eq!(
            accepted.compare_replication_proof(&cleared),
            VersionProofComparison::Older,
            "redelivery of the erased accepted effect must be ignored"
        );
    }

    #[test]
    fn replacement_tail_clear_separates_native_barriers_from_staged_only_proofs() {
        let stage_root = tempfile::tempdir().unwrap();
        let live_root = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(stage_root.path()).unwrap();
        let live = VersionStore::open(live_root.path()).unwrap();
        let precut = VersionRecord::new(1900, "node-b", false, 4).with_origin_proof(4, [4; 32]);
        live.upsert("overlap", &precut).unwrap();
        for id in ["staged-only", "overlap"] {
            stage
                .upsert(
                    id,
                    &VersionRecord::new(u64::MAX, "staging", false, 1)
                        .with_origin_proof(900, [9; 32]),
                )
                .unwrap();
        }
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 1000;
        cut.node_id = "node-a".into();
        let mut clear_stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        let accepted = VersionRecord::new(2000, "node-b", false, 7).with_origin_proof(5, [5; 32]);
        live.upsert("native-tail", &accepted).unwrap();
        let mut native = effect(7, Some("native-tail"), false);
        native.timestamp_ms = 2000;
        native.node_id = "node-b".into();
        native.origin_seq = Some(5);
        native.effect_digest = Some([5; 32]);
        stage
            .apply_replacement_prefix_receipts(live_root.path(), &[native], &mut clear_stamps)
            .unwrap();
        assert_eq!(stage.get("native-tail").unwrap(), Some(accepted.clone()));
        let mut clear = effect(8, None, true);
        clear.timestamp_ms = 1100;
        clear.node_id = "node-a".into();
        stage
            .apply_replacement_prefix_receipts(live_root.path(), &[clear], &mut clear_stamps)
            .unwrap();
        drop(stage);
        let stage = VersionStore::open(stage_root.path()).unwrap();
        for (id, expected) in [("native-tail", &accepted), ("overlap", &precut)] {
            let barrier = stage.get(id).unwrap().unwrap();
            assert!(barrier.tombstone);
            assert_eq!(
                (barrier.timestamp_ms, barrier.node_id.as_str()),
                (expected.timestamp_ms, expected.node_id.as_str()),
                "retain the accepted native barrier for {id}"
            );
            assert_eq!(
                expected.compare_replication_proof(&barrier),
                VersionProofComparison::Older
            );
        }
        let staged_only = stage.get("staged-only").unwrap().unwrap();
        assert_eq!(
            (staged_only.timestamp_ms, staged_only.node_id.as_str()),
            (1100, "node-a")
        );
        assert!(
            stage
                .upsert(
                    "staged-only",
                    &VersionRecord::new(1101, "node-a", false, 9).with_origin_proof(9, [9; 32])
                )
                .unwrap(),
            "discarded staging proof must not block the next ordinary write"
        );
    }

    #[test]
    fn replacement_cut_exact_source_row_redelivery_is_ignored() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        let original =
            VersionRecord::new(1006, "destination", false, 6).with_origin_proof(6, [6; 32]);
        live.upsert("removed", &original).unwrap();
        stage
            .merge_replacement_evidence(&live, 6, Some(&effect(6, None, true)))
            .unwrap();
        let mut retry = effect(7, Some("removed"), false);
        retry.timestamp_ms = original.timestamp_ms;
        retry.origin_seq = original.origin_seq;
        retry.effect_digest = original.effect_digest;
        assert_eq!(stage.apply_receipts(&[retry]).unwrap(), 0);
        assert_eq!(
            original.compare_replication_proof(&stage.get("removed").unwrap().unwrap()),
            VersionProofComparison::Older
        );
    }

    #[test]
    fn replacement_tail_clear_retains_the_opening_cut_erasure_floor() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        live.upsert(
            "removed",
            &VersionRecord::new(500, "node-a", false, 5).with_origin_proof(5, [5; 32]),
        )
        .unwrap();
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 2000;
        cut.node_id = "node-b".into();
        let mut clear_stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        let before = stage.get("removed").unwrap().unwrap();
        let mut clear = effect(7, None, true);
        clear.timestamp_ms = 1100;
        clear.node_id = "node-a".into();
        stage
            .apply_replacement_prefix_receipts(b.path(), &[clear], &mut clear_stamps)
            .unwrap();
        let after = stage.get("removed").unwrap().unwrap();
        assert_eq!(
            (after.timestamp_ms, &after.node_id, after.origin_seq),
            (before.timestamp_ms, &before.node_id, before.origin_seq),
            "a later clear must retain the opening cut's trusted erasure floor"
        );
    }

    #[test]
    fn replacement_tail_clears_preserve_prior_erasure_but_discard_staged_deletion_proof() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        live.upsert(
            "native",
            &VersionRecord::new(500, "node-a", false, 5).with_origin_proof(5, [5; 32]),
        )
        .unwrap();
        stage
            .upsert(
                "staged-only",
                &VersionRecord::new(u64::MAX, "staging", true, 1).with_origin_proof(
                    900,
                    crate::index::oplog::delete_effect_digest("staged-only"),
                ),
            )
            .unwrap();
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 600;
        cut.node_id = "node-a".into();
        let mut clear_stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        for (seq, timestamp, node) in [
            (7, 1100, "node-a"),
            (8, 1100, "node-a"),
            (9, 1050, "node-a"),
        ] {
            let mut clear = effect(seq, None, true);
            clear.timestamp_ms = timestamp;
            clear.node_id = node.into();
            stage
                .apply_replacement_prefix_receipts(b.path(), &[clear], &mut clear_stamps)
                .unwrap();
            for id in ["native", "staged-only"] {
                let barrier = stage.get(id).unwrap().unwrap();
                assert!(barrier.tombstone);
                assert_eq!(
                    (
                        barrier.timestamp_ms,
                        barrier.node_id.as_str(),
                        barrier.origin_seq
                    ),
                    (1100, "node-a", Some(seq.min(8))),
                    "clear seq={seq} id={id}"
                );
            }
        }
    }

    #[test]
    fn replacement_tail_clear_does_not_trust_a_staged_cut_tuple_collision() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        live.upsert(
            "cut-record",
            &VersionRecord::new(2000, "node-b", false, 6).with_origin_proof(6, [6; 32]),
        )
        .unwrap();
        // Independent index-local source streams can have identical tuples.
        // This is an original staged tombstone, not a native erasure receipt.
        stage
            .upsert(
                "removed",
                &VersionRecord::new(2000, "node-b", true, 6)
                    .with_origin_proof(6, crate::index::oplog::delete_effect_digest("removed")),
            )
            .unwrap();
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 2000;
        cut.node_id = "node-b".into();
        let mut stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        let mut clear = effect(7, None, true);
        clear.timestamp_ms = 1100;
        clear.node_id = "node-a".into();
        stage
            .apply_replacement_prefix_receipts(b.path(), &[clear], &mut stamps)
            .unwrap();
        let erased = stage.get("removed").unwrap().unwrap();
        assert_eq!(
            (
                erased.timestamp_ms,
                erased.node_id.as_str(),
                erased.origin_seq
            ),
            (1100, "node-a", Some(7)),
            "matching the cut header does not prove this staged row was a native erasure"
        );
        let mut next = effect(8, Some("removed"), false);
        next.timestamp_ms = 1500;
        next.node_id = "node-a".into();
        assert_eq!(
            stage.apply_receipts(&[next]).unwrap(),
            1,
            "the staged collision must not suppress the next valid native write"
        );
    }

    async fn assert_window_floor(cut_on_another_id: bool) {
        use crate::index::{
            manager::publication::{PreStagedPublication, PublicationTarget},
            write_queue::ReplicatedWriteOrigin,
        };
        use crate::{Document, IndexManager};
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new_with_node_id(root.path(), "node-a");
        manager.create_tenant("target").unwrap();
        manager.create_tenant("source").unwrap();
        let future = chrono::Utc::now().timestamp_millis() as u64 + 60_000;
        if cut_on_another_id {
            manager
                .add_documents_durable(
                    "target",
                    vec![
                        Document::from_json(&json!({"objectID":"same","marker":"old-local"}))
                            .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        manager
            .add_documents_sync_for_replication_with_origins(
                "target",
                vec![(
                    Document::from_json(&json!({"objectID":if cut_on_another_id {"cut-anchor"} else {"same"},"marker":"pre-cut"})).unwrap(),
                    ReplicatedWriteOrigin::new(future, "node-b".into()).with_origin_seq(1),
                )],
            )
            .await
            .unwrap();
        manager
            .add_documents_durable(
                "source",
                vec![Document::from_json(&json!({"objectID":"same","marker":"copied"})).unwrap()],
            )
            .await
            .unwrap();
        let original = manager
            .get_object_version("target", "same")
            .unwrap()
            .unwrap();
        let baseline = manager
            .capture_replacement_staging_baseline("target")
            .await
            .unwrap();
        let publication =
            PreStagedPublication::prepare(root.path(), PublicationTarget::new("target").unwrap())
                .unwrap();
        let snapshot =
            crate::index::snapshot::export_to_bytes_with_key(&root.path().join("source"), None)
                .unwrap();
        crate::index::snapshot::import_from_bytes_with_key(
            &snapshot,
            &publication.paths().staging,
            None,
        )
        .unwrap();
        let task = manager
            .add_documents_durable(
                "target",
                vec![
                    Document::from_json(&json!({"objectID":"same","marker":"native-window"}))
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        let native = manager
            .get_object_version("target", "same")
            .unwrap()
            .unwrap();
        assert!(
            native.timestamp_ms >= original.timestamp_ms,
            "the accepted local write must not lower the existing native floor"
        );
        manager
            .replace_index_contents_from_pre_staged(publication, "target", baseline)
            .await
            .unwrap();
        let promoted = manager
            .get_object_version("target", "same")
            .unwrap()
            .unwrap();
        let body = manager
            .get_document("target", "same")
            .unwrap()
            .unwrap()
            .to_json();
        let task_read =
            VersionStore::read_client_task(&root.path().join("target"), task.numeric_id as i64);
        manager.graceful_shutdown().await;
        assert_eq!(
            body["marker"], "native-window",
            "the acknowledged native window effect is present"
        );
        assert_eq!(task_read, ClientTaskRead::Published(baseline.value() + 1));
        // Stop at metadata: do not deliver the old peer row and overwrite the acknowledged body.
        assert!(promoted.timestamp_ms >= future.max(native.timestamp_ms),
            "an ordered record receipt lowered the native floor: before={native:?}, after={promoted:?}");
        assert!(matches!(
            native.compare_replication_proof(&promoted),
            VersionProofComparison::Older | VersionProofComparison::Exact
        ));
    }

    #[tokio::test]
    async fn replacement_window_write_does_not_lower_an_existing_native_floor() {
        assert_window_floor(false).await;
    }

    #[tokio::test]
    async fn replacement_window_write_does_not_lower_the_cut_floor_from_another_id() {
        assert_window_floor(true).await;
    }

    // Each case isolates one candidate: the other candidates are deliberately lower.
    #[test]
    fn receipt_floor_cut_protects_a_new_window_id() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 2000;
        let mut stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        let mut write = effect(7, Some("new-window"), false);
        write.timestamp_ms = 1500;
        live.apply_receipts(&[write.clone()]).unwrap();
        stage
            .apply_replacement_prefix_receipts(b.path(), &[write], &mut stamps)
            .unwrap();
        assert_eq!(
            stage.get("new-window").unwrap().unwrap(),
            VersionRecord::cleared_at("new-window", &cut).erased_with_seq(7)
        );
    }

    #[test]
    fn receipt_floor_discards_an_untrusted_source_only_previous() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        stage
            .upsert(
                "same",
                &VersionRecord::new(9000, "foreign", false, 1).with_origin_proof(1, [9; 32]),
            )
            .unwrap();
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 2000;
        let mut stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        let mut write = effect(7, Some("same"), false);
        write.timestamp_ms = 1500;
        live.apply_receipts(&[write.clone()]).unwrap();
        stage
            .apply_replacement_prefix_receipts(b.path(), &[write], &mut stamps)
            .unwrap();
        assert_eq!(
            stage.get("same").unwrap().unwrap(),
            VersionRecord::cleared_at("same", &cut).erased_with_seq(7)
        );
    }

    #[test]
    fn receipt_floor_trusts_a_tail_clear_before_a_window_write() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        stage
            .upsert(
                "same",
                &VersionRecord::new(500, "foreign", false, 1).with_origin_proof(1, [1; 32]),
            )
            .unwrap();
        let mut stamps = ReplacementClearStamps::default();
        stage.merge_replacement_evidence(&live, 0, None).unwrap();
        let mut clear = effect(1, None, true);
        clear.timestamp_ms = 3000;
        stage
            .apply_replacement_prefix_receipts(b.path(), &[clear.clone()], &mut stamps)
            .unwrap();
        let mut write = effect(2, Some("same"), false);
        write.timestamp_ms = 1500;
        live.apply_receipts(&[write.clone()]).unwrap();
        stage
            .apply_replacement_prefix_receipts(b.path(), &[write], &mut stamps)
            .unwrap();
        assert_eq!(
            stage.get("same").unwrap().unwrap(),
            VersionRecord::cleared_at("same", &clear).erased_with_seq(2)
        );
    }

    #[test]
    fn receipt_floor_second_replacement_replays_real_window_receipts() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let c = tempfile::tempdir().unwrap();
        let live = VersionStore::open(a.path()).unwrap();
        let first = VersionStore::open(b.path()).unwrap();
        let second = VersionStore::open(c.path()).unwrap();
        let mut original = effect(1, Some("same"), false);
        original.timestamp_ms = 3000;
        live.apply_receipts(&[original.clone()]).unwrap();
        let mut cut = effect(1, None, true);
        cut.timestamp_ms = 1001;
        let mut stamps = ReplacementClearStamps::at_cut(Some(&cut));
        first
            .merge_replacement_evidence(&live, 1, Some(&cut))
            .unwrap();
        let mut window = effect(2, Some("same"), false);
        window.timestamp_ms = 1500;
        first
            .apply_replacement_prefix_receipts(a.path(), &[window], &mut stamps)
            .unwrap();
        let first_floor = first.get("same").unwrap().unwrap();
        assert_eq!(first_floor.timestamp_ms, 3000);
        let mut stamps = ReplacementClearStamps::at_cut(Some(&cut));
        second
            .merge_replacement_evidence(&first, 2, Some(&cut))
            .unwrap();
        let mut next_window = effect(3, Some("same"), false);
        next_window.timestamp_ms = 1600;
        second
            .finish_replacement_evidence(b.path(), 3, &[next_window], &mut stamps)
            .unwrap();
        assert_eq!(
            second.get("same").unwrap().unwrap(),
            first_floor.erased_with_seq(3)
        );
    }

    #[test]
    fn receipt_floor_preserves_an_ambiguous_opaque_canonical_row_exactly() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        let opaque = VersionRecord::new(3000, "destination", false, 1);
        live.upsert("same", &opaque).unwrap();
        let mut incoming = effect(2, Some("same"), false);
        incoming.timestamp_ms = 3000;
        stage
            .apply_replacement_prefix_receipts(
                b.path(),
                &[incoming],
                &mut ReplacementClearStamps::default(),
            )
            .unwrap();
        assert_eq!(
            stage.get("same").unwrap().unwrap(),
            opaque,
            "an opaque floor must not gain a made-up tombstone or local sequence"
        );
    }

    #[test]
    fn receipt_floor_preserves_an_ambiguous_opaque_incoming_receipt() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        live.upsert(
            "same",
            &VersionRecord::new(3000, "destination", false, 1).with_origin_proof(1, [1; 32]),
        )
        .unwrap();
        let mut incoming = effect(2, Some("same"), false);
        incoming.timestamp_ms = 3000;
        incoming.origin_seq = None;
        incoming.effect_digest = None;
        stage
            .apply_replacement_prefix_receipts(
                b.path(),
                &[incoming],
                &mut ReplacementClearStamps::default(),
            )
            .unwrap();
        assert_eq!(
            stage.get("same").unwrap().unwrap(),
            VersionRecord::new(3000, "destination", false, 2)
        );
    }

    #[test]
    fn receipt_floor_conflicting_complete_proofs_roll_back_the_whole_pass() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        let before = VersionRecord::new(500, "foreign", false, 1).with_origin_proof(1, [1; 32]);
        stage.upsert("same", &before).unwrap();
        live.upsert(
            "same",
            &VersionRecord::new(3000, "destination", false, 1).with_origin_proof(2, [1; 32]),
        )
        .unwrap();
        let mut conflict = effect(2, Some("same"), false);
        conflict.timestamp_ms = 3000;
        let err = stage
            .apply_replacement_prefix_receipts(
                b.path(),
                &[effect(1, Some("earlier-in-pass"), false), conflict],
                &mut ReplacementClearStamps::default(),
            )
            .unwrap_err();
        assert!(matches!(err, VersionStoreError::AmbiguousProof(_)));
        assert_eq!(stage.get("same").unwrap().unwrap(), before);
        assert!(stage.get("earlier-in-pass").unwrap().is_none());
    }

    fn assert_native_floor_case(tail_clear: bool, old_stamp: u64) {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let live = VersionStore::open(b.path()).unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        for (id, tombstone) in [("both", false), ("destination-only", true)] {
            live.upsert(
                id,
                &VersionRecord::new(old_stamp, "node-b", tombstone || old_stamp == 3000, 5)
                    .with_origin_proof(5, [5; 32]),
            )
            .unwrap();
        }
        for id in ["both", "source-only"] {
            stage
                .upsert(
                    id,
                    &VersionRecord::new(4000, "source", false, 1).with_origin_proof(1, [1; 32]),
                )
                .unwrap();
        }
        let mut cut = effect(6, None, true);
        cut.timestamp_ms = 2000;
        cut.node_id = "node-b".into();
        let mut stamps = ReplacementClearStamps::at_cut(Some(&cut));
        stage
            .merge_replacement_evidence(&live, 6, Some(&cut))
            .unwrap();
        if tail_clear {
            let mut clear = effect(7, None, true);
            clear.timestamp_ms = 1100;
            clear.node_id = "node-a".into();
            stage
                .apply_replacement_prefix_receipts(b.path(), &[clear], &mut stamps)
                .unwrap();
        }
        for id in ["both", "destination-only"] {
            let row = stage.get(id).unwrap().unwrap();
            assert_eq!(
                row.timestamp_ms,
                old_stamp.max(2000),
                "{id}, tail={tail_clear}"
            );
            let retry = live.get(id).unwrap().unwrap();
            assert!(matches!(
                retry.compare_replication_proof(&row),
                VersionProofComparison::Older | VersionProofComparison::Exact
            ));
        }
        let source = stage.get("source-only").unwrap().unwrap();
        assert_eq!(source.timestamp_ms, if tail_clear { 1100 } else { 4000 });
        let c = tempfile::tempdir().unwrap();
        let next = VersionStore::open(c.path()).unwrap();
        for id in ["both", "source-only"] {
            next.upsert(
                id,
                &VersionRecord::new(50, "source", false, 1).with_origin_proof(1, [2; 32]),
            )
            .unwrap();
        }
        next.merge_replacement_evidence(&stage, 8, Some(&cut))
            .unwrap();
        for id in ["both", "destination-only"] {
            assert!(next.get(id).unwrap().unwrap().timestamp_ms >= old_stamp.max(2000));
        }
        for (n, id) in ["both", "destination-only", "source-only"]
            .into_iter()
            .enumerate()
        {
            let mut later = effect(9 + n as u64, Some(id), false);
            later.timestamp_ms = 5000;
            assert_eq!(
                next.apply_receipts(&[later]).unwrap(),
                1,
                "later native write: {id}"
            );
        }
    }

    #[test]
    fn replacement_native_floors_survive_cut_clear_and_second_replacement() {
        for tail_clear in [false, true] {
            for old_stamp in [1500, 3000] {
                assert_native_floor_case(tail_clear, old_stamp);
            }
        }
    }

    #[test]
    fn replacement_clear_discards_future_staging_stamp_in_every_pass() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let _destination = VersionStore::open(b.path()).unwrap();
        let peer =
            VersionRecord::new(u64::MAX, "staging", false, 1).with_origin_proof(900, [9; 32]);
        stage.upsert("removed", &peer).unwrap();
        stage
            .apply_replacement_prefix_receipts(
                b.path(),
                &[effect(2, None, true)],
                &mut ReplacementClearStamps::default(),
            )
            .unwrap();
        let erased = stage.get("removed").unwrap().unwrap();
        assert!(erased.tombstone);
        assert_eq!(
            (
                erased.timestamp_ms,
                erased.node_id.as_str(),
                erased.origin_seq
            ),
            (1002, "destination", Some(2))
        );
        assert!(stage
            .upsert(
                "removed",
                &VersionRecord::new(1003, "destination", false, 3).with_origin_proof(3, [3; 32])
            )
            .unwrap());
    }

    #[test]
    fn replacement_tail_receipts_and_set_based_tasks_roll_back_together() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        seed(&stage, &destination);
        stage.connection.execute_batch("CREATE TRIGGER reject_tail_task BEFORE INSERT ON client_tasks BEGIN SELECT RAISE(ABORT,'tail alignment test'); END;").unwrap();
        assert!(stage
            .finish_replacement_evidence(
                b.path(),
                2,
                &[effect(2, Some("same"), false)],
                &mut ReplacementClearStamps::default()
            )
            .is_err());
        assert_eq!(stage.get("same").unwrap().unwrap().timestamp_ms, u64::MAX);
        assert_eq!(
            VersionStore::read_client_task(a.path(), 999),
            ClientTaskRead::Published(1)
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 42),
            ClientTaskRead::Unknown
        );
        assert_eq!(
            VersionStore::read_client_task(b.path(), 42),
            ClientTaskRead::Published(2)
        );
    }

    #[test]
    fn replacement_tail_keeps_low_number_empty_tasks_and_ordered_proofs() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        seed(&stage, &destination);
        destination
            .connection
            .execute("INSERT INTO client_tasks(number,last_seq) VALUES(7,0)", [])
            .unwrap();
        stage
            .finish_replacement_evidence(
                b.path(),
                2,
                &[effect(2, Some("same"), false)],
                &mut ReplacementClearStamps::default(),
            )
            .unwrap();
        assert_eq!(stage.get("same").unwrap().unwrap().origin_seq, Some(2));
        assert_eq!(stage.get("same").unwrap().unwrap().timestamp_ms, 1002);
        assert_eq!(
            VersionStore::read_client_task(a.path(), 42),
            ClientTaskRead::Published(2)
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 7),
            ClientTaskRead::Published(0)
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 999),
            ClientTaskRead::Unknown
        );
    }

    #[test]
    fn replacement_versions_and_task_alignment_roll_back_together() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let stage = VersionStore::open(a.path()).unwrap();
        let destination = VersionStore::open(b.path()).unwrap();
        seed(&stage, &destination);
        stage.connection.execute_batch("CREATE TRIGGER reject_task BEFORE INSERT ON client_tasks BEGIN SELECT RAISE(ABORT,'alignment test'); END;").unwrap();
        assert!(stage
            .merge_replacement_evidence(&destination, 2, Some(&effect(1, None, true)))
            .is_err());
        assert_eq!(stage.get("same").unwrap().unwrap().timestamp_ms, u64::MAX);
        assert_eq!(
            VersionStore::read_client_task(a.path(), 999),
            ClientTaskRead::Published(1)
        );
        assert_eq!(
            VersionStore::read_client_task(a.path(), 42),
            ClientTaskRead::Unknown
        );
        assert_eq!(
            stage
                .connection
                .query_row("SELECT task_id FROM finalized_write_tasks", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "private-task"
        );
    }
}
