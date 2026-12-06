//! Tier 3 procedural skills store, Git project scope binding, review guard, and Curator.

pub mod curator;
pub(crate) mod project;
pub(crate) mod review_guard;
pub(crate) mod store;

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::config::HermesMemoryConfig;
use crate::model::StoreError;
use project::{ProjectInfo, detect_project, find_git_repo_root};
pub(crate) use store::{
    SkillCreate, SkillDocument, SkillError, SkillRoots, SkillScope, SkillUpdate,
    validate_curated_document,
};

/// Scoped Pi-native skill roots owned by the Hermes plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedSkillRoots {
    /// Global Hermes skill library (e.g. `<agent-dir>/pi-hermes-memory/skills`).
    pub global: PathBuf,
    /// Trusted enclosing Git checkout skill library (`<git-root>/.hermes/skills`), if any.
    pub project: Option<PathBuf>,
}

impl ManagedSkillRoots {
    /// Returns all active roots in flat path form (`global`, followed by `project` when present).
    pub fn into_paths(self) -> Vec<PathBuf> {
        let mut roots = vec![self.global];
        if let Some(project) = self.project {
            roots.push(project);
        }
        roots
    }
}

/// Returns `true` when the enclosing Git checkout defines `.hermes/skills`
/// and therefore requires project trust before loading.
pub(crate) fn has_trust_requiring_project_skills(cwd: &Path) -> bool {
    find_git_repo_root(cwd).is_some_and(|root| root.join(".hermes/skills").exists())
}

#[derive(Debug, Clone)]
struct ProjectState {
    info: ProjectInfo,
}

/// Owns global and trusted project-scoped procedural skills.
pub(crate) struct SkillLibraryStore {
    global_skills_dir: PathBuf,
    pi_global_skills_dir: PathBuf,
    project_trusted: bool,
    project: RwLock<Option<ProjectState>>,
}

impl SkillLibraryStore {
    pub(crate) fn discover_managed_skill_roots(
        agent_dir: &Path,
        cwd: &Path,
        project_trusted: bool,
    ) -> ManagedSkillRoots {
        let config = HermesMemoryConfig::load_profile(agent_dir);
        let global = config.global_dir(agent_dir).join("skills");
        let project = if project_trusted {
            detect_project(cwd)
                .root
                .map(|root| root.join(".hermes/skills"))
        } else {
            None
        };
        ManagedSkillRoots { global, project }
    }

    pub(crate) fn managed_skill_roots(
        agent_dir: &Path,
        cwd: &Path,
        project_trusted: bool,
    ) -> Vec<PathBuf> {
        Self::discover_managed_skill_roots(agent_dir, cwd, project_trusted).into_paths()
    }

    pub(crate) fn load(
        agent_dir: &Path,
        global_dir: &Path,
        cwd: &Path,
        project_trusted: bool,
    ) -> Result<Self, StoreError> {
        let global_skills_dir = global_dir.join("skills");
        let pi_global_skills_dir = agent_dir.join("skills");
        store::ensure_and_migrate(
            &SkillRoots {
                global_root: &global_skills_dir,
                project_root: None,
                pi_global_root: &pi_global_skills_dir,
                project_key: None,
            },
            &agent_dir.join("memory").join("skills"),
            global_dir,
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        let library = Self {
            global_skills_dir,
            pi_global_skills_dir,
            project_trusted,
            project: RwLock::new(None),
        };
        library.bind_project(cwd);
        Ok(library)
    }

    pub(crate) fn bind_project(&self, cwd: &Path) -> Option<String> {
        let info = if self.project_trusted {
            detect_project(cwd)
        } else {
            ProjectInfo {
                name: None,
                root: None,
            }
        };
        let next_name = info.name.clone();
        let current_info = self
            .project
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|project| project.info.clone());
        if current_info.as_ref() == Some(&info) {
            return next_name;
        }
        *self
            .project
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            next_name.is_some().then_some(ProjectState { info });
        next_name
    }

