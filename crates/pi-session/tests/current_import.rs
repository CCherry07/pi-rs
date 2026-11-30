use std::fs;
use std::path::Path;

use pi_session::{AgentMessage, HistoryError, SessionHeader, SessionStore, stage_session_import};
use serde_json::{Value, json};

fn create_current_session(path: &Path, cwd: &Path) {
    let store = SessionStore::create(path, SessionHeader::new("native-session", cwd)).unwrap();
    store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "native",
                "timestamp": 1,
                "unknownMessage": {"preserve": true}
            }))
            .unwrap(),
        )
        .unwrap();
}

#[test]
fn staging_api_returns_history_error() {
    let directory = tempfile::tempdir().unwrap();
    let result = stage_session_import(
        &directory.path().join("missing.jsonl"),
        &directory.path().join("destination.jsonl"),
    );

    assert_eq!(
        std::any::type_name_of_val(&result),
        std::any::type_name::<Result<pi_session::StagedSessionImport, HistoryError>>()
    );
}

#[test]
fn staging_rejects_pre_v4_session_files() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("v3.jsonl");
    let destination = directory.path().join("staged.jsonl");
    fs::write(
        &source,
        "{\"type\":\"session\",\"version\":3,\"id\":\"legacy\",\"timestamp\":\"2025-01-01T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();

    assert!(stage_session_import(&source, &destination).is_err());
    assert!(!destination.exists());
}

#[test]
fn stages_v4_as_an_exact_validated_copy() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("native.jsonl");
    let destination = directory.path().join("native-copy.jsonl");
    create_current_session(&source, directory.path());
    let original = fs::read(&source).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();

    assert_eq!(staged.path(), destination);
    assert_eq!(fs::read(&destination).unwrap(), original);
    assert_eq!(staged.store().load().unwrap().entries.len(), 1);
    staged.commit();
    assert_eq!(fs::read(&destination).unwrap(), original);
    assert_eq!(fs::read(&source).unwrap(), original);
}

#[test]
fn v4_stage_preserves_a_missing_final_newline_until_the_first_append() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("native-no-newline.jsonl");
    let destination = directory.path().join("native-no-newline-copy.jsonl");
    create_current_session(&source, directory.path());
    let mut original = fs::read(&source).unwrap();
    assert_eq!(original.pop(), Some(b'\n'));
    fs::write(&source, &original).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), original);
    staged
        .store()
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "continued",
                "timestamp": 2
            }))
            .unwrap(),
        )
        .unwrap();

    let repaired = fs::read(&destination).unwrap();
    let mut expected_prefix = original.clone();
    expected_prefix.push(b'\n');
    assert!(repaired.starts_with(&expected_prefix));
    assert_eq!(SessionStore::read(&destination).unwrap().entries.len(), 2);
    assert_eq!(fs::read(&source).unwrap(), original);
    staged.commit();
}

#[test]
fn v4_stage_preserves_a_torn_tail_until_the_first_append() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("native-torn-tail.jsonl");
    let destination = directory.path().join("native-torn-tail-copy.jsonl");
    create_current_session(&source, directory.path());
    let valid_prefix = fs::read(&source).unwrap();
    let mut original = valid_prefix.clone();
    original.extend_from_slice(b"{\"kind\":\"entry\"");
    fs::write(&source, &original).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), original);
    staged
        .store()
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "continued",
                "timestamp": 2
            }))
            .unwrap(),
        )
        .unwrap();

    let repaired = fs::read(&destination).unwrap();
    assert!(repaired.starts_with(&valid_prefix));
    for line in repaired
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        serde_json::from_slice::<Value>(line).unwrap();
    }
    assert_eq!(SessionStore::read(&destination).unwrap().entries.len(), 2);
    assert_eq!(fs::read(&source).unwrap(), original);
    staged.commit();
}

