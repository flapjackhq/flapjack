// Kept standalone so the exact HTTP guard can also be mutation-checked with rustc.
#[test]
fn bulk_build_uses_insert_action_not_upsert() {
    let writer = include_str!("document_write.rs");
    let bulk_build = include_str!("bulk_build.rs");
    assert!(!bulk_build.contains("add_documents"), "bulk build delegates every document admission and wait to its insert-only writer");
    assert_eq!(writer.matches(".wait_for_write_durable(&task.id)").count(), 1, "the writer waits for its admitted task exactly once");
    let manager = include_str!("../../../../src/index/manager/write.rs");
    assert_eq!(
        writer.matches(".admit_documents_insert_durable(").count(),
        1,
        "exactly one insert-only admission call"
    );
    assert_eq!(writer.matches(".add_documents_durable(").count(), 0, "no upsert document admission");
    let admission = manager
        .split("pub fn admit_documents_insert_durable")
        .nth(1)
        .and_then(|tail| tail.split("/// Delete documents").next())
        .expect("IndexManager owns the staged insertion admission method");
    assert!(
        admission.contains("map(WriteAction::Add)"),
        "insert, not upsert"
    );
    assert!(
        admission.contains("WriteAdmissionMode::Durable"),
        "durable admission required"
    );
}
