use std::sync::Arc;

use pi_core::{PluginId, ToolCallId};
use pi_plugin::{
    EmptyActivityLookup, FrameStyle, Presentation, PresentationDensity, PresentationIconSet,
    PresentationPreferences, PresentationRegistry, SemanticColor, StyleColor,
    ToolPresentationContext, ToolPresenter, ViewSpan,
};
use ratatui::style::Color;
use ratatui::text::Line;
use serde_json::{Value, json};

use super::*;

#[allow(clippy::too_many_arguments)]
fn render_builtin_tool(
    presenters: &PresentationRegistry,
    name: &str,
    args: &Value,
    render_result: Option<&Value>,
    fallback_output: Option<&str>,
    preview: Option<&Value>,
    is_error: bool,
    expanded: bool,
    preferences: PresentationPreferences,
    theme: &theme::Theme,
) -> super::view::RenderedTranscriptItem {
    let call_id = ToolCallId::new("call-presenter-test");
    let empty = EmptyActivityLookup;
    let duration_ms = render_result
        .and_then(|res| res.get("durationMs"))
        .and_then(Value::as_f64);
    let doc = presenters
        .present_tool(&ToolPresentationContext {
            tool_call_id: &call_id,
            tool_name: name,
            args,
            fallback_detail: None,
            fallback_output,
            render_result,
            preview,
            is_pending: false,
            is_running: false,
            is_error,
            error_message: is_error.then_some("tool failed"),
            duration_ms,
            cwd: "/workspace",
            expanded,
            expand_hint: "ctrl+o",
            width: 80,
            activities: &empty,
            preferences,
        })
        .unwrap_or_else(|| panic!("expected presenter for tool `{name}`"));
    super::presentation::render_presentation(
        &doc,
        &super::presentation::PresentationRenderCtx {
            pad: 1,
            width: 80,
            expand_hint: "ctrl+o",
            code_indent: "  ",
            hyperlinks: false,
            mermaid_mode: pi_settings::MermaidModeSetting::Off,
            show_images: true,
            animation_frame: 0,
            preferences,
            theme,
        },
    )
}

