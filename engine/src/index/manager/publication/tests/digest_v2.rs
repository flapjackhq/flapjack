//! Digest V2: top-level Tantivy segment files count by name and length, every
//! other file by content, and journals carry the version in one optional field.
//! This binary still writes V1 and must read both; a version it does not know
//! is quarantined with every tree kept.
use super::*;

const SEGMENT_A: &str = "0123456789abcdef0123456789abcdef";

fn v2(root: &Path, inventory: &TantivyManagedInventory) -> ContentDigest {
    tenant_tree_digest(root, inventory, TreeDigestVersion::V2).unwrap()
}

/// A tree with every artifact kind V2 must tell apart.
fn write_mixed_tree(root: &Path) -> TantivyManagedInventory {
    if root.exists() {
        std::fs::remove_dir_all(root).unwrap();
    }
    for (relative, bytes) in [
        (format!("{SEGMENT_A}.idx"), vec![1u8; 4096]),
        (format!("{SEGMENT_A}.store"), vec![2u8; 8192]),
        (format!("{SEGMENT_A}.7.del"), vec![3u8; 64]),
        ("meta.json".to_string(), b"{\"segments\":[]}".to_vec()),
        (
            "settings.json".to_string(),
            b"{\"hitsPerPage\":20}".to_vec(),
        ),
        (
            "oplog/segment_0001.jsonl".to_string(),
            b"{\"seq\":1,\"op_type\":\"upsert\"}\n".to_vec(),
        ),
        ("vectors/index.usearch".to_string(), vec![4u8; 512]),
        // A 32-hex name below the top level is not a Tantivy segment file.
        (format!("vectors/{SEGMENT_A}.idx"), vec![5u8; 256]),
    ] {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    TantivyManagedInventory::new([
        PathBuf::from(format!("{SEGMENT_A}.idx")),
        PathBuf::from(format!("{SEGMENT_A}.store")),
        PathBuf::from(format!("{SEGMENT_A}.7.del")),
        PathBuf::from("meta.json"),
        PathBuf::from(format!("vectors/{SEGMENT_A}.idx")),
    ])
    .unwrap()
}

/// Same length, different bytes.
fn flip_first_byte(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(path, bytes).unwrap();
}

fn grow_by_one_byte(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes.push(0);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn v2_digest_tells_apart_every_change_except_same_length_segment_bytes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("tree");
    let inventory = write_mixed_tree(&root);
    let original = v2(&root, &inventory);
    assert_eq!(v2(&root, &inventory), original, "V2 must be deterministic");
    assert_ne!(
        original,
        canonical_tenant_tree_digest(&root, &inventory).unwrap(),
        "a tree holding segment files must never have equal V1 and V2 digests"
    );

    type Change = (&'static str, fn(&Path), String);
    let changes: [Change; 6] = [
        ("small file", flip_first_byte, "settings.json".to_string()),
        (
            "oplog row",
            flip_first_byte,
            "oplog/segment_0001.jsonl".to_string(),
        ),
        (
            "vector file",
            flip_first_byte,
            "vectors/index.usearch".to_string(),
        ),
        (
            ".del length",
            grow_by_one_byte,
            format!("{SEGMENT_A}.7.del"),
        ),
        (
            "segment length",
            grow_by_one_byte,
            format!("{SEGMENT_A}.idx"),
        ),
        (
            "32-hex file in a subfolder, same length",
            flip_first_byte,
            format!("vectors/{SEGMENT_A}.idx"),
        ),
    ];
    for (case, change, relative) in changes {
        write_mixed_tree(&root);
        change(&root.join(&relative));
        assert_ne!(
            v2(&root, &inventory),
            original,
            "{case}: a tree differing only in {relative} was judged equal"
        );
    }

    // The rule itself: a top-level segment file contributes name and length,
    // so a same-length rewrite of its bytes is not seen (a known limit).
    write_mixed_tree(&root);
    flip_first_byte(&root.join(format!("{SEGMENT_A}.store")));
    assert_eq!(v2(&root, &inventory), original);
}

#[test]
fn tantivy_segment_file_names_match_only_the_documented_pattern() {
    use crate::index::utils::is_tantivy_segment_file_name as is_segment;
    for name in [
        format!("{SEGMENT_A}.idx"),
        format!("{SEGMENT_A}.fieldnorm"),
        format!("{SEGMENT_A}.12.del"),
    ] {
        assert!(is_segment(&name), "{name}");
    }
    for name in [
        "meta.json".to_string(),
        ".managed.json".to_string(),
        "committed_seq".to_string(),
        SEGMENT_A.to_string(),
        format!("{SEGMENT_A}."),
        format!("{SEGMENT_A}.idx.tmp"),
        format!("{SEGMENT_A}.x.del"),
        format!("{}.idx", &SEGMENT_A[..31]),
        format!("{SEGMENT_A}0.idx"),
        format!("{}g.idx", &SEGMENT_A[..31]),
    ] {
        assert!(!is_segment(&name), "{name}");
    }
}

/// An activation fixture whose old and new trees hold real committed Tantivy
/// segments, so V1 and V2 digests of them differ.
fn segmented_activation_fixture() -> ActivationFixture {
    let mut fixture = ActivationFixture::new();
    for (root, kind) in [
        (fixture.old_source.clone(), FixtureTreeKind::Old),
        (fixture.new_source.clone(), FixtureTreeKind::New),
    ] {
        write_authentic_fixture_tree(&root, kind);
        Index::open(&root)
            .unwrap()
            .add_documents_simple(&[serde_json::json!({
                "objectID": kind.object_id(),
                "title": kind.title(),
            })])
            .unwrap();
        assert!(
            std::fs::read_dir(&root).unwrap().any(|entry| {
                crate::index::utils::is_tantivy_segment_file_name(
                    &entry.unwrap().file_name().to_string_lossy(),
                )
            }),
            "fixture must hold committed segment files"
        );
    }
    fixture.inventory = TantivyManagedInventory::from_existing_trees([
        fixture.old_source.as_path(),
        fixture.new_source.as_path(),
    ])
    .unwrap();
    fixture
}

/// Every journal state an activation can leave behind: the prepared states
/// before and after each rename, a commit whose backup was not yet removed,
/// and a finished commit.
const JOURNALED_STATES: [Option<PublicationFaultPoint>; 6] = [
    Some(PublicationFaultPoint::AfterPrepareJournal),
    Some(PublicationFaultPoint::AfterTargetBackup),
    Some(PublicationFaultPoint::AfterStagingPromote),
    Some(PublicationFaultPoint::BeforeCommitJournal),
    Some(PublicationFaultPoint::AfterCommitJournal),
    None,
];

fn leave_journal_in_state(fixture: &ActivationFixture, state: Option<PublicationFaultPoint>) {
    fixture.write_old_target();
    fixture.write_new_staging();
    match state {
        Some(point) => {
            let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                activate_publication_with_faults_for_test(
                    fixture.activation_inputs(PublicationArtifactManifest::default()),
                    &PanicAtCheckpoint::new(point),
                )
                .unwrap();
            }));
            assert!(crash.is_err(), "{state:?}: crash hook must fire");
        }
        None => {
            activate_publication(fixture.activation_inputs(PublicationArtifactManifest::default()))
                .unwrap();
        }
    }
    assert!(
        fixture.paths.journal.exists(),
        "{state:?}: journal must exist"
    );
}

