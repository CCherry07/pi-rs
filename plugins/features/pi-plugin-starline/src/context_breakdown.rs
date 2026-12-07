//! Live per-module context breakdown and 10×8 grid allocator for Starline.
//!
//! Mirrors `pi-starline`'s `context-breakdown.ts` semantics while reusing `pi-rs`'s
//! `ContextBudget` when a model request has already been estimated and falling back to
//! live estimation from `SessionContext` (`system_prompt`, `tools`, `active_tools`,
//! `context_usage`, `context_entries`) so the popover always shows real module shares
//! even before turn 1, after `/resume`, `/reload`, or compaction.

use std::collections::HashSet;
use std::sync::Arc;

use pi_core::{ContextBudget, ContextCategory, ToolSpec};
use serde_json::Value;
use serde_json::value::RawValue;

#[cfg(feature = "ratatui")]
use pi_plugin::ratatui::ThemeToken;

pub(crate) const GRID_COLUMNS: usize = 10;
pub(crate) const GRID_ROWS: usize = 8;
pub(crate) const GRID_TOTAL_CELLS: usize = GRID_COLUMNS * GRID_ROWS;

const MCP_NAMESPACE: &str = "mcp__";

/// Content categories attributed inside the context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextPartId {
    System,
    Tools,
    Mcp,
    Memory,
    Skills,
    Messages,
}

/// Non-content headroom categories inside the context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextSpaceId {
    Buffer,
    Free,
}

/// Unified identifier for both content parts and space buckets on the 10×8 grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextBucketId {
    Part(ContextPartId),
    Space(ContextSpaceId),
}

impl ContextBucketId {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Part(ContextPartId::System) => "System prompt",
            Self::Part(ContextPartId::Tools) => "Tools",
            Self::Part(ContextPartId::Mcp) => "MCP tools",
            Self::Part(ContextPartId::Memory) => "Memory",
            Self::Part(ContextPartId::Skills) => "Skills",
            Self::Part(ContextPartId::Messages) => "Messages",
            Self::Space(ContextSpaceId::Buffer) => "Autocompact buffer",
            Self::Space(ContextSpaceId::Free) => "Free space",
        }
    }

    pub(crate) const fn icon(self, use_nerd: bool) -> &'static str {
        if use_nerd {
            match self {
                Self::Part(ContextPartId::System) => "󰒓",
                Self::Part(ContextPartId::Tools) => "󰖷",
                Self::Part(ContextPartId::Mcp) => "󰒋",
                Self::Part(ContextPartId::Memory) => "󰍛",
                Self::Part(ContextPartId::Skills) => "󰐱",
                Self::Part(ContextPartId::Messages) => "󰭹",
                Self::Space(ContextSpaceId::Buffer) => "󰀼",
                Self::Space(ContextSpaceId::Free) => "󰝦",
            }
        } else {
            match self {
                Self::Part(ContextPartId::System) => "S",
                Self::Part(ContextPartId::Tools) => "T",
                Self::Part(ContextPartId::Mcp) => "M",
                Self::Part(ContextPartId::Memory) => "m",
                Self::Part(ContextPartId::Skills) => "K",
                Self::Part(ContextPartId::Messages) => "C",
                Self::Space(ContextSpaceId::Buffer) => "B",
                Self::Space(ContextSpaceId::Free) => "·",
            }
        }
    }

    #[cfg(feature = "ratatui")]
    pub(crate) const fn theme_token(self) -> ThemeToken {
        match self {
            Self::Part(ContextPartId::System) => ThemeToken::Dim,
            Self::Part(ContextPartId::Tools) => ThemeToken::Muted,
            Self::Part(ContextPartId::Mcp) => ThemeToken::MdLink,
            Self::Part(ContextPartId::Memory) => ThemeToken::Error,
            Self::Part(ContextPartId::Skills) => ThemeToken::Warning,
            Self::Part(ContextPartId::Messages) => ThemeToken::Accent,
            Self::Space(ContextSpaceId::Buffer) => ThemeToken::Dim,
            Self::Space(ContextSpaceId::Free) => ThemeToken::BorderMuted,
        }
    }
}

