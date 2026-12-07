use super::*;

#[test]
fn polished_layout_renders_semantic_regions() {
    let mut app = demo_app();
    app.cwd = "/workspace/pi-rs".to_string();
    let expected_cwd = compact_path(&app.cwd);
    let screen = render_app(&app, 100, 32);
    if std::env::var_os("PI_PRINT_TUI_TEST").is_some() {
        println!("{screen}");
    }
    assert!(!screen.contains("› "));
    assert!(screen.contains('•'));
    assert!(screen.contains('─'));
    assert!(screen.contains("gpt-5.6-sol • high"));
    assert!(screen.contains(&format!("{expected_cwd} (main)")));
    assert!(screen.contains("$ cargo test -p pi-runtime"));
    assert!(screen.contains("Follow-up:"));
    assert!(screen.contains("↳ alt+up to edit all queued messages"));
    assert!(screen.contains("↑8.5k"));
    assert!(screen.contains("↓4.0k"));
    assert!(!screen.contains("You"));
    assert!(!screen.contains("Message"));
}

#[test]
fn completed_read_tool_collapses_to_header_only_and_expands_full_output() {
    let item = TranscriptItem::Tool {
        render_result: None,
        id: ToolCallId::new("call-collapsed"),
        name: "read".to_string(),
        detail: Some("notes.txt".to_string()),
        input: Some("{\"path\":\"notes.txt\"}".to_string()),
        output: Some(
            (1..=14)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        state: ToolState::Succeeded,
    };

    let collapsed = transcript_lines(std::slice::from_ref(&item))
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(collapsed.contains("read"));
    assert!(collapsed.contains("notes.txt"));
    assert!(!collapsed.contains("line 1"));

    let expanded = transcript_item_lines(&item, TerminalAppearance::Dark, 0, true, 0)
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(expanded.contains("line 1"));
    assert!(expanded.contains("line 14"));
}

#[test]
fn expanded_tool_output_shows_complete_input_and_output() {
    let item = TranscriptItem::Tool {
        render_result: None,
        id: ToolCallId::new("call-expanded"),
        name: "custom_lookup".to_string(),
        detail: Some("notes.txt".to_string()),
        input: Some("{\"query\":\"complete input\"}".to_string()),
        output: Some(
            (1..=14)
                .map(|line| format!("output line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        state: ToolState::Succeeded,
    };

    let rendered = transcript_item_lines(&item, TerminalAppearance::Dark, 0, true, 0)
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(rendered.contains("query: complete input"));
    assert!(rendered.contains("output line 14"));
}

#[test]
fn ctrl_o_toggles_all_tool_output_and_reports_the_state() {
    let mut app = demo_app();
    let key = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);

    assert!(handle_tool_output_key(key, &mut app));
    assert!(app.tools_expanded);
    assert_eq!(app.status, "Tool output: expanded");

    assert!(handle_tool_output_key(key, &mut app));
    assert!(!app.tools_expanded);
    assert_eq!(app.status, "Tool output: collapsed");
}

#[test]
fn transcript_status_uses_one_dot_with_state_colors() {
    let dark = theme::Theme::builtin_dark();
    let states = [
        (
            ToolState::Pending,
            dark.bg_color(theme::BgToken::ToolPendingBg),
        ),
        (
            ToolState::Running,
            dark.bg_color(theme::BgToken::ToolPendingBg),
        ),
        (
            ToolState::Succeeded,
            dark.bg_color(theme::BgToken::ToolSuccessBg),
        ),
        (
            ToolState::Failed("boom".to_string()),
            dark.bg_color(theme::BgToken::ToolErrorBg),
        ),
    ];
    for (index, (state, expected_bg)) in states.into_iter().enumerate() {
        let card = tool_renderers::render_tool_card(tool_renderers::ToolRenderInput {
            name: &format!("tool-{index}"),
            args: &serde_json::json!({}),
            fallback_output: None,
            render_result: None,
            state: &state,
            expanded: false,
            expand_key_hint: "ctrl+o",
            output_pad: 1,
            max_width: None,
            theme: &dark,
        });
        assert_eq!(card.background, expected_bg);
    }
}

#[test]
fn transcript_items_share_one_line_of_vertical_spacing() {
    let items = vec![
        TranscriptItem::User("user".to_string()),
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "assistant".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
        TranscriptItem::Tool {
            render_result: None,
            id: ToolCallId::new("call-spacing"),
            name: "read".to_string(),
            detail: None,
            input: None,
            output: None,
            state: ToolState::Running,
        },
        TranscriptItem::Shell {
            command: "pwd".to_string(),
            output: String::new(),
            excluded_from_context: false,
            state: ShellState::Running,
        },
    ];

    let lines = transcript_lines(&items);

    // User(3) + spacer(1) + Assistant(1) + spacer(1) + ToolBox(3) + spacer(1) + ShellDynamicBorder(5) = 15
    assert_eq!(lines.len(), 15);
    for spacer in [3, 5, 9] {
        assert!(lines[spacer].spans.is_empty());
    }
    assert!(lines[1].to_string().contains("user"));
    assert!(!lines[1].to_string().contains('›'));
    assert_eq!(lines[4].to_string().trim(), "assistant");
    assert!(!lines[4].to_string().contains("• "));
    assert!(lines[7].to_string().contains("read"));
    assert!(lines[10].to_string().contains("─"));
    assert!(lines[11].to_string().contains("$ pwd"));
}

#[test]
fn assistant_markdown_renders_pi_headings_and_blockquotes() {
    let lines = render_assistant_markdown(
        "# Release notes\n\n### Subsection\n\n> Check the migration.",
        false,
        TerminalAppearance::Dark,
        0,
    );
    let rendered = lines
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(rendered.contains("Release notes"));
    assert!(!rendered.contains("# Release notes"));
    assert!(rendered.contains("### Subsection"));
    assert!(rendered.contains("│ Check the migration."));
}

#[test]
fn assistant_markdown_renders_inline_styles_links_and_tables() {
    let markdown = concat!(
        "Use **bold**, *italic*, and `code`.\n\n",
        "Read [the docs](https://example.com/docs).\n\n",
        "| Feature | Status |\n",
        "| --- | --- |\n",
        "| Markdown | ready |",
    );

    let lines = render_assistant_markdown(markdown, false, TerminalAppearance::Dark, 0);
    let rendered = lines
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(!lines[0].to_string().contains("• "));
    assert!(lines.iter().any(|line| {
        line.spans
            .iter()
            .any(|span| span.content == "bold" && span.style.add_modifier.contains(Modifier::BOLD))
    }));
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| {
            span.content == "italic" && span.style.add_modifier.contains(Modifier::ITALIC)
        })
    }));
    assert!(rendered.contains("the docs"));
    assert!(rendered.contains("Feature"));
    assert!(rendered.contains("Markdown"));
    assert!(!rendered.contains("**"));
    assert!(!rendered.contains("](https://"));
    assert!(!rendered.contains("| ---"));
}

#[test]
fn assistant_markdown_applies_uniform_output_padding() {
    let lines = render_assistant_markdown(
        "first line\ncontinued\n\nnext paragraph",
        false,
        TerminalAppearance::Dark,
        0,
    );

    for expected in ["first line", "continued", "next paragraph"] {
        let line = lines
            .iter()
            .find(|line| line.to_string().contains(expected))
            .expect("rendered body line");
        assert!(
            line.to_string().starts_with(' '),
            "assistant markdown must align with padding_x = 1"
        );
        assert!(
            !line.to_string().contains("• "),
            "assistant markdown must not prepend a Codex bullet dot"
        );
    }
}

#[test]
fn assistant_markdown_shows_fences_and_uses_transparent_code_backgrounds() {
    let markdown = concat!(
        "Use the `.vue` extension.\n\n",
        "```rust\n",
        "fn main() { println!(\"hello\"); }\n",
        "```",
    );

    let lines = render_assistant_markdown(markdown, false, TerminalAppearance::Dark, 0);
    let rendered = lines
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(rendered.contains("```rust"));
    assert!(rendered.contains("```"));
    let inline_code = lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content == ".vue")
        .expect("inline code span");
    assert!(inline_code.style.fg.is_some());
    assert_eq!(inline_code.style.bg, None);
    let code_line = lines
        .iter()
        .find(|line| line.to_string().contains("fn main"))
        .expect("fenced code line");
    assert_eq!(code_line.style.bg, None);
    let prose_line = lines
        .iter()
        .find(|line| line.to_string().contains("Use the"))
        .expect("prose line");
    assert_eq!(prose_line.style.bg, None);
}

#[test]
fn assistant_markdown_code_is_readable_on_a_light_background() {
    let lines = render_assistant_markdown(
        "```rust\nfn main() {}\n```",
        false,
        TerminalAppearance::Light,
        0,
    );
    let keyword = lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content.trim() == "fn")
        .expect("highlighted Rust keyword");
    let contrast = contrast_ratio(
        keyword.style.fg.expect("keyword foreground"),
        (255, 255, 255),
    );

    assert!(
        contrast >= 4.5,
        "Rust keyword contrast against white terminal background was only {contrast:.2}:1"
    );
}

#[test]
fn assistant_markdown_code_remains_readable_on_a_dark_background() {
    let lines = render_assistant_markdown(
        "```rust\nfn main() {}\n```",
        false,
        TerminalAppearance::Dark,
        0,
    );
    let keyword = lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content.trim() == "fn")
        .expect("highlighted Rust keyword");
    let contrast = contrast_ratio(keyword.style.fg.expect("keyword foreground"), (24, 24, 30));

    assert!(
        contrast >= 4.5,
        "Rust keyword contrast against the dark terminal background was only {contrast:.2}:1"
    );
}

#[test]
fn streaming_markdown_tolerates_an_unclosed_inline_marker() {
    let lines = render_assistant_markdown("Writing **partial", true, TerminalAppearance::Dark, 0);
    let rendered = lines.iter().map(Line::to_string).collect::<String>();

    assert!(rendered.contains("Writing"));
    assert!(rendered.contains("partial"));
    assert!(!rendered.contains("• "));
    assert!(!rendered.contains('▌'));
}

#[test]
fn streaming_empty_assistant_uses_pi_braille_working_indicator() {
    let frames = (0..4)
        .map(|frame| {
            render_assistant_markdown("", true, TerminalAppearance::Dark, frame)[0].to_string()
        })
        .collect::<Vec<_>>();

    assert_eq!(
        frames,
        [" ⠋ Working", " ⠙ Working", " ⠹ Working", " ⠸ Working"]
    );
}

