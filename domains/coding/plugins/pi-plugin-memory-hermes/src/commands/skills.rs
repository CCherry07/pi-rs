//! `/memory-skills` interactive skill management command.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel,
    RegisterContext, UiMultiSelectAction, UiMultiSelectOption, UiMultiSelectRequest,
};

use super::{execution, notify, notify_level};
use crate::skills::{SkillDocument, SkillLibraryStore, SkillScope};

pub(super) fn register(
    context: &mut RegisterContext<'_>,
    skills: Arc<SkillLibraryStore>,
) -> pi_plugin::Result<()> {
    context.register_command(Arc::new(SkillsCommand { skills }))
}

struct SkillsCommand {
    skills: Arc<SkillLibraryStore>,
}

#[async_trait]
impl Command for SkillsCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "memory-skills".to_string(),
            description: "Manage global, active-project, and loaded external procedural skills"
                .to_string(),
            argument_hint: None,
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        _arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        context
            .signal()
            .check()
            .map_err(|_| CommandError::Aborted)?;
        let cwd = pi_workspace::CodingContextExt::require_cwd(&context)
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        self.skills.bind_project(&cwd);
        manage_skills(&context, &self.skills).await?;
        Ok(CommandOutcome::Handled)
    }
}

fn render_skills_list(
    skills: &[SkillDocument],
    project_name: Option<&str>,
    external: &[(String, String)],
) -> String {
    let mut lines = vec![
        String::new(),
        "  ╔═══════════════════════════════════════════════════════════╗".to_string(),
        "  ║                    🧠 Procedural Skills                  ║".to_string(),
        "  ╚═══════════════════════════════════════════════════════════╝".to_string(),
        "  Legend: [G] global · [P] project · [E] external (read-only)".to_string(),
        String::new(),
    ];
    if skills.is_empty() && external.is_empty() {
        lines.extend([
            "  (no skills found in this session)".to_string(),
            String::new(),
            "  Ask the agent to save a reusable procedure".to_string(),
            "  with the skill_manage tool when it is worth keeping.".to_string(),
        ]);
        return lines.join("\n");
    }
    for (scope, heading, marker) in [
        (SkillScope::Global, "Global Skills", "G"),
        (SkillScope::Project, "Project Skills", "P"),
    ] {
        let scoped = skills
            .iter()
            .filter(|skill| skill.scope == scope)
            .collect::<Vec<_>>();
        if scoped.is_empty() {
            continue;
        }
        lines.push(format!("  [{marker}] {heading}"));
        if scope == SkillScope::Project
            && let Some(project_name) = project_name
        {
            lines.push(format!("      Active project: {project_name}"));
        }
        lines.push("  ─────────────────".to_string());
        for skill in scoped {
            let display_name = skill.display_name.as_deref().unwrap_or(&skill.name);
            lines.push(format!(
                "  📄 {display_name} ({})",
                display_path(&skill.path)
            ));
            lines.push(format!(
                "     {}",
                if skill.description.is_empty() {
                    "(no description)"
                } else {
                    &skill.description
                }
            ));
            lines.push(format!("     id: {}", skill.id));
            lines.push(String::new());
        }
    }
    if !external.is_empty() {
        lines.extend([
            "  [E] External Skills (read-only)".to_string(),
            "  ───────────────────────────────".to_string(),
        ]);
        for (name, description) in external {
            lines.push(format!("  📄 {name} (loaded skill command)"));
            lines.push(format!(
                "     {}",
                if description.is_empty() {
                    "(no description)"
                } else {
                    description
                }
            ));
            lines.push(format!("     id: external:{name}"));
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

async fn manage_skills(
    context: &CommandContext,
    store: &SkillLibraryStore,
) -> Result<(), CommandError> {
    #[derive(Clone)]
    struct Row {
        id: String,
        scope: Option<SkillScope>,
        option: UiMultiSelectOption,
    }

    let mut retained_ids = HashSet::<String>::new();
    let mut retained_query = String::new();
    let mut retained_categories = Vec::new();
    let mut retained_sort_mode = 0usize;
    let mut summary_lines = vec![
        "Select skills with space, then move with g/p or delete with d. Press s to change sort and f for filters."
            .to_string(),
    ];
    loop {
        context
            .signal()
            .check()
            .map_err(|_| CommandError::Aborted)?;
        let skills = store.list_skills().map_err(execution)?;
        let managed_names = skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<HashSet<_>>();
        let external = context
            .session
            .commands()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|command| {
                let name = command.name.strip_prefix("skill:")?.to_string();
                (!managed_names.contains(name.as_str())).then_some((name, command.description))
            })
            .collect::<Vec<_>>();

        if !context.ui.is_available().unwrap_or(false) {
            notify(
                context,
                render_skills_list(&skills, store.current_project_name().as_deref(), &external),
            )?;
            return Ok(());
        }

        let mut rows = skills
            .iter()
            .map(|skill| {
                let marker = if skill.scope == SkillScope::Global {
                    "G"
                } else {
                    "P"
                };
                let label = skill.display_name.as_deref().unwrap_or(&skill.name);
                let shown_path = display_path(&skill.path);
                let recency = if skill.updated.is_empty() {
                    &skill.created
                } else {
                    &skill.updated
                };
                Row {
                    id: skill.id.clone(),
                    scope: Some(skill.scope),
                    option: UiMultiSelectOption {
                        label: format!("[{marker}] {label} ({shown_path})"),
                        search_text: format!(
                            "{label} {} {} {} {shown_path}",
                            skill.name,
                            skill.description,
                            skill.path.display()
                        ),
                        category: Some(marker.to_string()),
                        detail_lines: vec![
                            skill.description.clone(),
                            skill.id.clone(),
                            shown_path.clone(),
                        ],
                        read_only: false,
                        sort_values: vec![
                            vec![recency.clone(), skill.created.clone()],
                            vec![skill.created.clone(), recency.clone()],
                            vec![label.to_lowercase()],
                        ],
                    },
                }
            })
            .collect::<Vec<_>>();
        rows.extend(external.iter().map(|(name, description)| Row {
            id: format!("external:{name}"),
            scope: None,
            option: UiMultiSelectOption {
                label: format!("[E] {name} (loaded skill command)"),
                search_text: format!("{name} {description} loaded skill command"),
                category: Some("E".to_string()),
                detail_lines: vec![
                    description.clone(),
                    format!("external:{name}"),
                    "loaded skill command".to_string(),
                ],
                read_only: true,
                sort_values: vec![Vec::new(), Vec::new(), vec![name.to_lowercase()]],
            },
        }));
        let initially_selected = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| retained_ids.contains(&row.id).then_some(index))
            .collect();
        let response = match context
            .ui
            .multi_select(UiMultiSelectRequest {
                title: "Pi Hermes Memory — Procedural Skills".to_string(),
                options: rows.iter().map(|row| row.option.clone()).collect(),
                actions: vec![
                    UiMultiSelectAction {
                        id: "move-global".to_string(),
                        key: 'g',
                        label: "global".to_string(),
                        enabled: true,
                        confirmation: None,
                    },
                    UiMultiSelectAction {
                        id: "move-project".to_string(),
                        key: 'p',
                        label: "project".to_string(),
                        enabled: store.current_project_name().is_some(),
                        confirmation: None,
                    },
                    UiMultiSelectAction {
                        id: "delete".to_string(),
                        key: 'd',
                        label: "delete".to_string(),
                        enabled: true,
                        confirmation: Some(
                            "Delete {count} selected skill{plural}? This cannot be undone. Press y to confirm or n to cancel.{read_only_note}"
                                .to_string(),
                        ),
                    },
                ],
                categories: vec![
                    ("G".to_string(), "Global [G]".to_string()),
                    ("P".to_string(), "Project [P]".to_string()),
                    ("E".to_string(), "External [E] (read-only)".to_string()),
                ],
                sort_modes: vec![
                    ("Updated".to_string(), true),
                    ("Created".to_string(), true),
                    ("Name".to_string(), false),
                ],
                initially_selected,
                initial_query: retained_query.clone(),
                initial_active_categories: retained_categories.clone(),
                initial_sort_mode: retained_sort_mode,
                summary_lines: summary_lines.clone(),
            })
            .await
        {
            Ok(response) => response,
            Err(_) => {
                let latest_skills = store.list_skills().map_err(execution)?;
                let latest_names = latest_skills
                    .iter()
                    .map(|skill| skill.name.as_str())
                    .collect::<HashSet<_>>();
                let latest_external = context
                    .session
                    .commands()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|command| {
                        let name = command.name.strip_prefix("skill:")?.to_string();
                        (!latest_names.contains(name.as_str()))
                            .then_some((name, command.description))
                    })
                    .collect::<Vec<_>>();
                notify_level(
                    context,
                    NoticeLevel::Warning,
                    "Interactive skills manager unavailable in this runtime; showing read-only list fallback.",
                )?;
                notify(
                    context,
                    render_skills_list(
                        &latest_skills,
                        store.current_project_name().as_deref(),
                        &latest_external,
                    ),
                )?;
                return Ok(());
            }
        };
        let Some(response) = response else {
            return Ok(());
        };
        retained_query = response.query.clone();
        retained_categories = response.active_categories.clone();
        retained_sort_mode = response.sort_mode;
        let selected_rows = response
            .selected
            .into_iter()
            .filter_map(|index| rows.get(index))
            .collect::<Vec<_>>();
        let mutable = selected_rows
            .iter()
            .filter(|row| row.scope.is_some())
            .copied()
            .collect::<Vec<_>>();
        let external_ids = selected_rows
            .iter()
            .filter(|row| row.scope.is_none())
            .map(|row| row.id.clone())
            .collect::<Vec<_>>();
        retained_ids.clear();

        match response.action_id.as_str() {
            "move-global" | "move-project" => {
                let target = if response.action_id == "move-global" {
                    SkillScope::Global
                } else {
                    SkillScope::Project
                };
                let mut moved = 0usize;
                let mut unchanged = 0usize;
                let mut blocked = Vec::new();
                for row in mutable {
                    if row.scope == Some(target) {
                        unchanged += 1;
                        continue;
                    }
                    match store.move_skill(&row.id, target) {
                        Ok(_) => moved += 1,
                        Err(error) => {
                            retained_ids.insert(row.id.clone());
                            blocked.push((row.id.clone(), error.to_string()));
                        }
                    }
                }
                for id in external_ids {
                    retained_ids.insert(id.clone());
                    blocked.push((id, "external skills are read-only".to_string()));
                }
                summary_lines = vec![format!(
                    "Moved {moved} skill{} to {}.",
                    if moved == 1 { "" } else { "s" },
                    target.as_str()
                )];
                if unchanged > 0 {
                    summary_lines.push(format!("{unchanged} already matched the target scope."));
                }
                append_blocked_summary(&mut summary_lines, &blocked);
            }
            "delete" => {
                let mutable_ids = mutable.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
                let blocked_external_count = external_ids.len();
                if mutable_ids.is_empty() {
                    retained_ids.extend(external_ids);
                    summary_lines = vec![format!(
                        "Blocked {blocked_external_count} external skill{}: read-only (delete unavailable).",
                        if blocked_external_count == 1 { "" } else { "s" }
                    )];
                    continue;
                }
                let mut deleted = 0usize;
                let mut blocked = Vec::new();
                for id in mutable_ids {
                    match store.delete_skill(&id) {
                        Ok(_) => deleted += 1,
                        Err(error) => {
                            retained_ids.insert(id.clone());
                            blocked.push((id, error.to_string()));
                        }
                    }
                }
                for id in external_ids {
                    retained_ids.insert(id.clone());
                    blocked.push((id, "external skills are read-only".to_string()));
                }
                summary_lines = vec![format!(
                    "Deleted {deleted} skill{}.",
                    if deleted == 1 { "" } else { "s" }
                )];
                append_blocked_summary(&mut summary_lines, &blocked);
            }
            _ => {}
        }
    }
}

fn append_blocked_summary(summary: &mut Vec<String>, blocked: &[(String, String)]) {
    if blocked.is_empty() {
        return;
    }
    summary.push(format!(
        "Blocked {} skill{}:",
        blocked.len(),
        if blocked.len() == 1 { "" } else { "s" }
    ));
    summary.extend(
        blocked
            .iter()
            .take(4)
            .map(|(id, error)| format!("- {id}: {error}")),
    );
    if blocked.len() > 4 {
        summary.push(format!("- …and {} more", blocked.len() - 4));
    }
}

fn display_path(path: &std::path::Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(relative) if relative.as_os_str().is_empty() => "~".to_string(),
        Ok(relative) => format!("~/{}", relative.display()),
        Err(_) => path.display().to_string(),
    }
}