fn raw_journal(fixture: &ActivationFixture) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(&fixture.paths.journal).unwrap()).unwrap()
}

fn startup_repair(fixture: &ActivationFixture) -> Result<PublicationRepairReport> {
    scan_and_repair_publication_target(
        fixture.base(),
        &AnalyticsConfig::for_data_dir(fixture.base()),
        fixture.target.clone(),
    )
}

fn new_tree_bytes(fixture: &ActivationFixture) -> BTreeMap<PathBuf, Vec<u8>> {
    collect_fixture_tree_bytes(&fixture.new_source)
}

fn with_written_digest_version(version: TreeDigestVersion, write: impl FnOnce()) {
    let _version = executor::write_journals_with_digest_version_for_test(version);
    write();
}

/// Starts this binary on folders whose journals were written with `version`,
/// in every journal state, and requires every index served with the new tree.
fn assert_every_journal_state_serves_the_new_tree(version: TreeDigestVersion) {
    for state in JOURNALED_STATES {
        let fixture = segmented_activation_fixture();
        with_written_digest_version(version, || leave_journal_in_state(&fixture, state));
        let written = raw_journal(&fixture);
        assert_eq!(written["schema_version"], 2, "{state:?}");
        assert!(
            written["digest"].as_str().unwrap().starts_with("sha256:"),
            "{state:?}"
        );
        assert_eq!(
            written
                .get("digest_version")
                .and_then(serde_json::Value::as_u64),
            version.journal_value().map(u64::from),
            "{state:?}: the field is present exactly for V2"
        );

        let report = startup_repair(&fixture)
            .unwrap_or_else(|error| panic!("{state:?}: startup refused: {error}"));

        assert_eq!(
            report.disposition,
            PublicationTargetDisposition::Loadable,
            "{state:?}: {report:?}"
        );
        assert_eq!(
            collect_fixture_tree_bytes(&fixture.paths.target),
            new_tree_bytes(&fixture),
            "{state:?}: the journaled new tree must be served"
        );
        if fixture.paths.journal.exists() {
            assert_eq!(
                raw_journal(&fixture).get("digest_version"),
                written.get("digest_version"),
                "{state:?}: repair rewrites must carry digest_version through unchanged"
            );
        }
    }
}