/// One attributed slice (part or headroom space) in the context breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContextBucket {
    pub(crate) id: ContextBucketId,
    pub(crate) tokens: u64,
}

/// Complete per-module context window breakdown ready for grid + legend rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StarlineContextBreakdown {
    pub(crate) parts: Vec<ContextBucket>,
    pub(crate) spaces: Vec<ContextBucket>,
    /// Total attributed used tokens (measured provider tokens if present, else estimated sum).
    pub(crate) total: u64,
    /// Provider-measured context tokens; `None` until a turn has reported usage.
    pub(crate) measured: Option<u64>,
    pub(crate) context_window: Option<u64>,
    pub(crate) undeclared_mcp_tools: usize,
}

impl StarlineContextBreakdown {
    /// Returns all non-zero buckets in canonical display order (parts first, then buffer/free).
    pub(crate) fn non_zero_entries(&self) -> Vec<ContextBucket> {
        self.parts
            .iter()
            .chain(self.spaces.iter())
            .copied()
            .filter(|entry| entry.tokens > 0)
            .collect()
    }

    /// Context usage percentage (`0.0..=100.0` clamped only when formatting if desired).
    pub(crate) fn percent(&self) -> Option<f64> {
        let window = self.context_window.filter(|&w| w > 0)?;
        Some((self.total as f64 / window as f64) * 100.0)
    }

    /// Allocates exactly `GRID_TOTAL_CELLS` (80) cells proportionally across non-zero buckets.
    ///
    /// Every non-zero bucket receives at least 1 cell; if rounding overshoots 80, the largest
    /// bucket is shrunk one cell at a time so small categories stay visible.
    pub(crate) fn build_grid(&self) -> Vec<ContextBucketId> {
        let free = ContextBucketId::Space(ContextSpaceId::Free);
        let Some(window) = self.context_window.filter(|&w| w > 0) else {
            return vec![free; GRID_TOTAL_CELLS];
        };

        let cell_size = window as f64 / GRID_TOTAL_CELLS as f64;
        let mut counts: Vec<(ContextBucketId, usize)> = self
            .non_zero_entries()
            .into_iter()
            .map(|entry| {
                let raw = (entry.tokens as f64 / cell_size).round() as usize;
                (entry.id, raw.max(1))
            })
            .collect();

        let mut sum: usize = counts.iter().map(|(_, count)| *count).sum();
        while sum > GRID_TOTAL_CELLS {
            let Some((_, largest)) = counts.iter_mut().max_by_key(|(_, count)| *count) else {
                break;
            };
            if *largest <= 1 {
                break;
            }
            *largest -= 1;
            sum -= 1;
        }

        let mut cells = Vec::with_capacity(GRID_TOTAL_CELLS);
        for (id, count) in counts {
            for _ in 0..count {
                if cells.len() == GRID_TOTAL_CELLS {
                    break;
                }
                cells.push(id);
            }
        }
        while cells.len() < GRID_TOTAL_CELLS {
            cells.push(free);
        }
        cells.truncate(GRID_TOTAL_CELLS);
        cells
    }
}

/// Inputs used to synthesize a live breakdown when no `ContextBudget` is cached yet.
pub(crate) struct LiveContextInputs<'a> {
    pub(crate) system_prompt: &'a str,
    pub(crate) all_tools: &'a [ToolSpec],
    pub(crate) active_tools: &'a [String],
    pub(crate) context_entries: &'a [Arc<RawValue>],
    pub(crate) measured_tokens: Option<u64>,
    pub(crate) context_window: Option<u64>,
    pub(crate) reserve_tokens: u64,
}

