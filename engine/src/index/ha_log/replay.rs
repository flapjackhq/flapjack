//! Bounded groups preserve every canonical row and whole-object checkpoints.
use super::*;

pub struct ReplayGroup {
    pub cursor: Cursor,
    pub leadership: Leadership,
    pub entries: Vec<OpLogEntry>,
    pub objects: usize,
    pub encoded_bytes: usize,
    pub reached_missing_slot: bool,
}

impl ReplayGroup {
    pub fn new(cursor: Cursor, leadership: Leadership) -> Self {
        Self {
            cursor,
            leadership,
            entries: Vec::new(),
            objects: 0,
            encoded_bytes: 0,
            reached_missing_slot: false,
        }
    }

    pub fn push(&mut self, tenant: &str, identity: &str, bytes: &[u8]) -> Result<()> {
        let (object, cursor) =
            LogObject::decode_stored_after(bytes, tenant, identity, &self.cursor)?;
        let leadership = self.leadership.after(&object)?;
        self.entries.extend(object.entries);
        self.cursor = cursor;
        self.leadership = leadership;
        self.objects += 1;
        self.encoded_bytes = self.encoded_bytes.saturating_add(bytes.len());
        Ok(())
    }
}

// Eight overlaps store latency without backlog-sized fan-out or unbounded concurrent bodies.
const REPLAY_FETCH_CONCURRENCY: u64 = 8;

impl HaLogConfig {
    /// A prefetch miss only ends this group; the caller still owns the full
    /// rule9 End check. The first oversized object always makes progress.
    pub async fn read_replay_group(
        &self,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
        leadership: &Leadership,
        first: &[u8],
    ) -> Result<ReplayGroup> {
        let mut group = ReplayGroup::new(cursor.clone(), leadership.clone());
        group.push(tenant, identity, first)?;
        while group.encoded_bytes < MAX_ENTRIES_BYTES {
            let next = group
                .cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?;
            let Some(bytes) = self.get(&log_key(identity, next)).await? else {
                group.reached_missing_slot = true;
                break;
            };
            if group.encoded_bytes.saturating_add(bytes.len()) > MAX_ENTRIES_BYTES {
                break;
            }
            group.push(tenant, identity, &bytes)?;
        }
        Ok(group)
    }
}

impl HaLogConfig {
    /// A prefetch miss only ends this group; the caller still owns the full
    /// rule9 End check. The first oversized object always makes progress.
    pub(super) async fn read_startup_replay_group(
        &self,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
        leadership: &Leadership,
        first: &[u8],
    ) -> Result<ReplayGroup> {
        let mut group = ReplayGroup::new(cursor.clone(), leadership.clone());
        group.push(tenant, identity, first)?;
        while group.encoded_bytes < MAX_ENTRIES_BYTES {
            let next = group
                .cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?;
            let last = next.saturating_add(REPLAY_FETCH_CONCURRENCY - 1);
            // Keep response order, but only observe results through the first
            // missing slot or byte stop, just as the serial follower does.
            let fetched = futures::future::join_all(
                (next..=last).map(|slot| async move { self.get(&log_key(identity, slot)).await }),
            )
            .await;
            for result in fetched {
                if group.encoded_bytes >= MAX_ENTRIES_BYTES {
                    return Ok(group);
                }
                let Some(bytes) = result? else {
                    group.reached_missing_slot = true;
                    return Ok(group);
                };
                if group.encoded_bytes.saturating_add(bytes.len()) > MAX_ENTRIES_BYTES {
                    return Ok(group);
                }
                group.push(tenant, identity, &bytes)?;
            }
        }
        Ok(group)
    }
}

pub(super) async fn apply_group(
    manager: &Arc<IndexManager>,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
    group: ReplayGroup,
) -> Result<()> {
    let committed = {
        let mut pending = upload.replay_pending.lock().await;
        manager.settle_ha_replay_task(tenant, &mut pending).await?;
        let before = committed_position(manager, tenant)?;
        // A crash can leave the database ahead of the saved group cursor.
        // Skip covered whole objects BEFORE requiring exact equality.
        if before < group.cursor.source_seq {
            manager
                .replay_ha_entries_owned(tenant, &group.entries, &mut pending)
                .await?;
            let after = committed_position(manager, tenant)?;
            if after != group.cursor.source_seq {
                return Err(invalid("applier changed source sequence coordinates"));
            }
            after
        } else {
            before
        }
    };
    if committed < group.cursor.source_seq {
        return Err(invalid("replay group was not committed"));
    }
    journal.max_task_number = journal
        .max_task_number
        .max(task_numbers::max_number(&group.entries)?);
    manager.raise_ha_task_floor(journal.max_task_number)?;
    journal.cursor = group.cursor;
    journal.leadership = group.leadership;
    journal.applied_at_ms = chrono::Utc::now().timestamp_millis();
    save_progress(manager, tenant, upload, journal).await?;
    task_numbers::publish_replayed(manager, tenant, upload, &group.entries)?;
    upload.note_object();
    if journal.promotion_intent.is_none() {
        upload.record_confirmed(journal);
    }
    Ok(())
}