#[test]
fn working_status_renders_pi_braille_spinner_and_working_label() {
    let theme = theme::Theme::builtin_light();
    let first = working_status_line(&theme, 0, 1);
    let next = working_status_line(&theme, 1, 1);

    assert_eq!(first.to_string(), " ⠋ Working");
    assert_eq!(next.to_string(), " ⠙ Working");
    assert_eq!(format_elapsed_compact(0), "0s");
    assert_eq!(format_elapsed_compact(59), "59s");
    assert_eq!(format_elapsed_compact(3601), "1h 00m 01s");
    assert_eq!(
        first.spans[1].style.fg,
        theme.fg_color(theme::FgToken::Accent)
    );
    assert_eq!(
        first.spans[2].style.fg,
        theme.fg_color(theme::FgToken::Muted)
    );
}

#[test]
fn working_animation_reuses_the_finalized_markdown_layout() {
    let mut app = demo_app();
    app.awaiting_assistant = true;
    app.working_started_at = Some(Instant::now());
    let first = cached_transcript_layout(&app, 100, 2, TerminalAppearance::Dark);

    app.advance_animation();
    let next = cached_transcript_layout(&app, 100, 2, TerminalAppearance::Dark);

    assert!(Arc::ptr_eq(&first, &next));
}

#[test]
fn local_working_status_renders_in_composer_border_without_transcript_duplication() {
    let mut app = demo_app();
    app.transcript.clear();
    app.status = "Working...".to_string();
    app.working_started_at = Instant::now().checked_sub(Duration::from_secs(5));
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    let areas = ui_areas(Rect::new(0, 0, 80, 12), &app);

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    assert!(
        find_buffer_row(
            terminal.backend().buffer(),
            80,
            areas.transcript.bottom(),
            "Working"
        )
        .is_none(),
        "working indicator must not duplicate inside transcript when embedded in composer border"
    );
    let screen = render_app(&app, 80, 12);
    assert!(screen.contains("── ⠋ Working ─"), "{screen}");
}

#[test]
fn tool_execution_keeps_the_agent_working_indicator_active() {
    let mut app = demo_app();
    app.transcript.clear();
    app.apply_agent_event(AgentEvent::AgentStart);
    app.apply_agent_event(AgentEvent::ToolExecutionStart {
        tool_call_id: ToolCallId::new("call-web-search"),
        tool_name: "web_search".to_string(),
        args: raw_json(serde_json::json!({ "query": "Beijing weather tomorrow" })),
    });

    assert!(
        app.has_active_animation(),
        "the working indicator should keep animating while a tool is running"
    );
    let screen = render_app(&app, 100, 12);
    assert!(
        screen.contains("web_search"),
        "tool status should remain visible:\n{screen}"
    );
    assert!(
        screen.contains("Working"),
        "agent status should remain visible:\n{screen}"
    );
}

#[test]
fn provider_stream_replaces_the_local_working_placeholder_without_duplication() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: String::new(),
        segments: Vec::new(),
        streaming: true,
        error: None,
    }];
    app.streaming_assistant = Some(0);
    app.awaiting_assistant = true;
    app.status = "Working...".to_string();
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    let working_rows = (0..12)
        .filter(|&y| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
                .contains("Working")
        })
        .count();
    assert_eq!(working_rows, 1);
}

#[test]
fn legacy_skill_message_without_display_metadata_is_not_rewritten_by_the_tui() {
    let expanded = concat!(
        "<skill name=\"ask-matt\" location=\"/skills/ask-matt/SKILL.md\">\n",
        "References are relative to /skills/ask-matt.\n\n",
        "# Ask Matt\n\nChoose a workflow.\n",
        "</skill>\n\nhi"
    );
    let message = Message::User(pi_core::UserMessage::text(expanded, 0));
    let mut live = demo_app();
    live.transcript.clear();

    live.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::MessageStart {
            message: message.clone(),
        },
    )));
    assert_eq!(
        live.transcript,
        vec![TranscriptItem::User(expanded.to_string())]
    );

    let mut restored = Vec::new();
    push_history_message(&mut restored, &agent_message(message));
    assert_eq!(restored, vec![TranscriptItem::User(expanded.to_string())]);
}

#[test]
fn extension_notice_is_visible_in_the_transcript() {
    let mut app = demo_app();
    app.transcript.clear();

    app.apply_session_event(AgentSessionEvent::PluginNotice {
        message: "/todos requires interactive mode".to_string(),
        level: pi_session::NoticeLevel::Error,
    });

    assert_eq!(
        app.transcript,
        vec![TranscriptItem::Notice(
            "/todos requires interactive mode".to_string()
        )]
    );
    assert_eq!(app.status, "/todos requires interactive mode");
}

#[test]
fn transformed_user_message_displays_the_original_command_after_resume() {
    let message = pi_session::AgentMessage::with_display_text(
        Message::User(pi_core::UserMessage::text(
            "Run the private review prompt for accessibility",
            0,
        )),
        "/review accessibility",
    )
    .unwrap();
    let mut transcript = Vec::new();

    push_history_message(&mut transcript, &message);

    assert_eq!(
        transcript,
        vec![TranscriptItem::User("/review accessibility".to_string())]
    );
}

#[test]
fn provider_error_message_is_rendered_in_the_transcript() {
    let mut app = demo_app();
    app.transcript.clear();
    let failure = pi_core::AssistantMessage {
        duration_ms: None,
        thinking_level: None,
        provider_thinking_level: None,
        content: Vec::new(),
        api: "openai-completions".to_string(),
        provider: ProviderId::new("openai-compatible"),
        model: ModelId::new("gpt-5.6-sol"),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pi_core::Usage::default(),
        stop_reason: pi_core::StopReason::Error,
        error_message: Some("provider rejected request: invalid API key".to_string()),
        deferred: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp_ms: 0,
    };
    let persisted_failure = failure.clone();

    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::MessageStart {
            message: Message::assistant(failure.clone()),
        },
    )));
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(AgentEvent::MessageEnd {
        message: Message::assistant(failure),
    })));

    let screen = render_app(&app, 100, 12);
    assert!(
        screen.contains("Error: provider rejected request: invalid API key"),
        "provider error details should remain visible in the transcript:\n{screen}"
    );

    let mut restored = Vec::new();
    push_history_message(
        &mut restored,
        &agent_message(Message::assistant(persisted_failure)),
    );
    let restored = transcript_lines(&restored)
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        restored.contains("Error: provider rejected request: invalid API key"),
        "provider errors should remain visible after restoring the session: {restored}"
    );
}

#[test]
fn composer_surface_tracks_light_and_dark_terminal_backgrounds() {
    let light = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));
    assert_eq!(light.composer_background, Some(Color::Rgb(245, 245, 245)));
    assert_eq!(light.terminal_appearance, TerminalAppearance::Light);

    let dark = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    assert_eq!(dark.composer_background, Some(Color::Rgb(30, 30, 30)));
    assert_eq!(dark.terminal_appearance, TerminalAppearance::Dark);

    let unknown = UiPalette::from_background(None);
    assert_eq!(unknown.composer_background, None);
    assert_eq!(unknown.terminal_appearance, TerminalAppearance::Dark);
}

#[test]
fn resumed_transcript_cannot_emit_terminal_control_sequences() {
    let mut app = demo_app();
    for item in [
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "before\x1b[?1049lafter".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
        TranscriptItem::Shell {
            command: "printf escape".to_string(),
            output: "before\x1b[?1049lafter".to_string(),
            excluded_from_context: false,
            state: ShellState::Finished {
                exit_code: Some(0),
                cancelled: false,
                timed_out: false,
                truncated: false,
            },
        },
    ] {
        app.transcript = vec![item];
        let mut output = Vec::new();
        {
            let backend = CrosstermBackend::new(&mut output);
            let mut terminal = Terminal::with_options(
                backend,
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, 100, 32)),
                },
            )
            .unwrap();
            let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
            terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
        }

        assert!(!contains_bytes(&output, b"\x1b[?1049l"));
    }
}

#[test]
fn transcript_uses_a_blank_bottom_row_instead_of_a_separator_line() {
    let backend = TestBackend::new(40, 4);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "answer".to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    }];
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    for x in 0..40 {
        assert_eq!(buffer[(x, 3)].symbol(), " ");
        assert_eq!(buffer[(x, 3)].bg, Color::Reset);
    }
}

#[test]
fn user_and_assistant_leave_one_blank_row_before_the_composer() {
    let backend = TestBackend::new(40, 6);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = demo_app();
    app.transcript = vec![
        TranscriptItem::User("question".to_string()),
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "answer".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
    ];
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));

    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    let user_y = find_buffer_row(buffer, 40, 6, "question").unwrap();
    let assistant_y = find_buffer_row(buffer, 40, 6, "answer").unwrap();
    let transcript_bottom = 6u16;
    assert_eq!(assistant_y.saturating_sub(user_y), 3);
    assert_eq!(transcript_bottom.saturating_sub(assistant_y), 2);
    for x in 0..40 {
        assert_eq!(buffer[(x, transcript_bottom - 1)].symbol(), " ");
    }
}

#[test]
fn transcript_surfaces_keep_one_external_blank_row_between_items_and_composer() {
    let backend = TestBackend::new(40, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = demo_app();
    app.transcript = vec![
        TranscriptItem::User("first request".to_string()),
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "first answer".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
        TranscriptItem::User("second request".to_string()),
    ];
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));

    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    let first_user_y = find_buffer_row(buffer, 40, 10, "first request").unwrap();
    let assistant_y = find_buffer_row(buffer, 40, 10, "first answer").unwrap();
    let second_user_y = find_buffer_row(buffer, 40, 10, "second request").unwrap();
    assert_eq!(assistant_y.saturating_sub(first_user_y), 3);
    assert_eq!(second_user_y.saturating_sub(assistant_y), 3);
    for y in [first_user_y + 2, assistant_y + 1, 9] {
        assert_eq!(buffer[(20, y)].symbol(), " ");
        assert_eq!(buffer[(20, y)].bg, Color::Reset);
    }
}

