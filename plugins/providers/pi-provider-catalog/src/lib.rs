#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Pure programmable built-in LLM provider catalog, model routing, live catalog refresh,
//! dynamic provider overlays, and non-session authentication readiness checks.
//!
//! This crate performs no filesystem I/O and reads no ambient OS environment variables unless
//! explicitly supplied via [`ProviderCatalogConfig::with_ambient_host_environment`].

mod builtin;
mod check;
mod config;
mod dynamic;
mod oauth;
mod refresh;

#[cfg(test)]
mod tests;

pub use builtin::{BuiltinProviderSet, ProviderPluginSink};
pub use check::{
    AuthCheckDefaults, AuthCheckOptions, AuthCheckResult, AuthCheckStatus, check_provider_auth,
};
pub use config::{DEFAULT_PRIMARY_BASE_URL, DEFAULT_PRIMARY_PROVIDER, ProviderCatalogConfig};
pub use dynamic::{
    DynamicProviderCandidate, DynamicProviderOverlay, DynamicProviderPreparation,
    DynamicProviderSeed,
};
pub use oauth::{
    BuiltinOAuthRefresher, builtin_credential_source, builtin_credential_source_with_precedence,
    provider_environment_variables, read_environment_credential,
};
pub use pi_provider::{
    AuthCredentialSource, CredentialPrecedence, CredentialRepository, CredentialStore, EnvLookup,
    OAuthRefreshFuture, OAuthRefresher, StoredCredential, map_env_lookup, pkce_s256_challenge,
    process_env_lookup,
};
