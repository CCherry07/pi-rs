//! Domain-neutral, run-local system prompt rendering.
use pi_core::{Message, PromptContribution, SystemMessage};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use std::sync::Arc;

pub type PromptTransformFn = Arc<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Clone)]
enum TransientStep {
    Suffix(String),
    Transform { id: String, func: PromptTransformFn },
}

impl PartialEq for TransientStep {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Suffix(left), Self::Suffix(right)) => left == right,
            (
                Self::Transform {
                    id: left_id,
                    func: left_fn,
                },
                Self::Transform {
                    id: right_id,
                    func: right_fn,
                },
            ) => left_id == right_id && Arc::ptr_eq(left_fn, right_fn),
            _ => false,
        }
    }
}

#[derive(Clone, Default, PartialEq)]
struct TransientOverlay {
    steps: Vec<TransientStep>,
    suppress_section_updates: bool,
}

impl TransientOverlay {
    fn is_empty(&self) -> bool {
        self.steps.is_empty() && !self.suppress_section_updates
    }

    fn apply(&self, base: &str) -> Option<String> {
        if self.steps.is_empty() {
            return None;
        }
        let mut current = base.to_owned();
        for step in &self.steps {
            match step {
                TransientStep::Suffix(suffix) => {
                    if !suffix.is_empty() {
                        if current.is_empty() {
                            current.clone_from(suffix);
                        } else {
                            current.push_str("\n\n");
                            current.push_str(suffix);
                        }
                    }
                }
                TransientStep::Transform { func, .. } => {
                    current = func(&current);
                }
            }
        }
        Some(current)
    }
}

struct OrderedRawMap(Vec<(String, Box<RawValue>)>);

impl Serialize for OrderedRawMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OrderedRawMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RawMapVisitor;
        impl<'de> Visitor<'de> for RawMapVisitor {
            type Value = OrderedRawMap;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(OrderedRawMap(entries))
            }
        }
        deserializer.deserialize_map(RawMapVisitor)
    }
}

fn parse_ordered_map(raw: &RawValue) -> Option<OrderedRawMap> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let map = OrderedRawMap::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(map)
}

#[derive(Debug, Clone)]
pub struct RenderedSystemPrompt {
    pub text: String,
    pub options: Arc<RawValue>,
    /// Complete ordered sections, including their presentation delimiters.
    pub sections: Option<Vec<(String, String)>>,
    /// Underlying structured sections diffed into the transcript even when forced.
    pub transcript_sections: Option<Vec<(String, String)>>,
    /// A forced leading prompt is projected onto requests, never persisted.
    pub forced: bool,
    pub active_tools: Vec<String>,
    pub hidden_tools: Vec<String>,
    pub contributions: Vec<PromptContribution>,
}

impl PartialEq for RenderedSystemPrompt {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && crate::raw_codec::document_eq(&self.options, &other.options)
            && self.sections == other.sections
            && self.transcript_sections == other.transcript_sections
            && self.forced == other.forced
            && self.active_tools == other.active_tools
            && self.hidden_tools == other.hidden_tools
            && self.contributions == other.contributions
    }
}

/// A prepared generation supplies its own option schema and rendering policy.
pub trait SystemPromptResolver: Send + Sync {
    fn render(
        &self,
        active_tools: &[String],
        options: Option<&Arc<RawValue>>,
    ) -> Result<RenderedSystemPrompt, String>;
    fn render_selection(
        &self,
        active_tools: &[String],
        options: &Arc<RawValue>,
    ) -> Result<RenderedSystemPrompt, String> {
        self.render(active_tools, Some(options))
    }
    fn force_options(&self, _options: &Arc<RawValue>, _text: &str) -> Option<Arc<RawValue>> {
        None
    }
}

#[derive(Clone)]
pub struct RunSystemPrompt {
    resolver: Arc<dyn SystemPromptResolver>,
    rendered: RenderedSystemPrompt,
    uses_sections: bool,
    text_override: Option<String>,
    overlay: TransientOverlay,
    composed_text: Option<String>,
}

