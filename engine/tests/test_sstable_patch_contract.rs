//! Keep the allocation patch in the engine dependency graph and public projection.
use sstable::{SSTable, VoidSSTable};
use std::path::Path;
use std::process::Command;

#[test]
fn resolved_sstable_is_the_only_locked_version_and_uses_the_path_patch() {
    let engine = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(engine.join("Cargo.lock")).unwrap();
    let packages: Vec<_> = lock
        .split("[[package]]")
        .filter(|entry| {
            entry
                .lines()
                .any(|line| line == "name = \"tantivy-sstable\"")
        })
        .collect();
    assert_eq!(
        packages.len(),
        1,
        "a second SSTable version can silently bypass the allocation patch"
    );
    assert!(
        !packages[0]
            .lines()
            .any(|line| line.starts_with("source =") || line.starts_with("checksum =")),
        "SSTable must resolve to the path copy"
    );
    let output = Command::new(env!("CARGO"))
        .current_dir(engine)
        .args(["metadata", "--locked", "--format-version", "1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let copies: Vec<_> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"] == "tantivy-sstable")
        .collect();
    assert_eq!(copies.len(), 1);
    assert!(copies[0]["source"].is_null());
    assert_eq!(
        Path::new(copies[0]["manifest_path"].as_str().unwrap()),
        engine.join("vendor/tantivy-sstable/Cargo.toml")
    );
}

#[test]
fn vendored_sources_are_visible_to_git_in_private_and_public_layouts() {
    let engine = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut layouts = vec![(engine.join(".gitignore"), "vendor/tantivy-sstable/new.rs")];
    // engine/ becomes the public repository root. The private root owner is
    // present only in the development checkout, identified by its projection.
    let private_root = engine.parent().unwrap();
    if private_root.join(".debbie.toml").is_file() {
        layouts.push((
            private_root.join(".gitignore"),
            "engine/vendor/tantivy-sstable/new.rs",
        ));
    }
    for (ignore, relative) in layouts {
        let repo = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .arg(repo.path())
            .status()
            .unwrap()
            .success());
        std::fs::copy(ignore, repo.path().join(".gitignore")).unwrap();
        let source = repo.path().join(relative);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "// fixture").unwrap();
        let output = Command::new("git")
            .current_dir(repo.path())
            .args(["check-ignore", "--no-index", "--quiet", relative])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{relative} is hidden from git"
        );
        let unrelated = "sdk_test/php/vendor/package/file.php";
        let output = Command::new("git")
            .current_dir(repo.path())
            .args(["check-ignore", "--no-index", "--quiet", unrelated])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "unrelated vendor files must stay ignored"
        );
    }
}

#[test]
fn shortened_boundaries_keep_the_unpatched_serialized_bytes() {
    let mut key = vec![b'x'; 64 * 1024];
    let mut writer = VoidSSTable::writer(Vec::new());
    for i in 0u32..128 {
        key[..4].copy_from_slice(&i.to_be_bytes());
        writer.insert(&key, &()).unwrap();
    }
    let bytes = writer.finish().unwrap();
    // Captured from the checksummed, unpatched crates.io 0.7.0 release
    // with zstd-compression, matching the engine dependency graph.
    use sha2::{Digest, Sha256};
    assert_eq!(
        hex::encode(Sha256::digest(&bytes)),
        "c63a2a1b123abeaf4a4edddffcee93de1cc270158fb375e6241d75c9e72763da"
    );
    let table =
        sstable::Dictionary::<VoidSSTable>::from_bytes(tantivy::directory::OwnedBytes::new(bytes))
            .unwrap();
    for i in 0u32..128 {
        key[..4].copy_from_slice(&i.to_be_bytes());
        assert_eq!(table.get(&key).unwrap(), Some(()));
    }
}
