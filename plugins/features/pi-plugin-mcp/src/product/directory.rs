//! Bounded discovery hints for servers whose schemas are loaded on demand.

const INTRO: &str = "MCP servers whose tools are not declared to you.";
const MAX_SECTION: usize = 4096;
const MAX_SUMMARY: usize = 250;

pub(crate) fn render_servers_section<'a>(
    servers: impl Iterator<Item = (&'a str, Option<&'a str>, Option<&'a str>, &'a str)>,
) -> Option<String> {
    let mut servers = servers.collect::<Vec<_>>();
    servers.sort_by(|left, right| left.0.cmp(right.0));
    if servers.is_empty() {
        return None;
    }
    let mut intro = INTRO.to_string();
    if servers.iter().any(|(_, _, _, reach)| *reach == "codemode") {
        intro.push_str(" Call the tools of `codemode` servers from codemode scripts.");
    }
    if servers
        .iter()
        .any(|(_, _, _, reach)| *reach == "tool_search")
    {
        intro.push_str(" Load the tools of `tool_search` servers with `tool_search`.");
    }
    let heads = servers
        .iter()
        .map(|(name, _, _, reach)| format!("- mcp__{} ({reach})", name.replace('-', "_")))
        .collect::<Vec<_>>();
    let omitted = |count: usize| {
        if count == 0 {
            String::new()
        } else {
            format!(
                "\n- … {count} more server{}; find their tools with searchTools()",
                if count == 1 { "" } else { "s" }
            )
        }
    };
    let size = |kept: usize| {
        utf16_len(&intro)
            + heads[..kept]
                .iter()
                .map(|line| utf16_len(line) + 1)
                .sum::<usize>()
            + utf16_len(&omitted(servers.len() - kept))
    };
    let mut kept = servers.len();
    while kept > 0 && size(kept) > MAX_SECTION {
        kept -= 1;
    }
    let per_server = (MAX_SECTION - size(kept))
        .checked_div(kept)
        .unwrap_or_default()
        .saturating_sub(2)
        .min(MAX_SUMMARY);
    let mut section = intro;
    for (index, (_, description, instructions, _)) in servers.iter().take(kept).enumerate() {
        let summary = description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| instructions.map(str::trim))
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .trim();
        let summary = truncate(summary, per_server);
        section.push('\n');
        section.push_str(&heads[index]);
        if !summary.is_empty() {
            section.push_str(": ");
            section.push_str(&summary);
        }
    }
    section.push_str(&omitted(servers.len() - kept));
    Some(section)
}