impl std::fmt::Debug for RunSystemPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSystemPrompt")
            .field("rendered", &self.rendered)
            .field("text_override", &self.text_override)
            .field("has_overlay", &!self.overlay.is_empty())
            .finish_non_exhaustive()
    }
}
impl PartialEq for RunSystemPrompt {
    fn eq(&self, other: &Self) -> bool {
        self.rendered == other.rendered
            && self.uses_sections == other.uses_sections
            && self.text_override == other.text_override
            && self.overlay == other.overlay
    }
}

impl RunSystemPrompt {
    pub fn new(
        resolver: Arc<dyn SystemPromptResolver>,
        active_tools: &[String],
    ) -> Result<Self, String> {
        let rendered = resolver.render(active_tools, None)?;
        let uses_sections = rendered.sections.is_some() || rendered.transcript_sections.is_some();
        Ok(Self {
            resolver,
            rendered,
            uses_sections,
            text_override: None,
            overlay: TransientOverlay::default(),
            composed_text: None,
        })
    }
    fn rebuild_composed(mut self) -> Self {
        self.composed_text = if self.is_explicitly_forced() {
            None
        } else {
            self.overlay.apply(&self.rendered.text)
        };
        self
    }
    pub fn text(&self) -> &str {
        self.text_override
            .as_deref()
            .or(self.composed_text.as_deref())
            .unwrap_or(&self.rendered.text)
    }
    pub fn options(&self) -> &Arc<RawValue> {
        &self.rendered.options
    }
    pub fn active_tools(&self) -> &[String] {
        &self.rendered.active_tools
    }
    pub fn hidden_tools(&self) -> &[String] {
        &self.rendered.hidden_tools
    }
    pub fn contributions(&self) -> &[PromptContribution] {
        &self.rendered.contributions
    }
    pub fn is_explicitly_forced(&self) -> bool {
        self.text_override.is_some() || self.rendered.forced
    }
    pub fn is_forced(&self) -> bool {
        self.is_explicitly_forced() || !self.overlay.is_empty()
    }
    pub fn has_sections(&self) -> bool {
        self.uses_sections
            || self.rendered.sections.is_some()
            || self.rendered.transcript_sections.is_some()
    }
    pub fn with_options(&self, options: Arc<RawValue>) -> Result<Self, String> {
        let rendered = self.resolver.render(self.active_tools(), Some(&options))?;
        let uses_sections = self.uses_sections
            || rendered.sections.is_some()
            || rendered.transcript_sections.is_some();
        Ok(Self {
            resolver: Arc::clone(&self.resolver),
            rendered,
            uses_sections,
            text_override: self.text_override.clone(),
            overlay: self.overlay.clone(),
            composed_text: None,
        }
        .rebuild_composed())
    }
    pub fn with_active_tools(&self, active_tools: &[String]) -> Result<Self, String> {
        let rendered = self
            .resolver
            .render_selection(active_tools, self.options())?;
        let uses_sections = self.uses_sections
            || rendered.sections.is_some()
            || rendered.transcript_sections.is_some();
        Ok(Self {
            resolver: Arc::clone(&self.resolver),
            rendered,
            uses_sections,
            text_override: self.text_override.clone(),
            overlay: self.overlay.clone(),
            composed_text: None,
        }
        .rebuild_composed())
    }
    pub fn set_section(&self, name: &str, content: Option<&str>) -> Result<Option<Self>, String> {
        let Some(mut root) = parse_ordered_map(self.options()) else {
            return Ok(None);
        };
        let Some((_, sections_raw)) = root.0.iter_mut().find(|(key, _)| key == "sections") else {
            return Ok(None);
        };
        let Some(mut sections) = parse_ordered_map(sections_raw) else {
            return Ok(None);
        };
        match content.filter(|value| !value.is_empty()) {
            Some(value) => {
                let encoded =
                    serde_json::value::to_raw_value(value).map_err(|error| error.to_string())?;
                if let Some((_, existing)) = sections.0.iter_mut().find(|(key, _)| key == name) {
                    if existing.get() == encoded.get() {
                        return Ok(Some(self.clone()));
                    }
                    *existing = encoded;
                } else {
                    sections.0.push((name.to_owned(), encoded));
                }
            }
            None => {
                let before = sections.0.len();
                sections.0.retain(|(key, _)| key != name);
                if sections.0.len() == before {
                    return Ok(Some(self.clone()));
                }
            }
        }
        *sections_raw =
            serde_json::value::to_raw_value(&sections).map_err(|error| error.to_string())?;
        let next_options =
            Arc::from(serde_json::value::to_raw_value(&root).map_err(|error| error.to_string())?);
        self.with_options(next_options).map(Some)
    }
    pub fn with_transient_suffix(&self, suffix: impl Into<String>) -> Self {
        let suffix = suffix.into();
        if suffix.is_empty() || self.is_explicitly_forced() {
            return self.clone();
        }
        let mut next = self.clone();
        next.overlay.steps.push(TransientStep::Suffix(suffix));
        next.rebuild_composed()
    }
    pub fn with_transient_transform(
        &self,
        id: impl Into<String>,
        suppress_section_updates: bool,
        transform: PromptTransformFn,
    ) -> Self {
        if self.is_explicitly_forced() {
            return self.clone();
        }
        let mut next = self.clone();
        next.overlay.suppress_section_updates |= suppress_section_updates;
        next.overlay.steps.push(TransientStep::Transform {
            id: id.into(),
            func: transform,
        });
        next.rebuild_composed()
    }
    pub fn without_section_updates(mut self) -> Self {
        self.overlay.suppress_section_updates = true;
        self
    }
    pub fn with_text(mut self, text: String) -> Self {
        self.overlay.steps.clear();
        self.composed_text = None;
        if let Some(options) = self.resolver.force_options(self.options(), &text)
            && let Ok(rendered) = self.resolver.render(self.active_tools(), Some(&options))
        {
            self.uses_sections |=
                rendered.sections.is_some() || rendered.transcript_sections.is_some();
            self.rendered = rendered;
            self.text_override = None;
        } else {
            self.text_override = Some(text);
        }
        self
    }

