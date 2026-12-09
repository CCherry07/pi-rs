use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use pi_core::{ContentBlock, CustomMessageContent, Message};
use pi_session::{
    AgentMessage, AgentSession, SessionDocument, SessionEntry, SessionError, SessionStore,
};
use pi_workspace::{CodingContextExt, SessionHeaderWorkspaceExt};
use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, html};
use serde_json::Value;

const HTML_STYLE: &str = r#"
:root { color-scheme: light dark; --bg:#f7f7f5; --panel:#fff; --text:#202124; --muted:#687076; --border:#d9d9d4; --user:#e9f2ff; --tool:#f3f3ef; --error:#8f1d1d; }
@media (prefers-color-scheme: dark) { :root { --bg:#151615; --panel:#1f211f; --text:#eceeec; --muted:#9da39e; --border:#3a3d3a; --user:#1d344d; --tool:#292b29; --error:#ffb4ab; } }
* { box-sizing:border-box; }
body { margin:0; background:var(--bg); color:var(--text); font:15px/1.55 ui-sans-serif,system-ui,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; }
main { width:min(920px,calc(100% - 32px)); margin:32px auto 64px; }
header { margin-bottom:24px; }
h1 { margin:0 0 8px; font-size:24px; }
.meta,.label,.footer { color:var(--muted); }
.message,.notice { margin:14px 0; padding:16px 18px; border:1px solid var(--border); border-radius:12px; background:var(--panel); overflow-wrap:anywhere; }
.message.user { background:var(--user); }
.message.tool { background:var(--tool); }
.message.error { border-color:var(--error); }
.label { margin-bottom:8px; font-size:12px; font-weight:700; letter-spacing:.06em; text-transform:uppercase; }
.body > :first-child { margin-top:0; } .body > :last-child { margin-bottom:0; }
pre { overflow:auto; padding:12px; border-radius:8px; background:rgba(127,127,127,.12); white-space:pre-wrap; }
code { font-family:ui-monospace,SFMono-Regular,Consolas,monospace; }
blockquote { margin-left:0; padding-left:14px; border-left:3px solid var(--border); color:var(--muted); }
table { border-collapse:collapse; max-width:100%; } th,td { border:1px solid var(--border); padding:6px 8px; }
details { margin:8px 0; } summary { cursor:pointer; color:var(--muted); }
img { max-width:100%; height:auto; border-radius:8px; }
.footer { margin-top:28px; font-size:12px; }
@media print { body { background:#fff; } main { width:100%; margin:0; } .message,.notice { break-inside:avoid; } }
"#;

pub fn resolve_user_path(cwd: &Path, input: &str) -> PathBuf {
    let path = if input == "~" {
        home_directory().unwrap_or_else(|| PathBuf::from(input))
    } else if let Some(rest) = input.strip_prefix("~/") {
        home_directory()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(input))
    } else {
        PathBuf::from(input)
    };
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

pub fn export_jsonl(
    session: &AgentSession,
    requested_path: Option<&str>,
) -> Result<PathBuf, String> {
    let cwd = session
        .catalog()
        .env()
        .require_cwd()
        .map_err(|error| error.to_string())?;
    let destination = requested_path.map_or_else(
        || {
            cwd.join(format!(
                "pi-rs-session-{}.jsonl",
                session.history().header().id
            ))
        },
        |path| resolve_user_path(&cwd, path),
    );
    export_history(session.history(), &destination).map_err(|error| error.to_string())
}

/// Exports the active branch from an existing materialized session file.
pub fn export_jsonl_file(source: &Path, destination: &Path) -> Result<PathBuf, String> {
    let (store, _) = pi_session_jsonl::open_jsonl(source).map_err(|error| error.to_string())?;
    export_branch(&store, destination).map_err(|error| error.to_string())
}

/// Writes the active branch as a portable v4 file, replacing its destination atomically.
pub fn export_branch(store: &SessionStore, destination: &Path) -> Result<PathBuf, SessionError> {
    export_snapshot(
        store.is_materialized(),
        store.session_file(),
        store.header(),
        || store.main_branch_snapshot().map_err(Into::into),
        destination,
    )
}

fn export_history(
    history: pi_session::SessionHistory<'_>,
    destination: &Path,
) -> Result<PathBuf, SessionError> {
    export_snapshot(
        history.is_materialized(),
        history.session_file(),
        history.header(),
        || history.main_branch_snapshot(),
        destination,
    )
}

fn export_snapshot(
    materialized: bool,
    source: Option<&Path>,
    mut header: pi_session::SessionHeader,
    snapshot: impl FnOnce() -> Result<Vec<pi_session::SessionMutation>, SessionError>,
    destination: &Path,
) -> Result<PathBuf, SessionError> {
    if !materialized {
        return Err(SessionError::Storage(
            "nothing to export yet; wait for the first assistant response".to_string(),
        ));
    }
    if source.is_some_and(|source| {
        destination == source
            || std::fs::canonicalize(destination)
                .is_ok_and(|path| std::fs::canonicalize(source).is_ok_and(|source| source == path))
    }) {
        return Err(SessionError::Storage(
            "cannot export over the active session file".to_string(),
        ));
    }
    let mutations = snapshot()?;
    header.created_at = pi_utils::time::unix_timestamp_ms();
    header.parent_session_id = None;
    atomic_write_with(destination, |file| {
        serde_json::to_writer(&mut *file, &header)?;
        file.write_all(b"\n")?;
        for mutation in &mutations {
            serde_json::to_writer(&mut *file, mutation)?;
            file.write_all(b"\n")?;
        }
        Ok(())
    })?;
    Ok(destination.to_path_buf())
}

pub fn export_html(
    session: &AgentSession,
    requested_path: Option<&str>,
) -> Result<PathBuf, String> {
    let cwd = session
        .catalog()
        .env()
        .require_cwd()
        .map_err(|error| error.to_string())?;
    let destination = requested_path.map_or_else(
        || {
            cwd.join(format!(
                "pi-rs-session-{}.html",
                session.history().header().id
            ))
        },
        |path| resolve_user_path(&cwd, path),
    );
    export_html_to(session, &destination)
}

pub fn export_html_to(session: &AgentSession, destination: &Path) -> Result<PathBuf, String> {
    if !session.history().is_materialized() {
        return Err("nothing to export yet; start a conversation first".to_string());
    }
    let document = session
        .history()
        .load()
        .map_err(|error| error.to_string())?;
    let rendered = render_document_html(&document).map_err(|error| error.to_string())?;
    atomic_write(destination, rendered.as_bytes()).map_err(|error| error.to_string())?;
    Ok(destination.to_path_buf())
}

/// Renders an existing materialized session file as standalone HTML.
pub fn export_html_file(source: &Path, destination: &Path) -> Result<PathBuf, String> {
    let (_, document) = pi_session_jsonl::open_jsonl(source).map_err(|error| error.to_string())?;
    let rendered = render_document_html(&document).map_err(|error| error.to_string())?;
    atomic_write(destination, rendered.as_bytes()).map_err(|error| error.to_string())?;
    Ok(destination.to_path_buf())
}

fn render_document_html(document: &SessionDocument) -> Result<String, SessionError> {
    let branch = document.branch()?;
    let title = document
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Pi session {}", document.header.id));
    let mut output = String::new();
    let meta = match document.header.cwd().ok().flatten() {
        Some(cwd) => format!(
            "{} · {}",
            escape_html(&document.header.id),
            escape_html(&cwd.display().to_string())
        ),
        None => escape_html(&document.header.id),
    };
    let _ = write!(
        output,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{HTML_STYLE}</style></head><body><main><header><h1>{}</h1><div class=\"meta\">{meta}</div></header>",
        escape_html(&title),
        escape_html(&title),
    );
    for record in branch {
        render_entry(&mut output, &record.entry);
    }
    output.push_str(
        "<div class=\"footer\">Exported by pi-rs · active branch only</div></main></body></html>",
    );
    Ok(output)
}

fn render_entry(output: &mut String, entry: &SessionEntry) {
    match entry {
        SessionEntry::Message(message) => render_agent_message(output, &message.message),
        SessionEntry::CustomMessage(message) if message.display => {
            let text = custom_content_text(&message.content);
            render_article(
                output,
                "notice",
                &message.custom_type,
                &markdown_html(&text),
            );
        }
        SessionEntry::Compaction(compaction) => render_collapsible_notice(
            output,
            "Compaction summary",
            &markdown_html(&compaction.summary),
        ),
        SessionEntry::BranchSummary(summary) => {
            render_collapsible_notice(output, "Branch summary", &markdown_html(&summary.summary))
        }
        SessionEntry::ModelChange(model) => render_collapsible_notice(
            output,
            "Model changed",
            &format!(
                "<code>{}/{}</code>",
                escape_html(model.provider.as_str()),
                escape_html(model.model_id.as_str())
            ),
        ),
        SessionEntry::ThinkingLevelChange(thinking) => render_collapsible_notice(
            output,
            "Thinking level changed",
            &format!("<code>{}</code>", escape_html(&thinking.thinking_level)),
        ),
        _ => {}
    }
}

fn render_agent_message(output: &mut String, agent_message: &AgentMessage) {
    if let Some(message) = agent_message.as_standard() {
        match message {
            Message::System(message) => render_collapsible_notice(
                output,
                "System instructions",
                &markdown_html(&message.render()),
            ),
            Message::User(user) => {
                let text = agent_message
                    .display_text()
                    .map(str::to_string)
                    .unwrap_or_else(|| user_text(&user.content));
                render_article(output, "message user", "You", &markdown_html(&text));
            }
            Message::Assistant(assistant) => {
                let body = render_content_blocks(&assistant.content, true);
                let class = if assistant.error_message.is_some() {
                    "message assistant error"
                } else {
                    "message assistant"
                };
                render_article(output, class, "Assistant", &body);
                if let Some(error) = &assistant.error_message {
                    render_article(
                        output,
                        "notice error",
                        "Provider error",
                        &format!("<pre>{}</pre>", escape_html(error)),
                    );
                }
            }
            Message::ToolResult(result) => {
                let class = if result.is_error {
                    "message tool error"
                } else {
                    "message tool"
                };
                let mut body = format!("<pre>{}</pre>", escape_html(&user_text(&result.content)));
                if let Some(details) = &result.details
                    && let Ok(details) = serde_json::to_string_pretty(details)
                {
                    let _ = write!(
                        body,
                        "<details><summary>Details</summary><pre>{}</pre></details>",
                        escape_html(&details)
                    );
                }
                render_article(
                    output,
                    class,
                    &format!("Tool · {}", result.tool_name),
                    &body,
                );
            }
            Message::Custom(custom) if custom.display => render_article(
                output,
                "notice",
                &custom.custom_type,
                &markdown_html(&custom_content_text(&custom.content)),
            ),
            Message::Custom(_) => {}
        }
        return;
    }

    if agent_message.role() == "bashExecution"
        && let Some(value) = agent_message.as_custom()
    {
        let Ok(value) = serde_json::from_str::<Value>(value.get()) else {
            return;
        };
        let command = value
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let result = value
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default();
        render_article(
            output,
            "message tool",
            "Shell",
            &format!(
                "<pre><code>$ {}\n{}</code></pre>",
                escape_html(command),
                escape_html(result)
            ),
        );
    }
}

fn render_content_blocks(blocks: &[ContentBlock], markdown_text: bool) -> String {
    let mut output = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) if markdown_text => {
                output.push_str(&markdown_html(&text.text))
            }
            ContentBlock::Text(text) => {
                let _ = write!(output, "<pre>{}</pre>", escape_html(&text.text));
            }
            ContentBlock::Thinking(thinking) => {
                let body = if thinking.redacted == Some(true) {
                    "<em>Redacted reasoning</em>".to_string()
                } else {
                    markdown_html(&thinking.thinking)
                };
                let _ = write!(
                    output,
                    "<details><summary>Thinking</summary>{body}</details>"
                );
            }
            ContentBlock::Image(image) if safe_embedded_image(&image.mime_type) => {
                let _ = write!(
                    output,
                    "<img alt=\"Embedded image\" src=\"data:{};base64,{}\">",
                    escape_html(&image.mime_type),
                    escape_html(&image.data)
                );
            }
            ContentBlock::Image(image) => {
                let _ = write!(
                    output,
                    "<div class=\"meta\">Image omitted ({})</div>",
                    escape_html(&image.mime_type)
                );
            }
            ContentBlock::ToolCall(call) => {
                let arguments = serde_json::to_string_pretty(&call.arguments)
                    .unwrap_or_else(|_| call.arguments.to_string());
                let _ = write!(
                    output,
                    "<details><summary>Tool call · {}</summary><pre>{}</pre></details>",
                    escape_html(&call.name),
                    escape_html(&arguments)
                );
            }
        }
    }
    output
}

fn render_article(output: &mut String, class: &str, label: &str, body: &str) {
    let _ = write!(
        output,
        "<article class=\"{}\"><div class=\"label\">{}</div><div class=\"body\">{}</div></article>",
        escape_html(class),
        escape_html(label),
        body
    );
}

fn render_collapsible_notice(output: &mut String, label: &str, body: &str) {
    let _ = write!(
        output,
        "<details class=\"notice\"><summary>{}</summary><div class=\"body\">{}</div></details>",
        escape_html(label),
        body
    );
}

fn markdown_html(markdown: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let parser = Parser::new_ext(markdown, options).map(sanitize_markdown_event);
    let mut output = String::new();
    html::push_html(&mut output, parser);
    output
}

fn sanitize_markdown_event(event: Event<'_>) -> Event<'_> {
    match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: safe_link_destination(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: safe_link_destination(dest_url),
            title,
            id,
        }),
        event => event,
    }
}

fn safe_link_destination(destination: CowStr<'_>) -> CowStr<'_> {
    let trimmed = destination.trim();
    let lower = trimmed.to_ascii_lowercase();
    let has_unsafe_scheme = lower
        .split_once(':')
        .is_some_and(|(scheme, _)| !matches!(scheme, "http" | "https" | "mailto"));
    if has_unsafe_scheme {
        CowStr::from("#")
    } else {
        destination
    }
}

fn user_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn custom_content_text(content: &CustomMessageContent) -> String {
    match content {
        CustomMessageContent::Text(text) => text.clone(),
        CustomMessageContent::Blocks(blocks) => user_text(blocks),
    }
}

fn safe_embedded_image(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn escape_html(input: &str) -> String {
    input.chars().fold(
        String::with_capacity(input.len()),
        |mut output, character| {
            match character {
                '&' => output.push_str("&amp;"),
                '<' => output.push_str("&lt;"),
                '>' => output.push_str("&gt;"),
                '"' => output.push_str("&quot;"),
                '\'' => output.push_str("&#39;"),
                _ => output.push(character),
            }
            output
        },
    )
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_with(path, |file| file.write_all(bytes))
}

fn atomic_write_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("export destination is a directory: {}", path.display()),
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = sibling_transaction_path(path, "export");
    let backup = path
        .exists()
        .then(|| sibling_transaction_path(path, "backup"));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        if let Some(backup) = &backup {
            std::fs::rename(path, backup)?;
        }
        if let Err(error) = std::fs::rename(&temporary, path) {
            if let Some(backup) = &backup {
                let _ = std::fs::rename(backup, path);
            }
            return Err(error);
        }
        if let Some(backup) = &backup {
            let _ = std::fs::remove_file(backup);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

fn sibling_transaction_path(path: &Path, purpose: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| "session".into(), |name| name.to_os_string());
    name.push(format!(".{purpose}-{}.tmp", uuid::Uuid::now_v7()));
    path.with_file_name(name)
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use pi_core::{AssistantMessage, StopReason, Usage, UserMessage};
    use pi_session::SessionHeader;
    use pi_test_support::raw_json_value;

    use super::*;

    #[test]
    fn export_rejects_unmaterialized_sessions_without_creating_files() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let destination = directory.path().join("portable.jsonl");
        let log = pi_session_jsonl::create_deferred_jsonl(
            &source,
            SessionHeader::new("source")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap();
        log.append_message(Message::User(UserMessage::text("pending", 1)))
            .unwrap();

        assert!(export_branch(&log, &destination).is_err());
        assert!(!source.exists());
        assert!(!destination.exists());
    }

    #[test]
    fn exports_only_the_active_branch_as_a_portable_v4_session() {
        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("source.jsonl");
        let export_path = directory.path().join("portable.jsonl");
        let mut source_header = SessionHeader::new("source")
            .with_cwd(directory.path())
            .unwrap();
        source_header.parent_session_id = Some("parent-session".to_string());
        let log = pi_session_jsonl::create_jsonl(&source_path, source_header).unwrap();
        let root = log
            .append_message(Message::User(UserMessage::text("root", 1)))
            .unwrap();
        let abandoned = log
            .append_message(Message::User(UserMessage::text("abandoned", 2)))
            .unwrap();
        log.branch(Some(&root)).unwrap();
        let active = log
            .append_message(Message::User(UserMessage::text("active", 3)))
            .unwrap();
        log.set_name(Some("portable name".to_string())).unwrap();
        log.set_label(&active, Some("chosen".to_string())).unwrap();
        std::fs::write(&export_path, "replace me").unwrap();

        assert_eq!(export_branch(&log, &export_path).unwrap(), export_path);

        let (_, document) = pi_session_jsonl::open_jsonl(&export_path).unwrap();
        assert_eq!(document.header.id, log.header().id);
        assert_eq!(document.header.parent_session_id, None);
        assert_eq!(document.name.as_deref(), Some("portable name"));
        assert!(document.entries.iter().any(|entry| entry.id == root));
        assert!(document.entries.iter().any(|entry| entry.id == active));
        assert!(!document.entries.iter().any(|entry| entry.id == abandoned));
        assert_eq!(
            document.labels.get(&active).map(String::as_str),
            Some("chosen")
        );
        assert_eq!(document.branch().unwrap().len(), 2);
        assert!(source_path.exists());
    }

    #[test]
    fn exports_the_active_branch_when_its_leaf_is_not_a_message() {
        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("source.jsonl");
        let export_path = directory.path().join("portable.jsonl");
        let log = pi_session_jsonl::create_jsonl(
            &source_path,
            SessionHeader::new("source")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap();
        log.append_message(Message::User(UserMessage::text("root", 1)))
            .unwrap();
        let custom = log
            .append_custom_entry(
                "fixture.metadata",
                Some(raw_json_value(&serde_json::json!({"kept": true}))),
            )
            .unwrap();

        assert_eq!(export_branch(&log, &export_path).unwrap(), export_path);

        let (_, document) = pi_session_jsonl::open_jsonl(&export_path).unwrap();
        assert!(document.entries.iter().any(|entry| entry.id == custom));
        assert_eq!(document.branch().unwrap().len(), 2);
    }

    #[test]
    fn export_rejects_the_active_session_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let log = pi_session_jsonl::create_jsonl(
            &path,
            SessionHeader::new("source")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap();

        let error = export_branch(&log, &path).unwrap_err();

        assert!(error.to_string().contains("active session file"));
        assert!(pi_session_jsonl::open_jsonl(path).is_ok());
    }

    #[test]
    fn html_export_renders_markdown_and_escapes_active_content() {
        let directory = tempfile::tempdir().unwrap();
        let log = pi_session_jsonl::create_jsonl(
            directory.path().join("session.jsonl"),
            SessionHeader::new("html")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap();
        log.append_message(Message::User(UserMessage::text(
            "# Request\n<script>alert(1)</script>\n[bad](javascript:alert(1))",
            1,
        )))
        .unwrap();
        log.append_message(Message::assistant(AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: vec![ContentBlock::Text(pi_core::TextContent::new("**Done**"))],
            api: "test".to_string(),
            provider: "test".into(),
            model: "test".into(),
            provider_thinking_level: None,
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 2,
        }))
        .unwrap();
        let document = log.load().unwrap();

        let html = render_document_html(&document).unwrap();

        assert!(html.contains("<h1>Request</h1>"));
        assert!(html.contains("<strong>Done</strong>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("javascript:alert"));
    }
}