pub(crate) fn prompt_patch(
    event: pi_plugin::BeforeAgentStartEvent,
    section: Option<&str>,
) -> pi_plugin::BeforeAgentStartPatch {
    let contributions = match section {
        Some(text) => vec![pi_core::PromptContribution {
            category: pi_core::ContextCategory::McpTools,
            name: "MCP server directory".into(),
            text: format!("<mcp_servers>\n{text}\n</mcp_servers>"),
        }],
        None => Vec::new(),
    };
    if let Some(state) = &event.prompt_state {
        if let Ok(Some(next_state)) = state.set_section("mcp_servers", section) {
            return pi_plugin::BeforeAgentStartPatch {
                prompt_state: Some(next_state),
                prompt_contributions: if state.is_explicitly_forced() {
                    Vec::new()
                } else {
                    contributions
                },
                ..pi_plugin::BeforeAgentStartPatch::default()
            };
        }
        if state.is_explicitly_forced() {
            return pi_plugin::BeforeAgentStartPatch::default();
        }
        let Some(text) = section else {
            return pi_plugin::BeforeAgentStartPatch::default();
        };
        return pi_plugin::BeforeAgentStartPatch {
            prompt_state: Some(
                state.with_transient_suffix(format!("<mcp_servers>\n{text}\n</mcp_servers>")),
            ),
            prompt_contributions: contributions,
            ..pi_plugin::BeforeAgentStartPatch::default()
        };
    }
    let Some(text) = section else {
        return pi_plugin::BeforeAgentStartPatch::default();
    };
    pi_plugin::BeforeAgentStartPatch {
        prompt_contributions: contributions,
        system_prompt: Some(format!(
            "{}\n\n<mcp_servers>\n{text}\n</mcp_servers>",
            event.system_prompt
        )),
        ..pi_plugin::BeforeAgentStartPatch::default()
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn truncate(text: &str, limit: usize) -> String {
    if utf16_len(text) <= limit {
        return text.to_string();
    }
    if limit <= 1 {
        return String::new();
    }
    let mut remaining = limit - 1;
    let head = text
        .chars()
        .take_while(|ch| {
            if ch.len_utf16() > remaining {
                return false;
            }
            remaining -= ch.len_utf16();
            true
        })
        .collect::<String>();
    format!("{}…", head.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_use_description_then_instructions_and_normalized_names() {
        let section = render_servers_section(
            [
                (
                    "z-docs",
                    None,
                    Some("  Documentation server\nsecret second line"),
                    "tool_search",
                ),
                (
                    "a",
                    Some("  Configured summary\nlong description"),
                    Some("fallback"),
                    "tool_search",
                ),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(
            section,
            format!(
                "{INTRO} Load the tools of `tool_search` servers with `tool_search`.\n- mcp__a (tool_search): Configured summary\n- mcp__z_docs (tool_search): Documentation server"
            )
        );
        assert!(render_servers_section(std::iter::empty()).is_none());
    }

    #[test]
    fn codemode_servers_describe_the_script_discovery_path() {
        let section = render_servers_section(
            [("docs", Some("Reference library"), None, "codemode")].into_iter(),
        )
        .unwrap();
        assert_eq!(
            section,
            "MCP servers whose tools are not declared to you. Call the tools of `codemode` servers from codemode scripts.\n- mcp__docs (codemode): Reference library"
        );
        assert!(!section.contains("tool_search"));
    }

    #[test]
    fn mixed_servers_explain_only_their_reaches_in_pi_order() {
        let section = render_servers_section(
            [
                ("docs", None, None, "tool_search"),
                ("app", None, None, "codemode"),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(
            section,
            "MCP servers whose tools are not declared to you. Call the tools of `codemode` servers from codemode scripts. Load the tools of `tool_search` servers with `tool_search`.\n- mcp__app (codemode)\n- mcp__docs (tool_search)"
        );
    }

    #[test]
    fn catalog_and_unicode_summaries_are_bounded() {
        let description = "😀".repeat(300);
        let section = render_servers_section(std::iter::once((
            "docs",
            Some(description.as_str()),
            None,
            "tool_search",
        )))
        .unwrap();
        assert!(utf16_len(section.split(": ").last().unwrap()) <= MAX_SUMMARY);
        let names = (0..400)
            .map(|i| format!("server-{i:04}"))
            .collect::<Vec<_>>();
        let section = render_servers_section(names.iter().map(|name| {
            (
                name.as_str(),
                Some(description.as_str()),
                None,
                "tool_search",
            )
        }))
        .unwrap();
        assert!(utf16_len(&section) <= MAX_SECTION);
        assert!(section.contains("more servers; find their tools with searchTools()"));
    }

    #[test]
    fn non_section_prompt_state_uses_transient_suffix_without_explicit_force() {
        struct PlainResolver;
        impl pi_plugin::SystemPromptResolver for PlainResolver {
            fn render(
                &self,
                active_tools: &[String],
                _options: Option<&std::sync::Arc<serde_json::value::RawValue>>,
            ) -> Result<pi_plugin::RenderedSystemPrompt, String> {
                Ok(pi_plugin::RenderedSystemPrompt {
                    text: "base prompt".into(),
                    options: std::sync::Arc::from(
                        serde_json::value::RawValue::from_string("{}".into()).unwrap(),
                    ),
                    sections: None,
                    transcript_sections: None,
                    forced: false,
                    active_tools: active_tools.to_vec(),
                    hidden_tools: Vec::new(),
                    contributions: Vec::new(),
                })
            }
        }

        let state =
            pi_plugin::RunSystemPrompt::new(std::sync::Arc::new(PlainResolver), &[]).unwrap();
        let patch = prompt_patch(
            pi_plugin::BeforeAgentStartEvent {
                system_prompt: state.text().into(),
                prompt_state: Some(state),
                input_messages: Vec::new(),
                active_tools: Vec::new(),
                provider_id: "test".into(),
                model_id: "test".into(),
            },
            Some("MCP servers"),
        );
        let next = patch
            .prompt_state
            .expect("non-section prompt_state must update via transient overlay");
        assert!(patch.system_prompt.is_none());
        assert!(!next.is_explicitly_forced());
        assert_eq!(
            next.text(),
            "base prompt\n\n<mcp_servers>\nMCP servers\n</mcp_servers>"
        );
    }
}
