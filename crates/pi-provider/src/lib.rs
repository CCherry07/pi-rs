#![forbid(unsafe_code)]

//! Vendor-neutral HTTP transport, Server-Sent Events, and programmable credential primitives.

mod auth_source;
mod auth_store;
mod constrained_sampling;
mod credentials;
mod headers;
pub mod pi_messages;
mod sse;
mod strict_tool_limits;
mod transport;

pub use auth_source::{
    AuthCredentialSource, CredentialPrecedence, EnvLookup, OAuthRefreshFuture, OAuthRefresher,
    map_env_lookup, needs_oauth_refresh, pkce_s256_challenge, process_env_lookup,
    resolve_configured_api_key, resolve_configured_api_key_with,
};
pub use auth_store::{CredentialRepository, CredentialStore, StoredCredential, raw_metadata};
pub use constrained_sampling::{
    GrammarInputBuffer, GrammarSampling, grammar_tool_input_properties, resolve_grammar_sampling,
    resolve_json_schema_sampling, resolve_json_schema_sampling_with,
};
pub use credentials::{CredentialKind, CredentialProvider, CredentialSource, ProviderCredential};
pub use headers::{insert_header, remove_header};
pub use sse::{SseDecoder, SseEvent};
pub use strict_tool_limits::{
    clear_strict_tool_limits, disable_preferred_strict_tools, has_exceeded_strict_tool_limits,
    is_strict_tool_limit_error, mark_strict_tool_limits_exceeded, prefers_json_schema_sampling,
    with_provider_diagnostic,
};
pub use transport::{
    CONNECT_TIMEOUT_ENV, HttpBodyStream, HttpResponse, HttpTransport, REQUEST_TIMEOUT_ENV,
    ReqwestTransport, ReqwestTransportConfig, STREAM_IDLE_TIMEOUT_ENV, TransportError,
    collect_body_limited, post_json_with_provider_hooks, read_error_response,
};