    /// Resume, branch and live runs all diff against replayed transcript state.
    pub fn section_update(&self, messages: &[Message], timestamp_ms: i64) -> Option<SystemMessage> {
        if self.overlay.suppress_section_updates {
            return None;
        }
        let desired = self
            .rendered
            .transcript_sections
            .as_ref()
            .or(self.rendered.sections.as_ref())?;
        let mut previous: Vec<(String, String)> = Vec::new();
        for message in messages {
            if let Message::System(message) = message {
                for (name, value) in &message.sections {
                    if let Some(position) = previous.iter().position(|(key, _)| key == name) {
                        if let Some(value) = value {
                            previous[position].1.clone_from(value);
                        } else {
                            previous.remove(position);
                        }
                    } else if let Some(value) = value {
                        previous.push((name.clone(), value.clone()));
                    }
                }
            }
        }
        let mut sections = Vec::new();
        for (name, value) in desired {
            if !previous
                .iter()
                .any(|(key, old)| key == name && old == value)
            {
                sections.push((name.clone(), Some(value.clone())));
            }
        }
        for (name, _) in previous {
            if !desired.iter().any(|(key, _)| key == &name) {
                sections.push((name, None));
            }
        }
        (!sections.is_empty()).then_some(SystemMessage {
            content: Vec::new(),
            sections,
            tools_added: None,
            tools_removed: None,
            timestamp_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserializer;
    use serde::de::{MapAccess, Visitor};

    struct OrderedSections(Vec<(String, String)>);

    impl<'de> serde::Deserialize<'de> for OrderedSections {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct OrderedVisitor;
            impl<'de> Visitor<'de> for OrderedVisitor {
                type Value = OrderedSections;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("section map")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(entry) = map.next_entry()? {
                        out.push(entry);
                    }
                    Ok(OrderedSections(out))
                }
            }
            deserializer.deserialize_map(OrderedVisitor)
        }
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct TestOptions {
        #[serde(default)]
        preamble: String,
        #[serde(default)]
        force_system_prompt: Option<String>,
        #[serde(default)]
        sections: Option<OrderedSections>,
    }

    struct TestSectionResolver;

    impl SystemPromptResolver for TestSectionResolver {
        fn render(
            &self,
            active_tools: &[String],
            options: Option<&Arc<RawValue>>,
        ) -> Result<RenderedSystemPrompt, String> {
            let raw = match options {
                Some(raw) => Arc::clone(raw),
                None => Arc::from(
                    RawValue::from_string(
                        r#"{"preamble":"parent preamble","sections":{"z_extra":"first","a_extra":"second"}}"#
                            .into(),
                    )
                    .unwrap(),
                ),
            };
            let parsed: TestOptions = serde_json::from_str(raw.get()).map_err(|e| e.to_string())?;
            let mut built_sections = vec![("preamble".to_string(), parsed.preamble)];
            if let Some(OrderedSections(extra)) = parsed.sections {
                for (name, content) in extra {
                    if !content.is_empty() {
                        built_sections
                            .push((name.clone(), format!("<{name}>\n{content}\n</{name}>")));
                    }
                }
            }
            let forced = parsed.force_system_prompt.is_some();
            let text = match parsed.force_system_prompt {
                Some(forced_text) => forced_text,
                None => built_sections
                    .iter()
                    .map(|(_, text)| text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            };
            Ok(RenderedSystemPrompt {
                text,
                options: raw,
                sections: (!forced).then(|| built_sections.clone()),
                transcript_sections: Some(built_sections),
                forced,
                active_tools: active_tools.to_vec(),
                hidden_tools: Vec::new(),
                contributions: Vec::new(),
            })
        }

        fn force_options(&self, options: &Arc<RawValue>, text: &str) -> Option<Arc<RawValue>> {
            let escaped = serde_json::to_string(text).ok()?;
            let trimmed = options.get().trim_end().strip_suffix('}')?;
            RawValue::from_string(format!(r#"{trimmed},"forceSystemPrompt":{escaped}}}"#))
                .ok()
                .map(Arc::from)
        }
    }

    #[test]
    fn set_section_preserves_insertion_order_and_emits_add_and_remove_deltas() {
        let state = RunSystemPrompt::new(Arc::new(TestSectionResolver), &[]).unwrap();
        let initial = state.section_update(&[], 1).expect("initial sections");
        let added = state
            .set_section("mcp_servers", Some("server list"))
            .unwrap()
            .expect("sections supported");
        assert_eq!(
            added.text(),
            "parent preamble\n\n<z_extra>\nfirst\n</z_extra>\n\n<a_extra>\nsecond\n</a_extra>\n\n<mcp_servers>\nserver list\n</mcp_servers>"
        );
        let delta = added
            .section_update(&[Message::System(initial.clone())], 2)
            .expect("mcp_servers added");
        assert_eq!(
            delta.sections,
            vec![(
                "mcp_servers".into(),
                Some("<mcp_servers>\nserver list\n</mcp_servers>".into())
            )]
        );

        let removed = added
            .set_section("mcp_servers", None)
            .unwrap()
            .expect("sections supported");
        let remove_delta = removed
            .section_update(&[Message::System(initial), Message::System(delta)], 3)
            .expect("mcp_servers removed");
        assert_eq!(remove_delta.sections, vec![("mcp_servers".into(), None)]);
    }

    #[test]
    fn set_section_returns_none_without_sections_and_updates_transcript_when_explicitly_forced() {
        let state = RunSystemPrompt::new(Arc::new(TestSectionResolver), &[]).unwrap();
        let no_sections = state
            .with_options(Arc::from(
                RawValue::from_string(r#"{"preamble":"plain"}"#.into()).unwrap(),
            ))
            .unwrap();
        assert!(
            no_sections
                .set_section("mcp_servers", Some("x"))
                .unwrap()
                .is_none()
        );

        let forced = state.with_text("exact override".into());
        assert!(forced.is_explicitly_forced());
        let forced_with_mcp = forced
            .set_section("mcp_servers", Some("server list"))
            .unwrap()
            .expect("transcript sections remain editable behind explicit force");
        assert_eq!(forced_with_mcp.text(), "exact override");
        assert!(forced_with_mcp.is_explicitly_forced());
        let update = forced_with_mcp
            .section_update(&[], 1)
            .expect("transcript sections include downstream set_section");
        assert!(update.sections.contains(&(
            "mcp_servers".into(),
            Some("<mcp_servers>\nserver list\n</mcp_servers>".into())
        )));
    }

    #[test]
    fn transient_suffix_composes_with_downstream_sections_without_persisting_or_blocking_force() {
        let state = RunSystemPrompt::new(Arc::new(TestSectionResolver), &[]).unwrap();
        let with_memory = state.with_transient_suffix("memory block");
        assert!(!with_memory.is_explicitly_forced());
        assert!(with_memory.is_forced());
        assert!(with_memory.text().ends_with("\n\nmemory block"));

        let with_workspace = with_memory
            .set_section("workspace", Some("roots"))
            .unwrap()
            .expect("sections remain editable after transient suffix");
        assert!(
            with_workspace
                .text()
                .contains("<workspace>\nroots\n</workspace>")
        );
        assert!(with_workspace.text().ends_with("\n\nmemory block"));
        let update = with_workspace
            .section_update(&[], 1)
            .expect("sections persisted");
        assert!(update.sections.iter().any(|(name, _)| name == "workspace"));
        assert!(
            !update
                .sections
                .iter()
                .filter_map(|(_, text)| text.as_deref())
                .any(|text| text.contains("memory block"))
        );

        let forced = with_workspace.with_text("exact forced prompt".into());
        assert_eq!(forced.text(), "exact forced prompt");
        assert!(forced.is_explicitly_forced());
        let forced = forced
            .set_section("mcp_servers", Some("transcript only"))
            .unwrap()
            .expect("downstream transcript sections still update");
        assert_eq!(forced.text(), "exact forced prompt");
        let forced_update = forced
            .section_update(&[], 2)
            .expect("transcript sections still diffed");
        assert!(
            forced_update
                .sections
                .iter()
                .any(|(name, _)| name == "workspace")
        );
        assert!(
            forced_update
                .sections
                .iter()
                .any(|(name, _)| name == "mcp_servers")
        );
    }

    #[test]
    fn transient_transform_reapplies_across_downstream_sections_and_suppresses_section_updates() {
        let state = RunSystemPrompt::new(Arc::new(TestSectionResolver), &[])
            .unwrap()
            .with_transient_suffix("readonly memory")
            .with_transient_transform(
                "subagent:child-1",
                true,
                Arc::new(|base| {
                    format!(
                        "{}\n\nCollaboration identity: child-1",
                        base.replace("parent preamble", "child role")
                    )
                }),
            );
        assert!(state.is_forced());
        assert!(!state.is_explicitly_forced());
        assert!(state.section_update(&[], 1).is_none());

        let with_mcp = state
            .set_section("mcp_servers", Some("indirect docs"))
            .unwrap()
            .expect("child session still accepts downstream sections");
        assert!(with_mcp.text().starts_with("child role\n\n"));
        assert!(
            with_mcp
                .text()
                .contains("<mcp_servers>\nindirect docs\n</mcp_servers>")
        );
        assert!(with_mcp.text().contains("readonly memory"));
        assert!(with_mcp.text().contains("Collaboration identity: child-1"));
        assert!(with_mcp.section_update(&[], 2).is_none());

        let forced_child = with_mcp.with_text("explicit child override".into());
        assert_eq!(forced_child.text(), "explicit child override");
        assert!(forced_child.has_sections());
        assert!(
            forced_child.section_update(&[], 3).is_none(),
            "suppress_section_updates must survive downstream with_text overrides"
        );
    }
}
