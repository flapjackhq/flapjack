mod common;

use flapjack_http::auth::{
    generate_secured_api_key, validate_secured_key, KeyStore, SecuredKeyRestrictions,
};
use tempfile::TempDir;

fn setup_key_store() -> (TempDir, KeyStore) {
    let temp_dir = TempDir::new().unwrap();
    let store = KeyStore::load_or_create(temp_dir.path(), "admin_key_1234567890abcdef");
    (temp_dir, store)
}

fn get_search_key(store: &KeyStore) -> String {
    // The default search key's plaintext value is stored in hmac_key
    store
        .list_all()
        .iter()
        .find(|k| k.description == "Default Search API Key")
        .and_then(|k| k.hmac_key.clone())
        .expect("Default search key should have hmac_key with plaintext value")
}

#[test]
fn test_generate_and_validate_basic() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "filters=category%3Aphones&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);

    let result = validate_secured_key(&secured, &store);
    assert!(result.is_some(), "should validate secured key");
    let (parent, restrictions) = result.unwrap();
    // Verify parent key is the search key (by checking description)
    assert_eq!(parent.description, "Default Search API Key");
    assert_eq!(restrictions.filter, parsed("category:phones"));
    assert_eq!(restrictions.valid_until, Some(9999999999));
}

#[test]
fn test_expired_key_rejected() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "validUntil=1000000000";
    let secured = generate_secured_api_key(&search_key, params);

    let result = validate_secured_key(&secured, &store);
    assert!(result.is_none(), "expired key should be rejected");
}

#[test]
fn test_tampered_key_rejected() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "filters=category%3Aphones";
    let mut secured = generate_secured_api_key(&search_key, params);
    secured.push('X');

    let result = validate_secured_key(&secured, &store);
    assert!(result.is_none(), "tampered key should be rejected");
}

#[test]
fn test_wrong_parent_key_rejected() {
    let (_dir, store) = setup_key_store();

    let params = "filters=category%3Aphones";
    let secured = generate_secured_api_key("nonexistent_key_value", params);

    let result = validate_secured_key(&secured, &store);
    assert!(
        result.is_none(),
        "key signed with unknown parent should be rejected"
    );
}

#[test]
fn test_admin_key_cannot_be_parent() {
    let (_dir, store) = setup_key_store();

    let params = "filters=test";
    let secured = generate_secured_api_key("admin_key_1234567890abcdef", params);

    let result = validate_secured_key(&secured, &store);
    assert!(
        result.is_none(),
        "admin key should not be accepted as parent"
    );
}

#[test]
fn test_restrict_indices_parsed() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "restrictIndices=%5B%22products%22%2C%22users%22%5D&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);

    let (_, restrictions) = validate_secured_key(&secured, &store).unwrap();
    assert_eq!(
        restrictions.restrict_indices,
        Some(vec!["products".to_string(), "users".to_string()])
    );
}

#[test]
fn test_user_token_parsed() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "userToken=user_123&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);

    let (_, restrictions) = validate_secured_key(&secured, &store).unwrap();
    assert_eq!(restrictions.user_token, Some("user_123".to_string()));
}

#[test]
fn test_hits_per_page_parsed() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "hitsPerPage=5&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);

    let (_, restrictions) = validate_secured_key(&secured, &store).unwrap();
    assert_eq!(restrictions.hits_per_page, Some(5));
}

#[test]
fn test_no_restrictions_still_valid() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let secured = generate_secured_api_key(&search_key, "");

    let result = validate_secured_key(&secured, &store);
    assert!(
        result.is_some(),
        "secured key with valid HMAC but no restrictions should still validate"
    );
}

#[test]
fn test_empty_string_not_valid() {
    let (_dir, store) = setup_key_store();
    let result = validate_secured_key("", &store);
    assert!(result.is_none());
}

#[test]
fn test_garbage_not_valid() {
    let (_dir, store) = setup_key_store();
    let result = validate_secured_key("not_base64!!!", &store);
    assert!(result.is_none());
}

#[test]
fn test_algolia_compatible_format() {
    let parent_key = "d50a04204a5a4f9b88e3aabfc7d6b5f1";
    let params = "filters=user_id%3A42&validUntil=9999999999";

    let secured = generate_secured_api_key(parent_key, params);

    let decoded =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &secured).unwrap();
    let decoded_str = String::from_utf8(decoded).unwrap();

    assert!(decoded_str.len() > 64, "should have HMAC + params");
    let hmac_part = &decoded_str[..64];
    let params_part = &decoded_str[64..];
    assert!(
        hmac_part.chars().all(|c| c.is_ascii_hexdigit()),
        "first 64 chars should be hex"
    );
    assert_eq!(params_part, params, "remainder should be the params string");
}
#[test]
fn test_constant_time_comparison_with_invalid_hex() {
    let (_dir, store) = setup_key_store();
    let bad =
        BASE64.encode(b"NOT_HEX_NOT_HEX_NOT_HEX_NOT_HEX_NOT_HEX_NOT_HEX_NOT_HEX_NOT_Hparams=x");
    let result = validate_secured_key(&bad, &store);
    assert!(
        result.is_none(),
        "invalid hex in HMAC portion should be rejected"
    );
}

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};

#[test]
fn test_deleted_parent_key_invalidates_secured_key() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "filters=brand%3ASamsung&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);

    assert!(
        validate_secured_key(&secured, &store).is_some(),
        "should validate before deletion"
    );

    store.delete_key(&search_key);

    assert!(
        validate_secured_key(&secured, &store).is_none(),
        "should fail after parent key deleted"
    );
}

#[test]
fn test_restrict_indices_enforcement() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "restrictIndices=%5B%22products%22%5D&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);
    let (_, restrictions) = validate_secured_key(&secured, &store).unwrap();

    let ri = restrictions.restrict_indices.unwrap();
    assert!(
        flapjack_http::auth::index_pattern_matches(&ri, "products"),
        "products should match"
    );
    assert!(
        !flapjack_http::auth::index_pattern_matches(&ri, "users"),
        "users should NOT match"
    );
}

#[test]
fn test_restrict_indices_wildcard() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "restrictIndices=%5B%22dev_*%22%5D&validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);
    let (_, restrictions) = validate_secured_key(&secured, &store).unwrap();

    let ri = restrictions.restrict_indices.unwrap();
    assert!(
        flapjack_http::auth::index_pattern_matches(&ri, "dev_products"),
        "dev_products should match dev_*"
    );
    assert!(
        !flapjack_http::auth::index_pattern_matches(&ri, "prod_products"),
        "prod_products should NOT match dev_*"
    );
}

fn parsed(filter: &str) -> Option<flapjack::types::Filter> {
    Some(flapjack_http::filter_parser::parse_filter(filter).unwrap())
}

