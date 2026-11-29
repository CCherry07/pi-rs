use std::path::Path;

use pi_agent::AgentOptions;
use pi_runtime::PiRuntime;
use pi_session::{
    AgentSessionOptions, CreateSessionOptions, MultiSessionManager, OpenSessionOptions,
    PreparedSessionGeneration, SessionGenerationRequest, SessionStore,
};
use pi_test_support::ScriptedProviderPlugin;
use serde_json::{Value, json};

fn manager() -> MultiSessionManager {
    MultiSessionManager::new(|request: SessionGenerationRequest| async move {
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .agent_options(AgentOptions {
                provider_id: "scripted".into(),
                model_id: "test".into(),
                cwd: request.cwd,
                ..AgentOptions::default()
            })
            .build()?;
        Ok(PreparedSessionGeneration::new(
            runtime,
            AgentSessionOptions::default(),
        ))
    })
}

fn write_legacy(path: &Path, version: u32, cwd: &Path) -> Vec<u8> {
    let mut header = json!({
        "type": "session",
        "id": format!("public-legacy-v{version}"),
        "timestamp": "2025-01-01T00:00:00Z",
        "cwd": cwd
    });
    if version != 1 {
        header["version"] = json!(version);
    }
    let message = if version == 1 {
        json!({
            "type": "message",
            "timestamp": "2025-01-01T00:00:01Z",
            "message": {"role": "user", "content": "legacy", "timestamp": 1}
        })
    } else {
        json!({
            "type": "message",
            "id": "legacy-message",
            "parentId": null,
            "timestamp": "2025-01-01T00:00:01Z",
            "message": {"role": "user", "content": "legacy", "timestamp": 1}
        })
    };
    let bytes = [header, message]
        .iter()
        .map(|value: &Value| serde_json::to_string(value).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(path, bytes.as_bytes()).unwrap();
    bytes.into_bytes()
}

#[tokio::test]
async fn legacy_resume_public_api_uses_a_managed_v4_copy() {
    let directory = tempfile::tempdir().unwrap();
    let managed = directory.path().join("managed");
    let selected = directory.path().join("selected");
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::create_dir_all(&selected).unwrap();
    let source = selected.join("legacy.jsonl");
    let source_bytes = write_legacy(&source, 3, directory.path());
    let manager = manager();
    let session = manager
        .create_session(CreateSessionOptions::new(
            directory.path(),
            managed.join("current.jsonl"),
        ))
        .await
        .unwrap();

    session.resume_session(&source).await.unwrap();

    let destination = session.path();
    assert_eq!(destination.parent(), Some(managed.as_path()));
    assert_ne!(destination, source);
    assert!(destination.exists());
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    let imported = SessionStore::read(destination).unwrap();
    assert_eq!(
        imported.header.metadata.as_ref().unwrap()["piCodingAgentImport"]["sourceVersion"],
        3
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_resume_startup_open_places_the_v4_copy_beside_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("legacy.jsonl");
    let source_bytes = write_legacy(&source, 2, directory.path());
    let manager = manager();

    let session = manager
        .open_session(&source, OpenSessionOptions::default())
        .await
        .unwrap();

    let destination = session.path();
    assert_eq!(destination.parent(), source.parent());
    assert_ne!(destination, source);
    uuid::Uuid::parse_str(destination.file_stem().unwrap().to_str().unwrap()).unwrap();
    assert!(destination.exists());
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    manager.shutdown().await.unwrap();
}
