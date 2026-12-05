use std::path::PathBuf;

use thiserror::Error;

use crate::SettingsScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsDiagnosticKind {
    Read,
    Parse,
    InvalidValue,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDiagnostic {
    pub scope: SettingsScope,
    pub path: PathBuf,
    pub kind: SettingsDiagnosticKind,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("project is not trusted; refusing to write project settings")]
    ProjectNotTrusted,
    #[error("workspace preset settings in workspaces.json are read-only")]
    WorkspaceReadOnly,
    #[error("cannot {operation} settings {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid settings {path}: {message}")]
    InvalidDocument { path: PathBuf, message: String },
    #[error("cannot encode settings {path}: {message}")]
    Encode { path: PathBuf, message: String },
}
