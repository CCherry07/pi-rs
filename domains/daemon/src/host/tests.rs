use std::fs;
use std::path::Path;
use std::process::Command;

use pi_coding::ProjectTrustService;
use pi_daemon_kernel::{AccessProfile, RunOutboxContext};
use pi_settings::DefaultProjectTrust;
use pi_workspace::{WorkspaceRoot, WorkspaceRootId, WorkspaceSpec};

use super::workspace_tool::{
    DaemonSessionState, DaemonWorkspaceState, PersistedDaemonWorkspaceState, WorkspaceEnterMode,
    build_isolated_worktree_spec,
};
use super::worktrees::{ManagedWorktree, ManagedWorktreeService};

fn run_git_test(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Pi Test")
        .env("GIT_AUTHOR_EMAIL", "pi@example.com")
        .env("GIT_COMMITTER_NAME", "Pi Test")
        .env("GIT_COMMITTER_EMAIL", "pi@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn sanitizes_traversal_and_preserves_dirty_or_unmerged_worktrees_on_prune() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git_test(&repo, &["init", "-b", "master"]);
    fs::write(repo.join("README.md"), "v1\n").unwrap();
    run_git_test(&repo, &["add", "."]);
    run_git_test(&repo, &["commit", "-m", "init"]);

    let svc = ManagedWorktreeService::new(&agent_dir);

    // Path traversal must be rejected.
    assert!(svc.ensure_worktree("../escape", &repo, None, "s1").is_err());
    assert!(svc.ensure_worktree("a/b", &repo, None, "s1").is_err());
    assert!(svc.ensure_worktree("ok", &repo, None, "../s1").is_err());
    assert!(
        svc.ensure_worktree("ok", &repo, Some("nonexistent-branch"), "s1")
            .is_err()
    );

    // Fallback chain resolves `refs/heads/master` when no `origin/HEAD` or `main` exists.
    let clean = svc
        .ensure_worktree("svc", &repo, None, "0194f0a1-7b2c-7000-8000-112233445566")
        .unwrap();
    assert_eq!(clean.base_ref, "refs/heads/master");
    assert!(clean.branch.starts_with("pi/0194f0a1-"));

    // Idempotent reuse returns exact same worktree path and branch.
    let reused = svc
        .ensure_worktree("svc", &repo, None, "0194f0a1-7b2c-7000-8000-112233445566")
        .unwrap();
    assert_eq!(clean.worktree_path, reused.worktree_path);
    assert_eq!(clean.branch, reused.branch);

    // Worktree with an unmerged commit (clean `git status`, but ahead of base_commit) MUST survive prune!
    let ahead = svc
        .ensure_worktree("svc", &repo, None, "ahead-committed")
        .unwrap();
    fs::write(ahead.worktree_path.join("README.md"), "v2\n").unwrap();
    run_git_test(&ahead.worktree_path, &["add", "."]);
    run_git_test(&ahead.worktree_path, &["commit", "-m", "agent fix"]);
    assert_eq!(
        run_git_test(&ahead.worktree_path, &["status", "--porcelain"]),
        ""
    );

    // Worktree with an untracked file MUST also survive prune!
    let untracked = svc
        .ensure_worktree("svc", &repo, None, "dirty-untracked")
        .unwrap();
    fs::write(untracked.worktree_path.join("notes.txt"), "wip\n").unwrap();

    let pruned = svc.prune_clean_idle(0).unwrap();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0].session_id, "0194f0a1-7b2c-7000-8000-112233445566");
    assert!(!clean.worktree_path.exists());
    assert!(ahead.worktree_path.is_dir());
    assert!(untracked.worktree_path.is_dir());
    assert_eq!(svc.list().unwrap().len(), 2);
}

#[test]
fn build_isolated_worktree_spec_preserves_custom_primary_root_id_without_secondary_collision() {
    let temp = tempfile::tempdir().unwrap();
    let app_root = temp.path().join("app");
    let secondary_named_primary = temp.path().join("secondary");
    let wt_dir = temp.path().join("wt");
    fs::create_dir_all(&app_root).unwrap();
    fs::create_dir_all(&secondary_named_primary).unwrap();
    fs::create_dir_all(&wt_dir).unwrap();

    let base_spec = WorkspaceSpec::new(
        vec![
            WorkspaceRoot::external("app-main", "app", &app_root),
            WorkspaceRoot::external("primary", "shared", &secondary_named_primary),
        ],
        WorkspaceRootId::new("app-main"),
        &app_root,
    )
    .unwrap();
    let wt = ManagedWorktree {
        workspace_name: "app".to_owned(),
        session_id: "s-1".to_owned(),
        short_session_id: "s-1".to_owned(),
        repo_root: app_root,
        worktree_path: wt_dir.clone(),
        branch: "pi/s-1".to_owned(),
        base_ref: "main".to_owned(),
        base_commit: "deadbeef".to_owned(),
        created_at_ms: 1_000,
        last_accessed_at_ms: 1_000,
    };

    let isolated = build_isolated_worktree_spec(&base_spec, &wt)
        .expect("must not collide when a secondary root uses ID `primary`");
    assert_eq!(
        isolated.primary_root_id(),
        &WorkspaceRootId::new("app-main")
    );
    assert_eq!(isolated.cwd(), wt_dir.as_path());
    assert_eq!(isolated.roots().len(), 2);
}

