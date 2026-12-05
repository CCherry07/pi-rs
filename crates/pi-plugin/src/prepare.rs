/// Host-supplied environment for preparing an unpublished plugin instance.
///
/// Constructing this context performs no discovery or filesystem operations.
/// Domain hosts attach their own typed extensions and serializable metadata
/// onto [`crate::Environment`].
#[derive(Debug, Clone, Default)]
pub struct PrepareContext {
    environment: crate::Environment,
}

impl PrepareContext {
    pub fn new(environment: crate::Environment) -> Self {
        Self { environment }
    }

    pub fn env(&self) -> &crate::Environment {
        &self.environment
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error("invalid plugin options: {0}")]
    InvalidOptions(String),
    #[error("plugin initialization failed: {0}")]
    Initialization(String),
}

pub type PrepareResult<T> = Result<T, PrepareError>;

impl PrepareError {
    pub fn initialization(message: impl Into<String>) -> Self {
        Self::Initialization(message.into())
    }
}
