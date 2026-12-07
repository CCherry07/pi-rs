use super::*;

fn latest_store() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    McpOAuthCredentialStore,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mcp-auth.json");
    std::fs::write(&path, store::LATEST_DOCUMENT).unwrap();
    let credentials = McpOAuthCredentialStore::new(path.clone());
    (directory, path, credentials)
}

#[test]
fn read_only_load_does_not_rewrite_credential_bytes() {
    let (_directory, path, store) = latest_store();

    assert!(
        store
            .has_credentials("alpha", "https://server.example/mcp")
            .unwrap()
    );
    assert_eq!(
        std::fs::read(path).unwrap(),
        store::LATEST_DOCUMENT.as_bytes()
    );
}

#[tokio::test]
async fn credential_mutation_preserves_vendor_fields_pending_state_and_other_servers() {
    let (_directory, path, store) = latest_store();
    let before: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let state: StoredAuthorizationState = serde_json::from_value(serde_json::json!({
        "pkce_verifier": "new-pkce",
        "csrf_token": "csrf-a",
        "expected_issuer": null,
        "require_issuer": false,
        "created_at": 1_700_000_002_u64,
        "requested_scopes": ["gamma"]
    }))
    .unwrap();

    let server = store
        .for_server("alpha", "https://server.example/mcp")
        .unwrap();
    StateStore::save(&server, "csrf-a", state).await.unwrap();

    let bytes = std::fs::read(path).unwrap();
    let after: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        after["servers"]["alpha|https://server.example/mcp"]["credentials"],
        before["servers"]["alpha|https://server.example/mcp"]["credentials"]
    );
    assert_eq!(
        after["servers"]["alpha|https://server.example/mcp"]["pending"]["csrf-b"],
        before["servers"]["alpha|https://server.example/mcp"]["pending"]["csrf-b"]
    );
    assert_eq!(
        after["servers"]["zeta|https://other.example/mcp"],
        before["servers"]["zeta|https://other.example/mcp"]
    );
    assert!(after["servers"]["alpha|https://server.example/mcp"]["pending"]["csrf-a"].is_object());
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("\"vendor_z\": 1.00"));
    assert!(text.find("\"vendor_z\"").unwrap() < text.find("\"vendor_a\"").unwrap());
}

#[test]
fn document_without_the_current_version_is_not_loaded() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mcp-auth.json");
    let old = store::LATEST_DOCUMENT.replacen("  \"version\": 1,\n", "", 1);
    std::fs::write(&path, old).unwrap();
    let credentials = McpOAuthCredentialStore::new(path);

    assert!(
        credentials
            .has_credentials("alpha", "https://server.example/mcp")
            .is_err()
    );
}

#[tokio::test]
async fn credential_compare_and_swap_uses_the_private_revision() {
    let (_directory, _path, store) = latest_store();
    let server = store
        .for_server("alpha", "https://server.example/mcp")
        .unwrap();
    let current = server.load_record().await.unwrap().unwrap();
    let expected = current.revision().unwrap();
    let replacement = StoredCredentialsRecord::from_tokens(
        "client-two".into(),
        McpOAuthTokens {
            access_token: "rotated-access".into(),
            token_type: "Bearer".into(),
            refresh_token: Some("rotated-refresh".into()),
            expires_in: Some(7200),
            scope: Some("gamma".into()),
        },
        vec!["gamma".into()],
        Some(1_700_000_003),
    );

    assert!(
        !server
            .replace_record_if_revision([0; 32], replacement.clone())
            .await
            .unwrap()
    );
    assert!(
        server
            .replace_record_if_revision(expected, replacement)
            .await
            .unwrap()
    );
    assert_eq!(
        server
            .load_record()
            .await
            .unwrap()
            .unwrap()
            .token_response()
            .unwrap()
            .access_token(),
        "rotated-access"
    );
}

#[test]
fn custom_credential_repository_drives_oauth_store_without_filesystem() {
    struct CustomRepo {
        id: String,
        blob: Mutex<Option<Vec<u8>>>,
    }

    impl McpCredentialRepository for CustomRepo {
        fn label(&self) -> String {
            format!("custom:{}", self.id)
        }

        fn source_identity(&self) -> Option<String> {
            Some(format!("custom:{}", self.id))
        }

        fn load_json(&self) -> Result<Option<Vec<u8>>, String> {
            Ok(self.blob.lock().unwrap().clone())
        }

        fn transact_json(&self, update: McpCredentialTransaction<'_>) -> Result<(), String> {
            let mut guard = self.blob.lock().unwrap();
            if let Some(next) = update(guard.as_deref())? {
                *guard = Some(next);
            }
            Ok(())
        }
    }

    let repo = Arc::new(CustomRepo {
        id: "sqlite-mock".to_string(),
        blob: Mutex::new(None),
    });
    let store = McpOAuthCredentialStore::from_repository(repo.clone());
    assert!(
        !store
            .has_credentials("alpha", "https://server.example/mcp")
            .unwrap()
    );
    store
        .save_tokens(
            "alpha",
            "https://server.example/mcp",
            "client-1",
            McpOAuthTokens {
                access_token: "token-1".into(),
                token_type: "Bearer".into(),
                refresh_token: Some("refresh-1".into()),
                expires_in: Some(3600),
                scope: Some("read".into()),
            },
        )
        .unwrap();
    assert!(
        store
            .has_credentials("alpha", "https://server.example/mcp")
            .unwrap()
    );
    let cloned = McpOAuthCredentialStore::from_repository(Arc::new(CustomRepo {
        id: "sqlite-mock".to_string(),
        blob: Mutex::new(repo.blob.lock().unwrap().clone()),
    }));
    let config = crate::McpServerConfig::http("alpha", "https://server.example/mcp");
    assert!(
        McpClientAuth::default()
            .with_oauth_store(store.clone())
            .same_source(&McpClientAuth::default().with_oauth_store(cloned), &config)
    );
    assert!(
        store
            .sign_out("alpha", "https://server.example/mcp")
            .unwrap()
    );
    assert!(
        !store
            .has_credentials("alpha", "https://server.example/mcp")
            .unwrap()
    );
}
