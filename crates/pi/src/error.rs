use pi_plugin::ProviderError;
use pi_runtime::RuntimeError;
use pi_session::{MultiSessionManagerError, SessionError};

#[derive(Debug, thiserror::Error)]
pub enum PiError {
    #[error("environment variable `{0}` is not set or is empty")]
    MissingEnvironmentVariable(&'static str),
    #[error("invalid model selection `{0}`: expected `<provider>/<model>`")]
    InvalidModelSelection(String),
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    SessionManager(#[from] MultiSessionManagerError),
    #[error("{0}")]
    Configuration(String),
}
