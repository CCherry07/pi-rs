//! Memory-domain slash commands (`/memory-insights`, `/memory-preview-context`,
//! `/memory-consolidate`, `/memory-interview`, `/memory-index-sessions`,
//! `/memory-sync-markdown`, `/memory-pin`, `/learn-memory-tool`).

use std::sync::Arc;

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel,
    RegisterContext,
};

use super::{execution, notify, notify_level, preview};
use crate::config::{STANDING_MAX_CHARS, STANDING_MAX_ENTRIES, char_len};
use crate::core_memory::{CoreMemoryStore, consolidation, standing::StandingInstructions};
use crate::index::SearchIndex;
use crate::model::MemoryTarget;
use crate::providers::MemoryCoordinator;
use crate::review::execution::HermesRuns;
use crate::sync_markdown_memories;

pub(super) fn register(
    context: &mut RegisterContext<'_>,
    core_memory: Arc<CoreMemoryStore>,
    index: Arc<SearchIndex>,
    coordinator: Arc<MemoryCoordinator>,
    runs: Arc<HermesRuns>,
) -> pi_plugin::Result<()> {
    let mut kinds = vec![
        Kind::Memory,
        Kind::Consolidate,
        Kind::IndexSessions,
        Kind::Insights,
        Kind::Interview,
        Kind::Learn,
        Kind::Preview,
        Kind::SyncMarkdown,
    ];
    if core_memory.standing().is_some() {
        kinds.push(Kind::Pin);
    }
    for kind in kinds {
        context.register_command(Arc::new(MemoryCommand {
            core_memory: Arc::clone(&core_memory),
            index: Arc::clone(&index),
            coordinator: Arc::clone(&coordinator),
            runs: Arc::clone(&runs),
            kind,
        }))?;
    }
    Ok(())
}

struct MemoryCommand {
    core_memory: Arc<CoreMemoryStore>,
    index: Arc<SearchIndex>,
    coordinator: Arc<MemoryCoordinator>,
    runs: Arc<HermesRuns>,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Memory,
    Consolidate,
    IndexSessions,
    Insights,
    Interview,
    Learn,
    Preview,
    Pin,
    SyncMarkdown,
}

impl Kind {
    fn spec(self) -> CommandSpec {
        let (name, description, hint) = match self {
            Self::Memory => (
                "memory",
                "Manage pending memory approvals and inspect memory system status",
                Some("[pending | approve <id|all> | reject <id|all> | status]"),
            ),
            Self::Consolidate => (
                "memory-consolidate",
                "Manually trigger memory consolidation to free up space",
                None,
            ),
            Self::IndexSessions => (
                "memory-index-sessions",
                "Import past Pi sessions into the search database",
                None,
            ),
            Self::Insights => (
                "memory-insights",
                "Show what's stored in persistent memory",
                None,
            ),
            Self::Interview => (
                "memory-interview",
                "Answer a few questions to pre-fill your user profile so the agent remembers you across sessions",
                None,
            ),
            Self::Learn => (
                "learn-memory-tool",
                "Learn how to use the pi-hermes-memory extension effectively",
                None,
            ),
            Self::Preview => (
                "memory-preview-context",
                "Preview the memory policy or legacy memory context blocks",
                None,
            ),
            Self::Pin => (
                "memory-pin",
                "Pin a standing instruction that is injected into every session",
                Some("[list | remove <n> | clear | <instruction>]"),
            ),
            Self::SyncMarkdown => (
                "memory-sync-markdown",
                "Reconcile the SQLite search mirror with Markdown memories",
                None,
            ),
        };
        CommandSpec {
            name: name.to_string(),
            description: description.to_string(),
            argument_hint: hint.map(str::to_string),
        }
    }
}