    pub(crate) fn current_project_name(&self) -> Option<String> {
        self.project
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|project| project.info.name.clone())
    }

    pub(crate) fn global_skill_root(&self) -> PathBuf {
        self.global_skills_dir.clone()
    }

    pub(crate) fn curator_targets(&self, cwd: &Path) -> Vec<curator::scope::Target> {
        curator::scope::Target::discover(self.global_skill_root(), cwd, self.project_trusted)
    }

    pub(crate) fn skill_root(&self, scope: SkillScope) -> Result<PathBuf, SkillError> {
        self.with_skill_roots(|roots| match scope {
            SkillScope::Global => Ok(roots.global_root.to_path_buf()),
            SkillScope::Project => roots
                .project_root
                .map(Path::to_path_buf)
                .ok_or(SkillError::ProjectUnavailable),
        })
    }

    pub(crate) fn create_skill(&self, input: SkillCreate) -> Result<SkillDocument, SkillError> {
        self.with_skill_roots(|roots| store::create(&roots, input))
    }

    pub(crate) fn list_skills(&self) -> Result<Vec<SkillDocument>, SkillError> {
        self.with_skill_roots(|roots| store::list(&roots))
    }

    pub(crate) fn view_skill(&self, skill_id: &str) -> Result<SkillDocument, SkillError> {
        self.with_skill_roots(|roots| store::view(&roots, skill_id))
    }

    pub(crate) fn update_skill(&self, input: SkillUpdate) -> Result<SkillDocument, SkillError> {
        self.with_skill_roots(|roots| store::update(&roots, input))
    }

    pub(crate) fn patch_skill(
        &self,
        skill_id: &str,
        section: &str,
        content: &str,
    ) -> Result<SkillDocument, SkillError> {
        self.with_skill_roots(|roots| store::patch(&roots, skill_id, section, content))
    }

    pub(crate) fn delete_skill(&self, skill_id: &str) -> Result<SkillDocument, SkillError> {
        self.with_skill_roots(|roots| store::delete(&roots, skill_id))
    }

    pub(crate) fn move_skill(
        &self,
        skill_id: &str,
        target_scope: SkillScope,
    ) -> Result<SkillDocument, SkillError> {
        self.with_skill_roots(|roots| store::move_to_scope(&roots, skill_id, target_scope))
    }

    fn with_skill_roots<T>(
        &self,
        operation: impl FnOnce(SkillRoots<'_>) -> Result<T, SkillError>,
    ) -> Result<T, SkillError> {
        let project = self.current_project_name();
        let project_root = self
            .project
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|project| project.info.root.as_ref())
            .map(|root| root.join(".hermes/skills"));
        operation(SkillRoots {
            global_root: &self.global_skills_dir,
            project_root: project_root.as_deref(),
            pi_global_root: &self.pi_global_skills_dir,
            project_key: project.as_deref(),
        })
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    #[test]
    fn discover_managed_skill_roots_scopes_global_and_trusted_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let agent = root.join("agent");
        let repo = root.join("repo");
        let subdir = repo.join("packages/app");
        let outside = root.join("not-a-repo");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let trusted = SkillLibraryStore::discover_managed_skill_roots(&agent, &subdir, true);
        assert_eq!(trusted.global, agent.join("pi-hermes-memory/skills"));
        assert_eq!(trusted.project, Some(repo.join(".hermes/skills")));
        assert_eq!(
            SkillLibraryStore::managed_skill_roots(&agent, &subdir, true),
            vec![
                agent.join("pi-hermes-memory/skills"),
                repo.join(".hermes/skills"),
            ]
        );

        let untrusted = SkillLibraryStore::discover_managed_skill_roots(&agent, &subdir, false);
        assert_eq!(untrusted.global, agent.join("pi-hermes-memory/skills"));
        assert_eq!(untrusted.project, None);

        let non_git = SkillLibraryStore::discover_managed_skill_roots(&agent, &outside, true);
        assert_eq!(non_git.project, None);
    }

    #[test]
    fn trust_probe_detects_repository_hermes_skills_from_root_and_subdirs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let subdir = repo.join("a/b");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&subdir).unwrap();

        assert!(!has_trust_requiring_project_skills(&repo));
        assert!(!has_trust_requiring_project_skills(&subdir));

        std::fs::create_dir_all(repo.join(".hermes/skills/example")).unwrap();
        assert!(has_trust_requiring_project_skills(&repo));
        assert!(has_trust_requiring_project_skills(&subdir));
    }
}
