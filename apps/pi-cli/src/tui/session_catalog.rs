//! Session picker, tree, and fork catalog discovery for `/resume`, `/tree`, and `/fork`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pi_core::Message;
use pi_session::{AgentSession, EntryOrder, EntryQuery, SessionEntry, SessionStore};

use super::transcript::user_text;
use crate::modes::assistant_text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) struct SessionChoice {
    pub(in crate::tui) path: PathBuf,
    pub(in crate::tui) id: String,
    pub(in crate::tui) parent_session_id: Option<String>,
    pub(in crate::tui) cwd: PathBuf,
    pub(in crate::tui) workspace_preset: Option<String>,
    pub(in crate::tui) name: Option<String>,
    pub(in crate::tui) first_message: String,
    pub(in crate::tui) message_count: u64,
    pub(in crate::tui) modified_at_ms: u64,
    pub(in crate::tui) current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) struct SessionEntryChoice {
    pub(in crate::tui) id: String,
    pub(in crate::tui) parent_id: Option<String>,
    pub(in crate::tui) role: String,
    pub(in crate::tui) label_tag: Option<String>,
    pub(in crate::tui) seq: u64,
    pub(in crate::tui) is_active_path: bool,
    pub(in crate::tui) label: String,
    pub(in crate::tui) description: String,
    pub(in crate::tui) current: bool,
}

pub(in crate::tui) fn session_entry_choices(
    session: &AgentSession,
) -> (Vec<SessionEntryChoice>, Vec<SessionEntryChoice>) {
    let current = session.history().leaf_id();
    let (records, labels) = match session.history().load() {
        Ok(document) => {
            let mut entries = document.entries;
            entries.sort_by_key(|record| record.seq);
            (entries, document.labels)
        }
        Err(_) => (
            session
                .history()
                .find_entries(&EntryQuery {
                    order: EntryOrder::OldestFirst,
                    ..EntryQuery::default()
                })
                .unwrap_or_default(),
            HashMap::new(),
        ),
    };

    let parent_by_id: HashMap<&str, Option<&str>> = records
        .iter()
        .map(|record| (record.id.as_str(), record.parent_id.as_deref()))
        .collect();
    let mut active_path = HashSet::<String>::new();
    let mut cursor = current.as_deref();
    while let Some(id) = cursor {
        if !active_path.insert(id.to_string()) {
            break;
        }
        cursor = parent_by_id.get(id).copied().flatten();
    }

    let mut tree = Vec::new();
    let mut forks = Vec::new();
    for record in records {
        let (role, label) = match record.entry.as_ref() {
            SessionEntry::Message(entry) => {
                let role_str = match entry.message.role() {
                    "user" => "user",
                    "assistant" => "assistant",
                    "toolResult" | "tool" => "tool",
                    other => other,
                };
                let text = entry
                    .message
                    .as_standard()
                    .map(message_choice_text)
                    .unwrap_or_else(|| format!("{} message", entry.message.role()));
                (role_str.to_string(), text)
            }
            SessionEntry::CustomMessage(message) => {
                ("custom".to_string(), message.custom_type.clone())
            }
            SessionEntry::ModelChange(change) => (
                "model".to_string(),
                format!("Model: {}/{}", change.provider, change.model_id),
            ),
            SessionEntry::ThinkingLevelChange(change) => (
                "thinking".to_string(),
                format!("Thinking: {}", change.thinking_level),
            ),
            SessionEntry::ActiveToolsChange(_) => {
                ("other".to_string(), "Active tools changed".to_string())
            }
            SessionEntry::Compaction(_) => {
                ("compaction".to_string(), "Compaction summary".to_string())
            }
            SessionEntry::BranchSummary(_) => ("branch".to_string(), "Branch summary".to_string()),
            SessionEntry::Custom(change) => ("custom".to_string(), change.custom_type.clone()),
            SessionEntry::ContextEdit(_) => ("other".to_string(), "Context edited".to_string()),
        };
        let id = record.id.clone();
        let choice = SessionEntryChoice {
            current: current.as_deref() == Some(id.as_str()),
            is_active_path: active_path.contains(&id),
            parent_id: record.parent_id.clone(),
            label_tag: labels.get(&id).cloned(),
            seq: record.seq,
            role,
            id,
            label,
            description: format!("entry {}", record.seq),
        };
        if choice.role == "user" {
            forks.push(choice.clone());
        }
        tree.push(choice);
    }
    (tree, forks)
}

