mod discovery;
mod store;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pi_settings::DefaultProjectTrust;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use discovery::has_trust_requiring_project_resources;
use store::{ProjectTrustStore, ProjectTrustUpdate};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectTrustOption {
    pub label: String,
    trusted: bool,
    updates: Vec<ProjectTrustUpdate>,
    saved_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectTrustEvaluation {
    Known(bool),
    Ask(Vec<ProjectTrustOption>),
}

#[derive(Debug)]
pub struct ProjectTrustPromptRequest {
    pub cwd: PathBuf,
    pub options: Vec<ProjectTrustOption>,
    pub response: oneshot::Sender<Option<usize>>,
}

#[derive(Debug, Error)]
pub enum ProjectTrustError {
    #[error("cannot access project path {path}: {source}")]
    Canonicalize {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot access trust store {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid trust store {path}: {message}")]
    InvalidStore { path: PathBuf, message: String },
    #[error("project trust prompt is unavailable")]
    PromptUnavailable,
}

#[derive(Clone)]
pub struct ProjectTrustService {
    store: ProjectTrustStore,
    trust_override: Option<bool>,
    default_trust: DefaultProjectTrust,
    interactive: bool,
    decisions: Arc<Mutex<HashMap<PathBuf, bool>>>,
    prompt_sender: mpsc::UnboundedSender<ProjectTrustPromptRequest>,
}

impl ProjectTrustService {
    pub fn new(
        agent_dir: &Path,
        trust_override: Option<bool>,
        interactive: bool,
        default_trust: DefaultProjectTrust,
    ) -> Result<(Self, mpsc::UnboundedReceiver<ProjectTrustPromptRequest>), ProjectTrustError> {
        let (prompt_sender, prompt_receiver) = mpsc::unbounded_channel();
        Ok((
            Self {
                store: ProjectTrustStore::new(agent_dir),
                trust_override,
                default_trust,
                interactive,
                decisions: Arc::new(Mutex::new(HashMap::new())),
                prompt_sender,
            },
            prompt_receiver,
        ))
    }

    pub fn evaluate(&self, cwd: &Path) -> Result<ProjectTrustEvaluation, ProjectTrustError> {
        self.evaluate_inner(cwd, false)
            .map(|(evaluation, _)| evaluation)
    }

    /// Inspect authorization for reading or adding project resources without granting trust,
    /// prompting, or creating a trust store/lock. An empty project is not implicit permission
    /// to install executable resources. Atomic store writes make this lock-free read coherent.
    pub fn evaluate_resource_access(
        &self,
        cwd: &Path,
    ) -> Result<ProjectTrustEvaluation, ProjectTrustError> {
        self.evaluate_inner(cwd, true)
            .map(|(evaluation, _)| evaluation)
    }

    fn evaluate_inner(
        &self,
        cwd: &Path,
        resource_access: bool,
    ) -> Result<(ProjectTrustEvaluation, bool), ProjectTrustError> {
        let cwd = normalize_path(cwd)?;
        if let Some(decision) = self.trust_override {
            return Ok((ProjectTrustEvaluation::Known(decision), true));
        }
        if let Some(decision) = self
            .decisions
            .lock()
            .expect("trust decisions poisoned")
            .get(&cwd)
        {
            return Ok((ProjectTrustEvaluation::Known(*decision), true));
        }
        if !resource_access && !has_trust_requiring_project_resources(&cwd)? {
            // No resources means no authorization is needed, not permission to add resources.
            return Ok((ProjectTrustEvaluation::Known(true), false));
        }
        let entry = if resource_access {
            self.store.get_entry_read_only(&cwd)?
        } else {
            self.store.get_entry(&cwd)?
        };
        if let Some(entry) = entry {
            return Ok((ProjectTrustEvaluation::Known(entry.decision), true));
        }
        let evaluation = match self.default_trust {
            DefaultProjectTrust::Always => ProjectTrustEvaluation::Known(true),
            DefaultProjectTrust::Never => ProjectTrustEvaluation::Known(false),
            DefaultProjectTrust::Ask if !self.interactive => ProjectTrustEvaluation::Known(false),
            DefaultProjectTrust::Ask => {
                ProjectTrustEvaluation::Ask(project_trust_options(&cwd, true)?)
            }
        };
        Ok((evaluation, true))
    }

    pub fn remember(&self, cwd: &Path, trusted: bool) -> Result<(), ProjectTrustError> {
        let cwd = normalize_path(cwd)?;
        self.decisions
            .lock()
            .expect("trust decisions poisoned")
            .insert(cwd, trusted);
        Ok(())
    }

    pub fn has_trust_requiring_resources(&self, cwd: &Path) -> Result<bool, ProjectTrustError> {
        has_trust_requiring_project_resources(cwd)
    }

    pub fn save_decision(&self, cwd: &Path, trusted: bool) -> Result<(), ProjectTrustError> {
        let cwd = normalize_path(cwd)?;
        self.store.set_many(&[ProjectTrustUpdate {
            path: cwd.clone(),
            decision: Some(trusted),
        }])?;
        self.remember(&cwd, trusted)
    }

    pub fn apply_option(
        &self,
        cwd: &Path,
        option: &ProjectTrustOption,
    ) -> Result<bool, ProjectTrustError> {
        if !option.updates.is_empty() {
            self.store.set_many(&option.updates)?;
        }
        self.remember(cwd, option.trusted)?;
        Ok(option.trusted)
    }

    pub fn manual_options(&self, cwd: &Path) -> Result<Vec<ProjectTrustOption>, ProjectTrustError> {
        project_trust_options(cwd, false)
    }

    pub async fn resolve(&self, cwd: &Path) -> Result<bool, ProjectTrustError> {
        let (evaluation, cacheable) = self.evaluate_inner(cwd, false)?;
        match evaluation {
            ProjectTrustEvaluation::Known(trusted) => {
                if cacheable {
                    self.remember(cwd, trusted)?;
                }
                Ok(trusted)
            }
            ProjectTrustEvaluation::Ask(options) => {
                let (response, receiver) = oneshot::channel();
                self.prompt_sender
                    .send(ProjectTrustPromptRequest {
                        cwd: normalize_path(cwd)?,
                        options: options.clone(),
                        response,
                    })
                    .map_err(|_| ProjectTrustError::PromptUnavailable)?;
                let selected = receiver
                    .await
                    .map_err(|_| ProjectTrustError::PromptUnavailable)?;
                let trusted = match selected.and_then(|index| options.get(index)) {
                    Some(option) => self.apply_option(cwd, option)?,
                    None => false,
                };
                self.remember(cwd, trusted)?;
                Ok(trusted)
            }
        }
    }
}

pub(super) fn project_trust_options(
    cwd: &Path,
    include_session_only: bool,
) -> Result<Vec<ProjectTrustOption>, ProjectTrustError> {
    let cwd = normalize_path(cwd)?;
    let mut options = vec![ProjectTrustOption {
        label: "Trust".to_string(),
        trusted: true,
        updates: vec![ProjectTrustUpdate {
            path: cwd.clone(),
            decision: Some(true),
        }],
        saved_path: Some(cwd.clone()),
    }];
    if let Some(parent) = cwd.parent() {
        options.push(ProjectTrustOption {
            label: format!("Trust parent folder ({})", parent.display()),
            trusted: true,
            updates: vec![
                ProjectTrustUpdate {
                    path: parent.to_path_buf(),
                    decision: Some(true),
                },
                ProjectTrustUpdate {
                    path: cwd.clone(),
                    decision: None,
                },
            ],
            saved_path: Some(parent.to_path_buf()),
        });
    }
    if include_session_only {
        options.push(ProjectTrustOption {
            label: "Trust (this session only)".to_string(),
            trusted: true,
            updates: Vec::new(),
            saved_path: None,
        });
    }
    options.push(ProjectTrustOption {
        label: "Do not trust".to_string(),
        trusted: false,
        updates: vec![ProjectTrustUpdate {
            path: cwd.clone(),
            decision: Some(false),
        }],
        saved_path: Some(cwd.clone()),
    });
    if include_session_only {
        options.push(ProjectTrustOption {
            label: "Do not trust (this session only)".to_string(),
            trusted: false,
            updates: Vec::new(),
            saved_path: None,
        });
    }
    Ok(options)
}

pub(super) fn normalize_path(path: &Path) -> Result<PathBuf, ProjectTrustError> {
    fs::canonicalize(path).map_err(|source| ProjectTrustError::Canonicalize {
        path: path.to_path_buf(),
        source,
    })
}