/// The key's filter and the request's are parsed apart and ANDed as trees.
#[test]
fn test_key_filter_and_request_filter_combine_as_trees() {
    use flapjack_http::dto::SearchRequest;

    let key_filter = parsed("brand:Samsung");
    let mut req: SearchRequest =
        serde_json::from_str(r#"{"query":"phone","filters":"price > 100"}"#).unwrap();
    assert_eq!(req.build_combined_filter().unwrap(), parsed("price > 100"));
    req.key_filter = key_filter.clone();
    assert_eq!(
        req.build_combined_filter().unwrap(),
        Some(flapjack::types::Filter::And(vec![
            key_filter.clone().unwrap(),
            parsed("price > 100").unwrap(),
        ]))
    );
    req.filters = None;
    assert_eq!(req.build_combined_filter().unwrap(), key_filter);
}

#[test]
fn test_hits_per_page_cap() {
    let restrictions = SecuredKeyRestrictions {
        filter: None,
        valid_until: None,
        restrict_indices: None,
        user_token: None,
        hits_per_page: Some(5),
        restrict_sources: None,
        forced_params: String::new(),
    };

    use flapjack_http::dto::SearchRequest;
    let mut req: SearchRequest =
        serde_json::from_str(r#"{"query":"test","hitsPerPage":20}"#).unwrap();
    if let Some(max_hpp) = restrictions.hits_per_page {
        if req.hits_per_page.is_none_or(|h| h > max_hpp) {
            req.hits_per_page = Some(max_hpp);
        }
    }
    assert_eq!(
        req.hits_per_page,
        Some(5),
        "should cap to secured key limit"
    );

    let mut req2: SearchRequest =
        serde_json::from_str(r#"{"query":"test","hitsPerPage":3}"#).unwrap();
    if let Some(max_hpp) = restrictions.hits_per_page {
        if req2.hits_per_page.is_none_or(|h| h > max_hpp) {
            req2.hits_per_page = Some(max_hpp);
        }
    }
    assert_eq!(req2.hits_per_page, Some(3), "should keep lower value");
}

#[test]
fn test_secured_key_inherits_parent_acl() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "validUntil=9999999999";
    let secured = generate_secured_api_key(&search_key, params);
    let (parent, _) = validate_secured_key(&secured, &store).unwrap();

    assert!(
        parent.acl.contains(&"search".to_string()),
        "should inherit search ACL"
    );
    assert!(
        !parent.acl.contains(&"addObject".to_string()),
        "search key should NOT have addObject"
    );
}

#[test]
fn test_multiple_restrictions_combined() {
    let (_dir, store) = setup_key_store();
    let search_key = get_search_key(&store);

    let params = "filters=brand%3ASamsung&restrictIndices=%5B%22products%22%5D&validUntil=9999999999&hitsPerPage=10&userToken=user42";
    let secured = generate_secured_api_key(&search_key, params);
    let (_, r) = validate_secured_key(&secured, &store).unwrap();

    assert_eq!(r.filter, parsed("brand:Samsung"));
    assert_eq!(r.restrict_indices, Some(vec!["products".to_string()]));
    assert_eq!(r.valid_until, Some(9999999999));
    assert_eq!(r.hits_per_page, Some(10));
    assert_eq!(r.user_token, Some("user42".to_string()));
}
#[test]
fn test_parent_index_restriction_enforced() {
    let (_dir, store) = setup_key_store();
    let _search_key_value = get_search_key(&store);

    let (_scoped_key, scoped_key_plaintext) = store.create_key(flapjack_http::auth::ApiKey {
        hash: String::new(),
        salt: String::new(),
        hmac_key: None,
        created_at: 0,
        acl: vec!["search".to_string()],
        description: "Scoped to products only".to_string(),
        indexes: vec!["products".to_string()],
        max_hits_per_query: 0,
        max_queries_per_ip_per_hour: 0,
        query_parameters: String::new(),
        referers: vec![],
        restrict_sources: None,
        validity: 0,
    });

    let params = "restrictIndices=%5B%22users%22%5D&validUntil=9999999999";
    let secured = generate_secured_api_key(&scoped_key_plaintext, params);
    let result = validate_secured_key(&secured, &store);
    assert!(result.is_some(), "HMAC should still validate");
    let (parent, restrictions) = result.unwrap();

    assert_eq!(parent.indexes, vec!["products".to_string()]);
    assert_eq!(
        restrictions.restrict_indices,
        Some(vec!["users".to_string()])
    );

    assert!(
        flapjack_http::auth::index_pattern_matches(&parent.indexes, "products"),
        "parent allows products"
    );
    assert!(
        !flapjack_http::auth::index_pattern_matches(&parent.indexes, "users"),
        "parent does NOT allow users — middleware should reject"
    );
}

// ─── Admin key bootstrap tests ───────────────────────────────────────────────

mod admin_key_bootstrap {
    use flapjack_http::auth::{generate_admin_key, reset_admin_key, KeyStore};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_keystore_creates_admin_entry() {
        let temp_dir = TempDir::new().unwrap();
        let admin_key = "test_admin_key_1234567890abcdef";

        let store = KeyStore::load_or_create(temp_dir.path(), admin_key);

        let found = store.lookup(admin_key);
        assert!(found.is_some(), "Admin key should be in store");

        let admin = found.unwrap();
        assert_eq!(admin.description, "Admin API Key");
        assert!(admin.acl.len() > 10, "Admin should have all ACLs");
    }

    #[test]
    fn test_keystore_hashes_admin_key_at_rest() {
        let temp_dir = TempDir::new().unwrap();
        let admin_key = "test_admin_secret_key_plaintext";

        let _store = KeyStore::load_or_create(temp_dir.path(), admin_key);

        let keys_json = fs::read_to_string(temp_dir.path().join("keys.json")).unwrap();

        assert!(
            !keys_json.contains(admin_key),
            "keys.json should NOT contain plaintext key"
        );

        assert!(keys_json.contains("\"hash\":"), "Should have hash field");
        assert!(keys_json.contains("\"salt\":"), "Should have salt field");
    }

    #[test]
    fn test_keystore_rotates_admin_key() {
        let temp_dir = TempDir::new().unwrap();
        let old_key = "old_admin_key_1111111111111111";
        let new_key = "new_admin_key_2222222222222222";

        let _store1 = KeyStore::load_or_create(temp_dir.path(), old_key);
        flapjack::index::atomic_write_private_file(
            &temp_dir.path().join(".admin_key"),
            old_key.as_bytes(),
        )
        .unwrap();

        let keys_json_old = fs::read_to_string(temp_dir.path().join("keys.json")).unwrap();
        let data_old: serde_json::Value = serde_json::from_str(&keys_json_old).unwrap();
        let hash_old = data_old["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["description"] == "Admin API Key")
            .unwrap()["hash"]
            .as_str()
            .unwrap();

        let store2 = KeyStore::load_or_create(temp_dir.path(), new_key);

        assert!(
            store2.lookup(old_key).is_none(),
            "Old key should be invalid after rotation"
        );

        assert!(
            store2.lookup(new_key).is_some(),
            "New key should work after rotation"
        );

        let keys_json_new = fs::read_to_string(temp_dir.path().join("keys.json")).unwrap();
        let data_new: serde_json::Value = serde_json::from_str(&keys_json_new).unwrap();
        let hash_new = data_new["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["description"] == "Admin API Key")
            .unwrap()["hash"]
            .as_str()
            .unwrap();

        assert_ne!(hash_old, hash_new, "Hash should change on rotation");
    }

    #[test]
    fn test_reset_admin_key_refused_with_encrypted_material() {
        let temp_dir = TempDir::new().unwrap();
        let initial_key = "initial_admin_key_123456789abc";

        let _store = KeyStore::load_or_create(temp_dir.path(), initial_key);

        let result = reset_admin_key(temp_dir.path());
        assert!(
            result.is_err(),
            "offline reset must be refused when encrypted key material exists"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("Cannot reset admin key offline"),
            "expected refusal message, got: {err}"
        );
        assert!(
            err.contains("/internal/rotate-admin-key"),
            "refusal must point at the online rotate endpoint, got: {err}"
        );
    }

    #[test]
    fn test_reset_admin_key_succeeds_without_encrypted_material() {
        let temp_dir = TempDir::new().unwrap();
        let initial_key = "initial_admin_key_123456789abc";

        let _store = KeyStore::load_or_create(temp_dir.path(), initial_key);

        let admin_key_file = temp_dir.path().join(".admin_key");
        fs::write(&admin_key_file, initial_key).unwrap();

        fs::remove_file(temp_dir.path().join("key_material.json"))
            .expect("key_material.json should exist to remove");

        let new_key = reset_admin_key(temp_dir.path())
            .expect("Should reset admin key without encrypted material");

        assert_ne!(new_key, initial_key, "Should generate new key");
        assert!(
            new_key.starts_with("fj_admin_"),
            "New key should have correct prefix"
        );

        let file_key = fs::read_to_string(&admin_key_file).unwrap();
        assert_eq!(file_key, new_key, ".admin_key should be updated");

        let store_after_reset = KeyStore::load_or_create(temp_dir.path(), &new_key);
        assert!(
            store_after_reset.lookup(&new_key).is_some(),
            "New key should work"
        );
        assert!(
            store_after_reset.lookup(initial_key).is_none(),
            "Old key should not work"
        );
    }

    #[test]
    fn test_generate_admin_key_format() {
        let key = generate_admin_key();

        assert!(key.starts_with("fj_admin_"), "Should have fj_admin_ prefix");
        assert_eq!(key.len(), 41, "Should be fj_admin_ + 32 hex chars");

        let hex_part = &key[9..];
        assert!(
            hex_part.chars().all(|c| c.is_ascii_hexdigit()),
            "Suffix should be hex"
        );
    }

    #[test]
    fn test_admin_key_file_permissions_unix() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp_dir = TempDir::new().unwrap();
            let admin_key_file = temp_dir.path().join(".admin_key");
            let admin_key = "test_key_for_permissions_test";

            let _store = KeyStore::load_or_create(temp_dir.path(), admin_key);

            fs::write(&admin_key_file, admin_key).unwrap();
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(&admin_key_file, perms).unwrap();

            let metadata = fs::metadata(&admin_key_file).unwrap();
            let file_perms = metadata.permissions();
            let mode = file_perms.mode() & 0o777;

            assert_eq!(mode, 0o600, "Should have restrictive permissions");
        }
    }

    #[test]
    fn test_keystore_preserves_existing_keys() {
        let temp_dir = TempDir::new().unwrap();
        let admin_key = "test_admin_key";

        let store1 = KeyStore::load_or_create(temp_dir.path(), admin_key);
        let all_keys = store1.list_all();
        let initial_count = all_keys.len();

        assert!(initial_count >= 2, "Should have admin + search keys");

        let store2 = KeyStore::load_or_create(temp_dir.path(), admin_key);
        let keys_after_reload = store2.list_all();

        assert_eq!(
            keys_after_reload.len(),
            initial_count,
            "Should preserve existing keys on reload"
        );

        assert!(
            keys_after_reload
                .iter()
                .any(|k| k.description == "Admin API Key"),
            "Admin key should persist"
        );
        assert!(
            keys_after_reload
                .iter()
                .any(|k| k.description == "Default Search API Key"),
            "Search key should persist"
        );
    }

    #[test]
    fn test_cannot_delete_admin_key() {
        let temp_dir = TempDir::new().unwrap();
        let admin_key = "test_admin_key_delete_test";

        let store = KeyStore::load_or_create(temp_dir.path(), admin_key);

        let deleted = store.delete_key(admin_key);

        assert!(!deleted, "Should not be able to delete admin key");

        assert!(
            store.lookup(admin_key).is_some(),
            "Admin key should still exist"
        );
    }

    #[test]
    fn test_keystore_refuses_to_overwrite_corrupted_json() {
        let temp_dir = TempDir::new().unwrap();
        let keys_json_path = temp_dir.path().join("keys.json");
        let admin_key = "test_admin_key_corruption_test";
        let corrupted_json = "{ invalid json }";

        fs::write(&keys_json_path, corrupted_json).unwrap();

        let outcome = KeyStore::try_load_or_create(temp_dir.path(), admin_key);

        assert!(
            outcome.is_err(),
            "corrupted credential state must prevent key-store initialization"
        );
        assert_eq!(
            fs::read_to_string(&keys_json_path).unwrap(),
            corrupted_json,
            "failed initialization must preserve corrupted credential state byte-for-byte"
        );
    }

    #[test]
    fn test_admin_key_with_leading_trailing_whitespace() {
        let temp_dir = TempDir::new().unwrap();
        let key_with_spaces = " fj_admin_test_key_whitespace ";
        let trimmed_key = key_with_spaces.trim();

        let store1 = KeyStore::load_or_create(temp_dir.path(), trimmed_key);

        assert!(
            store1.lookup(trimmed_key).is_some(),
            "Trimmed key should authenticate immediately"
        );

        let admin_key_file = temp_dir.path().join(".admin_key");
        fs::write(&admin_key_file, trimmed_key).unwrap();

        let file_content = fs::read_to_string(&admin_key_file).unwrap();
        let file_key_trimmed = file_content.trim();
        let store2 = KeyStore::load_or_create(temp_dir.path(), file_key_trimmed);

        assert!(
            store2.lookup(file_key_trimmed).is_some(),
            "Trimmed key should authenticate after reload from file"
        );

        assert_eq!(file_content, trimmed_key, "File should contain trimmed key");
        assert!(
            !file_content.starts_with(' ') && !file_content.ends_with(' '),
            "File should not have leading/trailing whitespace"
        );

        assert_eq!(
            key_with_spaces.trim(),
            trimmed_key,
            "Original key with spaces should trim to expected value"
        );
    }
}

// ─── E2E secured key tests (HTTP server) ────────────────────────────────────

mod e2e {
    use super::common;
    use flapjack_http::auth::{generate_secured_api_key, KeyStore};

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn get_search_key(store: &KeyStore) -> String {
        store
            .list_all()
            .iter()
            .find(|k| k.description == "Default Search API Key")
            .unwrap()
            .hmac_key
            .clone()
            .unwrap()
    }

    async fn http_post(
        addr: &str,
        path: &str,
        body: &serde_json::Value,
        api_key: &str,
    ) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("http://{}{}", addr, path))
            .header("x-algolia-application-id", "test")
            .header("x-algolia-api-key", api_key)
            .header("content-type", "application/json")
            .json(body)
            .send()
            .await
            .unwrap()
    }

    async fn setup_index(addr: &str, admin_key: &str) {
        let docs = serde_json::json!({
            "requests": [
                {"action": "addObject", "body": {"objectID": "1", "brand": "Samsung", "name": "Galaxy S24"}},
                {"action": "addObject", "body": {"objectID": "2", "brand": "Samsung", "name": "Galaxy Tab"}},
                {"action": "addObject", "body": {"objectID": "3", "brand": "Apple", "name": "iPhone 15"}},
                {"action": "addObject", "body": {"objectID": "4", "brand": "Apple", "name": "MacBook Pro"}},
            ]
        });
        let resp = http_post(addr, "/1/indexes/products/batch", &docs, admin_key).await;
        assert_eq!(resp.status(), 200);
        let client = reqwest::Client::new();
        common::wait_for_response_task_authed(&client, addr, resp, Some(admin_key)).await;
    }

    #[tokio::test]
    async fn test_e2e_secured_key_forces_filter() -> Result<()> {
        let admin_key = "admin_key_1234567890abcdef";
        let (addr, tmp) = common::spawn_server_with_key(Some(admin_key)).await;
        let store = KeyStore::load_or_create(tmp.path(), admin_key);
        let search_key = get_search_key(&store);

        setup_index(&addr, admin_key).await;

        let settings = serde_json::json!({"attributesForFaceting": ["filterOnly(brand)"]});
        let settings_resp =
            http_post(&addr, "/1/indexes/products/settings", &settings, admin_key).await;
        let client = reqwest::Client::new();
        common::wait_for_response_task_authed(&client, &addr, settings_resp, Some(admin_key)).await;

        let unrestricted = http_post(
            &addr,
            "/1/indexes/products/query",
            &serde_json::json!({"query": ""}),
            &search_key,
        )
        .await;
        let unrestricted_body: serde_json::Value = unrestricted.json().await?;
        assert_eq!(
            unrestricted_body["nbHits"], 4,
            "unrestricted should see all 4 docs"
        );

        let secured =
            generate_secured_api_key(&search_key, "filters=brand%3ASamsung&validUntil=9999999999");
        let restricted = http_post(
            &addr,
            "/1/indexes/products/query",
            &serde_json::json!({"query": ""}),
            &secured,
        )
        .await;
        assert_eq!(restricted.status(), 200);
        let restricted_body: serde_json::Value = restricted.json().await?;
        assert_eq!(
            restricted_body["nbHits"], 2,
            "secured key should only see Samsung docs"
        );

        let hits = restricted_body["hits"].as_array().unwrap();
        for hit in hits {
            assert_eq!(hit["brand"], "Samsung", "all hits should be Samsung");
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_e2e_secured_key_restrict_indices_blocks_wrong_index() -> Result<()> {
        let admin_key = "admin_key_1234567890abcdef";
        let (addr, tmp) = common::spawn_server_with_key(Some(admin_key)).await;
        let store = KeyStore::load_or_create(tmp.path(), admin_key);
        let search_key = get_search_key(&store);

        setup_index(&addr, admin_key).await;

        let secured = generate_secured_api_key(
            &search_key,
            "restrictIndices=%5B%22other_index%22%5D&validUntil=9999999999",
        );
        let resp = http_post(
            &addr,
            "/1/indexes/products/query",
            &serde_json::json!({"query": ""}),
            &secured,
        )
        .await;
        assert_eq!(resp.status(), 403, "should be blocked from products index");

        Ok(())
    }

    #[tokio::test]
    async fn test_e2e_secured_key_expired_rejected() -> Result<()> {
        let admin_key = "admin_key_1234567890abcdef";
        let (addr, tmp) = common::spawn_server_with_key(Some(admin_key)).await;
        let store = KeyStore::load_or_create(tmp.path(), admin_key);
        let search_key = get_search_key(&store);

        let secured = generate_secured_api_key(&search_key, "validUntil=1000000000");
        let resp = http_post(
            &addr,
            "/1/indexes/products/query",
            &serde_json::json!({"query": ""}),
            &secured,
        )
        .await;
        assert_eq!(resp.status(), 403, "expired secured key should get 403");

        Ok(())
    }

    #[tokio::test]
    async fn test_e2e_secured_key_parent_index_scope_enforced() -> Result<()> {
        let admin_key = "admin_key_1234567890abcdef";
        let (addr, tmp) = common::spawn_server_with_key(Some(admin_key)).await;
        let store = KeyStore::load_or_create(tmp.path(), admin_key);

        let (_scoped, scoped_plaintext) = store.create_key(flapjack_http::auth::ApiKey {
            hash: String::new(),
            salt: String::new(),
            hmac_key: None,
            created_at: 0,
            acl: vec!["search".to_string()],
            description: "scoped".to_string(),
            indexes: vec!["allowed_*".to_string()],
            max_hits_per_query: 0,
            max_queries_per_ip_per_hour: 0,
            query_parameters: String::new(),
            referers: vec![],
            restrict_sources: None,
            validity: 0,
        });

        let secured = generate_secured_api_key(&scoped_plaintext, "validUntil=9999999999");
        let resp = http_post(
            &addr,
            "/1/indexes/products/query",
            &serde_json::json!({"query": ""}),
            &secured,
        )
        .await;
        assert_eq!(
            resp.status(),
            403,
            "parent scoped to allowed_* should block products"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_e2e_secured_key_filter_merges_with_user_filter() -> Result<()> {
        let admin_key = "admin_key_1234567890abcdef";
        let (addr, tmp) = common::spawn_server_with_key(Some(admin_key)).await;
        let store = KeyStore::load_or_create(tmp.path(), admin_key);
        let search_key = get_search_key(&store);

        setup_index(&addr, admin_key).await;

        let settings = serde_json::json!({"attributesForFaceting": ["filterOnly(brand)"]});
        let settings_resp =
            http_post(&addr, "/1/indexes/products/settings", &settings, admin_key).await;
        let client = reqwest::Client::new();
        common::wait_for_response_task_authed(&client, &addr, settings_resp, Some(admin_key)).await;

        let secured =
            generate_secured_api_key(&search_key, "filters=brand%3ASamsung&validUntil=9999999999");

        let resp = http_post(
            &addr,
            "/1/indexes/products/query",
            &serde_json::json!({"query": "Galaxy"}),
            &secured,
        )
        .await;
        let body: serde_json::Value = resp.json().await?;
        let hits = body["hits"].as_array().unwrap();
        assert!(!hits.is_empty(), "should find Samsung Galaxy docs");
        for hit in hits {
            assert_eq!(hit["brand"], "Samsung");
        }

        Ok(())
    }
}

// ─── Secured-key boundary: every read path, every embedded filter form ──────
//
// One index holds two tenants. A secured key for tenant `a` must never return
// a tenant `b` record, count, or facet value, whatever the request sends.

mod boundary {
    use super::common;
    use flapjack_http::auth::generate_secured_api_key;
    use serde_json::{json, Value};

    const ADMIN: &str = "admin_key_1234567890abcdef";
    const B_IDS: [&str; 2] = ["b1", "b2"];

    struct Fixture {
        addr: String,
        parent: String,
        _tmp: common::state::TempDir,
    }

    async fn send(
        addr: &str,
        method: reqwest::Method,
        path: &str,
        key: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .request(method, format!("http://{addr}{path}"))
            .header("x-algolia-application-id", "test")
            .header("x-algolia-api-key", key);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let body = resp.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn post(addr: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
        send(addr, reqwest::Method::POST, path, key, Some(body)).await
    }

    async fn write(addr: &str, method: reqwest::Method, path: &str, body: Value) {
        let resp = reqwest::Client::new()
            .request(method, format!("http://{addr}{path}"))
            .header("x-algolia-application-id", "test")
            .header("x-algolia-api-key", ADMIN)
            .json(&body)
            .send()
            .await
            .unwrap();
        common::wait_for_response_task_authed(&reqwest::Client::new(), addr, resp, Some(ADMIN))
            .await;
    }

    /// Two tenants in one index, plus a second index the key must not reach.
    /// The parent key holds `search` and `browse`, like a key a customer
    /// server derives browser keys from.
    async fn fixture(parent_query_parameters: &str) -> Fixture {
        let (addr, tmp) = common::spawn_server_with_key(Some(ADMIN)).await;
        let record = |id: &str, tenant: &str, color: &str, level: i64, status: &str| {
            json!({"action": "addObject", "body": {
                "objectID": id, "tenant": tenant, "color": color, "level": level,
                "status": status, "_tags": [format!("tenant_{tenant}")],
                "name": format!("alpha {id}"),
            }})
        };
        write(
            &addr,
            reqwest::Method::POST,
            "/1/indexes/tenants/batch",
            json!({"requests": [
                record("a1", "a", "red", 1, "live"),
                record("a2", "a", "red", 1, "draft"),
                record("b1", "b", "blue", 2, "live"),
                record("b2", "b", "blue", 2, "draft"),
            ]}),
        )
        .await;
        write(
            &addr,
            reqwest::Method::PUT,
            "/1/indexes/tenants/settings",
            json!({"attributesForFaceting":
                ["filterOnly(tenant)", "searchable(color)", "filterOnly(status)"]}),
        )
        .await;
        write(
            &addr,
            reqwest::Method::POST,
            "/1/indexes/private/batch",
            json!({"requests": [{"action": "addObject",
                "body": {"objectID": "p1", "secret": "other index"}}]}),
        )
        .await;
        let parent = create_key(&addr, &["search", "browse"], parent_query_parameters).await;
        Fixture {
            addr,
            parent,
            _tmp: tmp,
        }
    }

    async fn create_key(addr: &str, acl: &[&str], query_parameters: &str) -> String {
        let (status, created) = post(
            addr,
            "/1/keys",
            ADMIN,
            json!({"acl": acl, "description": "tenant parent",
                   "queryParameters": query_parameters}),
        )
        .await;
        assert_eq!(status, 200, "{created}");
        created["key"].as_str().unwrap().to_string()
    }

    fn hit_ids(body: &Value) -> Vec<String> {
        let mut ids: Vec<String> = body["hits"]
            .as_array()
            .unwrap_or_else(|| panic!("no hits in {body}"))
            .iter()
            .map(|hit| hit["objectID"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    async fn query_ids(fx: &Fixture, key: &str, body: Value) -> Vec<String> {
        let (status, resp) = post(&fx.addr, "/1/indexes/tenants/query", key, body.clone()).await;
        assert_eq!(status, 200, "query {body} -> {resp}");
        let ids = hit_ids(&resp);
        assert_eq!(
            resp["nbHits"],
            json!(ids.len()),
            "nbHits must count only visible records"
        );
        ids
    }

    async fn multi_query_ids(fx: &Fixture, key: &str, mut body: Value) -> Vec<String> {
        body["indexName"] = json!("tenants");
        let (status, resp) = post(
            &fx.addr,
            "/1/indexes/*/queries",
            key,
            json!({"requests": [body.clone()]}),
        )
        .await;
        assert_eq!(status, 200, "multi-query {body} -> {resp}");
        hit_ids(&resp["results"][0])
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    /// Claim 1. The request's filter text must not be able to change the
    /// secured side, and a request filter that does not parse on its own is
    /// refused. The legitimate-grouping case fails an implementation that
    /// merely escapes parentheses in the request text.
    #[tokio::test]
    async fn request_filter_text_cannot_escape_the_secured_filter() {
        let fx = fixture("").await;
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");

        for hostile in [
            json!({"filters": "tenant:b) OR (tenant:b"}),
            json!({"filters": "tenant:b)) OR ((tenant:b"}),
            json!({"params": "filters=tenant%3Ab)%20OR%20(tenant%3Ab"}),
        ] {
            let (status, resp) =
                post(&fx.addr, "/1/indexes/tenants/query", &key, hostile.clone()).await;
            assert_eq!(
                status, 400,
                "single search {hostile} must be refused: {resp}"
            );
            let mut multi = hostile.clone();
            multi["indexName"] = json!("tenants");
            let (status, resp) = post(
                &fx.addr,
                "/1/indexes/*/queries",
                &key,
                json!({"requests": [multi]}),
            )
            .await;
            assert_eq!(status, 400, "multi-query {hostile} must be refused: {resp}");
        }

        // Grouping inside the request is still the request's own business.
        let grouped =
            json!({"filters": "(color:red OR color:blue) AND (status:live OR status:draft)"});
        assert_eq!(
            query_ids(&fx, &key, grouped.clone()).await,
            ids(&["a1", "a2"])
        );
        assert_eq!(
            multi_query_ids(&fx, &key, grouped).await,
            ids(&["a1", "a2"])
        );

        // `filters` on the key combined with every other request filter form.
        for (request, expected) in [
            (json!({"filters": "tenant:b"}), ids(&[])),
            (
                json!({"filters": "tenant:a OR tenant:b"}),
                ids(&["a1", "a2"]),
            ),
            (json!({"filters": "NOT tenant:a"}), ids(&[])),
            (
                json!({"facetFilters": [["tenant:b", "tenant:a"]], "filters": "status:live"}),
                ids(&["a1"]),
            ),
            (json!({"numericFilters": ["level>=1"]}), ids(&["a1", "a2"])),
            (json!({"numericFilters": ["level>=2"]}), ids(&[])),
            (
                json!({"tagFilters": [["tenant_b", "tenant_a"]]}),
                ids(&["a1", "a2"]),
            ),
            (json!({"tagFilters": ["tenant_b"]}), ids(&[])),
        ] {
            assert_eq!(
                query_ids(&fx, &key, request.clone()).await,
                expected,
                "{request}"
            );
            assert_eq!(
                multi_query_ids(&fx, &key, request.clone()).await,
                expected,
                "{request}"
            );
        }
    }

    /// Claim 2. Every embedded filter-type parameter restricts, in the JSON
    /// form older clients send and the comma form the current JavaScript
    /// client sends (it joins arrays with commas).
    #[tokio::test]
    async fn every_embedded_filter_form_restricts_the_key() {
        let fx = fixture("").await;
        for params in [
            "tagFilters=%5B%22tenant_a%22%5D",
            "tagFilters=tenant_a",
            "facetFilters=%5B%22tenant%3Aa%22%5D",
            "facetFilters=tenant%3Aa",
            "facetFilters=%5B%5B%22tenant%3Aa%22%2C%22tenant%3Ac%22%5D%5D",
            "facetFilters=(tenant%3Aa%2Ctenant%3Ac)",
            "numericFilters=%5B%22level%3C2%22%5D",
            "numericFilters=level%3C2",
            "numericFilters=level%3C2%2Clevel%3E0",
            "filters=tenant%3Aa&tagFilters=tenant_a&validUntil=9999999999",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            assert_eq!(
                query_ids(&fx, &key, json!({})).await,
                ids(&["a1", "a2"]),
                "{params}"
            );
            assert_eq!(
                multi_query_ids(&fx, &key, json!({})).await,
                ids(&["a1", "a2"]),
                "{params}"
            );
            assert_eq!(
                query_ids(&fx, &key, json!({"filters": "tenant:b"})).await,
                ids(&[]),
                "{params}"
            );
            assert_eq!(
                query_ids(&fx, &key, json!({"facetFilters": ["tenant:b"]})).await,
                ids(&[]),
                "{params}"
            );
        }

        // An embedded parameter the engine cannot enforce refuses the key
        // instead of being dropped. (`optionalFilters` is not here: as on
        // Algolia it is a forced ranking parameter, not a restriction.)
        for params in [
            "facetFilters=%5B%22tenant%22%5D",
            "numericFilters=level%3Cabc",
            "tagFilters=%5B%5B%5D%5D",
            "notASearchParameter=1",
            "validUntil=soon",
            "hitsPerPage=many",
            "analytics=maybe",
            "filters=tenant%3Aa)%20OR%20(tenant%3Ab",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            let (status, resp) = post(&fx.addr, "/1/indexes/tenants/query", &key, json!({})).await;
            assert_eq!(status, 403, "{params} must refuse the key: {resp}");
        }
    }

    /// Every non-filter search parameter a secured key embeds is forced: it
    /// wins over the request, on every path that returns record fields. The
    /// key holder must not see a field the key hides, not even through
    /// highlights or snippets.
    #[tokio::test]
    async fn embedded_search_parameters_are_forced() {
        let fx = fixture("").await;
        // JSON form (older clients) and comma form (current JavaScript client).
        for params in [
            "filters=tenant%3Aa&attributesToRetrieve=%5B%22name%22%5D&hitsPerPage=1",
            "filters=tenant%3Aa&attributesToRetrieve=name&hitsPerPage=1",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            let only_name = |label: &str, hit: &Value| {
                let fields: Vec<&String> = hit
                    .as_object()
                    .unwrap_or_else(|| panic!("{label}: not a record: {hit}"))
                    .keys()
                    .filter(|field| !field.starts_with('_') && *field != "objectID")
                    .collect();
                assert_eq!(fields, vec!["name"], "{label} ({params}): {hit}");
                for derived in ["_highlightResult", "_snippetResult"] {
                    if let Some(map) = hit[derived].as_object() {
                        let shown: Vec<&String> = map.keys().collect();
                        assert!(
                            shown.iter().all(|field| *field == "name"),
                            "{label} ({params}) {derived} shows a hidden field: {hit}"
                        );
                    }
                }
            };
            let wide = json!({
                "query": "alpha",
                "attributesToRetrieve": ["*"],
                "attributesToHighlight": ["*"],
                "attributesToSnippet": ["name:5", "color:5", "status:5", "tenant:5"],
                "hitsPerPage": 10,
            });

            let (status, single) =
                post(&fx.addr, "/1/indexes/tenants/query", &key, wide.clone()).await;
            assert_eq!(status, 200, "{single}");
            let hits = single["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "embedded hitsPerPage caps: {single}");
            hits.iter().for_each(|hit| only_name("search", hit));
            assert!(hits[0]["_snippetResult"]["name"].is_object(), "{single}");

            let mut multi = wide.clone();
            multi["indexName"] = json!("tenants");
            let (status, resp) = post(
                &fx.addr,
                "/1/indexes/*/queries",
                &key,
                json!({"requests": [multi]}),
            )
            .await;
            assert_eq!(status, 200, "{resp}");
            let hits = resp["results"][0]["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "multi-query cap: {resp}");
            hits.iter().for_each(|hit| only_name("multi-query", hit));

            let (status, browse) = post(
                &fx.addr,
                "/1/indexes/tenants/browse",
                &key,
                json!({"attributesToRetrieve": ["*"], "hitsPerPage": 10}),
            )
            .await;
            assert_eq!(status, 200, "{browse}");
            let hits = browse["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "browse cap: {browse}");
            hits.iter().for_each(|hit| only_name("browse", hit));

            let (status, object) = send(
                &fx.addr,
                reqwest::Method::GET,
                "/1/indexes/tenants/a1?attributesToRetrieve=*",
                &key,
                None,
            )
            .await;
            assert_eq!(status, 200, "{object}");
            only_name("getObject", &object);

            let (status, objects) = post(
                &fx.addr,
                "/1/indexes/*/objects",
                &key,
                json!({"requests": [{"indexName": "tenants", "objectID": "a1",
                                     "attributesToRetrieve": ["*"]}]}),
            )
            .await;
            assert_eq!(status, 200, "{objects}");
            only_name("getObjects", &objects["results"][0]);
        }

        // Without a forced list nothing changes: every field is returned.
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        let (_, object) = send(
            &fx.addr,
            reqwest::Method::GET,
            "/1/indexes/tenants/a1",
            &key,
            None,
        )
        .await;
        assert_eq!(object["color"], json!("red"), "{object}");
    }

    /// The parent key's forced parameters bind every key derived from it: a
    /// secured key cannot widen them.
    #[tokio::test]
    async fn parent_forced_parameters_win_over_secured_ones() {
        let fx = fixture("attributesToRetrieve=%5B%22name%22%5D").await;
        let key = generate_secured_api_key(
            &fx.parent,
            "filters=tenant%3Aa&attributesToRetrieve=%5B%22*%22%5D",
        );
        let (status, resp) = post(
            &fx.addr,
            "/1/indexes/tenants/query",
            &key,
            json!({"attributesToRetrieve": ["*"]}),
        )
        .await;
        assert_eq!(status, 200, "{resp}");
        assert_eq!(hit_ids(&resp), ids(&["a1", "a2"]), "{resp}");
        for hit in resp["hits"].as_array().unwrap() {
            assert!(hit.get("color").is_none(), "parent list widened: {hit}");
            assert!(hit.get("name").is_some(), "{hit}");
        }
    }

    /// getObject never applies rules (as on Algolia): with a key filter the
    /// record is read by ID through that filter, so an empty-query promote
    /// rule cannot turn a visible record into a 404.
    #[tokio::test]
    async fn get_object_under_a_key_filter_ignores_rules() {
        let fx = fixture("").await;
        write(
            &fx.addr,
            reqwest::Method::PUT,
            "/1/indexes/tenants/rules/promote-a2",
            json!({"objectID": "promote-a2",
                   "conditions": [{"anchoring": "is", "pattern": ""}],
                   "consequence": {"promote": [{"objectID": "a2", "position": 0}]}}),
        )
        .await;
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        for (id, status) in [("a1", 200), ("a2", 200), ("b1", 404)] {
            let (got, body) = send(
                &fx.addr,
                reqwest::Method::GET,
                &format!("/1/indexes/tenants/{id}"),
                &key,
                None,
            )
            .await;
            assert_eq!(got, status, "getObject {id}: {body}");
            if status == 200 {
                assert_eq!(body["objectID"], json!(id), "{body}");
            }
        }
        let (status, objects) = post(
            &fx.addr,
            "/1/indexes/*/objects",
            &key,
            json!({"requests": [
                {"indexName": "tenants", "objectID": "a1"},
                {"indexName": "tenants", "objectID": "a2"},
                {"indexName": "tenants", "objectID": "b1"},
            ]}),
        )
        .await;
        assert_eq!(status, 200, "{objects}");
        assert_eq!(objects["results"][0]["objectID"], json!("a1"), "{objects}");
        assert_eq!(objects["results"][1]["objectID"], json!("a2"), "{objects}");
        assert_eq!(objects["results"][2], Value::Null, "{objects}");
    }

    /// A browse cursor carries only the request's own state: replayed under a
    /// different key it returns only what that key may see.
    #[tokio::test]
    async fn browse_cursor_replayed_under_another_key_stays_restricted() {
        let fx = fixture("").await;
        let key_a = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        let key_b = generate_secured_api_key(&fx.parent, "filters=tenant%3Ab");
        for minter in [fx.parent.as_str(), key_a.as_str()] {
            let (status, first) = post(
                &fx.addr,
                "/1/indexes/tenants/browse",
                minter,
                json!({"hitsPerPage": 1}),
            )
            .await;
            assert_eq!(status, 200, "{first}");
            let cursor = first["cursor"]
                .as_str()
                .unwrap_or_else(|| panic!("{first}"));
            let (status, replay) = post(
                &fx.addr,
                "/1/indexes/tenants/browse",
                &key_b,
                json!({"cursor": cursor}),
            )
            .await;
            assert_eq!(status, 200, "{replay}");
            for id in hit_ids(&replay) {
                assert!(id.starts_with('b'), "replayed cursor leaked {id}: {replay}");
            }
        }
    }

    /// Search by GET, with filters in the query string or in `params`.
    #[tokio::test]
    async fn search_by_get_is_restricted() {
        let fx = fixture("").await;
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        for path in [
            "/1/indexes/tenants",
            "/1/indexes/tenants/query",
            "/1/indexes/tenants?filters=tenant%3Ab",
            "/1/indexes/tenants/query?params=filters%3Dtenant%253Ab",
            "/1/indexes/tenants?params=filters%3Dtenant%253Ab)%2520OR%2520(tenant%253Ab",
        ] {
            let (status, body) = send(&fx.addr, reqwest::Method::GET, path, &key, None).await;
            if status == 200 {
                for id in hit_ids(&body) {
                    assert!(id.starts_with('a'), "GET {path} leaked {id}: {body}");
                }
            } else {
                assert_eq!(status, 400, "GET {path}: {body}");
            }
        }
        let (status, body) = send(
            &fx.addr,
            reqwest::Method::GET,
            "/1/indexes/tenants",
            &key,
            None,
        )
        .await;
        assert_eq!(
            (status, hit_ids(&body)),
            (200, ids(&["a1", "a2"])),
            "{body}"
        );
    }

    /// Algolia's exclusion form: with `*` in the list, every attribute except
    /// those named `-attr`; without `*`, only the attributes named. It hides
    /// the field from hits, highlights, snippets, browse and object reads,
    /// whether the key forces the list or the request sends it.
    #[tokio::test]
    async fn exclusion_form_of_attributes_to_retrieve_hides_the_field() {
        let fx = fixture("").await;
        let hides_color = |label: &str, hit: &Value| {
            assert!(hit.get("color").is_none(), "{label} shows color: {hit}");
            assert!(hit.get("status").is_some(), "{label} lost status: {hit}");
        };
        let wide = json!({
            "query": "alpha",
            "attributesToRetrieve": ["*"],
            "attributesToHighlight": ["*"],
            "attributesToSnippet": ["name:5", "color:5"],
        });

        // Forced by the key, in JSON form and in the comma form.
        for params in [
            "filters=tenant%3Aa&attributesToRetrieve=%5B%22*%22%2C%22-color%22%5D",
            "filters=tenant%3Aa&attributesToRetrieve=*%2C-color",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            let forced = |label: &str, hit: &Value| {
                hides_color(label, hit);
                for derived in ["_highlightResult", "_snippetResult"] {
                    if let Some(map) = hit[derived].as_object() {
                        assert!(!map.contains_key("color"), "{label} {derived}: {hit}");
                    }
                }
            };
            let (status, single) =
                post(&fx.addr, "/1/indexes/tenants/query", &key, wide.clone()).await;
            assert_eq!(status, 200, "{params}: {single}");
            assert_eq!(hit_ids(&single), ids(&["a1", "a2"]), "{single}");
            single["hits"]
                .as_array()
                .unwrap()
                .iter()
                .for_each(|hit| forced("search", hit));

            let mut multi = wide.clone();
            multi["indexName"] = json!("tenants");
            let (status, resp) = post(
                &fx.addr,
                "/1/indexes/*/queries",
                &key,
                json!({"requests": [multi]}),
            )
            .await;
            assert_eq!(status, 200, "{resp}");
            let hits = resp["results"][0]["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 2, "{resp}");
            hits.iter().for_each(|hit| forced("multi-query", hit));

            let (status, browse) = post(
                &fx.addr,
                "/1/indexes/tenants/browse",
                &key,
                json!({"attributesToRetrieve": ["*"]}),
            )
            .await;
            assert_eq!(status, 200, "{browse}");
            assert_eq!(hit_ids(&browse), ids(&["a1", "a2"]), "{browse}");
            browse["hits"]
                .as_array()
                .unwrap()
                .iter()
                .for_each(|hit| forced("browse", hit));

            let (status, object) = send(
                &fx.addr,
                reqwest::Method::GET,
                "/1/indexes/tenants/a1",
                &key,
                None,
            )
            .await;
            assert_eq!(status, 200, "{object}");
            forced("getObject", &object);

            let (status, objects) = post(
                &fx.addr,
                "/1/indexes/*/objects",
                &key,
                json!({"requests": [{"indexName": "tenants", "objectID": "a1",
                                     "attributesToRetrieve": ["*"]}]}),
            )
            .await;
            assert_eq!(status, 200, "{objects}");
            forced("getObjects", &objects["results"][0]);
        }

        // Sent by the request, with no forced list.
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        let excluding = json!({"query": "alpha", "attributesToRetrieve": ["*", "-color"]});
        let (status, single) = post(
            &fx.addr,
            "/1/indexes/tenants/query",
            &key,
            excluding.clone(),
        )
        .await;
        assert_eq!(status, 200, "{single}");
        assert_eq!(hit_ids(&single), ids(&["a1", "a2"]), "{single}");
        for hit in single["hits"].as_array().unwrap() {
            hides_color("request search", hit);
        }
        let (status, browse) = post(&fx.addr, "/1/indexes/tenants/browse", &key, excluding).await;
        assert_eq!(status, 200, "{browse}");
        for hit in browse["hits"].as_array().unwrap() {
            hides_color("request browse", hit);
        }
        let (status, objects) = post(
            &fx.addr,
            "/1/indexes/*/objects",
            &key,
            json!({"requests": [{"indexName": "tenants", "objectID": "a1",
                                 "attributesToRetrieve": ["*", "-color"]}]}),
        )
        .await;
        assert_eq!(status, 200, "{objects}");
        hides_color("request getObjects", &objects["results"][0]);

        // Without `*`, a `-attr` entry names nothing: only the listed fields.
        let (status, single) = post(
            &fx.addr,
            "/1/indexes/tenants/query",
            &key,
            json!({"query": "alpha", "attributesToRetrieve": ["name", "-color"]}),
        )
        .await;
        assert_eq!(status, 200, "{single}");
        for hit in single["hits"].as_array().unwrap() {
            let fields: Vec<&String> = hit
                .as_object()
                .unwrap()
                .keys()
                .filter(|field| !field.starts_with('_') && *field != "objectID")
                .collect();
            assert_eq!(fields, vec!["name"], "{hit}");
        }
    }

    /// `_rankingInfo.matchedGeoLocation` is copied from the record's
    /// `_geoloc`, so a key that hides `_geoloc` hides it there too.
    #[tokio::test]
    async fn ranking_info_leaves_out_a_geolocation_the_key_hides() {
        let fx = fixture("").await;
        write(
            &fx.addr,
            reqwest::Method::POST,
            "/1/indexes/tenants/batch",
            json!({"requests": [{"action": "partialUpdateObject", "body":
                {"objectID": "a1", "_geoloc": {"lat": 40.71, "lng": -74.0}}}]}),
        )
        .await;
        let body = json!({"aroundLatLng": "40.70, -74.00", "getRankingInfo": true});

        let open = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        let (status, resp) = post(&fx.addr, "/1/indexes/tenants/query", &open, body.clone()).await;
        assert_eq!(status, 200, "{resp}");
        let a1 = resp["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["objectID"] == json!("a1"))
            .unwrap_or_else(|| panic!("{resp}"));
        assert!(
            a1["_rankingInfo"]["matchedGeoLocation"].is_object(),
            "the route reports the location when nothing hides it: {resp}"
        );

        for params in [
            "filters=tenant%3Aa&attributesToRetrieve=%5B%22name%22%5D",
            "filters=tenant%3Aa&attributesToRetrieve=%5B%22*%22%2C%22-_geoloc%22%5D",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            let (status, resp) =
                post(&fx.addr, "/1/indexes/tenants/query", &key, body.clone()).await;
            assert_eq!(status, 200, "{resp}");
            let hits = resp["hits"].as_array().unwrap();
            assert!(!hits.is_empty(), "{resp}");
            for hit in hits {
                assert!(hit.get("_geoloc").is_none(), "{params}: {hit}");
                assert!(hit["_rankingInfo"].is_object(), "{params}: {hit}");
                assert!(
                    hit["_rankingInfo"].get("matchedGeoLocation").is_none(),
                    "{params} leaks the hidden location: {hit}"
                );
            }
        }
    }

    /// Browse, getObject and getObjects apply only the key's filter, field
    /// list and hits cap. A key forcing anything that could narrow which
    /// records it reads, which these routes would silently ignore, is refused.
    #[tokio::test]
    async fn record_reads_refuse_a_key_forcing_what_they_cannot_apply() {
        let fx = fixture("").await;
        let refused = |label: String, status: u16, body: &Value| {
            assert_eq!(status, 403, "{label} must be refused: {body}");
        };
        let read_all = |fx: &Fixture, key: String| {
            let addr = fx.addr.clone();
            async move {
                let (browse, body) =
                    post(&addr, "/1/indexes/tenants/browse", &key, json!({})).await;
                let (object, object_body) = send(
                    &addr,
                    reqwest::Method::GET,
                    "/1/indexes/tenants/a1",
                    &key,
                    None,
                )
                .await;
                let (objects, objects_body) = post(
                    &addr,
                    "/1/indexes/*/objects",
                    &key,
                    json!({"requests": [{"indexName": "tenants", "objectID": "a1"}]}),
                )
                .await;
                [
                    ("browse", browse, body),
                    ("getObject", object, object_body),
                    ("getObjects", objects, objects_body),
                ]
            }
        };

        for params in [
            "filters=tenant%3Aa&aroundLatLng=40.71%2C-74.00&aroundRadius=5000",
            "filters=tenant%3Aa&insideBoundingBox=%5B%5B40%2C-75%2C41%2C-73%5D%5D",
            "filters=tenant%3Aa&query=alpha%20a1",
            "filters=tenant%3Aa&restrictSearchableAttributes=%5B%22name%22%5D",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            // The key itself is valid: search applies what it forces.
            let (status, resp) = post(&fx.addr, "/1/indexes/tenants/query", &key, json!({})).await;
            assert_eq!(status, 200, "{params}: {resp}");
            for (route, status, body) in read_all(&fx, key).await {
                refused(format!("{route} with {params}"), status, &body);
            }
        }

        // The parent key's forced parameters are checked the same way.
        let parent = create_key(&fx.addr, &["search", "browse"], "query=alpha").await;
        for (route, status, body) in read_all(&fx, parent).await {
            refused(
                format!("{route} with a parent forcing query"),
                status,
                &body,
            );
        }

        // A forced parameter that cannot narrow the records read is allowed:
        // typo, rule and query-tuning settings, from a secured or parent key.
        let allowed = [
            (
                "secured typoTolerance",
                generate_secured_api_key(&fx.parent, "filters=tenant%3Aa&typoTolerance=false"),
                ids(&["a1", "a2"]),
            ),
            (
                "secured optionalFilters",
                generate_secured_api_key(
                    &fx.parent,
                    "filters=tenant%3Aa&optionalFilters=%5B%22color%3Ared%22%5D",
                ),
                ids(&["a1", "a2"]),
            ),
            (
                "parent ruleContexts",
                create_key(
                    &fx.addr,
                    &["search", "browse"],
                    "ruleContexts=%5B%22mobile%22%5D",
                )
                .await,
                ids(&["a1", "a2", "b1", "b2"]),
            ),
        ];
        for (label, key, visible) in allowed {
            let results = read_all(&fx, key).await;
            for (route, status, body) in &results {
                assert_eq!(*status, 200, "{route} with {label}: {body}");
            }
            assert_eq!(hit_ids(&results[0].2), visible, "{label}: {}", results[0].2);
            assert_eq!(
                results[1].2["objectID"],
                json!("a1"),
                "{label}: {}",
                results[1].2
            );
            assert_eq!(
                results[2].2["results"][0]["objectID"],
                json!("a1"),
                "{label}: {}",
                results[2].2
            );
        }
    }

    /// Recommend and chat do not apply a key's filter or forced parameters
    /// yet, so a key carrying either is refused there rather than read open.
    #[tokio::test]
    async fn recommend_and_chat_refuse_a_key_carrying_restrictions() {
        let fx = fixture("").await;
        let acl = ["search", "browse", "recommendation", "inference"];
        let recommend = |key: String| {
            let addr = fx.addr.clone();
            async move {
                post(
                    &addr,
                    "/1/indexes/*/recommendations",
                    &key,
                    json!({"requests": [{"indexName": "tenants", "model": "related-products",
                                         "objectID": "a1", "threshold": 0}]}),
                )
                .await
            }
        };
        let chat = |key: String| {
            let addr = fx.addr.clone();
            async move {
                post(
                    &addr,
                    "/1/indexes/tenants/chat",
                    &key,
                    json!({"query": "alpha"}),
                )
                .await
            }
        };

        let open_parent = create_key(&fx.addr, &acl, "").await;
        for key in [
            open_parent.clone(),
            generate_secured_api_key(&open_parent, "userToken=user-1&validUntil=4102444800"),
        ] {
            let (status, body) = recommend(key.clone()).await;
            assert_ne!(status, 403, "an unrestricted key reaches recommend: {body}");
            let (status, body) = chat(key).await;
            assert_ne!(status, 403, "an unrestricted key reaches chat: {body}");
        }

        let mut restricted = vec![
            generate_secured_api_key(&open_parent, "filters=tenant%3Aa"),
            generate_secured_api_key(&open_parent, "tagFilters=tenant_a"),
            generate_secured_api_key(&open_parent, "typoTolerance=false"),
            generate_secured_api_key(&open_parent, "hitsPerPage=1"),
        ];
        restricted.push(create_key(&fx.addr, &acl, "filters=tenant%3Aa").await);
        restricted.push(create_key(&fx.addr, &acl, "typoTolerance=false").await);
        for key in restricted {
            let (status, body) = recommend(key.clone()).await;
            assert_eq!(status, 403, "recommend: {body}");
            let (status, body) = chat(key).await;
            assert_eq!(status, 403, "chat: {body}");
        }
    }

    /// A non-filter parameter embedded twice refuses the key: the second
    /// value could widen the first.
    #[tokio::test]
    async fn repeated_embedded_parameter_refuses_the_key() {
        let fx = fixture("").await;
        for params in [
            "filters=tenant%3Aa&hitsPerPage=1&hitsPerPage=50",
            "filters=tenant%3Aa&attributesToRetrieve=name&attributesToRetrieve=*",
            "filters=tenant%3Aa&validUntil=1&validUntil=4102444800",
        ] {
            let key = generate_secured_api_key(&fx.parent, params);
            let (status, resp) = post(&fx.addr, "/1/indexes/tenants/query", &key, json!({})).await;
            assert_eq!(status, 403, "{params}: {resp}");
        }
        // Repeated filters are ANDed, not refused.
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa&filters=status%3Alive");
        assert_eq!(query_ids(&fx, &key, json!({})).await, ids(&["a1"]));
    }

    /// A forced value wins over the request's own value for the same
    /// parameter, not only for `attributesToRetrieve`.
    #[tokio::test]
    async fn forced_typo_tolerance_wins_over_the_request() {
        let fx = fixture("").await;
        let typo = json!({"query": "alphx", "typoTolerance": true});
        let open = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        assert_eq!(
            query_ids(&fx, &open, typo.clone()).await,
            ids(&["a1", "a2"])
        );
        let strict = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa&typoTolerance=false");
        assert_eq!(query_ids(&fx, &strict, typo.clone()).await, ids(&[]));
        assert_eq!(multi_query_ids(&fx, &strict, typo).await, ids(&[]));
    }

    /// Claim 3. Parent key `queryParameters` AND secured key AND request, the
    /// same on single search and multi-query.
    #[tokio::test]
    async fn parent_key_parameters_and_secured_filter_both_apply() {
        let fx = fixture("filters=status%3Alive").await;
        let key = generate_secured_api_key(&fx.parent, "filters=tenant%3Aa");
        for (request, expected) in [
            (json!({}), ids(&["a1"])),
            (json!({"filters": "color:red"}), ids(&["a1"])),
            (json!({"filters": "status:draft"}), ids(&[])),
            (json!({"filters": "tenant:b"}), ids(&[])),
        ] {
            assert_eq!(
                query_ids(&fx, &key, request.clone()).await,
                expected,
                "{request}"
            );
            assert_eq!(
                multi_query_ids(&fx, &key, request.clone()).await,
                expected,
                "{request}"
            );
        }
        // The parent key alone still forces its own parameters.
        assert_eq!(
            query_ids(&fx, &fx.parent, json!({})).await,
            ids(&["a1", "b1"])
        );
    }

    /// The same secured key is restricted on every read path that returns
    /// records, counts or facet values.
    #[tokio::test]
    async fn secured_filter_restricts_every_read_path() {
        let fx = fixture("").await;
        let key = generate_secured_api_key(
            &fx.parent,
            "filters=tenant%3Aa&restrictIndices=%5B%22tenants%22%5D",
        );

        let (status, browse) = post(&fx.addr, "/1/indexes/tenants/browse", &key, json!({})).await;
        assert_eq!(status, 200, "{browse}");
        assert_eq!(hit_ids(&browse), ids(&["a1", "a2"]), "browse");
        assert_eq!(browse["nbHits"], json!(2), "browse count");

        for id in B_IDS {
            let (status, resp) = send(
                &fx.addr,
                reqwest::Method::GET,
                &format!("/1/indexes/tenants/{id}"),
                &key,
                None,
            )
            .await;
            assert_eq!(status, 404, "getObject {id} must be absent: {resp}");
        }
        let (status, own) = send(
            &fx.addr,
            reqwest::Method::GET,
            "/1/indexes/tenants/a1",
            &key,
            None,
        )
        .await;
        assert_eq!((status, own["tenant"].clone()), (200, json!("a")), "{own}");

        let (status, objects) = post(
            &fx.addr,
            "/1/indexes/*/objects",
            &key,
            json!({"requests": [
                {"indexName": "tenants", "objectID": "b1"},
                {"indexName": "tenants", "objectID": "a1"},
            ]}),
        )
        .await;
        assert_eq!(status, 200, "{objects}");
        assert_eq!(
            objects["results"][0],
            Value::Null,
            "getObjects b1: {objects}"
        );
        assert_eq!(objects["results"][1]["objectID"], json!("a1"), "{objects}");

        // getObjects names its indexes in the body, so the index restriction
        // must be checked per requested index.
        let (status, resp) = post(
            &fx.addr,
            "/1/indexes/*/objects",
            &key,
            json!({"requests": [{"indexName": "private", "objectID": "p1"}]}),
        )
        .await;
        assert_eq!(
            status, 403,
            "getObjects on an index outside the key: {resp}"
        );

        let facet_values = |body: &Value| -> Vec<String> {
            let mut values: Vec<String> = body["facetHits"]
                .as_array()
                .unwrap_or_else(|| panic!("no facetHits in {body}"))
                .iter()
                .map(|hit| format!("{}={}", hit["value"].as_str().unwrap(), hit["count"]))
                .collect();
            values.sort();
            values
        };
        let (status, sffv) = post(
            &fx.addr,
            "/1/indexes/tenants/facets/color/query",
            &key,
            json!({"facetQuery": ""}),
        )
        .await;
        assert_eq!(status, 200, "{sffv}");
        assert_eq!(
            facet_values(&sffv),
            vec!["red=2".to_string()],
            "search for facet values"
        );
        let (status, multi) = post(
            &fx.addr,
            "/1/indexes/*/queries",
            &key,
            json!({"requests": [{"indexName": "tenants", "type": "facet",
                                 "facet": "color", "facetQuery": ""}]}),
        )
        .await;
        assert_eq!(status, 200, "{multi}");
        assert_eq!(
            facet_values(&multi["results"][0]),
            vec!["red=2".to_string()],
            "multi facet"
        );

        // A rule that promotes another tenant's record must not show it.
        write(
            &fx.addr,
            reqwest::Method::PUT,
            "/1/indexes/tenants/rules/promote-b1",
            json!({"objectID": "promote-b1",
                   "conditions": [{"anchoring": "contains", "pattern": "alpha"}],
                   "consequence": {"promote": [{"objectID": "b1", "position": 0}]}}),
        )
        .await;
        assert_eq!(
            query_ids(&fx, &key, json!({"query": "alpha"})).await,
            ids(&["a1", "a2"]),
            "rule promotion"
        );
        assert_eq!(
            multi_query_ids(&fx, &key, json!({"query": "alpha"})).await,
            ids(&["a1", "a2"]),
            "rule promotion in multi-query"
        );
    }
}
