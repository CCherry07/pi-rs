#![forbid(unsafe_code)]

//! Vendor-neutral HTTP transport, Server-Sent Events, and programmable credential primitives.

mod auth_source;
mod auth_store;
mod constrained_sampling;
mod credentials;
mod headers;
pub mod openrouter;
pub mod pi_messages;
mod prompt_cache;
mod sampling;
mod sse;
mod strict_tool_limits;
mod thinking_budget;
pub mod transform_messages;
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
pub use openrouter::{
    OPENROUTER_CATEGORIES, OPENROUTER_REFERER, OPENROUTER_TITLE, apply_openrouter_reported_cost,
    combine_openrouter_raw_stop_reason, insert_openrouter_attribution_headers,
    is_openrouter_endpoint, openrouter_empty_stop_error, read_openrouter_native_finish_reason,
};
pub use prompt_cache::{
    OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH, clamp_prompt_cache_key, lookup_provider_env,
    resolve_cache_retention,
};
pub use sampling::resolve_sampling_params;
pub use sse::{SseDecoder, SseEvent};
pub use strict_tool_limits::{
    clear_strict_tool_limits, disable_preferred_strict_tools, has_exceeded_strict_tool_limits,
    is_strict_tool_limit_error, mark_strict_tool_limits_exceeded, prefers_json_schema_sampling,
    with_provider_diagnostic,
};
pub use thinking_budget::{
    MIN_ANSWER_TOKENS, adjust_max_tokens_for_thinking, clamp_max_tokens_to_context,
    clamp_thinking_budget_to_answer_room, default_thinking_budget, estimate_request_input_tokens,
    thinking_budget_for_level,
};
pub use transform_messages::{
    ERROR_TOOL_IMAGE_PLACEHOLDER, NON_VISION_TOOL_IMAGE_PLACEHOLDER,
    NON_VISION_USER_IMAGE_PLACEHOLDER, SplitErrorToolResult, TransformTarget,
    split_error_tool_result_images, target_for, transform_messages,
};
pub use transport::{
    CONNECT_TIMEOUT_ENV, HttpBodyStream, HttpResponse, HttpTransport, REQUEST_TIMEOUT_ENV,
    ReqwestTransport, ReqwestTransportConfig, STREAM_IDLE_TIMEOUT_ENV, TransportError,
    TransportRetryOverride, collect_body_limited, ensure_default_tls_provider,
    post_json_with_provider_hooks, post_json_with_provider_hooks_and_retry_override,
    read_error_response,
};
