use std::sync::Arc;

use pi_core::json::parse_raw_value;
use serde_json::value::RawValue;

pub(crate) const MCP_PROTOCOL_VERSION: &str = "2026-07-28";
const LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
const LEGACY_PROTOCOL_VERSIONS: &[&str] = &[
    LEGACY_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
#[derive(Clone, Debug)]
pub(crate) struct DiscoveryRequest {
    params: Arc<RawValue>,
    meta: Arc<RawValue>,
}
impl DiscoveryRequest {
    pub(crate) fn new() -> Self {
        let meta = discovery_meta();
        let bytes = serde_json::to_vec(&serde_json::json!({
            "_meta": meta.as_ref(),
        }))
        .unwrap();
        Self {
            params: parse_raw_value(&bytes).unwrap(),
            meta,
        }
    }
    pub(crate) fn params(&self) -> &Arc<RawValue> {
        &self.params
    }
    pub(crate) fn meta(&self) -> &Arc<RawValue> {
        &self.meta
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct ServerImplementation {
    raw: Arc<RawValue>,
    name: String,
    version: Option<String>,
}
impl ServerImplementation {
    #[cfg(test)]
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DiscoveryCapabilities {
    tools: bool,
    tools_list_changed: bool,
    resources: bool,
}
impl DiscoveryCapabilities {
    pub(crate) fn tools(&self) -> bool {
        self.tools
    }
    pub(crate) fn tools_list_changed(&self) -> bool {
        self.tools_list_changed
    }
    pub(crate) fn resources(&self) -> bool {
        self.resources
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct DiscoveryResult {
    raw: Arc<RawValue>,
    result_type: String,
    supported_versions: Vec<String>,
    selected_version: String,
    capabilities: DiscoveryCapabilities,
    instructions: Option<String>,
    ttl_ms: Option<u64>,
    cache_scope: Option<String>,
    meta: Option<Arc<RawValue>>,
    server_info: Option<ServerImplementation>,
}
impl DiscoveryResult {
    pub(crate) fn decode(raw: Arc<RawValue>) -> Result<Self, DiscoveryError> {
        if !raw.get().starts_with('{') {
            return Err(DiscoveryError::InvalidField("result"));
        }
        let raw_result_type = member(&raw, "resultType")?;
        let raw_supported_versions = member(&raw, "supportedVersions")?;
        if raw_result_type.is_none() && raw_supported_versions.is_none() {
            return Err(DiscoveryError::UnrecognizedResponse);
        }
        let result_type = required_string(raw_result_type.as_ref(), "resultType")?;
        let supported_versions: Vec<String> = serde_json::from_str(
            raw_supported_versions
                .ok_or(DiscoveryError::MissingField("supportedVersions"))?
                .get(),
        )
        .map_err(|_| DiscoveryError::InvalidField("supportedVersions"))?;
        if !supported_versions
            .iter()
            .any(|version| version == MCP_PROTOCOL_VERSION)
        {
            return Err(DiscoveryError::UnsupportedVersion);
        }
        let capabilities = decode_capabilities(
            member(&raw, "capabilities")?.ok_or(DiscoveryError::MissingField("capabilities"))?,
        )?;
        let instructions = optional_string(member(&raw, "instructions")?.as_ref(), "instructions")?;
        let ttl_ms = member(&raw, "ttlMs")?
            .as_ref()
            .map(|value| {
                serde_json::from_str(value.get()).map_err(|_| DiscoveryError::InvalidField("ttlMs"))
            })
            .transpose()?;
        let cache_scope = optional_string(member(&raw, "cacheScope")?.as_ref(), "cacheScope")?;
        if cache_scope
            .as_deref()
            .is_some_and(|scope| !matches!(scope, "public" | "private"))
        {
            return Err(DiscoveryError::InvalidCacheScope);
        }
        let meta = member(&raw, "_meta")?;
        let server_info = meta.as_ref().map(decode_server_info).transpose()?.flatten();
        Ok(Self {
            raw,
            result_type,
            supported_versions,
            selected_version: MCP_PROTOCOL_VERSION.to_owned(),
            capabilities,
            instructions,
            ttl_ms,
            cache_scope,
            meta,
            server_info,
        })
    }

    pub(crate) fn from_initialize(raw: Arc<RawValue>) -> Result<Self, DiscoveryError> {
        if !raw.get().starts_with('{') {
            return Err(DiscoveryError::InvalidField("result"));
        }
        let selected_version =
            required_string(member(&raw, "protocolVersion")?.as_ref(), "protocolVersion")?;
        if !LEGACY_PROTOCOL_VERSIONS.contains(&selected_version.as_str()) {
            return Err(DiscoveryError::UnsupportedLegacyVersion);
        }
        let capabilities = decode_capabilities(
            member(&raw, "capabilities")?.ok_or(DiscoveryError::MissingField("capabilities"))?,
        )?;
        let instructions = optional_string(member(&raw, "instructions")?.as_ref(), "instructions")?;
        let server_info = decode_initialize_server_info(
            member(&raw, "serverInfo")?.ok_or(DiscoveryError::MissingField("serverInfo"))?,
        )?;
        Ok(Self {
            raw,
            result_type: "server".to_owned(),
            supported_versions: vec![selected_version.clone()],
            selected_version,
            capabilities,
            instructions,
            ttl_ms: None,
            cache_scope: None,
            meta: None,
            server_info: Some(server_info),
        })
    }
    #[cfg(test)]
    pub(crate) fn raw(&self) -> &Arc<RawValue> {
        &self.raw
    }
    #[cfg(test)]
    pub(crate) fn result_type(&self) -> &str {
        &self.result_type
    }
    pub(crate) fn selected_version(&self) -> &str {
        &self.selected_version
    }
    pub(crate) fn capabilities(&self) -> &DiscoveryCapabilities {
        &self.capabilities
    }
    pub(crate) fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }
    #[cfg(test)]
    pub(crate) fn ttl_ms(&self) -> Option<u64> {
        self.ttl_ms
    }
    #[cfg(test)]
    pub(crate) fn cache_scope(&self) -> Option<&str> {
        self.cache_scope.as_deref()
    }
    #[cfg(test)]
    pub(crate) fn meta(&self) -> Option<&Arc<RawValue>> {
        self.meta.as_ref()
    }
    #[cfg(test)]
    pub(crate) fn server_info(&self) -> Option<&ServerImplementation> {
        self.server_info.as_ref()
    }
}

pub(crate) fn legacy_initialize_request() -> Arc<RawValue> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "protocolVersion": LEGACY_PROTOCOL_VERSION,
        "capabilities": {"roots": {}},
        "clientInfo": {"name": "pi-rs", "version": env!("CARGO_PKG_VERSION")}
    }))
    .unwrap();
    parse_raw_value(&bytes).unwrap()
}

pub(crate) fn initialize_protocol_version(raw: &Arc<RawValue>) -> Option<String> {
    optional_string(
        member(raw, "protocolVersion").ok()?.as_ref(),
        "protocolVersion",
    )
    .ok()
    .flatten()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DiscoveryError {
    #[error(transparent)]
    Json(#[from] pi_core::json::JsonError),
    #[error("MCP server returned an unrecognized discovery response")]
    UnrecognizedResponse,
    #[error("MCP discovery result is missing {0}")]
    MissingField(&'static str),
    #[error("MCP discovery field {0} is invalid")]
    InvalidField(&'static str),
    #[error("MCP server does not support protocol 2026-07-28")]
    UnsupportedVersion,
    #[error("MCP server selected an unsupported legacy protocol version")]
    UnsupportedLegacyVersion,
    #[error("MCP cacheScope must be lowercase public or private")]
    InvalidCacheScope,
}

fn discovery_meta() -> Arc<RawValue> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": MCP_PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientInfo": {"name":"pi-rs", "version":env!("CARGO_PKG_VERSION")},
        "io.modelcontextprotocol/clientCapabilities": {}
    }))
    .unwrap();
    parse_raw_value(&bytes).unwrap()
}
fn decode_capabilities(raw: Arc<RawValue>) -> Result<DiscoveryCapabilities, DiscoveryError> {
    if !raw.get().starts_with('{') {
        return Err(DiscoveryError::InvalidField("capabilities"));
    }
    let tools = member(&raw, "tools")?;
    let resources = member(&raw, "resources")?;
    let tools_list_changed = tools
        .as_ref()
        .map(|tools| optional_bool_member(tools, "listChanged"))
        .transpose()?
        .flatten()
        .unwrap_or(false);
    Ok(DiscoveryCapabilities {
        tools: tools.is_some(),
        tools_list_changed,
        resources: resources.is_some(),
    })
}
fn decode_server_info(
    meta: &Arc<RawValue>,
) -> Result<Option<ServerImplementation>, DiscoveryError> {
    if !meta.get().starts_with('{') {
        return Err(DiscoveryError::InvalidField("_meta"));
    }
    let Some(raw) = member(meta, "io.modelcontextprotocol/serverInfo")? else {
        return Ok(None);
    };
    if !raw.get().starts_with('{') {
        return Err(DiscoveryError::InvalidField(
            "_meta.io.modelcontextprotocol/serverInfo",
        ));
    }
    let name = required_string(
        member(&raw, "name")?.as_ref(),
        "_meta.io.modelcontextprotocol/serverInfo.name",
    )?;
    let version = optional_string(member(&raw, "version")?.as_ref(), "serverInfo.version")?;
    Ok(Some(ServerImplementation { raw, name, version }))
}

fn decode_initialize_server_info(
    raw: Arc<RawValue>,
) -> Result<ServerImplementation, DiscoveryError> {
    if !raw.get().starts_with('{') {
        return Err(DiscoveryError::InvalidField("serverInfo"));
    }
    let name = required_string(member(&raw, "name")?.as_ref(), "serverInfo.name")?;
    let version = required_string(member(&raw, "version")?.as_ref(), "serverInfo.version")?;
    Ok(ServerImplementation {
        raw,
        name,
        version: Some(version),
    })
}
fn optional_bool_member(
    object: &Arc<RawValue>,
    name: &str,
) -> Result<Option<bool>, DiscoveryError> {
    member(object, name)?
        .as_ref()
        .map(|value| {
            serde_json::from_str(value.get())
                .map_err(|_| DiscoveryError::InvalidField("capability flag"))
        })
        .transpose()
}
fn member(object: &Arc<RawValue>, target: &str) -> Result<Option<Arc<RawValue>>, DiscoveryError> {
    crate::wire::member(object, target)
        .map_err(|_| DiscoveryError::InvalidField("duplicate member"))
}
fn required_string(
    value: Option<&Arc<RawValue>>,
    field: &'static str,
) -> Result<String, DiscoveryError> {
    decode_string(value.ok_or(DiscoveryError::MissingField(field))?, field)
}
fn optional_string(
    value: Option<&Arc<RawValue>>,
    field: &'static str,
) -> Result<Option<String>, DiscoveryError> {
    value.map(|value| decode_string(value, field)).transpose()
}
fn decode_string(value: &RawValue, field: &'static str) -> Result<String, DiscoveryError> {
    serde_json::from_str(value.get()).map_err(|_| DiscoveryError::InvalidField(field))
}
