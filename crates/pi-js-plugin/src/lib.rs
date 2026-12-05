//! JavaScript / TypeScript extension bridge implementing Pi's plugin,
//! provider, command, and tool contracts over typed callback dispatchers.

mod adapters;
mod context;
mod custom_provider;
mod generation;
mod manifest;
mod projection;
#[allow(dead_code)] // Prepared privately for the Task 11 raw-path cutover.
mod raw_protocol;
#[cfg(test)]
mod tool_result_patch_tests;

pub use context::*;
pub(crate) use generation::JsGenerationLease;
pub use generation::{
    JsCallbackDispatcher, JsCallbackError, JsPluginError, JsPluginGeneration, JsPluginHost,
    JsProviderCallbackClient, JsProviderCredentialResolver,
};
pub use manifest::{
    JsAgentPluginManifest, JsCommandManifest, JsContextHookBatchInvocation,
    JsContextHookBatchResult, JsContextReplacement, JsDiscoveredResources, JsExtensionDiagnostic,
    JsExtensionSupportStatus, JsGenerationManifest, JsGenerationRequest, JsHookBatchCallback,
    JsHookBatchError, JsHookBatchInvocation, JsHookBatchResult, JsHookManifest, JsHookSnapshot,
    JsHostOperation, JsInvocation, JsInvocationKind, JsMcpServerMutation, JsMcpServerRegistration,
    JsProjectTrustDecision, JsProjectTrustError, JsProjectTrustOutcome, JsProjectTrustRequest,
    JsProviderOAuthManifest, JsProviderPluginManifest, JsProviderRegistration,
    JsProviderStreamSink, JsResourceDiscoverReason, JsSessionPluginManifest,
    JsStreamHookBatchInvocation, JsToolManifest,
};
pub use projection::{PROJECT_TRUSTED_ENV_KEY, WORKSPACE_METADATA_KEY};

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

pub(crate) static NEXT_JS_INVOCATION_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn raw_from_value(value: &Value) -> Result<Arc<RawValue>, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    pi_core::json::parse_raw_value(&bytes).map_err(|error| error.to_string())
}

pub(crate) fn deserialize_json<T>(bytes: &[u8]) -> Result<T, serde_json::Error>
where
    T: for<'de> Deserialize<'de>,
{
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(serde_stacker::Deserializer::new(&mut deserializer))?;
    deserializer.end()?;
    Ok(value)
}

pub(crate) fn serialize_json_value<T: Serialize>(value: &T) -> Result<Value, serde_json::Error> {
    deserialize_json(&serde_json::to_vec(value)?)
}