/// Folders written before V2 existed (no field, V1 digests) start under this
/// binary with every index served.
#[test]
fn v1_journal_folders_start_with_every_index_served() {
    assert_every_journal_state_serves_the_new_tree(TreeDigestVersion::V1);
}

/// The rollback test for the later switch of `TreeDigestVersion::WRITTEN` to
/// V2: this binary (which still writes V1) started on folders written with V2
/// in every journal state serves every index, and its repairs keep the field.
#[test]
fn v2_journal_folders_start_with_every_index_served() {
    assert_every_journal_state_serves_the_new_tree(TreeDigestVersion::V2);
}

/// Until the switch, production activations write V1: no `digest_version`
/// field and the whole-content digest of the staged tree.
#[test]
fn production_activation_writes_v1_journals() {
    assert_eq!(TreeDigestVersion::WRITTEN, TreeDigestVersion::V1);
    let fixture = segmented_activation_fixture();
    fixture.write_old_target();
    fixture.write_new_staging();
    let staged_v1 =
        canonical_tenant_tree_digest(&fixture.paths.staging, &fixture.inventory).unwrap();
    let prior_v1 = canonical_tenant_tree_digest(&fixture.paths.target, &fixture.inventory).unwrap();

    let journal =
        activate_publication(fixture.activation_inputs(PublicationArtifactManifest::default()))
            .unwrap();

    assert_eq!(journal.digest_version, None);
    assert_eq!(journal.digest, staged_v1);
    assert_eq!(journal.prior_digest, Some(prior_v1));
    assert!(raw_journal(&fixture).get("digest_version").is_none());
}

/// A lifecycle MOVE written with V2 commits without runtime adoption; at the
/// next start repair proves the committed target with the V2 digest
/// (MatchesNew, so Clean) and the index is served.
#[tokio::test(flavor = "current_thread")]
async fn committed_v2_move_is_served_after_restart() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    for (name, id) in [("source", "moved"), ("destination", "replaced")] {
        manager.create_tenant(name).unwrap();
        manager
            .add_documents_sync(
                name,
                vec![Document::from_json(&serde_json::json!({"objectID": id})).unwrap()],
            )
            .await
            .unwrap();
    }
    {
        let _v2 = executor::write_journals_with_digest_version_for_test(TreeDigestVersion::V2);
        manager.move_index("source", "destination").await.unwrap();
    }
    manager.graceful_shutdown().await;
    drop(manager);
    let namespace = tmp.path().join(".publication").join("destination");
    let journals: Vec<PathBuf> = std::fs::read_dir(&namespace)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("journal.json"))
        .filter(|path| path.exists())
        .collect();
    assert_eq!(journals.len(), 1, "{journals:?}");
    let journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&journals[0]).unwrap()).unwrap();
    assert_eq!(
        journal["digest_version"], 2,
        "the MOVE must have written V2"
    );

    let report = scan_and_repair_publication_target(
        tmp.path(),
        &AnalyticsConfig::for_data_dir(tmp.path()),
        PublicationTarget::new("destination").unwrap(),
    )
    .unwrap();

    assert_eq!(report.action, PublicationScanAction::Clean, "{report:?}");
    assert_eq!(
        report.disposition,
        PublicationTargetDisposition::Loadable,
        "{report:?}"
    );
    let restarted = IndexManager::new(tmp.path());
    assert_eq!(
        restarted
            .search("destination", "", None, None, 10)
            .unwrap()
            .total,
        1
    );
    restarted.graceful_shutdown().await;
}