#[async_trait]
impl Command for MemoryCommand {
    fn spec(&self) -> CommandSpec {
        self.kind.spec()
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        context
            .signal()
            .check()
            .map_err(|_| CommandError::Aborted)?;
        let arguments = arguments.trim();
        match self.kind {
            Kind::Memory => {
                manage_memory(
                    &context,
                    &self.core_memory,
                    &self.index,
                    &self.coordinator,
                    arguments,
                )?;
            }
            Kind::Interview => {
                if let Ok(entries) = self.core_memory.entries(MemoryTarget::User)
                    && !entries.is_empty()
                {
                    let previews = entries
                        .iter()
                        .map(|entry| format!("     • {}", preview(entry, 80)))
                        .collect::<Vec<_>>()
                        .join("\n");
                    notify(
                        &context,
                        format!(
                            "\n  🧠 You already have {} profile {}:\n{}\n\n  Starting the interview will add to or update these.\n",
                            entries.len(),
                            if entries.len() == 1 {
                                "entry"
                            } else {
                                "entries"
                            },
                            previews,
                        ),
                    )?;
                }
                return Ok(CommandOutcome::TransformInput(INTERVIEW_PROMPT.to_string()));
            }
            Kind::Consolidate => {
                let mut outcomes = Vec::new();
                let target_count = 2;
                let _ = context.ui.notify(
                    NoticeLevel::Info,
                    format!(
                        "🔄 Starting memory consolidation for {target_count} target{}...",
                        if target_count == 1 { "" } else { "s" }
                    ),
                );
                for target in [MemoryTarget::Memory, MemoryTarget::User] {
                    let label = target.as_str();
                    if self
                        .core_memory
                        .entries(target)
                        .map_err(execution)?
                        .is_empty()
                    {
                        outcomes.push(format!("{label}: (empty, nothing to consolidate)"));
                        continue;
                    }
                    let _ = context
                        .ui
                        .notify(NoticeLevel::Info, format!("⏳ Consolidating {label}..."));
                    let result = consolidation::with_command_context(
                        &context,
                        Arc::clone(&self.core_memory),
                        Arc::clone(&self.runs),
                        target,
                    )
                    .await;
                    outcomes.push(if result.consolidated {
                        format!("{label}: ✅ consolidated")
                    } else {
                        format!(
                            "{label}: ❌ {}",
                            result.error.unwrap_or_else(|| "unknown error".to_string())
                        )
                    });
                }
                notify(
                    &context,
                    format!(
                        "\n  🔄 Memory Consolidation\n  {}\n{}",
                        "─".repeat(30),
                        outcomes
                            .iter()
                            .map(|outcome| format!("  {outcome}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ),
                )?;
            }
            Kind::IndexSessions => {
                notify(&context, "🔍 Scanning session directories...")?;
                let (files, projects) = self.index.session_file_inventory();
                notify(
                    &context,
                    format!(
                        "📁 Found {files} session files across {projects} projects\n⏳ Indexing..."
                    ),
                )?;
                let result = match self.index.backfill_sessions(None) {
                    Ok(result) => result,
                    Err(error) => {
                        notify_level(
                            &context,
                            NoticeLevel::Error,
                            format!("❌ Session indexing failed: {error}"),
                        )?;
                        return Ok(CommandOutcome::Handled);
                    }
                };
                let stats = match self.index.session_stats() {
                    Ok(stats) => stats,
                    Err(error) => {
                        notify_level(
                            &context,
                            NoticeLevel::Error,
                            format!("❌ Session indexing failed: {error}"),
                        )?;
                        return Ok(CommandOutcome::Handled);
                    }
                };
                let mut output = format!(
                    "\n✅ Session indexing complete!\n\n📊 Results:\n├─ Sessions processed: {}\n├─ Sessions indexed: {}\n├─ Sessions skipped (already indexed): {}\n└─ Messages indexed: {}\n",
                    result.sessions_processed,
                    result.sessions_indexed,
                    result.sessions_skipped,
                    result.messages_indexed,
                );
                if !stats.projects.is_empty() {
                    output.push_str("\n📁 Projects indexed:\n");
                    for project in &stats.projects {
                        output.push_str(&format!(
                            "├─ {}: {} sessions, {} messages\n",
                            project.project, project.sessions, project.messages
                        ));
                    }
                }
                output.push_str(&format!(
                    "\n📈 Database totals:\n├─ {} sessions\n├─ {} messages\n└─ {} projects\n",
                    stats.total_sessions,
                    stats.total_messages,
                    stats.projects.len()
                ));
                if !result.errors.is_empty() {
                    output.push_str(&format!("\n⚠️ Errors ({}):\n", result.errors.len()));
                    for error in result.errors.iter().take(3) {
                        output.push_str(&format!("├─ {error}\n"));
                    }
                    if result.errors.len() > 3 {
                        output.push_str(&format!("└─ ... and {} more\n", result.errors.len() - 3));
                    }
                }
                output.push_str(
                    "\n💡 Use the session_search tool to search across indexed sessions.",
                );
                notify(&context, output)?;
            }
            Kind::Insights => {
                notify(
                    &context,
                    render_insights(&self.core_memory).map_err(execution)?,
                )?;
            }
            Kind::Learn => {
                learn(&context).await?;
            }
            Kind::Preview => {
                notify(
                    &context,
                    render_preview(&self.core_memory, &self.coordinator),
                )?;
            }
            Kind::Pin => {
                pin(&context, &self.core_memory, arguments)?;
            }
            Kind::SyncMarkdown => {
                notify(
                    &context,
                    "🔄 Reconciling the SQLite search mirror with Markdown memories...",
                )?;
                let result = match sync_markdown_memories(&self.core_memory, &self.index) {
                    Ok(result) => result,
                    Err(error) => {
                        notify_level(
                            &context,
                            NoticeLevel::Error,
                            format!("❌ Markdown sync failed: {error}"),
                        )?;
                        return Ok(CommandOutcome::Handled);
                    }
                };
                let mut output = format!(
                    "\n✅ Markdown → SQLite sync complete!\n\n📊 Results:\n├─ Files scanned: {}\n├─ Entries scanned: {}\n├─ Imported into SQLite: {}\n├─ Skipped as duplicates: {}\n└─ Removed orphaned rows: {}\n",
                    result.files_scanned,
                    result.entries_scanned,
                    result.imported,
                    result.skipped,
                    result.removed,
                );
                if result.project_count > 0 {
                    output.push_str(&format!(
                        "\n📁 Project memories scanned: {}\n",
                        result.project_count
                    ));
                }
                if !result.warnings.is_empty() {
                    output.push_str(&format!("\n⚠️ Warnings ({}):\n", result.warnings.len()));
                    for warning in result.warnings.iter().take(5) {
                        output.push_str(&format!("├─ {warning}\n"));
                    }
                    if result.warnings.len() > 5 {
                        output
                            .push_str(&format!("└─ ... and {} more\n", result.warnings.len() - 5));
                    }
                }
                output.push_str(
                    "\n💡 Re-running this command is safe — existing SQLite rows are de-duplicated.",
                );
                notify(&context, output)?;
            }
        }
        Ok(CommandOutcome::Handled)
    }
}

fn manage_memory(
    context: &CommandContext,
    core_memory: &CoreMemoryStore,
    index: &SearchIndex,
    coordinator: &MemoryCoordinator,
    arguments: &str,
) -> Result<(), CommandError> {
    let mut parts = arguments.split_whitespace();
    let subcommand = parts.next().unwrap_or("pending").to_ascii_lowercase();
    let rest = parts.collect::<Vec<_>>().join(" ");
    let approval = core_memory.approval();

    match subcommand.as_str() {
        "" | "pending" | "list" => {
            let entries = approval.list().map_err(execution)?;
            if entries.is_empty() {
                notify(
                    context,
                    "No pending memory changes awaiting approval. Run `/memory status` to inspect memory usage.",
                )?;
                return Ok(());
            }
            let mut lines = vec![format!("⏳ Pending memory changes ({}):", entries.len())];
            for entry in &entries {
                lines.push(format!(
                    "- `{}` | {} | {} ({}) | {}",
                    entry.id,
                    entry.target.as_str(),
                    entry.origin,
                    entry.reason,
                    entry.summary
                ));
            }
            lines.push(String::new());
            lines.push(
                "Run `/memory approve <id|all>` to commit or `/memory reject <id|all>` to discard."
                    .to_string(),
            );
            notify(context, lines.join("\n"))?;
        }
        "approve" => {
            let target_id = rest.trim();
            if target_id.is_empty() {
                notify_level(
                    context,
                    NoticeLevel::Warning,
                    "Usage: /memory approve <id|all>",
                )?;
                return Ok(());
            }
            if target_id.eq_ignore_ascii_case("all") {
                let outcomes = approval.approve_all(core_memory).map_err(execution)?;
                if outcomes.is_empty() {
                    notify(context, "No pending memory changes to approve.")?;
                    return Ok(());
                }
                let mut succeeded = 0_usize;
                let mut failed = 0_usize;
                let mut lines = Vec::new();
                for (entry, result) in &outcomes {
                    if result.success {
                        succeeded += 1;
                        lines.push(format!(
                            "✓ Approved `{}` ({}): {}",
                            entry.id,
                            entry.target.as_str(),
                            entry.summary
                        ));
                    } else {
                        failed += 1;
                        lines.push(format!(
                            "✗ Failed `{}` ({}): {}",
                            entry.id,
                            entry.target.as_str(),
                            result.error.as_deref().unwrap_or("unknown error")
                        ));
                    }
                }
                if succeeded > 0
                    && let Err(error) = sync_markdown_memories(core_memory, index)
                {
                    lines.push(format!("⚠️ SQLite search mirror sync failed: {error}"));
                }
                let level = if failed > 0 {
                    NoticeLevel::Warning
                } else {
                    NoticeLevel::Info
                };
                notify_level(
                    context,
                    level,
                    format!(
                        "Approved {succeeded} pending change(s), {failed} failed:\n{}",
                        lines.join("\n")
                    ),
                )?;
                return Ok(());
            }

            let (entry, result) = match approval.approve(target_id, core_memory) {
                Ok(pair) => pair,
                Err(error) => {
                    notify_level(context, NoticeLevel::Warning, format!("⚠️ {error}"))?;
                    return Ok(());
                }
            };
            if result.success {
                let mut msg = format!(
                    "✓ Approved `{}` ({}): {}",
                    entry.id,
                    entry.target.as_str(),
                    entry.summary
                );
                if let Err(error) = sync_markdown_memories(core_memory, index) {
                    msg.push_str(&format!("\n⚠️ SQLite search mirror sync failed: {error}"));
                }
                notify(context, msg)?;
            } else {
                notify_level(
                    context,
                    NoticeLevel::Warning,
                    format!(
                        "⚠️ Could not approve `{}`: {}",
                        entry.id,
                        result.error.as_deref().unwrap_or("unknown error")
                    ),
                )?;
            }
        }
        "reject" => {
            let target_id = rest.trim();
            if target_id.is_empty() {
                notify_level(
                    context,
                    NoticeLevel::Warning,
                    "Usage: /memory reject <id|all>",
                )?;
                return Ok(());
            }
            if target_id.eq_ignore_ascii_case("all") {
                let removed = approval.reject_all().map_err(execution)?;
                notify(
                    context,
                    format!("Discarded {removed} pending memory change(s)."),
                )?;
                return Ok(());
            }
            match approval.reject(target_id) {
                Ok(entry) => {
                    notify(
                        context,
                        format!(
                            "Discarded pending change `{}` ({}): {}",
                            entry.id,
                            entry.target.as_str(),
                            entry.summary
                        ),
                    )?;
                }
                Err(error) => {
                    notify_level(context, NoticeLevel::Warning, format!("⚠️ {error}"))?;
                }
            }
        }
        "status" => {
            let config = core_memory.config();
            let memory_entries = core_memory
                .entries(MemoryTarget::Memory)
                .map_err(execution)?;
            let user_entries = core_memory.entries(MemoryTarget::User).map_err(execution)?;
            let mem_chars = char_len(&memory_entries.join("\n§\n"));
            let user_chars = char_len(&user_entries.join("\n§\n"));
            let pending_count = approval.count().map_err(execution)?;
            let stats = index.session_stats().map_err(execution)?;
            let indexed_memories = index.indexed_memory_count().map_err(execution)?;
            let standing_status = match core_memory.standing() {
                Some(standing) => format!("enabled ({} pinned)", standing.list().len()),
                None => "disabled".to_string(),
            };
            let soul_status = core_memory.soul_status();
            let external_status = coordinator.status_summary();
            notify(
                context,
                format!(
                    "🧠 Hermes Memory Status\n\
                     ├─ SOUL.md: {soul_status}\n\
                     ├─ MEMORY.md: {mem_chars}/{} chars ({} entries)\n\
                     ├─ USER.md: {user_chars}/{} chars ({} entries)\n\
                     ├─ STANDING.md: {standing_status}\n\
                     ├─ External provider: {external_status}\n\
                     ├─ Approval policy: writeApproval={}, backgroundDeleteGate={}\n\
                     ├─ Pending approvals: {pending_count}\n\
                     └─ Search index: {} sessions, {} messages, {indexed_memories} memories",
                    config.memory_char_limit,
                    memory_entries.len(),
                    config.user_char_limit,
                    user_entries.len(),
                    config.write_approval,
                    config.background_delete_gate,
                    stats.total_sessions,
                    stats.total_messages,
                ),
            )?;
        }
        _ => {
            notify_level(
                context,
                NoticeLevel::Warning,
                "Usage: /memory [pending | approve <id|all> | reject <id|all> | status]",
            )?;
        }
    }
    Ok(())
}

fn render_insights(store: &CoreMemoryStore) -> Result<String, crate::model::StoreError> {
    let sections = vec![
        String::new(),
        "  ╔══════════════════════════════════════════════╗".to_string(),
        "  ║            🧠 Memory Insights                ║".to_string(),
        "  ╚══════════════════════════════════════════════╝".to_string(),
        String::new(),
        render_entries(
            "📋 MEMORY (your personal notes)",
            &store.entries(MemoryTarget::Memory)?,
        ),
        String::new(),
        render_entries("👤 USER PROFILE", &store.entries(MemoryTarget::User)?),
        String::new(),
    ];
    Ok(sections.join("\n"))
}

fn render_entries(title: &str, entries: &[String]) -> String {
    let mut lines = vec![format!("  {title}"), format!("  {}", "─".repeat(44))];
    if entries.is_empty() {
        lines.push("  (empty)".to_string());
        return lines.join("\n");
    }
    lines.extend(
        entries
            .iter()
            .enumerate()
            .map(|(index, entry)| format!("  {}. {}", index + 1, preview(entry, 100))),
    );
    lines.join("\n")
}

fn render_preview(store: &CoreMemoryStore, coordinator: &MemoryCoordinator) -> String {
    let mut blocks = Vec::new();
    let memory = store.rendered_context();
    if !memory.is_empty() {
        blocks.push(memory);
    }
    if let Some(external) = coordinator.cached_system_contribution() {
        blocks.push(external.text);
    }
    let combined = blocks.join("\n\n");
    format!(
        "Frozen memory context for this session (writes become visible next session):\n\n{combined}"
    )
}

async fn learn(context: &CommandContext) -> Result<(), CommandError> {
    if !context.ui.is_available().unwrap_or(false) {
        notify(context, LEARN_GUIDE)?;
        return Ok(());
    }
    let options = LEARN_SECTION_LABELS
        .iter()
        .map(ToString::to_string)
        .collect();
    if let Some(index) = context.ui.select("Pi Hermes Memory Guide", options).await?
        && let Some(section) = LEARN_SECTIONS.get(index)
    {
        notify(context, *section)?;
    }
    Ok(())
}

fn pin(
    context: &CommandContext,
    store: &CoreMemoryStore,
    arguments: &str,
) -> Result<(), CommandError> {
    let standing = store
        .standing()
        .ok_or_else(|| execution("standing instructions are disabled"))?;
    let mut words = arguments.split_whitespace();
    let head = words.next().unwrap_or("list").to_ascii_lowercase();
    match head.as_str() {
        "list" => notify(context, standing_list(standing)),
        "clear" => match standing.clear() {
            Ok(message) => notify(context, format!("📌 {message}")),
            Err(error) => notify_level(context, NoticeLevel::Warning, format!("❌ {error}")),
        },
        "remove" => {
            let Some(position) = words.next().and_then(|value| value.parse::<usize>().ok()) else {
                return notify_level(
                    context,
                    NoticeLevel::Warning,
                    "❌ Position must be a valid instruction number.",
                );
            };
            match standing.remove(position) {
                Ok(message) => notify(
                    context,
                    format!("📌 {message}\n\n{}", standing_list(standing)),
                ),
                Err(error) => notify_level(context, NoticeLevel::Warning, format!("❌ {error}")),
            }
        }
        _ => match standing.add(arguments) {
            Ok(message) => notify(
                context,
                format!(
                    "📌 {message}\n\n  This is now injected into every session, in all memory modes.\n  It takes effect from your next message.\n"
                ),
            ),
            Err(error) => notify_level(context, NoticeLevel::Warning, format!("❌ {error}")),
        },
    }
}

fn standing_list(standing: &StandingInstructions) -> String {
    let entries = standing.list();
    let mut lines = vec![
        String::new(),
        "  ╔══════════════════════════════════════════════╗".to_string(),
        "  ║          📌 Standing Instructions            ║".to_string(),
        "  ╚══════════════════════════════════════════════╝".to_string(),
        String::new(),
    ];
    if entries.is_empty() {
        lines.extend([
            "  (none pinned)".to_string(),
            String::new(),
            "  Pin a rule that must hold in every session:".to_string(),
            "    /memory-pin never run find / or other root-wide searches".to_string(),
            String::new(),
        ]);
        return lines.join("\n");
    }
    let render = standing.render();
    lines.extend(
        entries
            .iter()
            .enumerate()
            .map(|(index, entry)| format!("  {}. {entry}", index + 1)),
    );
    lines.extend([
        String::new(),
        format!(
            "  {}/{} entries · {}/{} chars",
            entries.len(),
            STANDING_MAX_ENTRIES,
            char_len(&entries.join("\n")),
            STANDING_MAX_CHARS,
        ),
        format!("  Injected into every session: {}", render.injected_count),
    ]);
    if render.omitted_count > 0 {
        lines.push(format!(
            "  ⚠️ {} over budget and NOT injected — remove or shorten entries.",
            render.omitted_count
        ));
    }
    lines.extend([
        format!("  File: {}", standing.path().display()),
        String::new(),
        "  /memory-pin remove <n> · /memory-pin clear".to_string(),
        String::new(),
    ]);
    lines.join("\n")
}

const INTERVIEW_PROMPT: &str = r#"You are conducting a brief onboarding interview with a new user. Your goal is to pre-fill their USER PROFILE so future sessions start with context instead of a blank slate.

Ask these questions ONE AT A TIME, waiting for the user's answer before moving to the next. Be conversational and adapt follow-ups based on their answers — don't firehose all questions at once.

1. What should I call you? (name or nickname)
2. What timezone are you in?
3. What programming languages and tools do you use most?
4. What's your preferred editor or IDE?
5. How do you like me to communicate? (concise vs detailed, show code vs explain, etc.)
6. Anything about your work style I should know? (action-first vs plan-first, specific workflows, pet peeves)
7. Is there anything else you want me to always remember?

After EACH answer, immediately save it to the 'user' target using memory(action='add'). If you're updating something they already told you, use memory(action='replace').

If the user already has entries in their USER PROFILE, acknowledge them and ask whether they'd like to update, add to, or skip the existing profile before starting the questions.

Keep it light. This should feel like a friendly chat, not a form."#;

const LEARN_GUIDE: &str = r#"Pi Hermes Memory

Stores profile-scoped facts in MEMORY.md, USER.md, and failures.md. Repository instructions belong in HERMES.md or AGENTS.md; repository procedures belong in trusted .hermes/skills or .agents/skills directories. The SQLite database mirrors durable memory and indexes prior sessions for memory_search and session_search.

Tools: memory(action='add'), memory(action='replace'), memory(action='remove'), memory_search, session_search, skill_manage.

Commands: /memory, /memory-insights, /memory-skills, /memory-consolidate, /memory-interview, /memory-index-sessions, /memory-sync-markdown, /memory-preview-context, /memory-pin.

Save stable preferences, environment facts, corrections, conventions, failures, and reusable procedures. Do not save task progress, session outcomes, secrets, or temporary state."#;

const LEARN_SECTION_LABELS: [&str; 7] = [
    "📦 What Gets Saved",
    "🔧 Tools Available",
    "📋 Commands",
    "✅ Best Practices",
    "🔄 How Memory Flows",
    "🏗️ Architecture",
    "❓ Troubleshooting",
];

const LEARN_SECTIONS: [&str; 7] = [
    r#"
  ╔══════════════════════════════════════════════╗
  ║           📦 What Gets Saved                 ║
  ╚══════════════════════════════════════════════╝

  Type            │ File          │ Limit
  ────────────────┼───────────────┼────────────
  🧠 Memory       │ MEMORY.md     │ 2,200 chars
  👤 User Profile │ USER.md       │ 1,375 chars
  ⚠️  Failures     │ failures.md   │ 10,000 chars
  📚 Skills       │ Pi-native skill dirs │ Unlimited
  💾 Extended     │ sessions.db   │ Unlimited

  Memory:   Facts — env details, project conventions, tool quirks
  User:     Who you are — name, preferences, communication style
  Failures: What didn't work — corrections, failures, insights
  Skills:   Procedures — how to debug, deploy, test
  Extended: SQLite search mirror for Markdown memory + backfill

  Memory Categories:
  ─────────────────
  [failure]      What was tried but didn't work
  [correction]   User corrected the agent
  [insight]      Learning from experience
  [preference]   User preference
  [convention]   Project convention
  [tool-quirk]   Tool-specific knowledge"#,
    r#"
  ╔══════════════════════════════════════════════╗
  ║           🔧 Tools Available                 ║
  ╚══════════════════════════════════════════════╝

  memory (add/replace/remove)
    Save, update, or delete memories
    Targets: memory, user

  skill_manage (create/view/patch/update/delete)
    Save reusable procedures

  session_search
    Search past conversations across all sessions

  memory_search
    Search the SQLite-backed memory mirror/store
    Filters: project, target, category
    Categories: failure, correction, insight, preference, convention, tool-quirk"#,
    r#"
  ╔══════════════════════════════════════════════╗
  ║             📋 Commands                      ║
  ╚══════════════════════════════════════════════╝

  /memory               Review pending memory approvals or inspect status
  /memory-insights      Show everything stored in memory
  /memory-skills        List all saved skills
  /memory-consolidate   Manually trigger memory cleanup
  /memory-interview     Answer questions to pre-fill profile
  /memory-index-sessions Import past sessions for search
  /memory-sync-markdown Backfill Markdown memories into SQLite
  /memory-preview-context Show this session's frozen MEMORY/USER prompt"#,
    r#"
  ╔══════════════════════════════════════════════╗
  ║           ✅ Best Practices                  ║
  ╚══════════════════════════════════════════════╝

  ✅ DO save:
     • User preferences ("prefers pnpm", "uses vim")
     • Environment facts ("macOS M1", "Node 20")
     • Corrections ("don't use npm — use pnpm")
     • Project conventions ("monorepo with turborepo")
     • Failures ("tried localStorage — XSS vulnerability")

  ❌ DON'T save:
     • Task progress ("finished implementing auth")
     • Session outcomes ("PR #42 was merged")
     • Temporary state ("currently debugging X")"#,
    r#"
  ╔══════════════════════════════════════════════╗
  ║          🔄 How Memory Flows                 ║
  ╚══════════════════════════════════════════════╝

  1. Session starts      → Frozen MEMORY.md and USER.md are injected
  2. During conversation → Agent may read, search, and save useful facts
  3. Agent saves         → Atomic Markdown + derived SQLite search
  4. Every 10 requests   → Memory review becomes due
  5. Every 10 iterations → Skill review becomes due (skill_manage resets it)
  6. Request settles     → One private Agent performs due review
  7. When full           → Current Agent consolidates and retries
  8. New request/close   → Cancel background review

  No correction-regex writes or automatic final flush. Review can
  create skills and update agent-owned, unpinned skills after reading."#,
    r#"
  ╔══════════════════════════════════════════════╗
  ║          🏗️ Two-Tier Architecture            ║
  ╚══════════════════════════════════════════════╝

  Frozen prompt: MEMORY.md and USER.md, refreshed for a new session.
  Search: memory_search and session_search retain historical data.
  Skill catalog: Pi-native SKILL.md documents; reload after mutation.
  Review: one in-process Agent fork, no child CLI or resume entry."#,
    r#"
  ╔══════════════════════════════════════════════╗
  ║          ❓ Troubleshooting                  ║
  ╚══════════════════════════════════════════════╝

  "Memory is full"
    → /memory-consolidate to merge entries
    → If it still fails, the save does NOT silently become SQLite-only

  "Can't find something"
    → memory_search to search the SQLite mirror/store
    → /memory-sync-markdown to import older Markdown entries

  "Agent forgot something"
    → Check /memory-insights, tell agent "remember X"

  "Want to edit manually"
    → Files at ~/.pi/agent/memory/ (plain markdown)"#,
];