pub(super) fn committed_position(manager: &IndexManager, tenant: &str) -> Result<u64> {
    Ok(manager
        .get_existing_oplog(tenant)?
        .map(|log| log.committed_seq())
        .transpose()?
        .flatten()
        .unwrap_or(0))
}

pub(super) fn require_committed_end(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
) -> Result<()> {
    if committed_position(manager, tenant)? != journal.cursor.source_seq {
        rebuild::mark(
            manager,
            tenant,
            upload,
            journal,
            "committed state differs from checked log endpoint",
        )?;
        return Err(invalid(
            "checked End does not cover committed state; rebuild required",
        ));
    }
    Ok(())
}

pub(super) async fn save_progress(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
) -> Result<()> {
    // Retain this exact attempted state even if rename/directory sync fails.
    // Never let a retry reconstruct different claim bytes from an older clone.
    *upload.journal.lock().await = journal.clone();
    if let Err(error) = journal.save(&manager.base_path.join(tenant).join(STATE_FILE)) {
        fencing::hold(upload, "local HA journal persistence failed");
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stored_chain(count: u64, body_size: usize) -> Vec<Vec<u8>> {
        let mut cursor = Cursor::default();
        (1..=count).map(|seq| {
            let row = OpLogEntry {
                seq, timestamp_ms: 1, node_id: "source".into(), tenant_id: "docs".into(),
                op_type: "upsert".into(), payload: serde_json::json!({
                    "objectID": seq.to_string(), "body": {"_id":seq.to_string(), "text":"x".repeat(body_size)}
                }),
            };
            let object = LogObject::new("docs", "identity", &cursor, vec![row], "source", 0).unwrap();
            let wire = serde_json::to_vec(&object).unwrap();
            cursor = LogObject::decode_stored_after(&wire, "docs", "identity", &cursor).unwrap().1;
            wire
        }).collect()
    }

    async fn ordered_http_reply(
        mut stream: tokio::net::TcpStream,
        stored: Arc<Vec<Vec<u8>>>,
        mut third_sent: tokio::sync::watch::Receiver<bool>,
        signal_third: tokio::sync::watch::Sender<bool>,
        completed: Arc<std::sync::Mutex<Vec<u64>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut request = Vec::new();
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut buffer = [0u8; 1024];
            let bytes = stream.read(&mut buffer).await.unwrap();
            assert!(bytes > 0, "client closed before request headers");
            request.extend_from_slice(&buffer[..bytes]);
        }
        let request = std::str::from_utf8(&request).unwrap();
        let slot: u64 = request
            .split_whitespace()
            .nth(1)
            .unwrap()
            .split('?')
            .next()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        if slot == 2 {
            third_sent.wait_for(|sent| *sent).await.unwrap();
        }
        let (status, body) = match slot {
            2 => (200, stored[1].clone()),
            3 => (200, stored[2].clone()),
            5 => (200, b"invalid but beyond the missing slot".to_vec()),
            _ => (404, Vec::new()),
        };
        let headers = format!(
            "HTTP/1.1 {status} response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();
        completed.lock().unwrap().push(slot);
        if slot == 3 {
            signal_third.send(true).unwrap();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn replay_prefetch_applies_in_order_and_stops_at_first_missing() {
        let _credentials = super::super::tests::Credentials::local();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let wires = stored_chain(3, 0);
        let stored = Arc::new(wires.clone());
        let completed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&completed);
        let (signal, third_sent) = tokio::sync::watch::channel(false);
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move {
            let mut replies = tokio::task::JoinSet::new();
            for _ in 0..REPLAY_FETCH_CONCURRENCY {
                let (stream, _) = listener.accept().await.unwrap();
                replies.spawn(ordered_http_reply(
                    stream,
                    Arc::clone(&stored),
                    third_sent.clone(),
                    signal.clone(),
                    Arc::clone(&observed),
                ));
            }
            while let Some(reply) = replies.join_next().await {
                reply.unwrap();
            }
        });
        // Keep the existing50ms GET deadline. Response2 waits for the positive
        // completion of response3, rather than sleeping for the whole deadline.
        let config = super::super::tests::config(&endpoint);
        let group = super::super::transport_tests::drive(config.read_startup_replay_group(
            "docs",
            "identity",
            &Cursor::default(),
            &Leadership::default(),
            &wires[0],
        ))
        .await
        .unwrap();
        while let Some(server) = server.join_next().await {
            server.unwrap();
        }
        assert_eq!(
            group.entries.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(group.cursor.slot, 3);
        assert!(group.reached_missing_slot);
        let completed = completed.lock().unwrap();
        assert_eq!(completed.len(), REPLAY_FETCH_CONCURRENCY as usize);
        assert!(
            completed.iter().position(|slot| *slot == 3).unwrap()
                < completed.iter().position(|slot| *slot == 2).unwrap(),
            "fixture must complete the later response first"
        );
    }

    async fn window_fixture(missing: u64, error: u64) -> Result<ReplayGroup> {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let wires = stored_chain(4, 0);
        let stored = wires.clone();
        Mock::given(method("GET"))
            .respond_with(move |request: &wiremock::Request| {
                let slot: u64 = request
                    .url
                    .path()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                if slot == error {
                    // This fixture proves where an error is observed, not retry jitter.
                    return ResponseTemplate::new(403);
                }
                if slot == missing {
                    return ResponseTemplate::new(404);
                }
                stored
                    .get(slot as usize - 1)
                    .map(|wire| ResponseTemplate::new(200).set_body_bytes(wire.clone()))
                    .unwrap_or_else(|| ResponseTemplate::new(404))
            })
            .mount(&server)
            .await;
        let config = super::super::tests::config(&server.uri());
        super::super::transport_tests::drive(config.read_startup_replay_group(
            "docs",
            "identity",
            &Cursor::default(),
            &Leadership::default(),
            &wires[0],
        ))
        .await
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn replay_prefetch_ignores_error_after_first_missing_slot() {
        let _credentials = super::super::tests::Credentials::local();
        let group = window_fixture(2, 4).await.unwrap();
        assert_eq!(group.cursor.slot, 1);
        assert_eq!(group.objects, 1);
        assert!(group.reached_missing_slot);
        // Slot 3 is present in that fixture but remains beyond the first miss.
        // Errors at or before the stop must not be swallowed either.
        for (missing, error) in [(2, 2), (4, 2), (4, 3)] {
            assert!(matches!(
                window_fixture(missing, error).await,
                Err(FlapjackError::HaStorageUnavailable(_))
            ));
        }
    }

    async fn byte_stop_fixture(error: u64) -> Result<ReplayGroup> {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let wires = stored_chain(3, MAX_ENTRIES_BYTES / 3);
        let stored = wires.clone();
        Mock::given(method("GET"))
            .respond_with(move |request: &wiremock::Request| {
                let slot: u64 = request
                    .url
                    .path()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                if slot == error {
                    // This fixture proves where an error is observed, not retry jitter.
                    return ResponseTemplate::new(403);
                }
                stored
                    .get(slot as usize - 1)
                    .map(|wire| ResponseTemplate::new(200).set_body_bytes(wire.clone()))
                    .unwrap_or_else(|| ResponseTemplate::new(404))
            })
            .mount(&server)
            .await;
        let mut config = super::super::tests::config(&server.uri());
        // This is a size/error boundary proof, not a transfer-latency test.
        config.io_timeout = Duration::from_secs(2);
        super::super::transport_tests::drive(config.read_startup_replay_group(
            "docs",
            "identity",
            &Cursor::default(),
            &Leadership::default(),
            &wires[0],
        ))
        .await
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn replay_prefetch_ignores_error_after_byte_stop() {
        let _credentials = super::super::tests::Credentials::local();
        let group = byte_stop_fixture(4).await.unwrap();
        assert_eq!(group.objects, 2);
        assert_eq!(group.cursor.slot, 2);
        assert!(group.encoded_bytes <= MAX_ENTRIES_BYTES);
        assert!(
            !group.reached_missing_slot,
            "the byte boundary precedes later misses"
        );
        // An error encountered before establishing that byte stop is still fatal.
        for error in [2, 3] {
            assert!(matches!(
                byte_stop_fixture(error).await,
                Err(FlapjackError::HaStorageUnavailable(_))
            ));
        }
    }

    #[tokio::test]
    async fn slice3_failed_plan_sync_holds_immutable_claim_before_any_network() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let config = super::super::tests::config("http://127.0.0.1:9");
        let upload = IndexUpload::new(
            &config,
            IndexRegistration {
                tenant_id: "docs".into(),
                identity: "unique-docs".into(),
                bucket: "test".into(),
                region: "us-east-1".into(),
                prefix: String::new(),
                snapshots: false,
            },
            uuid::Uuid::new_v4(),
        );
        let mut journal = Journal::fresh("unique-docs", "");
        let mut object = LogObject::new(
            "docs",
            "unique-docs",
            &journal.cursor,
            vec![],
            &journal.own_writer_id,
            1,
        )
        .unwrap();
        object.record_type = "takeover".into();
        let wire = serde_json::to_string(&object).unwrap();
        journal.promotion_intent = Some(1);
        journal.pending = Some(object);
        journal.pending_wire = Some(wire.clone());
        std::fs::create_dir(root.path().join("docs").join(STATE_FILE)).unwrap();
        upload.writable.store(true, Ordering::Release);
        assert!(save_progress(&manager, "docs", &upload, &journal)
            .await
            .is_err());
        assert!(
            upload.held.lock().unwrap().is_some(),
            "failed metadata sync left the worker retrying from an older journal"
        );
        assert!(!upload.writable.load(Ordering::Acquire));
        assert_eq!(
            upload.journal.lock().await.pending_wire.as_ref(),
            Some(&wire)
        );
        manager.graceful_shutdown().await;
    }
}