/// Measurement, not a gate: the two digests a MOVE takes (prior destination and
/// staged tree) over two 300 MiB segment-heavy trees, V1 then V2. Run with
/// `-- --ignored --nocapture digest_v2_timing`.
#[test]
#[ignore = "measurement: writes 600 MiB and prints seconds"]
fn digest_v2_timing_on_two_300_mib_trees() {
    const SEGMENT_FILES: usize = 30;
    const SEGMENT_BYTES: usize = 10 * 1024 * 1024;
    let tmp = TempDir::new().unwrap();
    let chunk: Vec<u8> = (0..SEGMENT_BYTES).map(|i| (i % 251) as u8).collect();
    let trees = [tmp.path().join("target"), tmp.path().join("staging")];
    let mut inventory_files = write_mixed_tree(&tmp.path().join("probe")).files;
    for root in &trees {
        write_mixed_tree(root);
        for i in 0..SEGMENT_FILES {
            let name = format!("{i:032x}.store");
            std::fs::write(root.join(&name), &chunk).unwrap();
            inventory_files.insert(PathBuf::from(name));
        }
    }
    let inventory = TantivyManagedInventory::new(inventory_files).unwrap();
    for version in [TreeDigestVersion::V1, TreeDigestVersion::V2] {
        let started = Instant::now();
        for root in &trees {
            tenant_tree_digest(root, &inventory, version).unwrap();
        }
        println!(
            "digest {version:?}: both hashes over 2 x {} MiB took {:.3} s",
            (SEGMENT_FILES * SEGMENT_BYTES) / (1024 * 1024),
            started.elapsed().as_secs_f64()
        );
    }
}

/// Prepared-phase crash states: the journal is written, nothing committed.
const PRE_COMMIT_STATES: [PublicationFaultPoint; 4] = [
    PublicationFaultPoint::AfterPrepareJournal,
    PublicationFaultPoint::AfterTargetBackup,
    PublicationFaultPoint::AfterStagingPromote,
    PublicationFaultPoint::BeforeCommitJournal,
];

/// Every crash state that leaves a journal to repair.
const CRASH_STATES: [PublicationFaultPoint; 5] = [
    PublicationFaultPoint::AfterPrepareJournal,
    PublicationFaultPoint::AfterTargetBackup,
    PublicationFaultPoint::AfterStagingPromote,
    PublicationFaultPoint::BeforeCommitJournal,
    PublicationFaultPoint::AfterCommitJournal,
];

/// Rewrites the journal's `digest_version` field in place, as a newer or older
/// binary's journal would read to this one.
fn set_journal_digest_version(fixture: &ActivationFixture, version: u64) {
    let mut journal = raw_journal(fixture);
    journal["digest_version"] = version.into();
    std::fs::write(
        &fixture.paths.journal,
        serde_json::to_vec_pretty(&journal).unwrap(),
    )
    .unwrap();
}

/// Target, staging and backup trees plus the live journal's bytes.
fn layout_and_journal(fixture: &ActivationFixture) -> (PublicationLayoutSnapshot, Vec<u8>) {
    (
        PublicationLayoutSnapshot::capture(fixture),
        std::fs::read(&fixture.paths.journal).unwrap(),
    )
}