#[test]
fn dark_mode_styles_submitted_and_active_composers_without_a_separator() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::User("dark request".to_string())];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let active_theme = app.active_theme(palette.terminal_appearance);
    let expected_user_bg = active_theme
        .bg_color(theme::BgToken::UserMessageBg)
        .unwrap();

    let buffer = terminal.backend().buffer();
    let areas = ui_areas(Rect::new(0, 0, 80, 12), &app);
    let user_y = find_buffer_row(buffer, 80, 12, "dark request").unwrap();
    let composer_y = areas.composer.y.saturating_add(1);
    for y in user_y.saturating_sub(1)..=user_y.saturating_add(1) {
        assert_eq!(buffer[(0, y)].bg, expected_user_bg);
        assert_eq!(buffer[(79, y)].bg, expected_user_bg);
    }
    assert_eq!(buffer[(0, composer_y.saturating_sub(1))].symbol(), "─");
    assert_eq!(buffer[(79, composer_y.saturating_add(1))].symbol(), "─");
    let transcript_bottom_y = composer_y.saturating_sub(2);
    assert_eq!(buffer[(40, transcript_bottom_y)].symbol(), " ");
    assert_eq!(buffer[(40, transcript_bottom_y)].bg, Color::Reset);
}

#[test]
fn assistant_code_block_uses_transparent_background_with_fences() {
    let backend = TestBackend::new(40, 6);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "```rust\nfn main() {}\n```".to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    }];
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    assert!(find_buffer_row(buffer, 40, 6, "```rust").is_some());
    let code_y = find_buffer_row(buffer, 40, 6, "fn main").expect("rendered Rust code");
    for x in 0..40 {
        assert_eq!(buffer[(x, code_y)].bg, Color::Reset);
    }
}

#[test]
fn submitted_prompt_keeps_a_full_width_composer_surface_in_place() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::User("submitted prompt".to_string())];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let active_theme = app.active_theme(palette.terminal_appearance);
    let expected_user_bg = active_theme
        .bg_color(theme::BgToken::UserMessageBg)
        .unwrap();

    let buffer = terminal.backend().buffer();
    let areas = ui_areas(Rect::new(0, 0, 80, 12), &app);
    let user_y = find_buffer_row(buffer, 80, 12, "submitted prompt").unwrap();
    let composer_y = areas.composer.y.saturating_add(1);
    // In fullscreen mode, the composer dock is pinned to the bottom of the viewport.
    assert!(composer_y > user_y);
    for y in user_y.saturating_sub(1)..=user_y.saturating_add(1) {
        assert_eq!(buffer[(0, y)].bg, expected_user_bg);
        assert_eq!(buffer[(79, y)].bg, expected_user_bg);
    }
}

#[test]
fn user_and_assistant_transcript_messages_align_at_output_padding() {
    let mut app = demo_app();
    app.transcript = vec![
        TranscriptItem::User("aligned **request**".to_string()),
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "response".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
    ];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    let buffer = terminal.backend().buffer();
    let (user_x, _) = find_buffer_position(buffer, 80, 12, "aligned request").unwrap();
    let (assistant_x, _) = find_buffer_position(buffer, 80, 12, "response").unwrap();
    assert_eq!(user_x, 1);
    assert_eq!(assistant_x, 1);
}

#[test]
fn assistant_interleaved_thinking_and_stop_reasons_match_legacy_pi() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: "step 1\nstep 2".to_string(),
        text: "final answer".to_string(),
        segments: vec![
            AssistantSegment::Thinking("inspect **alpha**".to_string()),
            AssistantSegment::Text("intermediate note".to_string()),
            AssistantSegment::Thinking("check `beta`".to_string()),
            AssistantSegment::Text("final answer".to_string()),
        ],
        streaming: false,
        error: Some("Response was truncated before completion.".to_string()),
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let expanded = render_app(&app, 80, 16);
    let p1 = expanded.find("inspect alpha").expect("first thinking");
    let p2 = expanded.find("intermediate note").expect("first text");
    let p3 = expanded.find("check beta").expect("second thinking");
    let p4 = expanded.find("final answer").expect("second text");
    let p5 = expanded
        .find("Response was truncated before completion.")
        .expect("stop reason error");
    assert!(p1 < p2 && p2 < p3 && p3 < p4 && p4 < p5);

    app.hide_thinking_block = true;
    app.ui_settings.hidden_thinking_label = "Custom thinking...".to_string();
    let custom_hidden = render_app(&app, 80, 16);
    assert!(custom_hidden.contains("Custom thinking..."));
    assert!(!custom_hidden.contains("inspect alpha"));

    app.ui_settings.hidden_thinking_label = String::new();
    let omitted_hidden = render_app(&app, 80, 16);
    assert!(!omitted_hidden.contains("Thinking..."));
    assert!(!omitted_hidden.contains("Custom thinking..."));
    assert!(omitted_hidden.contains("final answer"));

    let aborted = pi_core::AssistantMessage {
        duration_ms: None,
        thinking_level: None,
        content: Vec::new(),
        api: "scripted".into(),
        provider: ProviderId::new("scripted"),
        model: ModelId::new("test"),
        provider_thinking_level: None,
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pi_core::Usage::default(),
        stop_reason: StopReason::Aborted,
        error_message: None,
        deferred: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp_ms: 1,
    };
    assert_eq!(
        assistant_error(&aborted).as_deref(),
        Some("Operation aborted")
    );

    let mut aborted_with_tool = aborted.clone();
    aborted_with_tool
        .content
        .push(ContentBlock::ToolCall(pi_core::ToolCall {
            id: ToolCallId::new("call-1"),
            namespace: None,
            name: "read".to_string(),
            arguments: raw_json(serde_json::json!({})),
            thought_signature: None,
        }));
    assert_eq!(assistant_error(&aborted_with_tool), None);

    let mut truncated = aborted;
    truncated.stop_reason = StopReason::Length;
    assert_eq!(
        assistant_error(&truncated).as_deref(),
        Some("Response was truncated before completion.")
    );
}

#[test]
fn colorfgbg_uses_the_last_ansi_slot_as_background() {
    assert_eq!(
        colorfgbg_background("0;15"),
        Some(RgbColor::new(255, 255, 255))
    );
    assert_eq!(colorfgbg_background("15;0"), Some(RgbColor::new(0, 0, 0)));
    assert_eq!(colorfgbg_background("0;256"), None);
    assert_eq!(colorfgbg_background("invalid"), None);
}