/// Builds a [`StarlineContextBreakdown`] from Pi's latest [`ContextBudget`], reconciling
/// against provider-measured `measured_tokens` when available.
pub(crate) fn breakdown_from_budget(
    budget: &ContextBudget,
    measured_tokens: Option<u64>,
    fallback_window: Option<u64>,
) -> StarlineContextBreakdown {
    let mut system = 0u64;
    let mut tools = 0u64;
    let mut mcp = 0u64;
    let mut memory = 0u64;
    let mut skills = 0u64;
    let mut budget_messages = 0u64;

    for usage in &budget.request.categories {
        match usage.category {
            ContextCategory::SystemPrompt => system = system.saturating_add(usage.tokens),
            ContextCategory::SystemTools => tools = tools.saturating_add(usage.tokens),
            ContextCategory::McpTools => mcp = mcp.saturating_add(usage.tokens),
            ContextCategory::MemoryFiles => memory = memory.saturating_add(usage.tokens),
            ContextCategory::Skills => skills = skills.saturating_add(usage.tokens),
            ContextCategory::Messages => {
                budget_messages = budget_messages.saturating_add(usage.tokens);
            }
        }
    }

    let static_tokens = system
        .saturating_add(tools)
        .saturating_add(mcp)
        .saturating_add(memory)
        .saturating_add(skills);
    let measured = measured_tokens.filter(|&t| t > 0);
    let (total, messages) = if let Some(m) = measured {
        (m, m.saturating_sub(static_tokens))
    } else {
        (
            static_tokens.saturating_add(budget_messages),
            budget_messages,
        )
    };
    let context_window = budget
        .context_window
        .filter(|&w| w > 0)
        .or_else(|| fallback_window.filter(|&w| w > 0));

    assemble_breakdown(
        system,
        tools,
        mcp,
        memory,
        skills,
        messages,
        total,
        measured,
        context_window,
        budget.reserve_tokens,
        budget.request.undeclared_mcp_tools.len(),
    )
}