#[cfg(unix)]
#[test]
fn dangling_destination_is_never_followed_or_removed() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.jsonl");
    let external = directory.path().join("external-owner.jsonl");
    let destination = directory.path().join("destination.jsonl");
    create_current_session(&source, directory.path());
    symlink(&external, &destination).unwrap();

    assert!(stage_session_import(&source, &destination).is_err());
    assert!(
        fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!external.exists());
}

#[test]
fn stage_uses_destination_permissions_instead_of_readonly_source_permissions() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("readonly-native.jsonl");
    let destination = directory.path().join("writable-stage.jsonl");
    create_current_session(&source, directory.path());
    let mut permissions = fs::metadata(&source).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&source, permissions).unwrap();

    let staged = stage_session_import(&source, &destination).unwrap();
    assert!(!fs::metadata(&destination).unwrap().permissions().readonly());
    staged
        .store()
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "continued",
                "timestamp": 2
            }))
            .unwrap(),
        )
        .unwrap();
    staged.commit();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&source, permissions).unwrap();
    }
}

#[test]
fn rollback_does_not_delete_a_replacement_at_the_staged_path() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.jsonl");
    let destination = directory.path().join("staged.jsonl");
    create_current_session(&source, directory.path());

    let staged = stage_session_import(&source, &destination).unwrap();
    fs::remove_file(&destination).unwrap();
    fs::write(&destination, b"external replacement\n").unwrap();
    drop(staged);

    assert_eq!(fs::read(&destination).unwrap(), b"external replacement\n");
}

#[test]
fn staged_publication_rejects_path_replacement_and_preserves_the_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.jsonl");
    let destination = directory.path().join("staged.jsonl");
    let replacement = b"external replacement\n";
    create_current_session(&source, directory.path());

    let staged = stage_session_import(&source, &destination).unwrap();
    fs::remove_file(&destination).unwrap();
    fs::write(&destination, replacement).unwrap();

    assert!(staged.validate_publication().is_err());
    drop(staged);
    assert_eq!(fs::read(&destination).unwrap(), replacement);
}

#[test]
fn rollback_retires_the_shared_writer_before_removing_the_stage() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.jsonl");
    let destination = directory.path().join("staged.jsonl");
    let preserved_inode = directory.path().join("preserved-stage.jsonl");
    create_current_session(&source, directory.path());

    let staged = stage_session_import(&source, &destination).unwrap();
    let retained_store = staged.store().clone();
    retained_store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "open the shared writer",
                "timestamp": 3
            }))
            .unwrap(),
        )
        .unwrap();
    fs::hard_link(&destination, &preserved_inode).unwrap();

    drop(staged);

    assert!(!destination.exists());
    fs::rename(&preserved_inode, &destination).unwrap();
    let error = retained_store
        .append_message(
            AgentMessage::custom(json!({
                "role": "user",
                "content": "must never reopen a rolled-back journal",
                "timestamp": 4
            }))
            .unwrap(),
        )
        .unwrap_err();
    assert!(
        matches!(&error, HistoryError::Io(error) if error.kind() == std::io::ErrorKind::BrokenPipe)
    );
}

#[test]
fn failed_or_refused_staging_is_failure_clean() {
    let directory = tempfile::tempdir().unwrap();
    let valid = directory.path().join("valid.jsonl");
    create_current_session(&valid, directory.path());

    let existing = directory.path().join("existing.jsonl");
    fs::write(&existing, b"external owner\n").unwrap();
    assert!(stage_session_import(&valid, &existing).is_err());
    assert_eq!(fs::read(&existing).unwrap(), b"external owner\n");

    let malformed = directory.path().join("malformed.jsonl");
    fs::write(
        &malformed,
        b"{\"kind\":\"header\",\"version\":4,\"id\":\"bad\"}\nnot-json\n",
    )
    .unwrap();
    let malformed_destination = directory.path().join("malformed-copy.jsonl");
    assert!(stage_session_import(&malformed, &malformed_destination).is_err());
    assert!(!malformed_destination.exists());
}