#[test]
fn empty_state_uses_borderless_pi_logo_and_resource_sections() {
    let mut app = demo_app();
    app.transcript.clear();
    app.show_startup_header = true;
    app.registered_plugins = RegisteredPluginInventory {
        context_files: vec![pi_session::StartupResourceEntry {
            scope: "project".to_string(),
            source: None,
            name: "AGENTS.md".to_string(),
            path: "/repo/AGENTS.md".to_string(),
        }],
        skills: vec![pi_session::StartupResourceEntry {
            scope: "project".to_string(),
            source: None,
            name: "review-skill".to_string(),
            path: "/repo/.pi/skills/review/SKILL.md".to_string(),
        }],
        prompts: vec![pi_session::StartupResourceEntry {
            scope: "user".to_string(),
            source: None,
            name: "/release".to_string(),
            path: "/home/user/.pi/prompts/release.md".to_string(),
        }],
        js_extensions: vec!["clipboard.ts".to_string(), "session-tools.ts".to_string()],
        rust_plugins: vec!["frontend-check".to_string(), "release-audit".to_string()],
        diagnostics: Vec::new(),
    };
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let screen = render_app(&app, 80, 32);
    if std::env::var_os("PI_PRINT_TUI_TEST").is_some() {
        println!("{screen}");
    }

    assert!(screen.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
    assert!(!screen.contains('╭'), "startup header must be borderless");
    assert!(screen.contains("escape interrupt"));
    assert!(screen.contains("Press ctrl+o to show full startup help and loaded resources."));
    assert!(screen.contains("[Context]"));
    assert!(screen.contains("AGENTS.md"));
    assert!(screen.contains("[Skills]"));
    assert!(screen.contains("review-skill"));
    assert!(screen.contains("[Prompts]"));
    assert!(screen.contains("/release"));
    assert!(screen.contains("[Extensions]"));
    assert!(screen.contains("clipboard.ts, session-tools.ts"));
    assert!(screen.contains("[Rust plugins]"));
    assert!(screen.contains("frontend-check, release-audit"));

    // Ctrl+O expands the keybinding cheat sheet and scope-grouped resource paths.
    app.tools_expanded = true;
    let expanded = render_app(&app, 80, 50);
    assert!(expanded.contains("to cycle thinking level"));
    assert!(expanded.contains("project"));
    assert!(expanded.contains("/repo/.pi/skills/review/SKILL.md"));

    // quietStartup: true hides header and resource sections.
    app.ui_settings.quiet_startup = pi_settings::QuietStartupSetting::All;
    let quiet = render_app(&app, 80, 32);
    assert!(!quiet.contains("[Skills]"));
    assert!(!quiet.contains("escape interrupt"));
}

#[test]
fn startup_skill_warning_shows_active_and_skipped_paths() {
    let mut app = demo_app();
    app.transcript.clear();
    app.show_startup_header = true;
    app.registered_plugins = RegisteredPluginInventory {
        diagnostics: vec![
            pi_session::StartupResourceDiagnostic {
                category: "Skill warnings".to_string(),
                message: "\"shared\" collision:".to_string(),
                winner: Some("/a/shared/SKILL.md".to_string()),
                loser: Some("/b/shared/SKILL.md".to_string()),
            },
            pi_session::StartupResourceDiagnostic {
                category: "Skill warnings".to_string(),
                message: "description is required".to_string(),
                winner: None,
                loser: Some("/c/broken/SKILL.md".to_string()),
            },
            pi_session::StartupResourceDiagnostic {
                category: "Prompt conflicts".to_string(),
                message: "name \"dup\" collision; winner: /p/dup.md".to_string(),
                winner: Some("/p/dup.md".to_string()),
                loser: Some("/u/dup.md".to_string()),
            },
        ],
        ..RegisteredPluginInventory::default()
    };
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let screen = render_app(&app, 120, 40);
    assert_eq!(screen.matches("[Skill warnings]").count(), 1, "{screen}");
    assert!(!screen.contains("[Skill conflicts]"), "{screen}");
    let active_pos = screen
        .find("✓ /a/shared/SKILL.md")
        .expect("expected active skill path");
    let skipped_pos = screen
        .find("✗ /b/shared/SKILL.md (skipped)")
        .expect("expected skipped skill path");
    assert!(active_pos < skipped_pos, "{screen}");
    assert!(
        screen.contains("description is required (/c/broken/SKILL.md)"),
        "{screen}"
    );
    assert!(screen.contains("[Prompt conflicts]"), "{screen}");
    assert!(screen.contains("✗ /u/dup.md"), "{screen}");
    assert!(!screen.contains("/u/dup.md (skipped)"), "{screen}");
}

#[test]
fn registered_plugin_inventory_uses_resolved_js_identities_and_configured_native_plugins() {
    let runtime_inventory = SessionRuntimeInventory::new(
        [
            "npm:@counterposition/pi-web-search".to_string(),
            "npm:@narumitw/pi-lsp@0.49.5".to_string(),
            "clipboard.ts".to_string(),
        ],
        [pi_core::PluginId::new("frontend-check")],
    );
    let inventory = RegisteredPluginInventory::from_runtime(&runtime_inventory);

    assert_eq!(
        inventory.js_extensions,
        [
            "npm:@counterposition/pi-web-search",
            "npm:@narumitw/pi-lsp@0.49.5",
            "clipboard.ts",
        ]
    );
    assert_eq!(inventory.rust_plugins, ["frontend-check"]);
}

#[test]
fn startup_card_wraps_registration_lists_without_clipping_entries() {
    let mut app = demo_app();
    app.transcript.clear();
    app.show_startup_header = true;
    app.input.clear();
    app.queue = QueueSnapshot::default();
    app.registered_plugins = RegisteredPluginInventory {
        js_extensions: vec![
            "clipboard.ts".to_string(),
            "session-tools".to_string(),
            "review-workflow.ts".to_string(),
        ],
        rust_plugins: vec![
            "frontend-check".to_string(),
            "repository-policy".to_string(),
            "release-audit".to_string(),
            "last-native-plugin".to_string(),
        ],
        ..RegisteredPluginInventory::default()
    };

    let screen = render_app(&app, 60, 28);

    for registration in app
        .registered_plugins
        .js_extensions
        .iter()
        .chain(&app.registered_plugins.rust_plugins)
    {
        assert!(
            screen.contains(registration),
            "missing {registration}\n{screen}"
        );
    }
    assert!(screen.contains("[Extensions]"));
    assert!(screen.contains("[Rust plugins]"));
}

#[test]
fn startup_header_remains_visible_after_the_first_exchange() {
    let mut app = demo_app();
    app.show_startup_header = true;
    app.transcript = vec![
        TranscriptItem::User("hi".to_string()),
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "Hi! How can I help?".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
    ];
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let screen = render_app(&app, 80, 30);

    assert!(screen.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
    assert!(screen.contains("escape interrupt"));
    assert!(screen.contains("hi"));
    assert!(screen.contains("Hi! How can I help?"));
}

#[test]
fn fullscreen_pins_dock_to_bottom_while_regular_mode_follows_short_transcript() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Short answer".to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let root = Rect::new(0, 0, 80, 30);

    // Fullscreen mode pins the footer/composer dock to the bottom edge.
    app.fullscreen = true;
    let fs_areas = ui_areas(root, &app);
    assert_eq!(fs_areas.composer.y, fs_areas.transcript.bottom());
    assert_eq!(fs_areas.footer.bottom(), root.bottom());

    // Regular mode flows top-down directly below the short transcript.
    app.fullscreen = false;
    let regular_areas = ui_areas(root, &app);
    assert_eq!(regular_areas.composer.y, regular_areas.transcript.bottom());
    assert!(regular_areas.footer.bottom() < root.bottom());

    // Transcript exit serialization emits ANSI SGR content for scrollback reprint.
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    let serialized = serialize_transcript_for_exit(&app, 80, palette);
    assert!(serialized.contains("Short answer"));
    assert!(serialized.contains("\x1b["));
}

#[test]
fn scroll_redraw_stays_within_the_30_fps_frame_budget() {
    let mut app = demo_app();
    app.show_startup_header = true;
    app.input.clear();
    app.queue = QueueSnapshot::default();
    app.transcript = (0..240)
        .map(|index| TranscriptItem::Assistant {
            thinking: String::new(),
            text: format!(
                "## Response {index}\n\n- first item with `inline code`\n- second item\n\n```rust\nfn response_{index}() {{}}\n```"
            ),
            segments: Vec::new(),
            streaming: false,
            error: None,
        })
        .collect();
    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    std::hint::black_box(ScreenTextSurface::capture(completed.buffer));

    let started = std::time::Instant::now();
    for frame_index in 0..30 {
        if frame_index > 0 {
            app.scroll_transcript_up(MOUSE_SCROLL_LINES_PER_TICK);
        }
        let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
        std::hint::black_box(ScreenTextSurface::capture(completed.buffer));
    }
    let average_frame = started.elapsed() / 30;

    assert!(
        average_frame < Duration::from_millis(33),
        "scroll redraw averaged {average_frame:?}, exceeding the 30 fps budget"
    );
}

#[test]
fn narrow_layout_stays_renderable() {
    let mut app = demo_app();
    app.input.set_text("/");
    let screen = render_app(&app, 38, 12);
    assert!(screen.contains("/new"));
    assert!(!screen.contains("↑↓ select"));
}

#[test]
fn completion_panel_sits_directly_below_the_composer() {
    let mut app = demo_app();
    app.input.set_text("/skill:");

    let areas = ui_areas(Rect::new(0, 0, 80, 20), &app);

    assert!(!areas.context.is_empty());
    assert_eq!(areas.context.y, areas.composer.bottom());
    assert_eq!(areas.footer.y, areas.context.bottom());
}

#[test]
fn completion_panel_leaves_blank_spacer_row_above_footer_and_two_space_description_gap() {
    let mut app = demo_app();
    app.queue = QueueSnapshot::default();
    // Idle: no extra gap between composer and footer.
    let idle = ui_areas(Rect::new(0, 0, 100, 24), &app);
    assert!(idle.context.is_empty());
    assert_eq!(idle.footer.y, idle.composer.bottom());

    // Single matching command: 1 suggestion row + 1 blank spacer row right above the footer.
    app.input.set_text("/new");
    let areas = ui_areas(Rect::new(0, 0, 100, 24), &app);
    assert_eq!(areas.context.height, 2);
    assert_eq!(areas.footer.y, areas.context.bottom());

    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        (0..100)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
    };
    let first_row = row_text(areas.context.y);
    let spacer_row = row_text(areas.context.bottom() - 1);
    assert!(first_row.contains("/new"), "{first_row}");
    assert!(
        first_row.contains("  Start a new session") || first_row.contains("  "),
        "label and description should have at least two spaces: {first_row}"
    );
    assert!(
        spacer_row.trim().is_empty(),
        "row directly above footer should be blank breathing room, got: {spacer_row:?}"
    );

    // Overflow list (`/`) also keeps the final row above footer blank.
    app.input.set_text("/");
    let overflow_areas = ui_areas(Rect::new(0, 0, 100, 24), &app);
    assert!(overflow_areas.context.height >= 2);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let overflow_buf = terminal.backend().buffer();
    let overflow_spacer: String = (0..100)
        .map(|x| overflow_buf[(x, overflow_areas.context.bottom() - 1)].symbol())
        .collect();
    assert!(
        overflow_spacer.trim().is_empty(),
        "overflow completion panel must keep bottom spacer row blank, got: {overflow_spacer:?}"
    );
}

#[test]
fn completion_labels_align_with_the_composer_text_column() {
    let mut app = demo_app();
    app.input.set_text("/");
    let areas = ui_areas(Rect::new(0, 0, 80, 20), &app);
    let backend = TestBackend::new(80, 20);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    let buffer = terminal.backend().buffer();
    let composer_text_y = areas.composer.y.saturating_add(1);
    let composer_slash_x = (areas.composer.x..areas.composer.right())
        .find(|x| buffer[(*x, composer_text_y)].symbol() == "/")
        .expect("composer slash");
    let (completion_slash_x, _) =
        find_buffer_position(buffer, 80, 20, "/new").expect("completion slash");
    // Composer starts at `editor_padding_x` (0); autocomplete prefixes `→ ` (2 cols) before `/new`.
    assert_eq!(composer_slash_x, 0);
    assert_eq!(completion_slash_x, 2);
}

#[test]
fn dismissed_completion_hides_dropdown_while_keeping_footer_visible() {
    let mut app = demo_app();
    app.input.set_text("/");
    app.queue = QueueSnapshot::default();
    app.dismissed_completion = Some("/".to_string());

    let dismissed = ui_areas(Rect::new(0, 0, 80, 20), &app);
    assert!(dismissed.context.is_empty());
    assert!(!dismissed.footer.is_empty());
    assert!(suggestions_for_app(&app).is_empty());

    app.input.set_text("/m");
    let reopened = ui_areas(Rect::new(0, 0, 80, 20), &app);
    assert!(!reopened.context.is_empty());
    // Match legacy/pi: footer stays visible beneath the autocomplete dropdown.
    assert!(!reopened.footer.is_empty());
}

#[test]
fn extension_statuses_render_in_footer_row_three_without_replacing_rows_one_and_two() {
    use pi_plugin::{UiNode, UiRegion, UiRegionPlacement};
    let mut app = demo_app();
    app.queue = QueueSnapshot::default();
    app.extension_surface.push_region(UiRegion {
        id: "_statuses".to_string(),
        placement: UiRegionPlacement::Footer,
        root: UiNode::text("statuses", "ext-alpha ext-beta"),
        overlay: None,
    });
    assert!(!app.extension_surface.has_custom_footer());
    assert_eq!(
        app.extension_surface.extension_statuses(),
        vec![("_statuses".to_string(), "ext-alpha ext-beta".to_string())]
    );
    let screen = render_app(&app, 100, 16);
    assert!(screen.contains("gpt-5.6-sol • high"), "{screen}");
    assert!(screen.contains("ext-alpha ext-beta"), "{screen}");
}