/// Builds a live [`StarlineContextBreakdown`] directly from session prompt, active tool schemas,
/// and conversation entries when no request-time `ContextBudget` has been captured yet.
pub(crate) fn breakdown_from_live(inputs: LiveContextInputs<'_>) -> StarlineContextBreakdown {
    let prompt_parts = split_prompt_tokens(inputs.system_prompt);
    let (tool_tokens, mcp_tokens) = estimate_tools_tokens(inputs.all_tools, inputs.active_tools);

    let system = prompt_parts.system;
    let memory = prompt_parts.memory;
    let skills = prompt_parts.skills;
    let static_tokens = system
        .saturating_add(tool_tokens)
        .saturating_add(mcp_tokens)
        .saturating_add(memory)
        .saturating_add(skills);

    let measured = inputs.measured_tokens.filter(|&t| t > 0);
    let (total, messages) = if let Some(m) = measured {
        (m, m.saturating_sub(static_tokens))
    } else {
        let est_msgs = estimate_entries_tokens(inputs.context_entries);
        (static_tokens.saturating_add(est_msgs), est_msgs)
    };
    let context_window = inputs.context_window.filter(|&w| w > 0);

    assemble_breakdown(
        system,
        tool_tokens,
        mcp_tokens,
        memory,
        skills,
        messages,
        total,
        measured,
        context_window,
        inputs.reserve_tokens,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn assemble_breakdown(
    system: u64,
    tools: u64,
    mcp: u64,
    memory: u64,
    skills: u64,
    messages: u64,
    total: u64,
    measured: Option<u64>,
    context_window: Option<u64>,
    reserve_tokens: u64,
    undeclared_mcp_tools: usize,
) -> StarlineContextBreakdown {
    let parts = vec![
        ContextBucket {
            id: ContextBucketId::Part(ContextPartId::System),
            tokens: system,
        },
        ContextBucket {
            id: ContextBucketId::Part(ContextPartId::Tools),
            tokens: tools,
        },
        ContextBucket {
            id: ContextBucketId::Part(ContextPartId::Mcp),
            tokens: mcp,
        },
        ContextBucket {
            id: ContextBucketId::Part(ContextPartId::Memory),
            tokens: memory,
        },
        ContextBucket {
            id: ContextBucketId::Part(ContextPartId::Skills),
            tokens: skills,
        },
        ContextBucket {
            id: ContextBucketId::Part(ContextPartId::Messages),
            tokens: messages,
        },
    ];

    let mut spaces = Vec::new();
    if let Some(window) = context_window.filter(|&w| w > 0) {
        let remaining = window.saturating_sub(total);
        let buffer = reserve_tokens.min(remaining);
        let free = remaining.saturating_sub(buffer);
        spaces.push(ContextBucket {
            id: ContextBucketId::Space(ContextSpaceId::Buffer),
            tokens: buffer,
        });
        spaces.push(ContextBucket {
            id: ContextBucketId::Space(ContextSpaceId::Free),
            tokens: free,
        });
    }

    StarlineContextBreakdown {
        parts,
        spaces,
        total,
        measured,
        context_window,
        undeclared_mcp_tools,
    }
}

/// Formats a bucket's share of `context_window`, using `<0.1%` for tiny non-zero shares.
pub(crate) fn format_share_percent(tokens: u64, context_window: Option<u64>) -> String {
    let Some(window) = context_window.filter(|&w| w > 0) else {
        return String::new();
    };
    let pct = (tokens as f64 / window as f64) * 100.0;
    if pct > 0.0 && pct < 0.05 {
        "<0.1%".to_string()
    } else {
        format!("{pct:.1}%")
    }
}

/// Formats the summary line underneath the 10×8 grid.
pub(crate) fn format_breakdown_note(
    breakdown: &StarlineContextBreakdown,
    format_tokens: impl Fn(u64) -> String,
) -> String {
    let used = format_tokens(breakdown.total);
    let pct = format_share_percent(breakdown.total, breakdown.context_window);
    if breakdown.measured.is_none() {
        match breakdown.context_window.filter(|&w| w > 0) {
            Some(window) => format!(
                "{used} estimated, no turn yet · {pct} of {}",
                format_tokens(window)
            ),
            None => format!("{used} estimated, no turn yet"),
        }
    } else {
        match breakdown.context_window.filter(|&w| w > 0) {
            Some(window) => {
                if pct.is_empty() {
                    format!("{used} of {}", format_tokens(window))
                } else {
                    format!("{used} of {} · {pct}", format_tokens(window))
                }
            }
            None => format!("{used} used"),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PromptTokenSplit {
    system: u64,
    memory: u64,
    skills: u64,
}

fn estimate_bytes_tokens(bytes: usize) -> u64 {
    u64::try_from(bytes.div_ceil(4)).unwrap_or(u64::MAX)
}

fn is_memory_tag(name: &str) -> bool {
    matches!(
        name,
        "project_context"
            | "project_instructions"
            | "memory"
            | "memories"
            | "pi_memory"
            | "memory-context"
            | "local_memory"
            | "claude_memory"
    )
}

fn is_skills_tag(name: &str) -> bool {
    matches!(name, "skills" | "available_skills")
}

/// Scans top-level XML-style prompt sections (`<name>...</name>`) and attributes
/// `<skills>`/`<available_skills>` to `skills`, memory/project-context tags to `memory`,
/// and everything else to `system`.
fn split_prompt_tokens(prompt: &str) -> PromptTokenSplit {
    let mut split = PromptTokenSplit::default();
    if prompt.is_empty() {
        return split;
    }

    let bytes = prompt.as_bytes();
    let mut cursor = 0usize;
    let mut system_bytes = 0usize;

    while cursor < bytes.len() {
        let Some(rel_open) = prompt[cursor..].find('<') else {
            system_bytes = system_bytes.saturating_add(bytes.len() - cursor);
            break;
        };
        let open_pos = cursor + rel_open;
        system_bytes = system_bytes.saturating_add(open_pos - cursor);

        if let Some((tag_name, open_end)) = parse_opening_tag(&prompt[open_pos..])
            && (is_skills_tag(tag_name) || is_memory_tag(tag_name))
        {
            let close_tag = format!("</{tag_name}>");
            if let Some(rel_close) = prompt[open_pos + open_end..].find(&close_tag) {
                let block_end = open_pos + open_end + rel_close + close_tag.len();
                let block_len = block_end - open_pos;
                if is_skills_tag(tag_name) {
                    split.skills = split
                        .skills
                        .saturating_add(estimate_bytes_tokens(block_len));
                } else {
                    split.memory = split
                        .memory
                        .saturating_add(estimate_bytes_tokens(block_len));
                }
                cursor = block_end;
                continue;
            }
        }

        // Not a recognized attributed tag; keep `<` as system text and advance.
        system_bytes = system_bytes.saturating_add(1);
        cursor = open_pos + 1;
    }

    split.system = estimate_bytes_tokens(system_bytes);
    split
}

/// Parses `<tag_name>` or `<tag_name attr="...">` at the start of `slice`.
fn parse_opening_tag(slice: &str) -> Option<(&str, usize)> {
    let rest = slice.strip_prefix('<')?;
    let mut name_end = 0usize;
    for (idx, ch) in rest.char_indices() {
        let valid = if idx == 0 {
            ch.is_ascii_lowercase()
        } else {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'
        };
        if valid {
            name_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if name_end == 0 {
        return None;
    }
    let tag_name = &rest[..name_end];
    let after_name = &rest[name_end..];
    if after_name.starts_with('>') {
        return Some((tag_name, 1 + name_end + 1));
    }
    if after_name.starts_with(char::is_whitespace)
        && let Some(gt) = after_name.find('>')
        && !after_name[..gt].contains('\n')
    {
        return Some((tag_name, 1 + name_end + gt + 1));
    }
    None
}

fn estimate_tools_tokens(all_tools: &[ToolSpec], active_tools: &[String]) -> (u64, u64) {
    if all_tools.is_empty() || active_tools.is_empty() {
        return (0, 0);
    }
    let active: HashSet<&str> = active_tools.iter().map(String::as_str).collect();
    let mut system_tools = 0u64;
    let mut mcp_tools = 0u64;
    for tool in all_tools {
        if !active.contains(tool.name.as_str()) {
            continue;
        }
        let schema_bytes = b"{\"name\":,\"description\":,\"parameters\":}".len()
            + serde_json::to_string(&tool.name).map_or(tool.name.len() + 2, |s| s.len())
            + serde_json::to_string(&tool.description)
                .map_or(tool.description.len() + 2, |s| s.len())
            + tool.parameters.get().len();
        let tokens = estimate_bytes_tokens(schema_bytes);
        if tool.name.starts_with(MCP_NAMESPACE) {
            mcp_tools = mcp_tools.saturating_add(tokens);
        } else {
            system_tools = system_tools.saturating_add(tokens);
        }
    }
    (system_tools, mcp_tools)
}

fn estimate_entries_tokens(entries: &[Arc<RawValue>]) -> u64 {
    let mut total_bytes = 0usize;
    for raw in entries {
        let Ok(value) = serde_json::from_str::<Value>(raw.get()) else {
            continue;
        };
        let entry_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match entry_type {
            "message" => {
                if let Some(content) = value.get("message").and_then(|m| m.get("content")) {
                    total_bytes = total_bytes.saturating_add(estimate_content_value_bytes(content));
                }
            }
            "custom_message" => {
                if let Some(content) = value.get("content") {
                    total_bytes = total_bytes.saturating_add(estimate_content_value_bytes(content));
                }
            }
            "compaction" | "branch_summary" => {
                if let Some(summary) = value.get("summary").and_then(Value::as_str) {
                    total_bytes = total_bytes.saturating_add(summary.len());
                }
            }
            _ => {}
        }
    }
    estimate_bytes_tokens(total_bytes)
}

fn estimate_content_value_bytes(content: &Value) -> usize {
    match content {
        Value::String(s) => s.len(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| {
                let kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match kind {
                    "text" => block
                        .get("text")
                        .and_then(Value::as_str)
                        .map_or(0, str::len),
                    "thinking" => block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map_or(0, str::len),
                    "image" => 4_800,
                    "toolCall" | "tool_call" => {
                        let name_len = block
                            .get("name")
                            .and_then(Value::as_str)
                            .map_or(0, str::len);
                        let args_len = block.get("arguments").map_or(0, |a| a.to_string().len());
                        name_len.saturating_add(args_len)
                    }
                    _ => 0,
                }
            })
            .sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_json(s: &str) -> Arc<RawValue> {
        Arc::from(RawValue::from_string(s.to_string()).expect("valid raw json"))
    }

    fn tool(name: &str, desc: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_string(),
            label: name.to_string(),
            description: desc.to_string(),
            parameters: raw_json(r#"{"type":"object","properties":{}}"#),
            output_schema: None,
            constrained_sampling: None,
            execution_mode: pi_core::ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    #[test]
    fn splits_prompt_sections_tools_and_memory_before_first_turn() {
        let prompt = concat!(
            "You are a coding assistant.\n\n",
            "<project_context>\nProject rules from AGENTS.md\n</project_context>\n\n",
            "<skills>\n<available_skills>\n<skill>inspect</skill>\n</available_skills>\n</skills>\n\n",
            "<local_memory path=\"/tmp/mem.md\">remember this</local_memory>"
        );
        let tools = vec![
            tool("read", "Read a file from disk"),
            tool("mcp__docs__search", "Search documentation via MCP"),
            tool("inactive_tool", "Should not be counted"),
        ];
        let active = vec!["read".to_string(), "mcp__docs__search".to_string()];

        let breakdown = breakdown_from_live(LiveContextInputs {
            system_prompt: prompt,
            all_tools: &tools,
            active_tools: &active,
            context_entries: &[],
            measured_tokens: None,
            context_window: Some(200_000),
            reserve_tokens: 16_000,
        });

        assert!(breakdown.measured.is_none());
        assert!(breakdown.total > 0);
        let tokens_of = |id: ContextBucketId| {
            breakdown
                .parts
                .iter()
                .chain(breakdown.spaces.iter())
                .find(|b| b.id == id)
                .map_or(0, |b| b.tokens)
        };
        assert!(tokens_of(ContextBucketId::Part(ContextPartId::System)) > 0);
        assert!(tokens_of(ContextBucketId::Part(ContextPartId::Tools)) > 0);
        assert!(tokens_of(ContextBucketId::Part(ContextPartId::Mcp)) > 0);
        assert!(tokens_of(ContextBucketId::Part(ContextPartId::Memory)) > 0);
        assert!(tokens_of(ContextBucketId::Part(ContextPartId::Skills)) > 0);
        assert_eq!(tokens_of(ContextBucketId::Part(ContextPartId::Messages)), 0);
        assert_eq!(
            tokens_of(ContextBucketId::Space(ContextSpaceId::Buffer)),
            16_000
        );
        assert_eq!(
            tokens_of(ContextBucketId::Space(ContextSpaceId::Free)),
            200_000 - breakdown.total - 16_000
        );

        let grid = breakdown.build_grid();
        assert_eq!(grid.len(), GRID_TOTAL_CELLS);
        // Every non-zero category gets at least 1 cell in the 10x8 grid.
        assert!(grid.contains(&ContextBucketId::Part(ContextPartId::System)));
        assert!(grid.contains(&ContextBucketId::Part(ContextPartId::Tools)));
        assert!(grid.contains(&ContextBucketId::Part(ContextPartId::Mcp)));
        assert!(grid.contains(&ContextBucketId::Part(ContextPartId::Memory)));
        assert!(grid.contains(&ContextBucketId::Part(ContextPartId::Skills)));
        assert!(grid.contains(&ContextBucketId::Space(ContextSpaceId::Buffer)));
        assert!(grid.contains(&ContextBucketId::Space(ContextSpaceId::Free)));
    }

    #[test]
    fn formats_tiny_nonzero_share_as_lt_point_one_percent() {
        assert_eq!(format_share_percent(50, Some(200_000)), "<0.1%");
        assert_eq!(format_share_percent(0, Some(200_000)), "0.0%");
        assert_eq!(format_share_percent(48_000, Some(200_000)), "24.0%");
    }
}
