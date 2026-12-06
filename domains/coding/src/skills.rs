//! Read-only product configuration for the Desktop skill-file management seam.
//! Does not initialize providers, sessions, native plugins or background memory work.

use std::path::Path;

use pi::plugin::{CommandSourceInfo, CommandSourceOrigin, CommandSourceScope};
use pi::skills::{
    SkillLoaderOptions, SkillOverridePatterns, SkillPathEntry, SkillPrecedenceTier,
    management::SkillLibrary,
};
use pi_plugin_memory_hermes::{HermesMemoryPlugin, discover_managed_skill_roots};
use pi_settings::{SettingsContext, SettingsManager};

use crate::host::settings::GenerationSettings;
use crate::{Config, ProjectTrustEvaluation, ProjectTrustService};

fn package_skill_entry(
    resource: &pi_js_package_manager::ResolvedSkillResource,
    tier: SkillPrecedenceTier,
) -> SkillPathEntry {
    let scope = match resource.scope {
        pi_js_package_manager::ResolvedResourceScope::Workspace
        | pi_js_package_manager::ResolvedResourceScope::Project => CommandSourceScope::Project,
        pi_js_package_manager::ResolvedResourceScope::User => CommandSourceScope::User,
        pi_js_package_manager::ResolvedResourceScope::Temporary => CommandSourceScope::Temporary,
    };
    let origin = match resource.origin {
        pi_js_package_manager::ResolvedResourceOrigin::Package => CommandSourceOrigin::Package,
        pi_js_package_manager::ResolvedResourceOrigin::TopLevel => CommandSourceOrigin::TopLevel,
    };
    SkillPathEntry::new(&resource.path)
        .with_tier(tier)
        .with_source_info(CommandSourceInfo {
            path: String::new(),
            source: resource.source.clone(),
            scope,
            origin,
            base_dir: Some(resource.base_dir.to_string_lossy().into_owned()),
            changelog_path: None,
        })
}

pub(crate) fn runtime_skill_options(
    config: &Config,
    settings: &GenerationSettings,
    trusted: bool,
    hermes: bool,
) -> SkillLoaderOptions {
    let mut options = SkillLoaderOptions::new(&config.cwd, &config.agent_dir);
    options.include_defaults = config.discover_skills;
    options.project_trusted = trusted;
    // Legacy Pi's `enableSkillCommands` hides `/skill:<name>` from interactive autocomplete only;
    // manual `/skill:<name>` expansion and RPC `get_commands` stay active.
    options.enable_commands = true;

    // 1. Explicit CLI `-e` package skills survive `--no-skills`.
    for resource in settings
        .js_skill_resources
        .iter()
        .filter(|resource| resource.explicit_cli)
    {
        options.sourced_paths.push(package_skill_entry(
            resource,
            SkillPrecedenceTier::ExplicitPackage,
        ));
    }

    // 2. Automatic discovery, settings.skills, configured packages, and Hermes managed roots.
    if config.discover_skills {
        let scoped = &settings.skill_settings;
        options.default_override_patterns = SkillOverridePatterns {
            project_base: (!scoped.project_base.as_os_str().is_empty())
                .then(|| scoped.project_base.clone()),
            project_patterns: scoped.project_patterns.clone(),
            user_base: (!scoped.user_base.as_os_str().is_empty()).then(|| scoped.user_base.clone()),
            user_patterns: scoped.user_patterns.clone(),
        };

        let workspace_base_str = scoped.workspace_base.to_string_lossy().into_owned();
        for path in &scoped.workspace_plain_paths {
            options.sourced_paths.push(
                SkillPathEntry::new(path)
                    .with_tier(SkillPrecedenceTier::ProjectConfig)
                    .with_patterns(scoped.workspace_patterns.clone(), &scoped.workspace_base)
                    .with_source_info(CommandSourceInfo {
                        path: String::new(),
                        source: "local".to_string(),
                        scope: CommandSourceScope::Project,
                        origin: CommandSourceOrigin::TopLevel,
                        base_dir: (!workspace_base_str.is_empty())
                            .then(|| workspace_base_str.clone()),
                        changelog_path: None,
                    }),
            );
        }

        let project_base_str = scoped.project_base.to_string_lossy().into_owned();
        for path in &scoped.project_plain_paths {
            options.sourced_paths.push(
                SkillPathEntry::new(path)
                    .with_tier(SkillPrecedenceTier::ProjectConfig)
                    .with_patterns(scoped.project_patterns.clone(), &scoped.project_base)
                    .with_source_info(CommandSourceInfo {
                        path: String::new(),
                        source: "local".to_string(),
                        scope: CommandSourceScope::Project,
                        origin: CommandSourceOrigin::TopLevel,
                        base_dir: (!project_base_str.is_empty()).then(|| project_base_str.clone()),
                        changelog_path: None,
                    }),
            );
        }

        let user_base_str = scoped.user_base.to_string_lossy().into_owned();
        for path in &scoped.user_plain_paths {
            options.sourced_paths.push(
                SkillPathEntry::new(path)
                    .with_tier(SkillPrecedenceTier::UserConfig)
                    .with_patterns(scoped.user_patterns.clone(), &scoped.user_base)
                    .with_source_info(CommandSourceInfo {
                        path: String::new(),
                        source: "local".to_string(),
                        scope: CommandSourceScope::User,
                        origin: CommandSourceOrigin::TopLevel,
                        base_dir: (!user_base_str.is_empty()).then(|| user_base_str.clone()),
                        changelog_path: None,
                    }),
            );
        }

        if hermes {
            let roots = discover_managed_skill_roots(&config.agent_dir, &config.cwd, trusted);
            if let Some(project_root) = roots.project {
                options.project_additional_paths.push(project_root);
            }
            options.user_additional_paths.push(roots.global);
        }

        for resource in settings
            .js_skill_resources
            .iter()
            .filter(|resource| !resource.explicit_cli)
        {
            options
                .sourced_paths
                .push(package_skill_entry(resource, SkillPrecedenceTier::Package));
        }
    }

    // 3. Direct CLI `--skill` fallback paths survive `--no-skills` and report missing/non-markdown paths.
    options
        .fallback_paths
        .extend(config.explicit_skill_paths.iter().cloned());

    // 4. Extension `resources_discover` skill paths survive `--no-skills`.
    for path in &settings.extension_skill_paths {
        options.sourced_paths.push(
            SkillPathEntry::new(path)
                .with_tier(SkillPrecedenceTier::Discovered)
                .with_source_info(CommandSourceInfo {
                    path: String::new(),
                    source: "local".to_string(),
                    scope: CommandSourceScope::Temporary,
                    origin: CommandSourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                }),
        );
    }

    options
}