#[test]
fn interactive_shell_card_uses_dynamic_borders_without_background_and_read_docs_classifies() {
    let theme = theme::Theme::builtin_dark();
    let card = tool_renderers::render_interactive_shell_card(
        "echo hi",
        "hello world",
        true,
        &ShellState::Finished {
            exit_code: Some(0),
            cancelled: false,
            timed_out: false,
            truncated: false,
        },
        false,
        "ctrl+o",
        1,
        Some(40),
        0,
        &theme,
    );
    assert_eq!(card.background, None);
    let rendered = card
        .lines
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.starts_with("────"));
    assert!(rendered.contains("$ echo hi"));
    assert!(!rendered.contains("excluded from context"));
    assert!(rendered.ends_with("────"));

    let presenters = pi_coding::builtin_tool_presenters();
    let call_id = ToolCallId::new("call-docs");
    let args = serde_json::json!({ "path": "docs/architecture.md" });
    let empty_activities = pi_plugin::EmptyActivityLookup;
    let preferences = pi_plugin::PresentationPreferences::default();
    let doc = presenters
        .present_tool(&pi_plugin::ToolPresentationContext {
            tool_call_id: &call_id,
            tool_name: "read",
            args: &args,
            fallback_detail: None,
            fallback_output: Some("content"),
            render_result: None,
            preview: None,
            is_pending: false,
            is_running: false,
            is_error: false,
            error_message: None,
            duration_ms: None,
            cwd: "/repo",
            expanded: false,
            expand_hint: "ctrl+o",
            width: 80,
            activities: &empty_activities,
            preferences,
        })
        .expect("read presenter");
    let docs_card = super::presentation::render_presentation(
        &doc,
        &super::presentation::PresentationRenderCtx {
            pad: 1,
            width: 80,
            expand_hint: "ctrl+o",
            code_indent: "  ",
            hyperlinks: false,
            mermaid_mode: pi_settings::MermaidModeSetting::Off,
            show_images: false,
            animation_frame: 0,
            preferences,
            theme: &theme,
        },
    );
    let docs_text = docs_card
        .lines
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(docs_text.contains("read docs docs/architecture.md"));
}

#[test]
fn extension_widgets_preserve_composer_completion_and_transcript_layout() {
    use pi_plugin::{UiNode, UiRegion, UiRegionPlacement};
    let mut app = demo_app();
    for placement in [
        UiRegionPlacement::AboveEditor,
        UiRegionPlacement::BelowEditor,
    ] {
        app.extension_surface.push_region(UiRegion {
            id: format!("{placement:?}"),
            placement,
            root: UiNode::text("widget", "widget"),
            overlay: None,
        });
    }
    app.input.insert_str("/model");
    let areas = ui_areas(Rect::new(0, 0, 80, 30), &app);
    assert!(areas.transcript.bottom() <= areas.above_editor.y);
    assert!(areas.above_editor.bottom() <= areas.context.y);
    assert!(areas.context.bottom() <= areas.composer.y);
    assert!(areas.composer.bottom() <= areas.below_editor.y);
    app.push_bottom_view(BottomPaneView::Model);
    assert_eq!(
        ui_areas(Rect::new(0, 0, 80, 30), &app).above_editor.height,
        0
    );
}

#[tokio::test]
async fn app_new_defers_session_discovery_until_resume_and_scanner_handles_facts_and_torn_tail() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(directory.path()).unwrap();
    let sessions = cwd.join("sessions");
    let previous_path = sessions.join("previous.jsonl");
    let previous = pi_session_jsonl::create_jsonl(
        &previous_path,
        pi_coding::SessionHeaderWorkspaceExt::with_cwd(
            pi_session::SessionHeader::new("previous"),
            &cwd,
        )
        .unwrap(),
    )
    .unwrap();
    previous
        .append_message(Message::User(pi_core::UserMessage::text(
            "First   user\n\tmessage",
            1,
        )))
        .unwrap();
    previous
        .append_message(Message::assistant(pi_core::AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: vec![ContentBlock::Text(pi_core::TextContent::new("ok"))],
            api: "scripted".into(),
            provider: ProviderId::new("scripted"),
            model: ModelId::new("test"),
            provider_thinking_level: None,
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pi_core::Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 2,
        }))
        .unwrap();
    previous.set_name(Some("Initial".to_string())).unwrap();
    previous.set_name(None).unwrap();
    previous.set_name(Some("Final name".to_string())).unwrap();
    drop(previous);
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&previous_path)
        .unwrap();
    writeln!(file, "{{\"kind\":\"entry\",\"torn").unwrap();

    let runtime = pi_runtime::PiRuntime::builder()
        .env(pi_coding::workspace_environment(
            pi_coding::WorkspaceSpec::from_cwd(&cwd),
        ))
        .provider(pi_test_support::ScriptedProviderPlugin::scripted(
            std::iter::empty::<pi_test_support::ScriptedTurn>(),
        ))
        .agent_options(pi_agent::AgentOptions {
            ..pi_agent::AgentOptions::default()
        })
        .build()
        .unwrap();
    let current_path = sessions.join("current.jsonl");
    let session = AgentSession::create_with_spec(
        runtime,
        pi_session_jsonl::JsonlJournalBackend::deferred_spec(&current_path),
        Default::default(),
    )
    .await
    .unwrap();
    let mut app = App::new(&session, &session.snapshot());
    assert!(app.session_choices.is_empty());

    assert!(activate_bottom_view_for_command(&mut app, "/resume"));
    assert_eq!(app.session_choices.len(), 1);
    assert_eq!(app.session_choices[0].name.as_deref(), Some("Final name"));
    assert_eq!(app.session_choices[0].first_message, "First user message");
    assert_eq!(app.session_choices[0].message_count, 2);
}

#[test]
fn incremental_layout_cache_reuses_light_appearance_and_preserves_render_output() {
    let mut app = demo_app();
    let palette = UiPalette::from_background(Some(RgbColor::new(247, 247, 249)));
    app.appearance.set(palette.terminal_appearance);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();

    let areas = ui_areas(Rect::new(0, 0, 100, 30), &app);
    assert!(!areas.transcript.is_empty());
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert_eq!(app.transcript_layout_cache.borrow().entries.len(), 1);

    let before = Arc::clone(&app.transcript_layout_cache.borrow().entries[0].layout);
    app.transcript.push(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "```rust\nlet x = 1;\n```".to_string(),
        segments: Vec::new(),
        streaming: true,
        error: None,
    });
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let cache = app.transcript_layout_cache.borrow();
    assert_eq!(cache.entries.len(), 1);
    assert!(Arc::ptr_eq(
        &cache.entries[0].layout.blocks[0].lines,
        &before.blocks[0].lines
    ));
}

#[test]
fn latest_context_usage_matches_session_estimate_with_and_without_usage() {
    let messages_without_usage = vec![
        Message::User(pi_core::UserMessage::text("hello world", 1)),
        Message::User(pi_core::UserMessage::text("second message", 2)),
    ];
    let expected_without = pi_session::estimate_context_tokens(
        &messages_without_usage
            .iter()
            .cloned()
            .map(|message| pi_session::AgentMessage::from_message(message).unwrap())
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        latest_context_usage(&messages_without_usage),
        expected_without
    );

    let messages_with_usage = vec![
        Message::User(pi_core::UserMessage::text("first prompt", 1)),
        Message::assistant(pi_core::AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            content: vec![ContentBlock::Text(pi_core::TextContent::new("answer"))],
            api: "scripted".into(),
            provider: ProviderId::new("scripted"),
            model: ModelId::new("test"),
            provider_thinking_level: None,
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: billed_usage(120, 40, 30, 10),
            stop_reason: StopReason::Stop,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 2,
        }),
        Message::User(pi_core::UserMessage::text("trailing prompt", 3)),
    ];
    let expected_with = pi_session::estimate_context_tokens(
        &messages_with_usage
            .iter()
            .cloned()
            .map(|message| pi_session::AgentMessage::from_message(message).unwrap())
            .collect::<Vec<_>>(),
    );
    assert_eq!(latest_context_usage(&messages_with_usage), expected_with);
}

#[test]
fn edit_and_hashline_edit_render_live_preview_and_completed_word_diff() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("main.rs");
    std::fs::write(&target, "fn main() {\n    let count = 1;\n}\n").unwrap();

    let mut app = demo_app();
    app.cwd = dir.path().to_string_lossy().into_owned();
    app.transcript.clear();
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let edit_id = ToolCallId::new("call-edit-live");
    let edit_args = raw_json(serde_json::json!({
        "path": "main.rs",
        "oldText": "    let count = 1;",
        "newText": "    let count = 2;"
    }));
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionStart {
            tool_call_id: edit_id.clone(),
            tool_name: "edit".to_string(),
            args: edit_args,
        },
    )));

    // Live preview diff appears immediately before ToolExecutionEnd, even when collapsed.
    assert!(!app.tools_expanded);
    let live_screen = render_app(&app, 90, 16);
    assert!(live_screen.contains("edit main.rs"), "{live_screen}");
    assert!(
        live_screen.contains("-2     let count = 1;"),
        "{live_screen}"
    );
    assert!(
        live_screen.contains("+2     let count = 2;"),
        "{live_screen}"
    );

    // Complete edit and add a hashline_edit result with details.diff.
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionEnd {
            tool_call_id: edit_id,
            tool_name: "edit".to_string(),
            result: pi_core::ToolResult {
                details: Some(raw_json(serde_json::json!({
                    "diff": " 1 fn main() {\n-2     let count = 1;\n+2     let count = 2;\n 3 }",
                    "firstChangedLine": 2
                }))),
                ..pi_core::ToolResult::text("Successfully replaced text in main.rs.")
            },
            is_error: false,
            duration_ms: Some(1),
        },
    )));

    let lib_target = dir.path().join("lib.rs");
    std::fs::write(&lib_target, "pub fn old_api() {}\n").unwrap();
    let hl_anchor = pi_tool_support::hashline_tag(0, "pub fn old_api() {}", false);

    let hl_id = ToolCallId::new("call-hashline");
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionStart {
            tool_call_id: hl_id.clone(),
            tool_name: "hashline_edit".to_string(),
            args: raw_json(serde_json::json!({
                "path": "lib.rs",
                "edits": [{ "op": "replace", "pos": hl_anchor, "lines": "pub fn new_api() {}" }]
            })),
        },
    )));

    // hashline_edit live preview appears immediately before ToolExecutionEnd too.
    let hl_live_screen = render_app(&app, 90, 22);
    assert!(
        hl_live_screen.contains("hashline_edit lib.rs"),
        "{hl_live_screen}"
    );
    assert!(
        hl_live_screen.contains("-1 pub fn old_api() {}"),
        "{hl_live_screen}"
    );
    assert!(
        hl_live_screen.contains("+1 pub fn new_api() {}"),
        "{hl_live_screen}"
    );

    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionEnd {
            tool_call_id: hl_id,
            tool_name: "hashline_edit".to_string(),
            result: pi_core::ToolResult {
                details: Some(raw_json(serde_json::json!({
                    "diff": "-1 pub fn old_api() {}\n+1 pub fn new_api() {}",
                    "firstChangedLine": 1
                }))),
                ..pi_core::ToolResult::text("Updated lib.rs")
            },
            is_error: false,
            duration_ms: Some(1),
        },
    )));

    let completed_screen = render_app(&app, 90, 22);
    assert!(
        completed_screen.contains("edit main.rs"),
        "{completed_screen}"
    );
    assert!(
        completed_screen.contains("hashline_edit lib.rs"),
        "{completed_screen}"
    );
    assert!(
        completed_screen.contains("-1 pub fn old_api() {}"),
        "{completed_screen}"
    );
    assert!(
        completed_screen.contains("+1 pub fn new_api() {}"),
        "{completed_screen}"
    );
}

