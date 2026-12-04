use std::fs;
use std::path::Path;

use pi_settings::DefaultProjectTrust;

use super::{
    ProjectTrustEvaluation, ProjectTrustService, ProjectTrustUpdate,
    has_trust_requiring_project_resources, project_trust_options,
};

fn service(root: &Path) -> ProjectTrustService {
    ProjectTrustService::new(&root.join("agent"), None, true, DefaultProjectTrust::Ask)
        .unwrap()
        .0
}

#[test]
fn nearest_saved_ancestor_decision_wins() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("project");
    let child = parent.join("packages/app");
    fs::create_dir_all(child.join(".pi/skills")).unwrap();
    let service = service(root.path());
    service
        .store
        .set_many(&[
            ProjectTrustUpdate {
                path: parent.clone(),
                decision: Some(true),
            },
            ProjectTrustUpdate {
                path: child.clone(),
                decision: Some(false),
            },
        ])
        .unwrap();

    assert_eq!(
        service.evaluate(&child).unwrap(),
        ProjectTrustEvaluation::Known(false)
    );
    assert_eq!(
        service.evaluate(&parent).unwrap(),
        ProjectTrustEvaluation::Known(true)
    );
}

#[test]
fn trust_parent_removes_a_child_override() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("project");
    let child = parent.join("app");
    fs::create_dir_all(child.join(".pi/skills")).unwrap();
    let service = service(root.path());
    service.store.set(&child, Some(false)).unwrap();
    let option = project_trust_options(&child, true)
        .unwrap()
        .into_iter()
        .find(|option| option.label.starts_with("Trust parent"))
        .unwrap();

    service.apply_option(&child, &option).unwrap();

    assert_eq!(
        service.store.get_entry(&child).unwrap().unwrap().path,
        fs::canonicalize(parent).unwrap()
    );
    assert!(service.store.get_entry(&child).unwrap().unwrap().decision);
}

#[test]
fn bare_pi_directory_does_not_require_trust() {
    for resource in ["settings.json", "mcp.json"] {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".pi")).unwrap();
        assert!(!has_trust_requiring_project_resources(root.path()).unwrap());
        fs::write(root.path().join(".pi").join(resource), "{}").unwrap();
        assert!(has_trust_requiring_project_resources(root.path()).unwrap());
    }
}

#[test]
fn retired_desktop_extensions_do_not_require_trust() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join(".pi/desktop-extensions/example")).unwrap();

    assert!(!has_trust_requiring_project_resources(root.path()).unwrap());
}

#[test]
fn native_plugin_directory_requires_trust() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join(".pi/plugins/example")).unwrap();

    assert!(has_trust_requiring_project_resources(root.path()).unwrap());
}

#[test]
fn native_plugin_install_state_requires_trust() {
    for resource in ["plugins.json", "plugins.lock"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".pi").join(resource);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}").unwrap();
        assert!(has_trust_requiring_project_resources(root.path()).unwrap());
    }
}

#[test]
fn ancestor_agents_skills_require_trust() {
    let root = tempfile::tempdir().unwrap();
    let child = root.path().join("a/b");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(root.path().join(".agents/skills/example")).unwrap();
    assert!(has_trust_requiring_project_resources(&child).unwrap());
}

#[test]
fn repository_hermes_skills_require_trust() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let child = repo.join("a/b");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join(".hermes/skills/example")).unwrap();
    fs::create_dir_all(&child).unwrap();

    assert!(has_trust_requiring_project_resources(&child).unwrap());
}

#[test]
fn ancestor_pi_agents_require_trust() {
    let root = tempfile::tempdir().unwrap();
    let child = root.path().join("a/b");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(root.path().join(".pi/agents")).unwrap();

    assert!(has_trust_requiring_project_resources(&child).unwrap());
}

#[test]
fn noninteractive_ask_defaults_to_untrusted() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("project/.pi/skills")).unwrap();
    let (service, _) = ProjectTrustService::new(
        &root.path().join("agent"),
        None,
        false,
        DefaultProjectTrust::Ask,
    )
    .unwrap();

    assert_eq!(
        service.evaluate(&root.path().join("project")).unwrap(),
        ProjectTrustEvaluation::Known(false)
    );
}

#[test]
fn global_default_project_trust_matches_pi_values() {
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    fs::create_dir_all(project.join(".pi/skills")).unwrap();
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("settings.json"),
        r#"{"defaultProjectTrust":"always"}"#,
    )
    .unwrap();

    let (service, _) =
        ProjectTrustService::new(&agent, None, true, DefaultProjectTrust::Always).unwrap();

    assert_eq!(
        service.evaluate(&project).unwrap(),
        ProjectTrustEvaluation::Known(true)
    );
}

#[test]
fn null_store_entries_are_accepted_but_do_not_decide() {
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    fs::create_dir_all(project.join(".pi/skills")).unwrap();
    fs::create_dir_all(&agent).unwrap();
    let project = fs::canonicalize(project).unwrap();
    fs::write(
        agent.join("trust.json"),
        format!("{{\n  {:?}: null\n}}\n", project.to_string_lossy()),
    )
    .unwrap();

    let (service, _) =
        ProjectTrustService::new(&agent, None, true, DefaultProjectTrust::Ask).unwrap();

    assert!(matches!(
        service.evaluate(&project).unwrap(),
        ProjectTrustEvaluation::Ask(_)
    ));
}

#[tokio::test]
async fn unresolved_runtime_cwd_waits_for_the_tui_decision_broker() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(project.join(".pi/skills")).unwrap();
    let (service, mut requests) = ProjectTrustService::new(
        &root.path().join("agent"),
        None,
        true,
        DefaultProjectTrust::Ask,
    )
    .unwrap();
    let resolver = service.clone();
    let resolved_project = project.clone();
    let resolution = tokio::spawn(async move { resolver.resolve(&resolved_project).await });
    let request = requests.recv().await.unwrap();
    assert_eq!(request.cwd, fs::canonicalize(&project).unwrap());

    request.response.send(Some(2)).unwrap();

    assert!(resolution.await.unwrap().unwrap());
    assert_eq!(
        service.evaluate(&project).unwrap(),
        ProjectTrustEvaluation::Known(true)
    );
    assert!(!root.path().join("agent/trust.json").exists());
}

#[test]
fn save_decision_persists_decision_and_reports_resource_presence() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let service = service(root.path());
    assert!(!service.has_trust_requiring_resources(&project).unwrap());

    fs::create_dir_all(project.join(".pi/skills")).unwrap();
    assert!(service.has_trust_requiring_resources(&project).unwrap());

    service.save_decision(&project, true).unwrap();
    assert_eq!(
        service.evaluate(&project).unwrap(),
        ProjectTrustEvaluation::Known(true)
    );
    assert!(root.path().join("agent/trust.json").exists());
}
