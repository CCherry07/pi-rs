//! Coding-product disk credential store (`auth.json`), JavaScript OAuth extensions,
//! and settings-aware auth readiness wrapper.

mod check;
mod file_store;
mod js_oauth;

pub use check::check_auth;
pub(crate) use file_store::FileCredentialRepository;
pub use file_store::{modify_credentials, read_credentials, read_stored_credential};
pub(crate) use js_oauth::{CodingProviderAuthAccess, JsOAuthCredentialSource};