#[tokio::test]
async fn async_edit_previews_compute_off_thread_and_reject_stale_epochs_or_args() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("service.rs");
    std::fs::write(&target, "pub fn port() -> u16 {\n    8080\n}\n").unwrap();

    let mut app = demo_app();
    app.epoch = 7;
    app.async_edit_previews = true;
    app.cwd = dir.path().to_string_lossy().into_owned();
    app.transcript.clear();

    let call_id = ToolCallId::new("call-async-edit");
    app.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::ToolExecutionStart {
            tool_call_id: call_id.clone(),
            tool_name: "edit".to_string(),
            args: raw_json(serde_json::json!({
                "path": "service.rs",
                "oldText": "    8080",
                "newText": "    9090"
            })),
        },
    )));

    assert_eq!(app.pending_edit_preview_jobs.len(), 1);
    let active_args_key = app.pending_edit_preview_jobs[0].args_key.clone();

    // Stale epoch and mismatched args_key completions are ignored.
    app.update(AppMessage::EditPreviewCompleted(EditPreviewDone {
        epoch: 6,
        tool_call_id: call_id.clone(),
        args_key: active_args_key.clone(),
        preview: Some(Ok("-2     8080\n+2     0000".to_string())),
    }));
    app.update(AppMessage::EditPreviewCompleted(EditPreviewDone {
        epoch: 7,
        tool_call_id: call_id.clone(),
        args_key: "{\"stale\":true}".to_string(),
        preview: Some(Ok("-2     8080\n+2     1111".to_string())),
    }));
    assert!(
        app.tool_edit_previews
            .get(&call_id)
            .and_then(|entry| entry.preview.as_ref())
            .is_none()
    );

    // Background worker computes and delivers the matching preview.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_pending_edit_previews(&mut app, &tx);
    let done = rx.recv().await.expect("background preview result");
    app.update(AppMessage::EditPreviewCompleted(done));

    let screen = render_app(&app, 90, 20);
    assert!(screen.contains("edit service.rs"), "{screen}");
    assert!(screen.contains("-2     8080"), "{screen}");
    assert!(screen.contains("+2     9090"), "{screen}");
}

#[test]
fn skill_invocation_with_display_metadata_renders_collapsible_skill_card_live_and_on_resume() {
    let expanded = concat!(
        "<skill name=\"code-review\" location=\"/skills/code-review/SKILL.md\">\n",
        "References are relative to /skills/code-review.\n\n",
        "# Code Review\n\nCheck edge cases carefully.\n",
        "</skill>\n\nReview src/tui.rs"
    );
    let wire = pi_session::AgentMessage::with_display_text(
        Message::User(pi_core::UserMessage::text(expanded, 1)),
        "/skill:code-review Review src/tui.rs",
    )
    .unwrap();

    let mut restored = Vec::new();
    push_history_message(&mut restored, &wire);
    assert_eq!(
        restored,
        vec![
            TranscriptItem::SkillInvocation {
                name: "code-review".to_string(),
                content: "References are relative to /skills/code-review.\n\n# Code Review\n\nCheck edge cases carefully.".to_string(),
            },
            TranscriptItem::User("Review src/tui.rs".to_string()),
        ]
    );

    let mut live = demo_app();
    live.transcript.clear();
    live.input.clear();
    live.queue = QueueSnapshot::default();
    live.apply_session_event(AgentSessionEvent::Agent(Box::new(
        AgentEvent::MessageStart {
            message: Message::User(pi_core::UserMessage::text(
                "/skill:code-review Review src/tui.rs",
                1,
            )),
        },
    )));
    live.apply_session_event(AgentSessionEvent::EntryAppended {
        origin: pi_session::EntryAppendOrigin::Agent,
        entry: Arc::new(SessionRecord {
            id: "skill-msg".to_string(),
            seq: 1,
            parent_id: None,
            timestamp_ms: 1,
            entry: Arc::new(SessionEntry::message(wire)),
            raw: None,
        }),
    });
    assert_eq!(live.transcript, restored);

    let collapsed = render_app(&live, 90, 16);
    assert!(collapsed.contains("[skill] code-review"), "{collapsed}");
    assert!(collapsed.contains("Review src/tui.rs"), "{collapsed}");
    assert!(
        !collapsed.contains("Check edge cases carefully."),
        "{collapsed}"
    );

    live.toggle_item_expansion(0);
    let expanded_screen = render_app(&live, 90, 20);
    assert!(
        expanded_screen.contains("Check edge cases carefully."),
        "{expanded_screen}"
    );
}

#[test]
fn phase6_in_transcript_search_overlay_highlights_and_steps_matches() {
    let mut app = demo_app();
    app.transcript = vec![
        TranscriptItem::User("Check alpha one".to_string()),
        TranscriptItem::Assistant {
            text: "Found Alpha two and ALPHA three".to_string(),
            thinking: String::new(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
    ];
    // Render once to populate `last_transcript_area`.
    let _ = render_app(&app, 100, 24);
    assert!(controller::handle_search_key(
        KeyEvent::new(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ),
        &mut app,
    ));
    assert!(app.search.active);
    let empty_overlay = render_app(&app, 100, 24);
    assert!(
        empty_overlay.contains("Find in transcript"),
        "{empty_overlay}"
    );
    assert!(
        empty_overlay.contains("↑ Shift+Enter · ↓ Enter"),
        "{empty_overlay}"
    );

    for ch in "alpha".chars() {
        assert!(controller::handle_search_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut app,
        ));
    }
    assert_eq!(app.search.matches.len(), 3);
    let matched_screen = render_app(&app, 100, 24);
    assert!(matched_screen.contains("1/3"), "{matched_screen}");

    assert!(controller::handle_search_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut app,
    ));
    assert_eq!(app.search.active_index, 1);
    assert!(controller::handle_search_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut app,
    ));
    assert!(!app.search.active);
}

#[test]
fn phase6_markdown_renders_latex_math_mermaid_modes_and_tool_images() {
    let mut app = demo_app();
    app.transcript = vec![
        TranscriptItem::Assistant {
            text: "Inline $\\alpha^2 + \\beta_0$ and block:\n\n$$\\frac{a+b}{c}$$\n\n```mermaid\nflowchart LR\nA[Build] --> B[Test]\n```".to_string(),
            thinking: "```mermaid\nflowchart LR\nX[Hidden] --> Y[Nope]\n```".to_string(),
            segments: Vec::new(),
            streaming: false,
            error: None,
        },
        TranscriptItem::Tool {
            id: ToolCallId::new("img-1"),
            name: "read".to_string(),
            detail: Some("shot.png".to_string()),
            input: Some(r#"{"path":"shot.png"}"#.to_string()),
            output: Some("Read image".to_string()),
            render_result: Some(serde_json::json!({
                "content": [
                    {"type": "text", "text": "Read image"},
                    {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}
                ]
            })),
            state: ToolState::Succeeded,
        },
    ];

    // With mermaid_mode == Off, Mermaid stays as raw fenced code; LaTeX still renders!
    app.ui_settings.mermaid_mode = pi_settings::MermaidModeSetting::Off;
    let off_screen = render_app(&app, 100, 32);
    assert!(off_screen.contains("α² + β₀"), "{off_screen}");
    assert!(off_screen.contains("───"), "{off_screen}");
    assert!(off_screen.contains("```mermaid"), "{off_screen}");
    assert!(off_screen.contains("[image: image/png]"), "{off_screen}");

    // With mermaid_mode == Final, assistant Mermaid renders box-drawing while thinking stays raw.
    app.ui_settings.mermaid_mode = pi_settings::MermaidModeSetting::Final;
    app.overrides_revision = app.overrides_revision.wrapping_add(1);
    let on_screen = render_app(&app, 100, 32);
    assert!(on_screen.contains("Build"), "{on_screen}");
    assert!(on_screen.contains("▶"), "{on_screen}");
    assert!(on_screen.contains("Test"), "{on_screen}");

    // Inline LoginDialog mounts in editor region while keeping transcript and footer visible.
    app.login_dialog = Some(super::login_dialog::LoginDialogState::new(
        "anthropic".to_string(),
        None,
    ));
    app.push_bottom_view(BottomPaneView::LoginDialog);
    let areas = ui_areas(Rect::new(0, 0, 100, 24), &app);
    assert!(!areas.transcript.is_empty());
    assert!(!areas.footer.is_empty());
    let login_screen = render_app(&app, 100, 24);
    assert!(
        login_screen.contains("Login to anthropic"),
        "{login_screen}"
    );
    assert!(login_screen.contains("───"), "{login_screen}");
}

#[test]
fn scroll_up_clamps_to_max_scroll_after_draw_so_scroll_down_responds_immediately() {
    let mut app = demo_app();
    app.show_startup_header = false;
    app.scroll_input = ScrollInputNormalizer::with_events_per_tick(1);
    app.transcript = (0..40)
        .map(|i| TranscriptItem::User(format!("Turn {i}: line content")))
        .collect();

    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let surface = ScreenTextSurface::capture(completed.buffer);
    let max_scroll = app
        .transcript_scroll_max()
        .expect("draw populates max_scroll");
    assert!(max_scroll > MOUSE_SCROLL_LINES_PER_TICK);

    let mut clipboard = RecordingClipboard::default();
    for _ in 0..500 {
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
            &mut clipboard,
        );
    }
    assert_eq!(app.transcript_scroll_from_bottom(), max_scroll);
    assert_eq!(app.transcript_scroll_top(max_scroll), 0);

    // Extra trackpad inertia ticks past the top are no-ops once the scrollbar is visible.
    assert!(!handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    ));

    // Reversing direction scrolls down on the very first tick with zero overshoot lag.
    assert!(handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    ));
    assert_eq!(
        app.transcript_scroll_from_bottom(),
        max_scroll.saturating_sub(MOUSE_SCROLL_LINES_PER_TICK)
    );
    assert_eq!(
        app.transcript_scroll_top(max_scroll),
        MOUSE_SCROLL_LINES_PER_TICK
    );
}