/// A journal whose digest version this binary does not know proves nothing
/// about its trees, so a retry of the same transaction must not treat them as
/// drift and delete them: backup, staging and journal stay as they are, and
/// the next start quarantines without removing anything.
#[test]
fn unknown_digest_version_retry_and_restart_remove_nothing() {
    for state in PRE_COMMIT_STATES {
        let fixture = segmented_activation_fixture();
        with_written_digest_version(TreeDigestVersion::V2, || {
            leave_journal_in_state(&fixture, Some(state))
        });
        set_journal_digest_version(&fixture, 3);
        let before = layout_and_journal(&fixture);
        let invalid_fence = PublicationFenceEvidence {
            epoch_old: PublicationEpoch(2),
            epoch_new: PublicationEpoch(9),
            staging_baseline: PublicationStagingBaseline::new(8),
            watermark: PublicationWatermark(7),
        };

        let retry = activate_publication_with_fence_and_faults_for_test(
            fixture.activation_inputs(PublicationArtifactManifest::default()),
            Some(invalid_fence),
            &PublicationFaultScript::recording(),
        );
        assert!(retry.is_err(), "{state:?}: the retry must not proceed");
        assert!(
            layout_and_journal(&fixture) == before,
            "{state:?}: a retry removed or changed trees it could not verify"
        );

        let report = startup_repair(&fixture).unwrap();
        assert_eq!(
            report.action,
            PublicationScanAction::Quarantined,
            "{state:?}"
        );
        assert_eq!(
            report.disposition,
            PublicationTargetDisposition::Unavailable,
            "{state:?}"
        );
        assert!(
            layout_and_journal(&fixture) == before,
            "{state:?}: quarantine must leave every tree and the journal in place"
        );
    }
}

/// A binary that cannot verify a V2 journal (simulated with an unknown
/// version) quarantines and keeps the evidence; once the journal reads as V2
/// again, the next start completes the repair and serves the new tree.
#[test]
fn quarantined_unknown_version_repairs_once_the_version_is_known() {
    for state in CRASH_STATES {
        let fixture = segmented_activation_fixture();
        with_written_digest_version(TreeDigestVersion::V2, || {
            leave_journal_in_state(&fixture, Some(state))
        });
        set_journal_digest_version(&fixture, 3);
        let before = layout_and_journal(&fixture);

        let report = startup_repair(&fixture).unwrap();
        assert_eq!(
            report.action,
            PublicationScanAction::Quarantined,
            "{state:?}"
        );
        assert!(
            layout_and_journal(&fixture) == before,
            "{state:?}: quarantine must leave the live journal, staging and backup unchanged"
        );

        set_journal_digest_version(&fixture, 2);
        let report = startup_repair(&fixture)
            .unwrap_or_else(|error| panic!("{state:?}: repair refused: {error}"));
        assert_eq!(
            report.disposition,
            PublicationTargetDisposition::Loadable,
            "{state:?}: {report:?}"
        );
        assert_eq!(
            collect_fixture_tree_bytes(&fixture.paths.target),
            new_tree_bytes(&fixture),
            "{state:?}: the journaled new tree must be served"
        );
    }
}

async fn add_one_record(manager: &IndexManager, tenant: &str, id: &str) {
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(
            tenant,
            vec![Document::from_json(&serde_json::json!({"objectID": id})).unwrap()],
        )
        .await
        .unwrap();
}

/// The one journal under `target`'s publication namespace, and whether its
/// runtime adoption marker was written.
fn only_journal_and_adoption(base: &Path, target: &str) -> (serde_json::Value, bool) {
    let namespace = base.join(".publication").join(target);
    let journals: Vec<PathBuf> = std::fs::read_dir(&namespace)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("journal.json"))
        .filter(|path| path.exists())
        .collect();
    assert_eq!(journals.len(), 1, "{journals:?}");
    let journal = serde_json::from_slice(&std::fs::read(&journals[0]).unwrap()).unwrap();
    let adopted = journals[0].with_file_name("runtime-adoption.json").exists();
    (journal, adopted)
}