fn message_choice_text(message: &Message) -> String {
    match message {
        Message::System(_) => "System instructions".into(),
        Message::User(message) => user_text(&message.content),
        Message::Assistant(_) => {
            assistant_text(message).unwrap_or_else(|| "Assistant message".to_string())
        }
        Message::ToolResult(message) => format!("Tool result: {}", message.tool_name),
        Message::Custom(message) => format!("{} message", message.custom_type),
    }
}

pub(in crate::tui) fn compact_path(path: &str) -> String {
    let Ok(home) = std::env::var("HOME") else {
        return path.to_string();
    };
    path.strip_prefix(&home)
        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        .map_or_else(|| path.to_string(), |suffix| format!("~{suffix}"))
}

pub(in crate::tui) fn discover_session_choices(
    current_path: &Path,
    current_cwd: &Path,
) -> Vec<SessionChoice> {
    discover_session_choices_for_workspace(current_path, current_cwd, None, false)
}

#[allow(dead_code)]
pub(in crate::tui) fn discover_session_choices_with_scope(
    current_path: &Path,
    current_cwd: &Path,
    all_folders: bool,
) -> Vec<SessionChoice> {
    discover_session_choices_for_workspace(current_path, current_cwd, None, all_folders)
}

pub(in crate::tui) fn discover_session_choices_for_workspace(
    current_path: &Path,
    current_cwd: &Path,
    current_workspace_preset: Option<&str>,
    all_folders: bool,
) -> Vec<SessionChoice> {
    let root = session_catalog_root(current_path);
    let mut canonical_cache = HashMap::<PathBuf, PathBuf>::new();
    let current_path = canonical_path_cached(current_path, &mut canonical_cache);
    let current_cwd = canonical_path_cached(current_cwd, &mut canonical_cache);
    let mut line = String::new();
    let mut choices = session_catalog_paths(&root)
        .into_iter()
        .filter_map(|path| {
            summarize_session_choice(
                &path,
                &current_path,
                &current_cwd,
                current_workspace_preset,
                all_folders,
                &mut canonical_cache,
                &mut line,
            )
        })
        .collect::<Vec<_>>();
    choices.sort_by(|left, right| {
        right
            .modified_at_ms
            .cmp(&left.modified_at_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    choices
}

pub(in crate::tui) fn rename_session_file(
    path: &Path,
    new_name: Option<String>,
) -> Result<(), String> {
    let store = SessionStore::open(path).map_err(|error| error.to_string())?;
    store
        .0
        .set_name(new_name)
        .map_err(|error| error.to_string())
}

pub(in crate::tui) fn delete_session_file(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|error| error.to_string())
}

fn canonical_path_cached(path: &Path, cache: &mut HashMap<PathBuf, PathBuf>) -> PathBuf {
    if let Some(cached) = cache.get(path) {
        return cached.clone();
    }
    let resolved = canonical_path(path);
    cache.insert(path.to_path_buf(), resolved.clone());
    resolved
}

#[derive(serde::Deserialize)]
struct FactNameSummaryLine {
    fact: Option<String>,
    name: Option<String>,
}

#[derive(serde::Deserialize)]
struct UserEntryMessageLine {
    message: Message,
}

#[derive(serde::Deserialize)]
struct FallbackSummaryLine {
    kind: String,
    #[serde(rename = "type")]
    entry_type: Option<String>,
    fact: Option<String>,
    name: Option<String>,
    message: Option<Message>,
}

fn summarize_session_choice(
    path: &Path,
    current_path: &Path,
    current_cwd: &Path,
    current_workspace_preset: Option<&str>,
    all_folders: bool,
    canonical_cache: &mut HashMap<PathBuf, PathBuf>,
    line: &mut String,
) -> Option<SessionChoice> {
    let file = std::fs::File::open(path).ok()?;
    let modified_at_ms = file
        .metadata()
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    line.clear();
    if reader.read_line(line).ok()? == 0 {
        return None;
    }
    use pi_coding::SessionHeaderWorkspaceExt;
    let header: pi_session::SessionHeader =
        serde_json::from_str(line.trim_end_matches(['\r', '\n'])).ok()?;
    let header_cwd = header.cwd().ok().flatten()?;
    let (header_preset, _) = pi_coding::parse_workspace_preset_metadata(header.metadata.as_deref());
    if !all_folders {
        let matches_scope = match current_workspace_preset {
            Some(active) => header_preset.as_deref() == Some(active),
            None => {
                header_preset.is_none()
                    && canonical_path_cached(&header_cwd, canonical_cache) == current_cwd
            }
        };
        if !matches_scope {
            return None;
        }
    }

    let mut message_count = 0u64;
    let mut first_message: Option<String> = None;
    let mut name: Option<String> = None;

    loop {
        line.clear();
        let read = match reader.read_line(line) {
            Ok(read) => read,
            Err(_) => break,
        };
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with(r#"{"kind":"entry","#) {
            let head_end = trimmed
                .find(r#""message":{"#)
                .or_else(|| trimmed.find(r#""data":{"#))
                .unwrap_or_else(|| trimmed.floor_char_boundary(256));
            let head = &trimmed[..head_end];
            if head.contains(r#""type":"message""#) {
                message_count = message_count.saturating_add(1);
                if first_message.is_none()
                    && let Some(message_start) = trimmed.find(r#""message":{"#)
                    && trimmed[message_start
                        ..trimmed.floor_char_boundary(message_start.saturating_add(128))]
                        .contains(r#""role":"user""#)
                    && let Ok(parsed) = serde_json::from_str::<UserEntryMessageLine>(trimmed)
                {
                    first_message = normalized_user_summary(&parsed.message);
                }
                continue;
            }
            if head.contains(r#""type":"#) {
                continue;
            }
        } else if trimmed.starts_with(r#"{"kind":"fact","#) {
            if let Ok(parsed) = serde_json::from_str::<FactNameSummaryLine>(trimmed)
                && parsed.fact.as_deref() == Some("name")
            {
                name = parsed.name;
            }
            continue;
        } else if trimmed.starts_with(r#"{"kind":"record","#)
            || trimmed.starts_with(r#"{"kind":"lane","#)
        {
            continue;
        }

        let Ok(parsed) = serde_json::from_str::<FallbackSummaryLine>(trimmed) else {
            continue;
        };
        if parsed.kind == "entry" && parsed.entry_type.as_deref() == Some("message") {
            message_count = message_count.saturating_add(1);
            if first_message.is_none()
                && let Some(message) = parsed.message.as_ref()
            {
                first_message = normalized_user_summary(message);
            }
        } else if parsed.kind == "fact" && parsed.fact.as_deref() == Some("name") {
            name = parsed.name;
        }
    }

    Some(SessionChoice {
        current: canonical_path_cached(path, canonical_cache) == current_path,
        path: path.to_path_buf(),
        id: header.id,
        parent_session_id: header.parent_session_id,
        cwd: header_cwd,
        workspace_preset: header_preset,
        name: name.and_then(|value| {
            let trimmed = value.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        }),
        first_message: first_message.unwrap_or_else(|| "(no messages)".to_string()),
        message_count,
        modified_at_ms,
    })
}

fn normalized_user_summary(message: &Message) -> Option<String> {
    let Message::User(user) = message else {
        return None;
    };
    let text = user_text(&user.content);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

pub(in crate::tui) fn session_catalog_root(current_path: &Path) -> PathBuf {
    let parent = current_path.parent().unwrap_or_else(|| Path::new("."));
    let encoded_cwd_directory = parent
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("--") && name.ends_with("--"));
    if encoded_cwd_directory {
        parent.parent().unwrap_or(parent).to_path_buf()
    } else {
        parent.to_path_buf()
    }
}

pub(in crate::tui) fn session_catalog_paths(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if is_jsonl_file(&path) {
            paths.push(path);
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let Ok(children) = std::fs::read_dir(path) else {
            continue;
        };
        paths.extend(
            children
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| is_jsonl_file(path)),
        );
    }
    paths
}

pub(in crate::tui) fn is_jsonl_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
}

pub(in crate::tui) fn canonical_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(in crate::tui) fn format_session_age(modified_at_ms: u64, now_ms: u64) -> String {
    let elapsed_ms = now_ms.saturating_sub(modified_at_ms);
    let minutes = elapsed_ms / 60_000;
    let hours = elapsed_ms / 3_600_000;
    let days = elapsed_ms / 86_400_000;
    if minutes < 1 {
        "now".to_string()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else if days < 7 {
        format!("{days}d")
    } else if days < 30 {
        format!("{}w", days / 7)
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

pub(in crate::tui) fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}
