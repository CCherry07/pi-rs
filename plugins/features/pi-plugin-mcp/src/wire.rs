use std::fmt::Formatter;
use std::sync::Arc;

use pi_core::json::{JsonKind, parse_raw_value};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserializer, Serialize};
use serde_json::value::RawValue;

#[derive(Clone, Debug)]
pub(crate) struct RemoteTool {
    raw: Arc<RawValue>,
    pub(crate) name: String,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) input_schema: Arc<RawValue>,
    pub(crate) output_schema: Option<Arc<RawValue>>,
    pub(crate) annotation_title: Option<String>,
    pub(crate) read_only_hint: bool,
}
impl PartialEq for RemoteTool {
    fn eq(&self, other: &Self) -> bool {
        self.raw.get() == other.raw.get()
    }
}
impl Eq for RemoteTool {}

impl RemoteTool {
    pub(crate) fn decode(raw: Arc<RawValue>) -> Result<Self, WireError> {
        require_object(&raw, "tool")?;
        let name = required_string_member(&raw, "name")?;
        let title = optional_string_member(&raw, "title")?;
        let description = optional_string_member(&raw, "description")?;
        let input_schema = member(&raw, "inputSchema")?
            .unwrap_or_else(|| literal_document(r#"{"type":"object","properties":{}}"#));
        require_object(&input_schema, "tool.inputSchema")?;
        let output_schema = member(&raw, "outputSchema")?;
        if let Some(value) = &output_schema {
            require_object(value, "tool.outputSchema")?;
        }
        let annotations = member(&raw, "annotations")?;
        if let Some(value) = &annotations {
            require_object(value, "tool.annotations")?;
        }
        let annotation_title = annotations
            .as_ref()
            .map(|value| optional_string_member(value, "title"))
            .transpose()?
            .flatten();
        let read_only_hint = annotations
            .as_ref()
            .map(|value| optional_bool_member(value, "readOnlyHint"))
            .transpose()?
            .flatten()
            .unwrap_or(false);
        Ok(Self {
            raw,
            name,
            title,
            description,
            input_schema,
            output_schema,
            annotation_title,
            read_only_hint,
        })
    }
    #[cfg(test)]
    pub(crate) fn raw(&self) -> &Arc<RawValue> {
        &self.raw
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolPage {
    pub(crate) tools: Vec<RemoteTool>,
    pub(crate) next_cursor: Option<String>,
}

pub(crate) fn decode_tool_page(raw: &Arc<RawValue>) -> Result<ToolPage, WireError> {
    require_object(raw, "tools/list result")?;
    let tools = member(raw, "tools")?.ok_or(WireError::MissingField("tools"))?;
    if raw_kind(&tools) != JsonKind::Array {
        return Err(WireError::InvalidField("tools"));
    }
    let decoded = raw_array(&tools)?
        .into_iter()
        .map(RemoteTool::decode)
        .collect::<Result<_, _>>()?;
    let next_cursor = optional_string_member(raw, "nextCursor")?.filter(|value| !value.is_empty());
    Ok(ToolPage {
        tools: decoded,
        next_cursor,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct RawRequest {
    pub(crate) method: &'static str,
    pub(crate) params: Arc<RawValue>,
    pub(crate) remote_name: Option<String>,
}
impl RawRequest {
    pub(crate) fn tools_list(cursor: Option<&str>) -> Result<Self, WireError> {
        Ok(Self {
            method: "tools/list",
            params: paginated_params(cursor)?,
            remote_name: None,
        })
    }
    pub(crate) fn tools_call(
        name: impl Into<String>,
        arguments: &Arc<RawValue>,
    ) -> Result<Self, WireError> {
        require_object(arguments, "tool arguments")?;
        #[derive(Serialize)]
        struct Params<'a> {
            name: &'a str,
            arguments: &'a RawValue,
        }
        let name = name.into();
        let params = serialize_raw(&Params {
            name: &name,
            arguments,
        })?;
        Ok(Self {
            method: "tools/call",
            params,
            remote_name: Some(name),
        })
    }
    pub(crate) fn resources_list(cursor: Option<&str>) -> Result<Self, WireError> {
        Ok(Self {
            method: "resources/list",
            params: paginated_params(cursor)?,
            remote_name: None,
        })
    }
    pub(crate) fn resource_templates_list(cursor: Option<&str>) -> Result<Self, WireError> {
        Ok(Self {
            method: "resources/templates/list",
            params: paginated_params(cursor)?,
            remote_name: None,
        })
    }
    pub(crate) fn resource_read(uri: &str) -> Result<Self, WireError> {
        #[derive(Serialize)]
        struct Params<'a> {
            uri: &'a str,
        }
        Ok(Self {
            method: "resources/read",
            params: serialize_raw(&Params { uri })?,
            remote_name: Some(uri.to_owned()),
        })
    }
    pub(crate) fn is_tool_call(&self) -> bool {
        self.method == "tools/call"
    }
    pub(crate) fn is_resource(&self) -> bool {
        self.method.starts_with("resources/")
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WireError {
    #[error(transparent)]
    Json(#[from] pi_core::json::JsonError),
    #[error("MCP value is missing {0}")]
    MissingField(&'static str),
    #[error("MCP field {0} is invalid")]
    InvalidField(&'static str),
}

pub(crate) fn member(
    object: &Arc<RawValue>,
    target: &str,
) -> Result<Option<Arc<RawValue>>, WireError> {
    require_object(object, "object")?;
    let mut found = None;
    for (name, value) in raw_members(object)? {
        if name == target && found.replace(value).is_some() {
            return Err(WireError::InvalidField("duplicate member"));
        }
    }
    Ok(found)
}
pub(crate) fn required_string_member(
    object: &Arc<RawValue>,
    name: &'static str,
) -> Result<String, WireError> {
    optional_string_member(object, name)?.ok_or(WireError::MissingField(name))
}
pub(crate) fn optional_string_member(
    object: &Arc<RawValue>,
    name: &'static str,
) -> Result<Option<String>, WireError> {
    member(object, name)?
        .as_ref()
        .map(|value| decode_string(value, name))
        .transpose()
}
pub(crate) fn optional_bool_member(
    object: &Arc<RawValue>,
    name: &'static str,
) -> Result<Option<bool>, WireError> {
    member(object, name)?
        .as_ref()
        .map(|value| serde_json::from_str(value.get()).map_err(|_| WireError::InvalidField(name)))
        .transpose()
}
pub(crate) fn literal_document(raw: &str) -> Arc<RawValue> {
    parse_raw_value(raw.as_bytes()).expect("static MCP schema is valid")
}
fn decode_string(value: &RawValue, field: &'static str) -> Result<String, WireError> {
    serde_json::from_str(value.get()).map_err(|_| WireError::InvalidField(field))
}
fn require_object(value: &RawValue, field: &'static str) -> Result<(), WireError> {
    if raw_kind(value) == JsonKind::Object {
        Ok(())
    } else {
        Err(WireError::InvalidField(field))
    }
}
fn paginated_params(cursor: Option<&str>) -> Result<Arc<RawValue>, WireError> {
    #[derive(Serialize)]
    struct Params<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        cursor: Option<&'a str>,
    }
    serialize_raw(&Params { cursor })
}
fn serialize_raw(value: &impl Serialize) -> Result<Arc<RawValue>, WireError> {
    let bytes = serde_json::to_vec(value).map_err(|_| WireError::InvalidField("serialization"))?;
    Ok(parse_raw_value(&bytes)?)
}
pub(crate) fn raw_kind(value: &RawValue) -> JsonKind {
    match value.get().as_bytes().first().copied() {
        Some(b'{') => JsonKind::Object,
        Some(b'[') => JsonKind::Array,
        Some(b'"') => JsonKind::String,
        Some(b't' | b'f') => JsonKind::Bool,
        Some(b'n') => JsonKind::Null,
        _ => JsonKind::Number,
    }
}
struct MembersVisitor;
impl<'de> Visitor<'de> for MembersVisitor {
    type Value = Vec<(String, Arc<RawValue>)>;
    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = map.next_entry()? {
            values.push(value);
        }
        Ok(values)
    }
}
pub(crate) fn raw_members(value: &RawValue) -> Result<Vec<(String, Arc<RawValue>)>, WireError> {
    let mut de = serde_json::Deserializer::from_str(value.get());
    de.disable_recursion_limit();
    let values = de
        .deserialize_map(MembersVisitor)
        .map_err(|_| WireError::InvalidField("object"))?;
    de.end().map_err(|_| WireError::InvalidField("object"))?;
    Ok(values)
}
struct ArrayVisitor;
impl<'de> Visitor<'de> for ArrayVisitor {
    type Value = Vec<Arc<RawValue>>;
    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON array")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element()? {
            values.push(value);
        }
        Ok(values)
    }
}
pub(crate) fn raw_array(value: &RawValue) -> Result<Vec<Arc<RawValue>>, WireError> {
    let mut de = serde_json::Deserializer::from_str(value.get());
    de.disable_recursion_limit();
    let values = de
        .deserialize_seq(ArrayVisitor)
        .map_err(|_| WireError::InvalidField("array"))?;
    de.end().map_err(|_| WireError::InvalidField("array"))?;
    Ok(values)
}