#[test]
fn long_single_block_scroll_renders_exact_visible_rows_for_prewrapped_and_unwrapped_lines() {
    let dump =
        |buf: &ratatui::buffer::Buffer| ScreenTextSurface::capture(buf).plain_rows().join("\n");

    // 1. Pre-wrapped single block (fast visible-slice path: wrapped_row_starts == None).
    let mut app = demo_app();
    app.show_startup_header = false;
    app.ui_settings.fullscreen_scrollbar = pi_settings::FullscreenScrollbarSetting::Hidden;
    let body = (0..600)
        .map(|i| format!("row-{i:04}-payload"))
        .collect::<Vec<_>>()
        .join("\n");
    app.transcript = vec![TranscriptItem::User(body)];

    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let max_scroll = app.transcript_scroll_max().expect("max scroll");
    assert!(max_scroll > 500);

    // At bottom, final line is visible.
    let bottom = dump(terminal.backend().buffer());
    assert!(bottom.contains("row-0599-payload"), "{bottom}");
    assert!(!bottom.contains("row-0000-payload"), "{bottom}");

    // Scrolled to middle, mid lines are visible.
    app.scroll_transcript_to(max_scroll.saturating_sub(300), max_scroll, false);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let middle = dump(terminal.backend().buffer());
    assert!(middle.contains("row-0295-payload"), "{middle}");

    // Scrolled to top, first line is visible.
    app.scroll_transcript_to(0, max_scroll, false);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let top = dump(terminal.backend().buffer());
    assert!(top.contains("row-0000-payload"), "{top}");

    // 2. Unwrapped long lines via middleware (slow wrapped_row_starts binary-search path).
    use pi_plugin::PluginId;
    use pi_plugin::ratatui::{
        NextTranscriptLayout, RenderedBlock, RenderedView, TranscriptEntry, TranscriptLayout,
        TranscriptMiddleware, TuiHost, TuiLayoutEnv, TuiPlugin, TuiRegisterContext,
        TuiRegistryBuilder,
    };
    use ratatui::text::Line;

    struct LongUnwrappedMiddleware;
    impl TranscriptMiddleware for LongUnwrappedMiddleware {
        fn layout(
            &self,
            _entries: &[TranscriptEntry],
            _env: &TuiLayoutEnv<'_>,
            _host: &dyn TuiHost,
            _next: NextTranscriptLayout<'_>,
        ) -> TranscriptLayout {
            let lines = (0..120)
                .map(|i| {
                    Line::from(format!(
                        "wide-{i:03}: {} END-{i:03}",
                        "abcdefghij ".repeat(10)
                    ))
                })
                .collect();
            TranscriptLayout {
                blocks: vec![RenderedBlock::from_view(
                    None,
                    RenderedView::from_lines(lines),
                )],
                next_repaint_in_ms: None,
            }
        }
    }
    struct LongUnwrappedPlugin;
    impl TuiPlugin for LongUnwrappedPlugin {
        fn register_tui(&self, ctx: &mut TuiRegisterContext<'_>) -> pi_plugin::Result<()> {
            ctx.register_transcript_middleware(Arc::new(LongUnwrappedMiddleware));
            Ok(())
        }
    }

    let mut builder = TuiRegistryBuilder::new();
    builder
        .register_plugin(
            PluginId::new("test.long-unwrapped"),
            &LongUnwrappedPlugin,
            pi_plugin::ratatui::TuiOverlayLauncher::unavailable(),
        )
        .unwrap();
    app.tui_registry = Arc::new(builder.freeze());
    app.scroll_transcript_to_end();

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let wrapped_max = app.transcript_scroll_max().expect("wrapped max");
    assert!(wrapped_max > 200);
    let wrapped_bottom = dump(terminal.backend().buffer());
    assert!(wrapped_bottom.contains("END-119"), "{wrapped_bottom}");

    app.scroll_transcript_to(0, wrapped_max, false);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let wrapped_top = dump(terminal.backend().buffer());
    assert!(wrapped_top.contains("wide-000:"), "{wrapped_top}");

    app.scroll_transcript_to(wrapped_max / 2, wrapped_max, false);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let wrapped_mid = dump(terminal.backend().buffer());
    assert!(
        wrapped_mid.contains("wide-0") || wrapped_mid.contains("END-0"),
        "{wrapped_mid}"
    );
}

