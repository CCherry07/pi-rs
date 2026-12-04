//! Product credential storage, environment precedence, OAuth refresh, and readiness checks.

mod check;
mod js_oauth;
mod provider_env;
mod source;
mod store;

pub use check::{
    AuthCheckOptions, AuthCheckResult, AuthCheckStatus, check_auth, pkce_s256_challenge,
};
pub(crate) use js_oauth::{CodingProviderAuthAccess, JsOAuthCredentialSource};
pub(crate) use source::{CredentialPrecedence, StoredCredentialSource};
pub(crate) use store::raw_metadata;
pub use store::{StoredCredential, modify_credentials, read_credentials, read_stored_credential};