fn join_lines(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn coding_tool_presenters_cover_all_nine_builtin_tools_with_pi_parity() {
    let presenters = pi_coding::builtin_tool_presenters();
    let theme = theme::Theme::builtin_dark();
    let prefs = PresentationPreferences::default();

    for tool in [
        "read",
        "write",
        "edit",
        "hashline_edit",
        "bash",
        "powershell",
        "grep",
        "find",
        "ls",
    ] {
        assert!(
            presenters.has_tool_presenter(tool),
            "missing presenter for `{tool}`"
        );
        assert!(
            !presenters.tool_presenter_uses_activities(tool),
            "coding tool `{tool}` should stay statically cacheable once settled"
        );
    }

    // 1. edit & hashline_edit show diff even when collapsed and honor streaming preview
    let edit_args = json!({ "path": "src/main.rs", "edits": [{ "oldText": "a", "newText": "b" }] });
    let edit_res = json!({
        "content": [{ "type": "text", "text": "Successfully replaced 1 block(s)" }],
        "details": { "diff": "-1 a\n+1 b", "firstChangedLine": 1 }
    });
    let edit_card = render_builtin_tool(
        &presenters,
        "edit",
        &edit_args,
        Some(&edit_res),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let edit_text = join_lines(&edit_card.lines);
    assert!(edit_text.contains("edit src/main.rs"), "{edit_text}");
    assert!(edit_text.contains("-1 a"), "{edit_text}");
    assert!(edit_text.contains("+1 b"), "{edit_text}");
    assert_eq!(
        edit_card.background,
        theme.bg_color(theme::BgToken::ToolSuccessBg)
    );

    let hashline_preview = json!({ "diff": "-4 old\n+4 new" });
    let hashline_card = render_builtin_tool(
        &presenters,
        "hashline_edit",
        &json!({ "path": "src/lib.rs" }),
        None,
        None,
        Some(&hashline_preview),
        false,
        false,
        prefs,
        &theme,
    );
    let hashline_text = join_lines(&hashline_card.lines);
    assert!(
        hashline_text.contains("hashline_edit src/lib.rs"),
        "{hashline_text}"
    );
    assert!(hashline_text.contains("+4 new"), "{hashline_text}");

    // 2. write truncates collapsed code to 10 lines with total count hint
    let content = (1..=14)
        .map(|i| format!("let x_{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let write_card = render_builtin_tool(
        &presenters,
        "write",
        &json!({ "path": "lib.rs", "content": content }),
        None,
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let write_text = join_lines(&write_card.lines);
    assert!(write_text.contains("let x_10 = 10;"), "{write_text}");
    assert!(!write_text.contains("let x_14 = 14;"), "{write_text}");
    assert!(
        write_text.contains("4 more lines, 14 total"),
        "{write_text}"
    );

    // 3. bash & powershell tail-truncate output and display duration
    let bash_out = (1..=8)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let bash_res =
        json!({ "content": [{ "type": "text", "text": bash_out }], "durationMs": 1400.0 });
    let bash_card = render_builtin_tool(
        &presenters,
        "bash",
        &json!({ "command": "cargo test" }),
        Some(&bash_res),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let bash_text = join_lines(&bash_card.lines);
    assert!(bash_text.contains("$ cargo test"), "{bash_text}");
    assert!(bash_text.contains("3 earlier lines"), "{bash_text}");
    assert!(bash_text.contains("line 8"), "{bash_text}");
    assert!(!bash_text.contains("line 1\n"), "{bash_text}");
    assert!(bash_text.contains("Took 1.4s"), "{bash_text}");

    let ps_card = render_builtin_tool(
        &presenters,
        "powershell",
        &json!({ "command": "Get-ChildItem" }),
        Some(&json!({ "content": [{ "type": "text", "text": "Cargo.toml" }] })),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let ps_text = join_lines(&ps_card.lines);
    assert!(ps_text.contains("PS> Get-ChildItem"), "{ps_text}");
    assert!(ps_text.contains("Cargo.toml"), "{ps_text}");

    // 4. read classifies skill compactly when collapsed and reserves 10 image rows when image present
    let skill_card = render_builtin_tool(
        &presenters,
        "read",
        &json!({ "path": "/workspace/.pi/skills/demo-skill/SKILL.md" }),
        Some(&json!({ "content": [{ "type": "text", "text": "# Demo Skill" }] })),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let skill_text = join_lines(&skill_card.lines);
    assert!(skill_text.contains("[skill] demo-skill"), "{skill_text}");
    assert!(skill_text.contains("(ctrl+o to expand)"), "{skill_text}");

    let image_card = render_builtin_tool(
        &presenters,
        "read",
        &json!({ "path": "diagram.png" }),
        Some(&json!({
            "content": [{ "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" }]
        })),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    assert_eq!(image_card.images.len(), 1);
    assert_eq!(image_card.images[0].height, 10);

    // 5. grep, find, ls format headers and truncation warnings
    let grep_card = render_builtin_tool(
        &presenters,
        "grep",
        &json!({ "pattern": "ToolPresenter", "path": "crates", "glob": "*.rs", "limit": 20 }),
        Some(&json!({
            "content": [{ "type": "text", "text": "crates/pi-plugin/src/presentation.rs:1" }],
            "details": { "matchLimitReached": 20 }
        })),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let grep_text = join_lines(&grep_card.lines);
    assert!(
        grep_text.contains("grep /ToolPresenter/ in crates (*.rs) limit 20"),
        "{grep_text}"
    );
    assert!(
        grep_text.contains("[Truncated: 20 matches limit]"),
        "{grep_text}"
    );

    let find_card = render_builtin_tool(
        &presenters,
        "find",
        &json!({ "pattern": "*.rs", "path": "apps", "limit": 10 }),
        Some(&json!({
            "content": [{ "type": "text", "text": "apps/pi-cli/src/main.rs" }],
            "details": { "resultLimitReached": 10 }
        })),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let find_text = join_lines(&find_card.lines);
    assert!(
        find_text.contains("find *.rs in apps (limit 10)"),
        "{find_text}"
    );
    assert!(
        find_text.contains("[Truncated: 10 results limit]"),
        "{find_text}"
    );

    let ls_card = render_builtin_tool(
        &presenters,
        "ls",
        &json!({ "path": "crates", "limit": 5 }),
        Some(&json!({
            "content": [{ "type": "text", "text": "pi-core/\npi-plugin/" }],
            "details": { "entryLimitReached": 5 }
        })),
        None,
        None,
        false,
        false,
        prefs,
        &theme,
    );
    let ls_text = join_lines(&ls_card.lines);
    assert!(ls_text.contains("ls crates (limit 5)"), "{ls_text}");
    assert!(
        ls_text.contains("[Truncated: 5 entries limit]"),
        "{ls_text}"
    );
}

#[test]
fn presentation_density_and_ascii_icon_set_affect_coding_and_subagent_cards() {
    let presenters = pi_coding::builtin_tool_presenters();
    let theme = theme::Theme::builtin_dark();

    // Compact density tightens write preview from 10 -> 5 lines and drops boxed outer padding lines.
    let content = (1..=12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let comfortable = render_builtin_tool(
        &presenters,
        "write",
        &json!({ "path": "notes.txt", "content": content }),
        None,
        None,
        None,
        false,
        false,
        PresentationPreferences {
            density: PresentationDensity::Comfortable,
            icon_set: PresentationIconSet::Unicode,
        },
        &theme,
    );
    let compact = render_builtin_tool(
        &presenters,
        "write",
        &json!({ "path": "notes.txt", "content": content }),
        None,
        None,
        None,
        false,
        false,
        PresentationPreferences {
            density: PresentationDensity::Compact,
            icon_set: PresentationIconSet::Ascii,
        },
        &theme,
    );
    let comfortable_text = join_lines(&comfortable.lines);
    let compact_text = join_lines(&compact.lines);
    assert!(
        comfortable_text.contains("2 more lines, 12 total"),
        "{comfortable_text}"
    );
    assert!(
        compact_text.contains("7 more lines, 12 total"),
        "{compact_text}"
    );
    assert!(
        compact.lines.len() < comfortable.lines.len(),
        "compact card ({}) should be shorter than comfortable card ({})",
        compact.lines.len(),
        comfortable.lines.len()
    );

    // ASCII icon set replaces Unicode box-drawing rails/spinners/glyphs in subagent cards.
    let mut app = demo_app();
    let runtime = pi_runtime::PiRuntime::builder()
        .plugin(pi_plugin_subagents::SubagentsPlugin::default())
        .build()
        .expect("build runtime");
    app.presenters = runtime.presenters();
    app.transcript = vec![TranscriptItem::Tool {
        id: ToolCallId::new("call-sub-ascii"),
        name: "list_agents".to_string(),
        detail: None,
        input: Some("{}".to_string()),
        output: None,
        render_result: Some(json!({
            "content": [],
            "details": {
                "agents": [{
                    "id": "ag-1",
                    "agent": "scout",
                    "state": "idle",
                    "lastReport": { "outcome": "succeeded", "summary": "done", "truncated": false }
                }]
            }
        })),
        state: ToolState::Succeeded,
    }];

    app.ui_settings.presentation_icon_set = pi_settings::PresentationIconSetSetting::Unicode;
    let unicode_screen = render_app(&app, 90, 12);
    assert!(unicode_screen.contains('◈'), "{unicode_screen}");
    assert!(unicode_screen.contains('└'), "{unicode_screen}");

    app.ui_settings.presentation_icon_set = pi_settings::PresentationIconSetSetting::Ascii;
    let ascii_screen = render_app(&app, 90, 12);
    assert!(ascii_screen.contains("* subagents"), "{ascii_screen}");
    assert!(ascii_screen.contains("`- + scout"), "{ascii_screen}");
    assert!(!ascii_screen.contains('◈'), "{ascii_screen}");
    assert!(!ascii_screen.contains('└'), "{ascii_screen}");
}

#[test]
fn settings_cycle_updates_presentation_density_and_icon_set_and_persists_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();

    let mut app = demo_app();
    app.agent_dir = Some(agent_dir.clone());
    app.cwd = cwd.display().to_string();

    assert_eq!(
        app.ui_settings
            .value_label(settings_view::SettingRowKind::PresentationDensity, "high"),
        "comfortable"
    );
    assert_eq!(
        app.ui_settings
            .value_label(settings_view::SettingRowKind::PresentationIconSet, "high"),
        "unicode"
    );

    let density_update = app
        .ui_settings
        .cycle_row(settings_view::SettingRowKind::PresentationDensity)
        .expect("density update");
    app.persist_ui_setting(density_update);
    let icon_update = app
        .ui_settings
        .cycle_row(settings_view::SettingRowKind::PresentationIconSet)
        .expect("icon set update");
    app.persist_ui_setting(icon_update);

    let reloaded = settings_view::UiSettingsState::load(&agent_dir, &cwd, false);
    assert_eq!(
        reloaded.presentation_density,
        pi_settings::PresentationDensitySetting::Compact
    );
    assert_eq!(
        reloaded.presentation_icon_set,
        pi_settings::PresentationIconSetSetting::Ascii
    );
}

#[test]
fn custom_theme_slots_and_next_middleware_customize_builtin_coding_tools() {
    // 1. Theme slot override recolors `tool.path` without touching ReadPresenter.
    let dir = tempfile::tempdir().unwrap();
    let custom_theme = theme::Theme::from_json_str(
        "slot-coding",
        r##"{
            "name": "slot-coding",
            "vars": {
                "text": "#e4e4e7",
                "muted": "#a1a1aa",
                "pathPink": "#ff3366"
            },
            "colors": {
                "accent": "#0000ff",
                "border": "#60a5fa",
                "borderAccent": "#c084fc",
                "borderMuted": "#52525b",
                "success": "#4ade80",
                "error": "#f87171",
                "warning": "#facc15",
                "muted": "muted",
                "dim": "#71717a",
                "text": "text",
                "thinkingText": "#94a3b8",
                "selectedBg": "#1e3a8a",
                "userMessageBg": "#1e3a8a",
                "userMessageText": "text",
                "customMessageBg": "#3b0764",
                "customMessageText": "muted",
                "customMessageLabel": "#c084fc",
                "toolPendingBg": "#27272a",
                "toolSuccessBg": "#14532d",
                "toolErrorBg": "#7f1d1d",
                "toolTitle": "text",
                "toolOutput": "muted",
                "mdHeading": "#facc15",
                "mdLink": "#60a5fa",
                "mdLinkUrl": "muted",
                "mdCode": "#c084fc",
                "mdCodeBlock": "#4ade80",
                "mdCodeBlockBorder": "muted",
                "mdQuote": "muted",
                "mdQuoteBorder": "muted",
                "mdHr": "muted",
                "mdListBullet": "#c084fc",
                "toolDiffAdded": "#4ade80",
                "toolDiffRemoved": "#f87171",
                "toolDiffContext": "muted",
                "syntaxComment": "muted",
                "syntaxKeyword": "#60a5fa",
                "syntaxFunction": "#facc15",
                "syntaxVariable": "#38bdf8",
                "syntaxString": "#fde047",
                "syntaxNumber": "#4ade80",
                "syntaxType": "#c084fc",
                "syntaxOperator": "muted",
                "syntaxPunctuation": "muted",
                "thinkingOff": "#71717a",
                "thinkingMinimal": "#60a5fa",
                "thinkingLow": "#3b82f6",
                "thinkingMedium": "#8b5cf6",
                "thinkingHigh": "#a855f7",
                "thinkingXhigh": "#ec4899",
                "bashMode": "#34d399"
            },
            "slots": {
                "tool.path": "pathPink"
            }
        }"##,
        TerminalAppearance::Dark,
    )
    .expect("load slot theme");
    let base_presenters = pi_coding::builtin_tool_presenters();
    let read_card = render_builtin_tool(
        &base_presenters,
        "read",
        &json!({ "path": "src/main.rs" }),
        None,
        None,
        None,
        false,
        false,
        PresentationPreferences::default(),
        &custom_theme,
    );
    let path_span = read_card
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|span| span.content.as_ref().contains("src/main.rs"))
        .expect("path span");
    assert_eq!(path_span.style.fg, Some(Color::Rgb(0xff, 0x33, 0x66)));

    // 2. Third-party ToolPresenter middleware wraps built-in `bash` via `next()` in a live generation.
    struct BorderedBashWrapper;
    impl ToolPresenter for BorderedBashWrapper {
        fn matches_tool(&self, tool_name: &str) -> bool {
            tool_name == "bash"
        }

        fn present_tool(
            &self,
            _ctx: &ToolPresentationContext<'_>,
            next: &dyn Fn() -> Option<Presentation>,
        ) -> Option<Presentation> {
            let mut doc = next()?;
            doc.frame = FrameStyle::Bordered {
                title: Some("shell".to_string()),
                color: StyleColor::semantic(SemanticColor::Accent),
            };
            doc.header.push(ViewSpan::raw(" [audited]"));
            Some(doc)
        }
    }

    struct AuditThemePlugin;
    #[pi_plugin::plugin]
    impl pi_plugin::Plugin for AuditThemePlugin {
        fn id(&self) -> PluginId {
            PluginId::new("user-audit-theme")
        }

        fn register(&self, context: &mut pi_plugin::RegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_tool_presenter(Arc::new(BorderedBashWrapper));
            Ok(())
        }
    }

    let wrapped_runtime = pi_runtime::PiRuntime::builder()
        .plugin(
            pi_coding::WorkspacePlugin::local(dir.path())
                .read_write()
                .with_bash(true),
        )
        .plugin(AuditThemePlugin)
        .build()
        .expect("build wrapped runtime");
    let wrapped_presenters = wrapped_runtime.presenters();
    let wrapped_card = render_builtin_tool(
        &wrapped_presenters,
        "bash",
        &json!({ "command": "echo hi" }),
        Some(&json!({ "content": [{ "type": "text", "text": "hi" }] })),
        None,
        None,
        false,
        false,
        PresentationPreferences::default(),
        &theme::Theme::builtin_dark(),
    );
    let wrapped_text = join_lines(&wrapped_card.lines);
    assert!(wrapped_text.contains("╭─ shell ─"), "{wrapped_text}");
    assert!(
        wrapped_text.contains("$ echo hi [audited]"),
        "{wrapped_text}"
    );
    assert!(wrapped_text.contains("hi"), "{wrapped_text}");
}

#[test]
fn feature_plugin_presenters_cover_codemode_schedule_memory_and_tool_search() {
    let presenters = pi_coding::builtin_tool_presenters();
    let custom_theme = theme::Theme::from_json_str(
        "feature-slots",
        r##"{
            "name": "feature-slots",
            "vars": {
                "text": "#e4e4e7",
                "muted": "#a1a1aa",
                "codePink": "#ff2288",
                "schedGold": "#ffbb00",
                "memCyan": "#00ddff"
            },
            "colors": {
                "accent": "#60a5fa",
                "border": "#60a5fa",
                "borderAccent": "#c084fc",
                "borderMuted": "#52525b",
                "success": "#4ade80",
                "error": "#f87171",
                "warning": "#facc15",
                "muted": "muted",
                "dim": "#71717a",
                "text": "text",
                "thinkingText": "#94a3b8",
                "selectedBg": "#1e3a8a",
                "userMessageBg": "#1e3a8a",
                "userMessageText": "text",
                "customMessageBg": "#3b0764",
                "customMessageText": "muted",
                "customMessageLabel": "#c084fc",
                "toolPendingBg": "#27272a",
                "toolSuccessBg": "#14532d",
                "toolErrorBg": "#7f1d1d",
                "toolTitle": "text",
                "toolOutput": "muted",
                "mdHeading": "#facc15",
                "mdLink": "#60a5fa",
                "mdLinkUrl": "muted",
                "mdCode": "#c084fc",
                "mdCodeBlock": "#4ade80",
                "mdCodeBlockBorder": "muted",
                "mdQuote": "muted",
                "mdQuoteBorder": "muted",
                "mdHr": "muted",
                "mdListBullet": "#c084fc",
                "toolDiffAdded": "#4ade80",
                "toolDiffRemoved": "#f87171",
                "toolDiffContext": "muted",
                "syntaxComment": "muted",
                "syntaxKeyword": "#60a5fa",
                "syntaxFunction": "#facc15",
                "syntaxVariable": "#38bdf8",
                "syntaxString": "#fde047",
                "syntaxNumber": "#4ade80",
                "syntaxType": "#c084fc",
                "syntaxOperator": "muted",
                "syntaxPunctuation": "muted",
                "thinkingOff": "#71717a",
                "thinkingMinimal": "#60a5fa",
                "thinkingLow": "#3b82f6",
                "thinkingMedium": "#8b5cf6",
                "thinkingHigh": "#a855f7",
                "thinkingXhigh": "#ec4899",
                "bashMode": "#34d399"
            },
            "slots": {
                "codemode.title": "codePink",
                "schedule.action": "schedGold",
                "memory.accent": "memCyan"
            }
        }"##,
        TerminalAppearance::Dark,
    )
    .expect("load feature-slots theme");

    for tool in [
        "codemode",
        "schedule",
        "memory",
        "memory_search",
        "session_search",
        "skill_view",
        "skills_list",
        "skill_manage",
        "tool_search",
    ] {
        assert!(
            presenters.has_tool_presenter(tool),
            "missing feature presenter for `{tool}`"
        );
    }

    let unicode_prefs = PresentationPreferences::default();
    let ascii_compact = PresentationPreferences {
        density: PresentationDensity::Compact,
        icon_set: PresentationIconSet::Ascii,
    };

    // 1. codemode: nested call tree, code preview, ASCII/Compact density, and `codemode.title` slot
    let codemode_args = json!({ "code": "const a = await read({ path: 'a.rs' });\nconst b = await read({ path: 'b.rs' });\nreturn [a, b];" });
    let codemode_res = json!({
        "content": [{ "type": "text", "text": "done" }],
        "details": {
            "calls": [
                { "name": "read", "status": "ok", "durationMs": 12 },
                { "name": "grep", "status": "error", "error": "no matches" }
            ],
            "fullOutputPath": "/tmp/codemode-out.txt"
        }
    });
    let codemode_card = render_builtin_tool(
        &presenters,
        "codemode",
        &codemode_args,
        Some(&codemode_res),
        None,
        None,
        false,
        false,
        unicode_prefs,
        &custom_theme,
    );
    let codemode_text = join_lines(&codemode_card.lines);
    assert!(codemode_text.contains("codemode"), "{codemode_text}");
    assert!(codemode_text.contains("2 calls"), "{codemode_text}");
    assert!(codemode_text.contains("read"), "{codemode_text}");
    assert!(codemode_text.contains("grep"), "{codemode_text}");
    let codemode_title = codemode_card
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|span| span.content.as_ref() == "codemode")
        .expect("codemode title span");
    assert_eq!(codemode_title.style.fg, Some(Color::Rgb(0xff, 0x22, 0x88)));

    let codemode_ascii = render_builtin_tool(
        &presenters,
        "codemode",
        &codemode_args,
        Some(&codemode_res),
        None,
        None,
        false,
        false,
        ascii_compact,
        &custom_theme,
    );
    let codemode_ascii_text = join_lines(&codemode_ascii.lines);
    assert!(codemode_ascii_text.contains(" | "), "{codemode_ascii_text}");
    assert!(!codemode_ascii_text.contains("·"), "{codemode_ascii_text}");

    // 2. schedule: action badge + cron metadata + `schedule.action` theme slot + ASCII mode
    let schedule_args = json!({
        "action": "create",
        "name": "nightly-check",
        "schedule": "0 2 * * *",
        "scope": "project"
    });
    let schedule_res = json!({
        "content": [{ "type": "text", "text": "Created schedule job sched-1" }],
        "details": {
            "job": { "id": "sched-1", "name": "nightly-check", "schedule": "0 2 * * *", "enabled": true }
        }
    });
    let schedule_card = render_builtin_tool(
        &presenters,
        "schedule",
        &schedule_args,
        Some(&schedule_res),
        None,
        None,
        false,
        false,
        unicode_prefs,
        &custom_theme,
    );
    let schedule_text = join_lines(&schedule_card.lines);
    assert!(schedule_text.contains("schedule"), "{schedule_text}");
    assert!(schedule_text.contains("create"), "{schedule_text}");
    assert!(schedule_text.contains("nightly-check"), "{schedule_text}");
    let sched_action = schedule_card
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|span| span.content.as_ref() == "create")
        .expect("schedule action span");
    assert_eq!(sched_action.style.fg, Some(Color::Rgb(0xff, 0xbb, 0x00)));

    let schedule_ascii = render_builtin_tool(
        &presenters,
        "schedule",
        &schedule_args,
        Some(&schedule_res),
        None,
        None,
        false,
        false,
        ascii_compact,
        &custom_theme,
    );
    assert!(join_lines(&schedule_ascii.lines).contains("T "));

    // 3. memory / memory_search / session_search / skill_view / skills_list / skill_manage
    let memory_card = render_builtin_tool(
        &presenters,
        "memory",
        &json!({ "action": "add", "target": "memory", "content": "Prefer cargo check -p" }),
        Some(&json!({
            "content": [{ "type": "text", "text": "{\"success\":true,\"usage\":\"120/2200 chars\",\"pct\":5}" }]
        })),
        None,
        None,
        false,
        false,
        unicode_prefs,
        &custom_theme,
    );
    let memory_text = join_lines(&memory_card.lines);
    assert!(memory_text.contains("memory"), "{memory_text}");
    assert!(memory_text.contains("add"), "{memory_text}");
    let mem_accent = memory_card
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|span| span.content.as_ref() == "add")
        .expect("memory action span");
    assert_eq!(mem_accent.style.fg, Some(Color::Rgb(0x00, 0xdd, 0xff)));

    for (tool, args, out) in [
        (
            "memory_search",
            json!({ "query": "cargo" }),
            "{\"matches\":[{\"target\":\"memory\",\"snippet\":\"Prefer cargo check\"}]}",
        ),
        (
            "session_search",
            json!({ "query": "presentation" }),
            "{\"results\":[{\"session_id\":\"s-1\",\"summary\":\"Built IR\"}]}",
        ),
        (
            "skill_view",
            json!({ "name": "rust-review" }),
            "{\"name\":\"rust-review\",\"content\":\"# Review\"}",
        ),
        (
            "skills_list",
            json!({}),
            "{\"skills\":[{\"name\":\"rust-review\",\"category\":\"dev\"}]}",
        ),
        (
            "skill_manage",
            json!({ "action": "create", "name": "deploy-check" }),
            "{\"success\":true,\"name\":\"deploy-check\"}",
        ),
    ] {
        let card = render_builtin_tool(
            &presenters,
            tool,
            &args,
            Some(&json!({ "content": [{ "type": "text", "text": out }] })),
            None,
            None,
            false,
            false,
            ascii_compact,
            &custom_theme,
        );
        assert!(
            !card.lines.is_empty(),
            "expected non-empty rendered lines for `{tool}`"
        );
    }

    // 4. tool_search: query + loaded tools list + compact limit
    let search_card = render_builtin_tool(
        &presenters,
        "tool_search",
        &json!({ "query": "git diff", "limit": 5 }),
        Some(&json!({
            "content": [{ "type": "text", "text": "Loaded 2 tools" }],
            "details": { "loaded": ["git_diff", "git_status"] }
        })),
        None,
        None,
        false,
        false,
        unicode_prefs,
        &custom_theme,
    );
    let search_text = join_lines(&search_card.lines);
    assert!(search_text.contains("tool_search"), "{search_text}");
    assert!(search_text.contains("\"git diff\""), "{search_text}");
    assert!(search_text.contains("2 tools"), "{search_text}");
    assert!(search_text.contains("git_diff"), "{search_text}");
}

#[test]
fn js_surface_presentation_bridge_projects_base_presentation_and_renders_animated_ir() {
    use pi_plugin::{
        StatusIcon, UiSurfaceFrame, UiSurfaceSnapshot, UiTranscriptRender, ViewLine, ViewStyle,
    };

    // 1. Validate UiSurfaceFrame rejects transcript entries with neither root nor presentation.
    let invalid_frame = UiSurfaceFrame {
        owner: "js-ext".into(),
        revision: 1,
        render_transcript: true,
        transcript: vec![UiTranscriptRender {
            index: 0,
            fingerprint: "fp".into(),
            root: None,
            presentation: None,
        }],
        ..UiSurfaceFrame::default()
    };
    assert!(
        invalid_frame.validate().is_err(),
        "UiTranscriptRender with neither root nor presentation must fail validation"
    );

    // 2. Rust transcript snapshot projects built-in `basePresentation` and user preferences to JS.
    let mut app = demo_app();
    app.presenters = Arc::new(pi_coding::builtin_tool_presenters());
    app.ui_settings.presentation_density = pi_settings::PresentationDensitySetting::Compact;
    app.ui_settings.presentation_icon_set = pi_settings::PresentationIconSetSetting::Ascii;
    app.transcript = vec![TranscriptItem::Tool {
        id: ToolCallId::new("call-read-bridge"),
        name: "read".to_string(),
        detail: Some("src/main.rs".to_string()),
        input: Some(r#"{"path":"src/main.rs"}"#.to_string()),
        output: Some("fn main() {}".to_string()),
        render_result: Some(json!({
            "content": [{ "type": "text", "text": "fn main() {}" }]
        })),
        state: ToolState::Succeeded,
    }];

    let items = super::extensions::transcript_snapshot(&app);
    assert_eq!(items.len(), 1);
    let payload: Value = serde_json::from_str(items[0].payload.get()).expect("parse payload JSON");
    assert_eq!(payload["preferences"]["density"], "compact");
    assert_eq!(payload["preferences"]["iconSet"], "ascii");
    let projected_base: Presentation = serde_json::from_value(payload["basePresentation"].clone())
        .expect("basePresentation deserializes back into Presentation");
    assert!(
        projected_base
            .header
            .spans
            .iter()
            .any(|span| span.text.contains("src/main.rs")),
        "expected ReadPresenter header in basePresentation: {:?}",
        projected_base.header
    );

    // 3. JS returns a Presentation IR frame with a custom theme slot + Spinner; Rust renders and animates it.
    let mut wrapped = projected_base;
    wrapped.frame = FrameStyle::Bordered {
        title: Some("js-audited".to_string()),
        color: StyleColor::slot("js.custom.accent", SemanticColor::Accent),
    };
    wrapped.icon = Some(StatusIcon::spinner(ViewStyle::slot(
        "js.custom.accent",
        SemanticColor::Accent,
    )));
    wrapped.header.push(ViewSpan::styled(
        " [js-ir]",
        ViewStyle::slot("js.custom.accent", SemanticColor::Accent).bold(),
    ));
    wrapped.footer = Some(ViewLine::new(vec![ViewSpan::styled(
        "custom footer",
        ViewStyle::semantic(SemanticColor::Dim),
    )]));

    let frame = UiSurfaceFrame {
        owner: "js-presenter-ext".into(),
        revision: 1,
        render_transcript: true,
        transcript: vec![UiTranscriptRender {
            index: 0,
            fingerprint: items[0].fingerprint.clone(),
            root: None,
            presentation: Some(wrapped),
        }],
        ..UiSurfaceFrame::default()
    };
    frame.validate().expect("Presentation IR frame is valid");

    let custom_theme = theme::Theme::from_json_str(
        "js-slot-theme",
        r##"{
            "name": "js-slot-theme",
            "vars": { "text": "#e4e4e7", "muted": "#a1a1aa", "neon": "#11ee99" },
            "colors": {
                "accent": "#60a5fa",
                "border": "#60a5fa",
                "borderAccent": "#c084fc",
                "borderMuted": "#52525b",
                "success": "#4ade80",
                "error": "#f87171",
                "warning": "#facc15",
                "muted": "muted",
                "dim": "#71717a",
                "text": "text",
                "thinkingText": "#94a3b8",
                "selectedBg": "#1e3a8a",
                "userMessageBg": "#1e3a8a",
                "userMessageText": "text",
                "customMessageBg": "#3b0764",
                "customMessageText": "muted",
                "customMessageLabel": "#c084fc",
                "toolPendingBg": "#27272a",
                "toolSuccessBg": "#14532d",
                "toolErrorBg": "#7f1d1d",
                "toolTitle": "text",
                "toolOutput": "muted",
                "mdHeading": "#facc15",
                "mdLink": "#60a5fa",
                "mdLinkUrl": "muted",
                "mdCode": "#c084fc",
                "mdCodeBlock": "#4ade80",
                "mdCodeBlockBorder": "muted",
                "mdQuote": "muted",
                "mdQuoteBorder": "muted",
                "mdHr": "muted",
                "mdListBullet": "#c084fc",
                "toolDiffAdded": "#4ade80",
                "toolDiffRemoved": "#f87171",
                "toolDiffContext": "muted",
                "syntaxComment": "muted",
                "syntaxKeyword": "#60a5fa",
                "syntaxFunction": "#facc15",
                "syntaxVariable": "#38bdf8",
                "syntaxString": "#fde047",
                "syntaxNumber": "#4ade80",
                "syntaxType": "#c084fc",
                "syntaxOperator": "muted",
                "syntaxPunctuation": "muted",
                "thinkingOff": "#71717a",
                "thinkingMinimal": "#60a5fa",
                "thinkingLow": "#3b82f6",
                "thinkingMedium": "#8b5cf6",
                "thinkingHigh": "#a855f7",
                "thinkingXhigh": "#ec4899",
                "bashMode": "#34d399"
            },
            "slots": {
                "js.custom.accent": "neon"
            }
        }"##,
        TerminalAppearance::Dark,
    )
    .expect("load js-slot-theme");
    app.theme_override = Some(Arc::new(custom_theme));

    let (tx, _rx) = tokio::sync::oneshot::channel();
    let surface_snapshot = UiSurfaceSnapshot {
        columns: 80,
        rows: 24,
        transcript: items,
        presentation_preferences: app.ui_settings.presentation_preferences(),
        ..UiSurfaceSnapshot::default()
    };
    app.extension_surface.refresh(&surface_snapshot);
    app.extension_surface.exchange(frame, tx, &surface_snapshot);
    app.extension_surface.begin_frame();

    assert!(
        app.has_active_animation(),
        "JS Presentation containing StatusIcon::Spinner must enable Rust-side animation ticks"
    );

    app.animation_frame = 0;
    let frame0 = render_app(&app, 90, 20);
    assert!(frame0.contains("js-audited"), "{frame0}");
    assert!(frame0.contains("[js-ir]"), "{frame0}");
    assert!(frame0.contains("custom footer"), "{frame0}");
    // ASCII icon set spinner frame 0 is `-` and frame 1 is `\`.
    assert!(frame0.contains("- read"), "{frame0}");

    app.animation_frame = 1;
    let frame1 = render_app(&app, 90, 20);
    assert!(frame1.contains("\\ read"), "{frame1}");
    assert_ne!(
        frame0, frame1,
        "spinner frame should advance purely in Rust"
    );

    // Verify the JS-emitted `StyleColor::Slot { key: "js.custom.accent" }` resolved to neon RGB.
    let backend = ratatui::backend::TestBackend::new(90, 20);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| view::draw(frame, &app, UiPalette::from_background(None)))
        .expect("draw frame");
    let neon_cells = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .filter(|cell| cell.fg == Color::Rgb(0x11, 0xee, 0x99))
        .count();
    assert!(
        neon_cells > 0,
        "expected custom theme slot `js.custom.accent` (#11ee99) on rendered JS Presentation"
    );
}

#[test]
fn tidy_presenter_wraps_builtin_and_mcp_tools_in_rounded_transparent_frames() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wrapped_runtime = pi_runtime::PiRuntime::builder()
        .plugin(
            pi_coding::WorkspacePlugin::local(dir.path())
                .read_write()
                .with_bash(true),
        )
        .plugin(pi_plugin_tidy::TidyPlugin::new(
            pi_plugin_tidy::TidyConfig::default(),
        ))
        .build()
        .expect("build wrapped runtime");

    let mut app = demo_app();
    app.presenters = wrapped_runtime.presenters();
    app.ui_settings.tidy_enabled = true;
    app.transcript = vec![
        TranscriptItem::Tool {
            id: ToolCallId::new("call-tidy-bash"),
            name: "bash".to_string(),
            detail: Some("echo hello".to_string()),
            input: Some(r#"{"command":"echo hello"}"#.to_string()),
            output: Some("hello".to_string()),
            render_result: Some(json!({
                "content": [{ "type": "text", "text": "hello" }],
                "durationMs": 420.0
            })),
            state: ToolState::Succeeded,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("call-tidy-mcp"),
            name: "mcp_docs_search".to_string(),
            detail: None,
            input: Some(r#"{"query":"tidy"}"#.to_string()),
            output: Some("matched 3 docs".to_string()),
            render_result: None,
            state: ToolState::Succeeded,
        },
    ];
    // Disable tool-group folding here to inspect the individual framed cards.
    app.ui_settings.tidy.group_tools = false;

    let rendered = render_app(&app, 90, 24);
    assert!(rendered.contains("╭─ bash · 420ms"), "{rendered}");
    assert!(rendered.contains("╭─ mcp_docs_search"), "{rendered}");
    assert!(rendered.contains("✓"), "{rendered}");
    assert!(rendered.contains("╰─"), "{rendered}");

    let layout =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    for block in &layout.blocks {
        assert!(
            block.background_spans.is_empty(),
            "tidy rounded frames should have transparent (zero) background fill"
        );
    }
}

#[test]
fn tidy_clean_copy_strips_box_borders_from_screen_selection() {
    let mut app = demo_app();
    app.ui_settings.tidy_enabled = true;
    app.ui_settings.tidy.clean_copy = true;
    let area = Rect::new(0, 0, 24, 3);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    buffer.set_string(0, 0, "╭─ bash ───────────────╮", Style::default());
    buffer.set_string(0, 1, "│ echo clean copy      │", Style::default());
    buffer.set_string(0, 2, "╰──────────────────────╯", Style::default());
    let surface = ScreenTextSurface::capture(&buffer);
    app.screen_selection = Some(ScreenSelection::new(
        Position::new(0, 0),
        Position::new(23, 2),
    ));
    let mut clipboard = RecordingClipboard::default();

    let consumed = handle_copy_shortcut(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER),
        &mut app,
        &surface,
        &mut clipboard,
    );

    assert!(consumed);
    assert_eq!(clipboard.text.as_deref(), Some("echo clean copy"));
}

#[test]
fn tidy_tool_group_folds_consecutive_tools_keeps_edits_and_errors_and_toggles_on_click() {
    let mut app = demo_app();
    app.ui_settings.tidy_enabled = true;
    app.ui_settings.tidy.group_tools = true;
    app.transcript = vec![
        TranscriptItem::Tool {
            id: ToolCallId::new("g-1"),
            name: "read".to_string(),
            detail: Some("a.rs".to_string()),
            input: Some(r#"{"path":"a.rs"}"#.to_string()),
            output: Some("fn a() {}".to_string()),
            render_result: Some(json!({"durationMs": 100.0})),
            state: ToolState::Succeeded,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("g-2"),
            name: "grep".to_string(),
            detail: Some("foo".to_string()),
            input: Some(r#"{"pattern":"foo"}"#.to_string()),
            output: Some("a.rs:1".to_string()),
            render_result: Some(json!({"durationMs": 200.0})),
            state: ToolState::Succeeded,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("g-3"),
            name: "read".to_string(),
            detail: Some("b.rs".to_string()),
            input: Some(r#"{"path":"b.rs"}"#.to_string()),
            output: Some("fn b() {}".to_string()),
            render_result: Some(json!({"durationMs": 300.0})),
            state: ToolState::Succeeded,
        },
        // `edit` is in `always_show_tools` so it stays outside the folded group.
        TranscriptItem::Tool {
            id: ToolCallId::new("g-edit"),
            name: "edit".to_string(),
            detail: Some("a.rs".to_string()),
            input: Some(r#"{"path":"a.rs"}"#.to_string()),
            output: Some("edited".to_string()),
            render_result: None,
            state: ToolState::Succeeded,
        },
        // Failed tools always stay visible outside the fold.
        TranscriptItem::Tool {
            id: ToolCallId::new("g-err"),
            name: "bash".to_string(),
            detail: Some("false".to_string()),
            input: Some(r#"{"command":"false"}"#.to_string()),
            output: Some("exit 1".to_string()),
            render_result: None,
            state: ToolState::Failed("exit status 1".to_string()),
        },
    ];

    let folded_layout =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    // 1 folded group block + 1 edit block + 1 failed bash block = 3 blocks total.
    assert_eq!(folded_layout.blocks.len(), 3);
    assert_eq!(
        folded_layout.blocks[0].tool_group_key.as_deref(),
        Some("g-1")
    );
    let folded_text = join_lines(&folded_layout.blocks[0].lines);
    assert!(folded_text.contains("▸ 3 tools"), "{folded_text}");
    assert!(folded_text.contains("2 read, grep"), "{folded_text}");
    assert!(folded_text.contains("600ms"), "{folded_text}");

    // Expanding the group reveals the collapse header + all 3 tools (+ edit + failed bash = 6 blocks).
    app.toggle_tool_group("g-1");
    let expanded_layout =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(expanded_layout.blocks.len(), 6);
    let header_text = join_lines(&expanded_layout.blocks[0].lines);
    assert!(header_text.contains("▾ 3 tools"), "{header_text}");

    // Clicking again re-folds back to 3 blocks.
    app.toggle_tool_group("g-1");
    let refolded =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(refolded.blocks.len(), 3);
}

#[test]
fn tidy_tool_group_holds_then_smoothly_collapses_and_animates_incremental_tools() {
    use std::time::{Duration, Instant};

    let mut app = demo_app();
    app.ui_settings.tidy_enabled = true;
    app.ui_settings.tidy.group_tools = true;
    let tool = |id: &str, name: &str, out: &str| TranscriptItem::Tool {
        id: ToolCallId::new(id),
        name: name.to_string(),
        detail: Some(id.to_string()),
        input: Some(format!(r#"{{"path":"{id}.rs"}}"#)),
        output: Some(out.to_string()),
        render_result: Some(json!({
            "content": [{ "type": "text", "text": out }],
            "durationMs": 120.0
        })),
        state: ToolState::Succeeded,
    };
    app.transcript = vec![
        tool("s-1", "read", "line 1\nline 2\nline 3\nline 4"),
        tool("s-2", "grep", "match 1\nmatch 2\nmatch 3\nmatch 4"),
    ];

    let t0 = Instant::now();
    app.schedule_tidy_tool_group_fold(&ToolCallId::new("s-2"), t0);
    assert!(app.ui_timer_deadline().is_some());

    // During the 750ms hold window, both completed tools stay fully visible so the user can read them.
    let hold_layout =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(hold_layout.blocks.len(), 2);
    let hold_height = hold_layout.line_count;

    // After the hold expires, every single frame of the smooth ease-out collapse is strictly
    // monotonically non-increasing (zero upward reverse bounce when the header appears).
    let t_collapse_start = t0 + super::state::TOOL_GROUP_HOLD_DURATION;
    assert!(app.expire_ui_timers(t_collapse_start));
    let mut prev_height = hold_height;
    let mut saw_intermediate = false;
    let mut cursor = t_collapse_start;
    while let Some(next_tick) = app.ui_timer_deadline() {
        let frame_layout =
            super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
        assert!(
            frame_layout.line_count <= prev_height,
            "collapse must never bounce upward: prev={prev_height}, cur={}",
            frame_layout.line_count
        );
        if frame_layout.line_count < hold_height && frame_layout.blocks.len() == 2 {
            saw_intermediate = true;
        }
        prev_height = frame_layout.line_count;
        cursor = next_tick;
        assert!(app.expire_ui_timers(cursor));
    }
    assert_eq!(app.ui_timer_deadline(), None);
    let t_done = cursor;
    let folded_layout =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(folded_layout.blocks.len(), 1);
    let folded_height = folded_layout.line_count;
    assert!(folded_height <= prev_height);
    assert!(
        saw_intermediate && folded_height < hold_height,
        "expected intermediate accordion frames during collapse: hold={hold_height}, folded={folded_height}"
    );
    assert!(join_lines(&folded_layout.blocks[0].lines).contains("▸ 2 tools"));

    // When a 3rd tool finishes later, the already-folded 2-tool group stays folded while only tool #3 holds & glides in.
    app.transcript
        .push(tool("s-3", "read", "third 1\nthird 2\nthird 3"));
    let t_third = t_done + Duration::from_secs(1);
    app.schedule_tidy_tool_group_fold(&ToolCallId::new("s-3"), t_third);
    let inc_hold =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(
        inc_hold.blocks.len(),
        2,
        "already-folded prefix (▸ 2 tools) + newly completed s-3"
    );
    assert!(join_lines(&inc_hold.blocks[0].lines).contains("▸ 2 tools"));

    // After tool #3 holds and rolls up, the header cleanly becomes ▸ 3 tools.
    let t_third_collapse = t_third + super::state::TOOL_GROUP_HOLD_DURATION;
    assert!(app.expire_ui_timers(t_third_collapse));
    assert!(app.expire_ui_timers(t_third_collapse + super::state::TOOL_GROUP_COLLAPSE_DURATION));
    let final_folded =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(final_folded.blocks.len(), 1);
    assert!(join_lines(&final_folded.blocks[0].lines).contains("▸ 3 tools"));

    // Animated click expands smoothly and reverses cleanly if clicked mid-flight.
    let t_click = t_third_collapse + Duration::from_secs(1);
    app.toggle_tool_group_animated("s-1", t_click);
    assert!(app.expire_ui_timers(t_click + Duration::from_millis(80)));
    let mid_expand =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(mid_expand.blocks.len(), 2);
    assert!(mid_expand.line_count > final_folded.line_count);

    // Clicking mid-expand smoothly reverses back to folded without jumping.
    let t_reverse = t_click + Duration::from_millis(80);
    app.toggle_tool_group_animated("s-1", t_reverse);
    assert!(app.expire_ui_timers(t_reverse + super::state::TOOL_GROUP_CLICK_COLLAPSE_DURATION));
    let reversed_folded =
        super::layout_cache::cached_transcript_layout(&app, 90, 0, TerminalAppearance::Dark);
    assert_eq!(reversed_folded.blocks.len(), 1);
    assert_eq!(app.ui_timer_deadline(), None);
}