#[test]
fn collapsing_long_folded_section_after_scrolling_keeps_codemode_in_view_not_old_history() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use pi_plugin::PluginId;
    use pi_plugin::ratatui::{
        NextTranscriptLayout, RenderedBlock, RenderedView, TranscriptEntry, TranscriptEntryKind,
        TranscriptLayout, TranscriptMiddleware, TuiCursor, TuiEffect, TuiHost, TuiHoverBand,
        TuiLayoutEnv, TuiPlugin, TuiRegisterContext, TuiRegistryBuilder, TuiSpot, TuiSpotEvent,
    };
    use ratatui::text::Line;

    struct FoldSectionMiddleware {
        owner: PluginId,
        open: AtomicBool,
        revision: AtomicU64,
        output_lines: usize,
    }

    impl TranscriptMiddleware for FoldSectionMiddleware {
        fn state_revision(&self) -> u64 {
            self.revision.load(Ordering::Relaxed)
        }

        fn layout(
            &self,
            entries: &[TranscriptEntry],
            env: &TuiLayoutEnv<'_>,
            host: &dyn TuiHost,
            next: NextTranscriptLayout<'_>,
        ) -> TranscriptLayout {
            let mut base = next(entries, env, host);
            let is_open = self.open.load(Ordering::Relaxed);
            for block in &mut base.blocks {
                let Some(idx) = block.transcript_index else {
                    continue;
                };
                if matches!(
                    entries.get(idx).map(|e| &e.kind),
                    Some(TranscriptEntryKind::Tool { name, .. }) if name == "codemode"
                ) {
                    let header = "╭─ codemode (nested) ─╮".to_string();
                    let toggle_label = if is_open {
                        format!("▾ output · {} lines", self.output_lines)
                    } else {
                        format!("▸ output · {} lines", self.output_lines)
                    };
                    let mut lines = vec![Line::from(header), Line::from(toggle_label.clone())];
                    if is_open {
                        for i in 0..self.output_lines {
                            lines.push(Line::from(format!("  out-line-{i:03}")));
                        }
                    }
                    lines.push(Line::from("╰─────────────────────╯"));
                    let spot = TuiSpot {
                        line: 1,
                        col_start: 0,
                        col_end: toggle_label.chars().count(),
                        owner: self.owner.clone(),
                        action_id: "nested_fold_row".to_string(),
                        payload: format!("{idx}\noutput"),
                        cursor: TuiCursor::Pointer,
                        hover_band: TuiHoverBand::FullLine,
                    };
                    *block = RenderedBlock::from_view(
                        Some(idx),
                        RenderedView {
                            lines,
                            spots: vec![spot],
                            ..RenderedView::default()
                        },
                    );
                }
            }
            base
        }

        fn on_spot_event(
            &self,
            spot: &TuiSpot,
            event: TuiSpotEvent,
            _entries: &[TranscriptEntry],
            _env: &TuiLayoutEnv<'_>,
        ) -> TuiEffect {
            if event == TuiSpotEvent::Click && spot.action_id == "nested_fold_row" {
                self.open.fetch_xor(true, Ordering::Relaxed);
                self.revision.fetch_add(1, Ordering::Relaxed);
                return TuiEffect::Handled;
            }
            TuiEffect::None
        }
    }

    struct FoldPlugin(Arc<FoldSectionMiddleware>);
    impl TuiPlugin for FoldPlugin {
        fn register_tui(&self, ctx: &mut TuiRegisterContext<'_>) -> pi_plugin::Result<()> {
            ctx.register_transcript_middleware(Arc::clone(&self.0) as Arc<dyn TranscriptMiddleware>);
            Ok(())
        }
    }

    let click = |app: &mut App,
                 surface: &ScreenTextSurface,
                 col: u16,
                 row: u16,
                 clipboard: &mut RecordingClipboard| {
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            app,
            surface,
            clipboard,
        );
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            app,
            surface,
            clipboard,
        );
    };

    let dump =
        |buf: &ratatui::buffer::Buffer| ScreenTextSurface::capture(buf).plain_rows().join("\n");

    // Case A: codemode near the bottom of a long conversation (old history above, short final reply below).
    let owner = PluginId::new("test.codemode-fold");
    let middleware = Arc::new(FoldSectionMiddleware {
        owner: owner.clone(),
        open: AtomicBool::new(false),
        revision: AtomicU64::new(1),
        output_lines: 120,
    });
    let mut builder = TuiRegistryBuilder::new();
    builder
        .register_plugin(
            owner.clone(),
            &FoldPlugin(Arc::clone(&middleware)),
            pi_plugin::ratatui::TuiOverlayLauncher::unavailable(),
        )
        .unwrap();

    let mut app = demo_app();
    app.show_startup_header = false;
    app.ui_settings.fullscreen_scrollbar = pi_settings::FullscreenScrollbarSetting::Hidden;
    app.scroll_input = ScrollInputNormalizer::with_events_per_tick(1);
    app.tui_registry = Arc::new(builder.freeze());

    let mut items: Vec<TranscriptItem> = (0..40)
        .map(|i| TranscriptItem::User(format!("history-turn-{i:02}")))
        .collect();
    items.push(TranscriptItem::Tool {
        id: pi_core::ToolCallId::new("cm-1"),
        name: "codemode".to_string(),
        detail: None,
        input: None,
        output: Some("long output".to_string()),
        render_result: None,
        state: ToolState::Succeeded,
    });
    items.push(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "final-reply-after-codemode".to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    });
    app.transcript = items;

    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    let mut clipboard = RecordingClipboard::default();

    // 1. Initially at bottom: codemode card and final reply are visible.
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let surface = ScreenTextSurface::capture(completed.buffer);
    let initial = dump(completed.buffer);
    assert!(initial.contains("codemode (nested)"), "{initial}");
    assert!(initial.contains("▸ output · 120 lines"), "{initial}");
    let (toggle_x, toggle_y) =
        find_buffer_position(completed.buffer, 80, 20, "▸ output · 120 lines")
            .expect("collapsed output toggle visible");

    // 2. Click to expand 120 lines from bottom: toggle and start of output stay visible (not jumped 120 lines down).
    click(&mut app, &surface, toggle_x + 1, toggle_y, &mut clipboard);
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let expanded_top = dump(completed.buffer);
    assert!(
        expanded_top.contains("▾ output · 120 lines"),
        "{expanded_top}"
    );
    assert!(expanded_top.contains("out-line-000"), "{expanded_top}");

    // 3. Scroll down into the long output, then scroll back up to the `▾ output` header.
    let surface = ScreenTextSurface::capture(completed.buffer);
    for _ in 0..25 {
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
            &mut clipboard,
        );
    }
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let mid_output = dump(completed.buffer);
    assert!(mid_output.contains("out-line-"), "{mid_output}");
    assert!(
        !mid_output.contains("▾ output · 120 lines"),
        "expected scrolled past header:\n{mid_output}"
    );

    let surface = ScreenTextSurface::capture(completed.buffer);
    for _ in 0..25 {
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
            &mut clipboard,
        );
    }
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let back_at_header = dump(completed.buffer);
    assert!(
        back_at_header.contains("▾ output · 120 lines"),
        "{back_at_header}"
    );
    assert!(!app.is_transcript_following_end());

    // 4. Click `▾ output` to collapse: viewport stays on codemode (does NOT jump back to history-turn-00!).
    let (collapse_x, collapse_y) =
        find_buffer_position(completed.buffer, 80, 20, "▾ output · 120 lines")
            .expect("expanded output toggle visible");
    let surface = ScreenTextSurface::capture(completed.buffer);
    click(
        &mut app,
        &surface,
        collapse_x + 1,
        collapse_y,
        &mut clipboard,
    );
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let after_collapse = dump(completed.buffer);
    assert!(
        after_collapse.contains("codemode (nested)"),
        "expected codemode to remain in view after collapsing:\n{after_collapse}"
    );
    assert!(
        after_collapse.contains("▸ output · 120 lines"),
        "expected collapsed output row in view:\n{after_collapse}"
    );
    assert!(
        !after_collapse.contains("history-turn-00"),
        "viewport must not jump up to old history after collapse:\n{after_collapse}"
    );

    // Case B: codemode in the middle of a conversation (30 newer turns below it) -> exact row preserved!
    for i in 0..30 {
        app.transcript
            .push(TranscriptItem::User(format!("later-turn-{i:02}")));
    }
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let area = app.last_transcript_area.get();
    let content_width = super::components::scrollbar::transcript_content_width(
        area.width,
        app.ui_settings.fullscreen_scrollbar,
    );
    let layout = super::layout_cache::cached_transcript_layout(
        &app,
        content_width,
        super::view::horizontal_gutter(area.width),
        app.effective_appearance(),
    );
    let cm_block_start = layout
        .blocks
        .iter()
        .find(|b| b.transcript_index == Some(40))
        .expect("codemode block")
        .start;
    let max_scroll = app.transcript_scroll_max().expect("max scroll");
    let target_top = cm_block_start.saturating_sub(2);
    app.scroll_transcript_to(target_top, max_scroll, false);
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let (mid_x, mid_y_before) =
        find_buffer_position(completed.buffer, 80, 20, "▸ output · 120 lines")
            .expect("middle codemode toggle visible");

    // Expand, scroll down & back up to the exact same top row, then collapse.
    let surface = ScreenTextSurface::capture(completed.buffer);
    click(&mut app, &surface, mid_x + 1, mid_y_before, &mut clipboard);
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let mid_expanded_dump = dump(completed.buffer);
    assert!(
        mid_expanded_dump.contains("out-line-000"),
        "expected expanded output lines:\n{mid_expanded_dump}"
    );
    // Note: because the toggle stays directly under the mouse cursor, host hover styling swaps `▾` -> `▼`.
    let (open_x, open_y) = find_buffer_position(completed.buffer, 80, 20, "output · 120 lines")
        .expect("middle codemode expanded toggle visible");
    assert_eq!(
        open_y, mid_y_before,
        "expanding while scrolled up must keep toggle at exact screen row"
    );
    assert!(
        matches!(completed.buffer[(mid_x, open_y)].symbol(), "▾" | "▼"),
        "expected open fold glyph, got {:?}\n{mid_expanded_dump}",
        completed.buffer[(mid_x, open_y)].symbol()
    );

    // Scroll down into the 120-line output and back up to `target_top` before collapsing.
    let surface = ScreenTextSurface::capture(completed.buffer);
    for _ in 0..15 {
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
            &mut clipboard,
        );
    }
    for _ in 0..15 {
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
            &mut clipboard,
        );
    }
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let surface = ScreenTextSurface::capture(completed.buffer);
    click(&mut app, &surface, open_x, open_y, &mut clipboard);
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let mid_collapsed_dump = dump(completed.buffer);
    let (_, mid_y_after) = find_buffer_position(completed.buffer, 80, 20, "output · 120 lines")
        .expect("middle codemode collapsed toggle visible");
    assert_eq!(
        mid_y_after, mid_y_before,
        "collapsing while scrolled up must keep toggle at exact screen row:\n{mid_collapsed_dump}"
    );
    assert!(
        !mid_collapsed_dump.contains("out-line-000"),
        "expected output collapsed:\n{mid_collapsed_dump}"
    );
    assert!(
        matches!(completed.buffer[(mid_x, mid_y_after)].symbol(), "▸" | "▶"),
        "expected closed fold glyph, got {:?}\n{mid_collapsed_dump}",
        completed.buffer[(mid_x, mid_y_after)].symbol()
    );
}

#[test]
fn manual_scroll_stays_anchored_when_new_lines_append_at_bottom() {
    let dump =
        |buf: &ratatui::buffer::Buffer| ScreenTextSurface::capture(buf).plain_rows().join("\n");

    let mut app = demo_app();
    app.show_startup_header = false;
    app.ui_settings.fullscreen_scrollbar = pi_settings::FullscreenScrollbarSetting::Hidden;
    app.scroll_input = ScrollInputNormalizer::with_events_per_tick(1);
    app.transcript = (0..30)
        .map(|i| TranscriptItem::User(format!("msg-{i:02}")))
        .collect();

    let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    let mut clipboard = RecordingClipboard::default();

    // 1. At bottom (following end): appending a new message auto-follows.
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert!(app.is_transcript_following_end());
    app.transcript.push(TranscriptItem::User("msg-30".into()));
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert!(dump(completed.buffer).contains("msg-30"));

    // 2. Scroll up once to disengage follow-end.
    let surface = ScreenTextSurface::capture(completed.buffer);
    handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    );
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert!(!app.is_transcript_following_end());
    let before_append = dump(completed.buffer);
    let pinned_max = app.transcript_scroll_max().expect("max scroll");
    let pinned_top = app.transcript_scroll_top(pinned_max);

    // 3. Append 10 new messages while scrolled up: viewport stays anchored to the exact same rows!
    for i in 31..41 {
        app.transcript
            .push(TranscriptItem::User(format!("msg-{i:02}")));
    }
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let new_max = app.transcript_scroll_max().expect("new max scroll");
    assert!(new_max > pinned_max);
    assert_eq!(app.transcript_scroll_top(new_max), pinned_top);
    assert!(!app.is_transcript_following_end());
    assert_eq!(dump(completed.buffer), before_append);
}

#[test]
fn collapsing_long_stock_tool_card_from_middle_reveals_collapsed_card() {
    let dump =
        |buf: &ratatui::buffer::Buffer| ScreenTextSurface::capture(buf).plain_rows().join("\n");

    let mut app = demo_app();
    app.show_startup_header = false;
    app.ui_settings.fullscreen_scrollbar = pi_settings::FullscreenScrollbarSetting::Hidden;
    let long_output = (0..100)
        .map(|i| format!("bash-out-{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut items: Vec<TranscriptItem> = (0..20)
        .map(|i| TranscriptItem::User(format!("before-{i:02}")))
        .collect();
    items.push(TranscriptItem::Tool {
        id: pi_core::ToolCallId::new("b-1"),
        name: "bash".to_string(),
        detail: Some("seq 1 100".to_string()),
        input: Some(r#"{"command":"seq 1 100"}"#.to_string()),
        output: Some(long_output),
        render_result: None,
        state: ToolState::Succeeded,
    });
    for i in 0..25 {
        items.push(TranscriptItem::User(format!("after-{i:02}")));
    }
    app.transcript = items;
    app.toggle_item_expansion(20); // start expanded

    let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    // Scroll into the middle of the expanded bash card (past its block.start).
    let area = app.last_transcript_area.get();
    let content_width = super::components::scrollbar::transcript_content_width(
        area.width,
        app.ui_settings.fullscreen_scrollbar,
    );
    let layout = super::layout_cache::cached_transcript_layout(
        &app,
        content_width,
        super::view::horizontal_gutter(area.width),
        app.effective_appearance(),
    );
    let bash_start = layout
        .blocks
        .iter()
        .find(|b| b.transcript_index == Some(20))
        .expect("bash block")
        .start;
    let max_scroll = app.transcript_scroll_max().expect("max scroll");
    app.scroll_transcript_to(bash_start + 50, max_scroll, false);
    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let mid_screen = dump(completed.buffer);
    assert!(mid_screen.contains("bash-out-"), "{mid_screen}");

    // Click inside the expanded bash body to collapse it.
    let surface = ScreenTextSurface::capture(completed.buffer);
    let mut clipboard = RecordingClipboard::default();
    let click_row = area.y + 4;
    handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 6,
            row: click_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    );
    handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: area.x + 6,
            row: click_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    );

    let completed = terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let after = dump(completed.buffer);
    assert!(
        after.contains("seq 1 100"),
        "expected collapsed bash card header in view:\n{after}"
    );
    assert!(
        !after.contains("before-00"),
        "must not jump to early history:\n{after}"
    );
}