#[test]
fn apply_persisted_recomputes_project_trust_from_source_repository_root() {
    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().join("agent");
    let home_dir = agent_dir.join("daemon/home");
    let untrusted_repo = temp.path().join("untrusted");
    let trusted_repo = temp.path().join("trusted");
    let wt_dir = agent_dir.join("daemon/worktrees/ws/s1");
    for dir in [&home_dir, &untrusted_repo, &trusted_repo, &wt_dir] {
        fs::create_dir_all(dir).unwrap();
    }

    let (trust, _rx) =
        ProjectTrustService::new(&agent_dir, None, false, DefaultProjectTrust::Ask).unwrap();
    trust.save_decision(&trusted_repo, true).unwrap();

    let state = DaemonSessionState::new(
        agent_dir,
        trust,
        true,
        DaemonWorkspaceState {
            workspace_name: None,
            mode: None,
            snapshot: WorkspaceSpec::from_cwd(&home_dir).snapshot(),
            confine_to_roots: false,
            worktree: None,
            workspace_instructions: None,
            context_files: Vec::new(),
        },
        AccessProfile::owner(),
        Vec::new(),
        None,
    );

    let wt_spec = WorkspaceSpec::from_cwd(&wt_dir);
    state.apply_persisted(&PersistedDaemonWorkspaceState {
        workspace_name: "untrusted".to_owned(),
        mode: WorkspaceEnterMode::IsolatedWorktree,
        active_cwd: wt_dir.clone(),
        source_repo_root: Some(untrusted_repo),
        spec: wt_spec.clone(),
        confine_to_roots: true,
        worktree: None,
        allowlisted_build_commands: Vec::new(),
    });
    assert!(!state.is_project_trusted());

    state.apply_persisted(&PersistedDaemonWorkspaceState {
        workspace_name: "trusted".to_owned(),
        mode: WorkspaceEnterMode::IsolatedWorktree,
        active_cwd: wt_dir,
        source_repo_root: Some(trusted_repo),
        spec: wt_spec,
        confine_to_roots: true,
        worktree: None,
        allowlisted_build_commands: Vec::new(),
    });
    assert!(state.is_project_trusted());
}

#[test]
fn effective_run_context_updates_allowed_attachment_roots_for_owner() {
    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().join("agent");
    let home_dir = agent_dir.join("daemon/home");
    let wt_dir = agent_dir.join("daemon/worktrees/ws/s1");
    let secondary_dir = temp.path().join("secondary");
    for dir in [&home_dir, &wt_dir, &secondary_dir] {
        fs::create_dir_all(dir).unwrap();
    }

    let (trust, _rx) =
        ProjectTrustService::new(&agent_dir, None, false, DefaultProjectTrust::Ask).unwrap();

    let owner_state = DaemonSessionState::new(
        agent_dir.clone(),
        trust.clone(),
        false,
        DaemonWorkspaceState {
            workspace_name: None,
            mode: None,
            snapshot: WorkspaceSpec::from_cwd(&home_dir).snapshot(),
            confine_to_roots: false,
            worktree: None,
            workspace_instructions: None,
            context_files: Vec::new(),
        },
        AccessProfile::owner(),
        Vec::new(),
        None,
    );
    let thread = pi_plugin::channel::ThreadKey::new("local-webhook", "dm-owner");
    owner_state.set_run_context(Some(RunOutboxContext::conversational(thread.clone())), 0);

    let before = owner_state.effective_run_context().unwrap();
    assert_eq!(before.agent_dir(), Some(agent_dir.as_path()));
    assert!(before.allowed_attachment_roots().contains(&home_dir));
    assert!(
        before
            .allowed_attachment_roots()
            .contains(&agent_dir.join("daemon").join("attachments"))
    );
    assert!(
        before
            .allowed_attachment_roots()
            .contains(&std::env::temp_dir())
    );
    assert!(!before.allowed_attachment_roots().contains(&wt_dir));

    let wt_spec = WorkspaceSpec::new(
        vec![
            WorkspaceRoot::external("primary", "ws", &wt_dir),
            WorkspaceRoot::external("secondary", "shared", &secondary_dir),
        ],
        WorkspaceRootId::new("primary"),
        &wt_dir,
    )
    .unwrap();
    owner_state.apply_persisted(&PersistedDaemonWorkspaceState {
        workspace_name: "ws".to_owned(),
        mode: WorkspaceEnterMode::IsolatedWorktree,
        active_cwd: wt_dir.clone(),
        source_repo_root: None,
        spec: wt_spec,
        confine_to_roots: true,
        worktree: None,
        allowlisted_build_commands: Vec::new(),
    });

    let after = owner_state.effective_run_context().unwrap();
    assert_eq!(after.workspace(), Some("ws"));
    assert!(after.allowed_attachment_roots().contains(&wt_dir));
    assert!(after.allowed_attachment_roots().contains(&secondary_dir));
    assert!(
        after
            .allowed_attachment_roots()
            .contains(&agent_dir.join("daemon").join("attachments"))
    );
    assert!(
        after
            .allowed_attachment_roots()
            .contains(&std::env::temp_dir())
    );
}