/// Builds a fresh disk view using Desktop's native-only resource configuration.
/// Unknown trust is treated as untrusted; this read never opens a trust dialog.
pub fn desktop_skill_library(
    agent_dir: &Path,
    cwd: Option<&Path>,
    trust: &ProjectTrustService,
) -> Result<(SkillLibrary, bool), String> {
    let trusted = match cwd {
        Some(cwd) => matches!(
            trust.evaluate(cwd).map_err(|e| e.to_string())?,
            ProjectTrustEvaluation::Known(true)
        ),
        None => false,
    };
    let base = cwd.unwrap_or(agent_dir);
    let snapshot = SettingsManager::new(agent_dir).load(&SettingsContext::new(base, trusted));
    let mut config = Config::new(base.to_path_buf(), agent_dir.to_path_buf());
    config.discover_extensions = false;
    let mut settings = GenerationSettings::from_snapshot(&config, &snapshot);
    let installed_resources =
        pi_js_package_manager::PackageManager::new(config.javascript_resolve_request(trusted))
            .installed_skill_resources();
    settings.skill_paths.extend(
        installed_resources
            .iter()
            .map(|resource| resource.path.clone()),
    );
    settings.js_skill_resources.extend(installed_resources);
    let hermes =
        HermesMemoryPlugin::configured_enabled(agent_dir).map_err(|error| match error {
            pi_plugin::PrepareError::InvalidOptions(message)
            | pi_plugin::PrepareError::Initialization(message) => message,
        })?;
    let options = runtime_skill_options(&config, &settings, trusted, hermes);
    let destination = match cwd {
        Some(cwd) if trusted => Some(cwd.join(".pi/skills")),
        Some(_) => None,
        None => Some(agent_dir.join("skills")),
    };
    Ok((SkillLibrary::new(options, destination), trusted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_options_only_add_configured_and_cross_feature_roots() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let agent_dir = dir.path().join("agent");
        let config = Config::new(cwd.clone(), agent_dir.clone());
        let mut settings = GenerationSettings::default();
        settings
            .skill_settings
            .user_plain_paths
            .push(cwd.join("configured-skills"));
        settings.values.enable_skill_commands = false;

        let options = runtime_skill_options(&config, &settings, false, false);
        assert!(options.include_defaults);
        assert!(!options.project_trusted);
        // enableSkillCommands hides interactive autocomplete only; command registration stays enabled.
        assert!(options.enable_commands);
        assert!(options.project_additional_paths.is_empty());
        assert!(options.user_additional_paths.is_empty());
        assert!(options.fallback_paths.is_empty());
        assert_eq!(
            options
                .sourced_paths
                .iter()
                .map(|entry| (&entry.path, entry.tier))
                .collect::<Vec<_>>(),
            vec![(
                &cwd.join("configured-skills"),
                SkillPrecedenceTier::UserConfig
            )]
        );

        let with_hermes = runtime_skill_options(&config, &settings, false, true);
        let expected_roots = discover_managed_skill_roots(&agent_dir, &cwd, false);
        assert!(with_hermes.project_additional_paths.is_empty());
        assert_eq!(
            with_hermes.user_additional_paths,
            vec![expected_roots.global]
        );
        assert!(with_hermes.fallback_paths.is_empty());
    }

    #[test]
    fn hermes_repo_skills_load_only_when_hermes_and_trust_are_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(repo.join(".hermes/skills/release")).unwrap();
        std::fs::write(
            repo.join(".hermes/skills/release/SKILL.md"),
            "---\nname: release\ndescription: Release repository\n---\nBody",
        )
        .unwrap();
        std::fs::create_dir_all(agent_dir.join("pi-hermes-memory/skills/global-proc")).unwrap();
        std::fs::write(
            agent_dir.join("pi-hermes-memory/skills/global-proc/SKILL.md"),
            "---\nname: global-proc\ndescription: Global procedure\n---\nBody",
        )
        .unwrap();

        let config = Config::new(cwd, agent_dir);
        let settings = GenerationSettings::default();

        // Hermes disabled, even when project is trusted: .hermes/skills is NOT discovered.
        let disabled =
            pi::skills::SkillsPlugin::load(runtime_skill_options(&config, &settings, true, false));
        assert!(!disabled.skills().iter().any(|s| s.name == "release"));
        assert!(!disabled.skills().iter().any(|s| s.name == "global-proc"));

        // Hermes enabled, project untrusted: only global Hermes skill loads.
        let untrusted =
            pi::skills::SkillsPlugin::load(runtime_skill_options(&config, &settings, false, true));
        assert!(!untrusted.skills().iter().any(|s| s.name == "release"));
        assert!(untrusted.skills().iter().any(|s| s.name == "global-proc"));

        // Hermes enabled, project trusted: both repo .hermes/skills and global skill load.
        let trusted_opts = runtime_skill_options(&config, &settings, true, true);
        assert_eq!(
            trusted_opts.project_additional_paths,
            vec![repo.join(".hermes/skills")]
        );
        let trusted = pi::skills::SkillsPlugin::load(trusted_opts);
        assert!(trusted.skills().iter().any(|s| s.name == "release"));
        assert!(trusted.skills().iter().any(|s| s.name == "global-proc"));
    }

    #[test]
    fn explicit_skills_survive_settings_refresh_and_session_cwd_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::path::PathBuf::from("project");
        let agent_dir = dir.path().join("agent");
        let mut config = Config::new(cwd, agent_dir.clone());
        config.set_skill_paths(["extra-skills".into()]);
        config.cwd = dir.path().join("next-project");
        let snapshot =
            SettingsManager::new(&agent_dir).load(&SettingsContext::new(&config.cwd, false));
        let settings = GenerationSettings::from_snapshot(&config, &snapshot);

        let options = runtime_skill_options(&config, &settings, false, false);
        assert!(options.additional_paths.is_empty());
        assert_eq!(
            options.fallback_paths,
            [std::env::current_dir()
                .unwrap()
                .join("project/extra-skills")]
        );
        assert!(options.include_defaults);
        assert!(!options.project_trusted);
    }

    #[test]
    fn disk_view_gates_projects_and_never_initializes_memory() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let agent = root.join("agent");
        let project = root.join("project");
        std::fs::create_dir_all(project.join(".pi/skills/check")).unwrap();
        std::fs::write(
            project.join(".pi/skills/check/SKILL.md"),
            "---\nname: check\ndescription: Check\n---\nBody",
        )
        .unwrap();
        let (trust, _) =
            ProjectTrustService::new(&agent, None, false, pi_settings::DefaultProjectTrust::Ask)
                .unwrap();
        let (library, trusted) = desktop_skill_library(&agent, Some(&project), &trust).unwrap();
        assert!(!trusted);
        assert!(library.destination().is_none());
        assert!(
            !library
                .list()
                .iter()
                .any(|row| row.path.starts_with(&project))
        );
        assert!(!agent.join("pi-hermes-memory").exists());
        trust.remember(&project, true).unwrap();
        let (library, trusted) = desktop_skill_library(&agent, Some(&project), &trust).unwrap();
        assert!(trusted);
        assert!(library.list().iter().any(|row| row.name == "check"));
        assert!(!agent.join("pi-hermes-memory").exists());
    }

    #[test]
    fn disk_view_preserves_memory_profile_selection_without_opening_stores() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let skill = agent.join("pi-hermes-memory/skills/managed/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            &skill,
            "---\nname: managed\ndescription: Managed\n---\nBody",
        )
        .unwrap();
        let (trust, _) =
            ProjectTrustService::new(&agent, None, false, pi_settings::DefaultProjectTrust::Ask)
                .unwrap();
        for (raw, expected) in [
            ("{}", true),
            (r#"{"enabled":false}"#, false),
            (r#"{"provider":"local"}"#, false),
        ] {
            std::fs::write(agent.join("memory.json"), raw).unwrap();
            let (library, _) = desktop_skill_library(&agent, None, &trust).unwrap();
            assert_eq!(
                library.list().iter().any(|row| row.name == "managed"),
                expected
            );
            assert!(!agent.join("pi-hermes-memory/sessions.db").exists());
        }
        std::fs::write(agent.join("memory.json"), "not json").unwrap();
        assert!(desktop_skill_library(&agent, None, &trust).is_err());
        assert!(!agent.join("pi-hermes-memory/sessions.db").exists());
        assert!(skill.exists());
    }
}
