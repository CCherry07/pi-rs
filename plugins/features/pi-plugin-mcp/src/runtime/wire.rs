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
pub(crate) struct ResourceListPage {
    pub(crate) items: Vec<Arc<RawValue>>,
    pub(crate) next_cursor: Option<String>,
}

pub(crate) fn decode_resources_page(raw: &Arc<RawValue>) -> Result<ResourceListPage, WireError> {
    decode_resource_items_page(raw, "resources", "uri", true)
}

pub(crate) fn decode_resource_templates_page(
    raw: &Arc<RawValue>,
) -> Result<ResourceListPage, WireError> {
    decode_resource_items_page(raw, "resourceTemplates", "uriTemplate", false)
}

fn decode_resource_items_page(
    raw: &Arc<RawValue>,
    list_field: &'static str,
    uri_field: &'static str,
    allow_size: bool,
) -> Result<ResourceListPage, WireError> {
    require_object(raw, list_field)?;
    let list = member(raw, list_field)?.ok_or(WireError::MissingField(list_field))?;
    if raw_kind(&list) != JsonKind::Array {
        return Err(WireError::InvalidField(list_field));
    }
    let items = raw_array(&list)?;
    for item in &items {
        require_object(item, list_field)?;
        required_string_member(item, uri_field)?;
        required_string_member(item, "name")?;
        let _ = optional_string_member(item, "title")?;
        let _ = optional_string_member(item, "description")?;
        let _ = optional_string_member(item, "mimeType")?;
        if allow_size
            && let Some(size) = member(item, "size")?
            && raw_kind(&size) != JsonKind::Null
            && serde_json::from_str::<u64>(size.get()).is_err()
        {
            return Err(WireError::InvalidField("size"));
        }
    }
    let next_cursor = optional_string_member(raw, "nextCursor")?.filter(|value| !value.is_empty());
    Ok(ResourceListPage { items, next_cursor })
}

pub(crate) fn decode_resource_read_contents(
    raw: &Arc<RawValue>,
) -> Result<Vec<Arc<RawValue>>, WireError> {
    require_object(raw, "resources/read result")?;
    let contents = member(raw, "contents")?.ok_or(WireError::MissingField("contents"))?;
    if raw_kind(&contents) != JsonKind::Array {
        return Err(WireError::InvalidField("contents"));
    }
    let items = raw_array(&contents)?;
    for item in &items {
        require_object(item, "contents")?;
        required_string_member(item, "uri")?;
        let _ = optional_string_member(item, "mimeType")?;
        let has_text = optional_string_member(item, "text")?.is_some();
        let has_blob = optional_string_member(item, "blob")?.is_some();
        if !has_text && !has_blob {
            return Err(WireError::MissingField("resource content text or blob"));
        }
    }
    Ok(items)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(value: serde_json::Value) -> Arc<RawValue> {
        parse_raw_value(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[test]
    fn resource_decoders_validate_required_fields_and_preserve_raw_items() {
        let page = decode_resources_page(&raw(json!({
            "resources": [{"uri": "doc://one", "name": "one", "size": 42, "custom": true}],
            "nextCursor": "next"
        })))
        .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("next"));
        assert!(page.items[0].get().contains("\"custom\":true"));

        assert!(decode_resources_page(&raw(json!({"resources": [{"uri": "doc://one"}]}))).is_err());
        assert!(
            decode_resources_page(&raw(
                json!({"resources": [{"uri": "doc://one", "name": "one", "size": "bad"}]})
            ))
            .is_err()
        );
        assert!(
            decode_resource_templates_page(&raw(json!({
                "resourceTemplates": [{"uriTemplate": "doc://{id}", "name": "template"}],
                "nextCursor": ""
            })))
            .unwrap()
            .next_cursor
            .is_none()
        );
        assert!(
            decode_resource_read_contents(&raw(json!({"contents": [{"uri": "doc://empty"}]})))
                .is_err()
        );
        assert_eq!(
            decode_resource_read_contents(&raw(json!({
                "contents": [{"uri": "doc://ok", "text": "hello"}]
            })))
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn non_auth_production_modules_do_not_reference_rmcp() {
        fn visit(dir: &std::path::Path, src_root: &std::path::Path) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(src_root).unwrap();
                if path.is_dir() {
                    let name = path.file_name().unwrap().to_str().unwrap();
                    if matches!(name, "auth" | "tests" | "recovery_tests") {
                        continue;
                    }
                    visit(&path, src_root);
                    continue;
                }
                if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                    continue;
                }
                let stem = path.file_stem().unwrap().to_str().unwrap();
                if rel == std::path::Path::new("auth.rs")
                    || stem == "tests"
                    || stem.ends_with("_tests")
                    || stem == "m8_parity"
                {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let production = source.split("\n#[cfg(test)]").next().unwrap();
                assert!(
                    !production.contains("rmcp"),
                    "unexpected rmcp reference in {}",
                    rel.display()
                );
            }
        }
        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        visit(&src_root, &src_root);
    }
}