/// A replace adopts its committed tree for runtime writes right after
/// activation (`adopt_fenced_publication`). With a V2 journal the adoption
/// check must use the V2 digest, or every replace would fail after the switch.
#[tokio::test(flavor = "current_thread")]
async fn v2_replace_passes_runtime_adoption_and_is_served_after_restart() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    add_one_record(&manager, "staging", "new_document").await;
    add_one_record(&manager, "destination", "old_document").await;
    {
        let _v2 = executor::write_journals_with_digest_version_for_test(TreeDigestVersion::V2);
        let baseline = manager
            .capture_replacement_staging_baseline("destination").await
            .unwrap();
        manager
            .replace_index_contents("staging", "destination", baseline)
            .await
            .unwrap();
    }
    let (journal, adopted) = only_journal_and_adoption(tmp.path(), "destination");
    assert_eq!(
        journal["digest_version"], 2,
        "the replace must have written V2"
    );
    assert!(adopted, "the replace must have passed runtime adoption");
    manager.graceful_shutdown().await;
    drop(manager);

    let restarted = IndexManager::new(tmp.path());
    assert!(restarted
        .get_document("destination", "new_document")
        .unwrap()
        .is_some());
    assert!(restarted
        .get_document("destination", "old_document")
        .unwrap()
        .is_none());
    restarted.graceful_shutdown().await;
}

/// Standard replica population publishes a snapshot and adopts it
/// (`adopt_snapshot_publication`); with V2 that check uses the V2 digest.
#[tokio::test(flavor = "current_thread")]
async fn v2_replica_population_passes_runtime_adoption_and_is_served_after_restart() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    add_one_record(&manager, "products", "p1").await;
    let epochs: Vec<_> = ["products", "products_replica"]
        .into_iter()
        .map(|name| {
            (
                name.to_string(),
                read_publication_epoch(tmp.path(), &PublicationTarget::new(name).unwrap()).unwrap(),
            )
        })
        .collect();
    let task = manager
        .accept_recoverable_task("products", serde_json::json!({}))
        .unwrap();
    {
        let _v2 = executor::write_journals_with_digest_version_for_test(TreeDigestVersion::V2);
        manager
            .populate_standard_replicas(
                "products",
                &["products_replica".to_string()],
                &epochs,
                task.task.numeric_id,
                || Ok(()),
            )
            .await
            .unwrap();
    }
    let (journal, adopted) = only_journal_and_adoption(tmp.path(), "products_replica");
    assert_eq!(
        journal["digest_version"], 2,
        "population must have written V2"
    );
    assert!(adopted, "population must have passed runtime adoption");
    manager.graceful_shutdown().await;
    drop(manager);

    let restarted = IndexManager::new(tmp.path());
    assert!(restarted
        .get_document("products_replica", "p1")
        .unwrap()
        .is_some());
    restarted.graceful_shutdown().await;
}

/// A snapshot publication that committed but stopped before its runtime
/// handoff is adopted by startup repair (`adopt_repaired_publication`), which
/// checks the target with the journal's V2 digest.
#[tokio::test(flavor = "current_thread")]
async fn v2_snapshot_adopted_by_startup_repair_is_served_after_restart() {
    let seed = TempDir::new().unwrap();
    let seeding = IndexManager::new(seed.path());
    add_one_record(&seeding, "products", "p1").await;
    seeding.graceful_shutdown().await;
    drop(seeding);

    let tmp = TempDir::new().unwrap();
    let target = PublicationTarget::new("products").unwrap();
    let journal = {
        let _v2 = executor::write_journals_with_digest_version_for_test(TreeDigestVersion::V2);
        let publication = PreStagedPublication::prepare(tmp.path(), target.clone()).unwrap();
        crate::index::utils::copy_dir_recursive(
            &seed.path().join("products"),
            &publication.paths().staging,
        )
        .unwrap();
        publication.activate().unwrap()
    };
    assert_eq!(journal.digest_version, Some(2));
    let (_, adopted) = only_journal_and_adoption(tmp.path(), "products");
    assert!(!adopted, "the handoff has not run yet");

    let report = scan_and_repair_publication_target(
        tmp.path(),
        &AnalyticsConfig::for_data_dir(tmp.path()),
        target,
    )
    .unwrap();
    assert_eq!(
        report.disposition,
        PublicationTargetDisposition::Loadable,
        "{report:?}"
    );
    let (_, adopted) = only_journal_and_adoption(tmp.path(), "products");
    assert!(adopted, "startup repair must adopt the committed snapshot");

    let restarted = IndexManager::new(tmp.path());
    assert!(restarted.get_document("products", "p1").unwrap().is_some());
    restarted.graceful_shutdown().await;
}
