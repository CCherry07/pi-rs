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
    assert!(screen.contains('›'));
    assert!(screen.contains('•'));
    assert!(screen.contains('─'));
    assert!(screen.contains("gpt-5.6-sol • high"));
    assert!(screen.contains(&format!("{expected_cwd} (main)")));
    assert!(screen.contains("! cargo test -p pi-runtime"));
    assert!(screen.contains("1 queued"));
    assert!(screen.contains("↑8.5k"));
    assert!(screen.contains("↓4.0k"));
    assert!(!screen.contains("You"));
    assert!(!screen.contains("Message"));
}

#[test]
fn completed_tool_output_is_collapsed_by_default() {
    let items = vec![TranscriptItem::Tool {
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
    }];

    let rendered = transcript_lines(&items)
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(rendered.contains("read"));
    assert!(rendered.contains("notes.txt"));
    assert!(rendered.contains("line 10"));
    assert!(!rendered.contains("line 14"));
    assert!(rendered.contains("4 more lines, 14 total"));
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
            fallback_detail: None,
            fallback_output: None,
            render_result: None,
            edit_preview: None,
            state: &state,
            expanded: false,
            expand_key_hint: "ctrl+o",
            cwd: ".",
            output_pad: 1,
            max_width: None,
            elapsed_ms: None,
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

    // User(1) + spacer(1) + Assistant(1) + spacer(1) + ToolBox(3) + spacer(1) + ShellBox(3) = 11
    assert_eq!(lines.len(), 11);
    for spacer in [1, 3, 7] {
        assert!(lines[spacer].spans.is_empty());
    }
    assert!(lines[0].spans[0].content.contains('›'));
    assert_eq!(lines[2].spans[0].content, "• ");
    assert!(lines[5].to_string().contains("read"));
    assert!(lines[9].to_string().contains("! pwd"));
}

#[test]
fn assistant_markdown_theme_omits_hashes_and_emoji_alerts() {
    let lines = render_assistant_markdown(
        "# Release notes\n\n> [!WARNING]\n> Check the migration.",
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
    assert!(rendered.contains("• Warning"));
    assert!(!rendered.contains('⚠'));
    assert!(!rendered.contains('❗'));
    assert!(!rendered.contains('🔴'));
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

    assert_eq!(lines[0].spans[0].content, format!("{STATUS_DOT} "));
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
fn assistant_markdown_does_not_add_a_global_body_indent() {
    let lines = render_assistant_markdown(
        "first line\ncontinued\n\nnext paragraph",
        false,
        TerminalAppearance::Dark,
        0,
    );

    assert_eq!(lines[0].spans[0].content, format!("{STATUS_DOT} "));
    for expected in ["continued", "next paragraph"] {
        let line = lines
            .iter()
            .find(|line| line.to_string().contains(expected))
            .expect("rendered body line");
        assert_eq!(
            line.spans.first().map(|span| span.content.as_ref()),
            Some(expected),
            "body text must begin at the transcript edge"
        );
    }
}

#[test]
fn assistant_markdown_hides_fences_and_preserves_code_backgrounds() {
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

    assert!(!rendered.contains("```"));
    let background = code_block_background(TerminalAppearance::Dark);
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
    assert_eq!(code_line.style.bg, Some(background));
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
        (242, 242, 244),
    );

    assert!(
        contrast >= 4.5,
        "Rust keyword contrast against the light code background was only {contrast:.2}:1"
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
    let contrast = contrast_ratio(keyword.style.fg.expect("keyword foreground"), (31, 31, 33));

    assert!(
        contrast >= 4.5,
        "Rust keyword contrast against the dark code background was only {contrast:.2}:1"
    );
}

#[test]
fn streaming_markdown_tolerates_an_unclosed_inline_marker() {
    let lines = render_assistant_markdown("Writing **partial", true, TerminalAppearance::Dark, 0);
    let rendered = lines.iter().map(Line::to_string).collect::<String>();

    assert!(rendered.contains("Writing"));
    assert!(rendered.contains("partial"));
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(110, 93, 22)));
    assert!(!rendered.contains('▌'));
}

#[test]
fn working_indicator_breathes_color_without_changing_shape() {
    let dark_frames = (0..4)
        .map(|frame| {
            let span = render_assistant_markdown("", true, TerminalAppearance::Dark, frame)[0]
                .spans[0]
                .clone();
            (span.content.to_string(), span.style.fg)
        })
        .collect::<Vec<_>>();
    let light_colors = (0..4)
        .map(|frame| {
            render_assistant_markdown("", true, TerminalAppearance::Light, frame)[0].spans[0]
                .style
                .fg
        })
        .collect::<Vec<_>>();

    assert!(dark_frames.iter().all(|(indicator, _)| indicator == "• "));
    assert_eq!(
        dark_frames
            .iter()
            .map(|(_, color)| *color)
            .collect::<Vec<_>>(),
        [
            Some(Color::Rgb(110, 93, 22)),
            Some(Color::Rgb(198, 144, 38)),
            Some(Color::Rgb(242, 204, 96)),
            Some(Color::Rgb(198, 144, 38)),
        ]
    );
    assert_eq!(
        light_colors,
        [
            Some(Color::Rgb(138, 109, 0)),
            Some(Color::Rgb(181, 137, 0)),
            Some(Color::Rgb(210, 153, 34)),
            Some(Color::Rgb(181, 137, 0)),
        ]
    );
    assert!(
        !dark_frames
            .iter()
            .any(|(indicator, _)| indicator.contains('▌'))
    );
}

#[test]
fn working_status_shimmers_and_formats_elapsed_time_like_codex() {
    let first = working_status_line(TerminalAppearance::Light, 0, 65);
    let next = working_status_line(TerminalAppearance::Light, 1, 65);

    assert_eq!(
        first.to_string(),
        "• Working... (1m 05s • esc to interrupt)"
    );
    assert_eq!(format_elapsed_compact(0), "0s");
    assert_eq!(format_elapsed_compact(59), "59s");
    assert_eq!(format_elapsed_compact(3601), "1h 00m 01s");
    assert_eq!(first.spans[0].style.fg, first.spans[1].style.fg);
    assert_eq!(next.spans[0].style.fg, next.spans[1].style.fg);
    assert!(first.spans[0].style.add_modifier.contains(Modifier::BOLD));
    let first_colors = first.spans[1..=10]
        .iter()
        .map(|span| span.style.fg)
        .collect::<Vec<_>>();
    let next_colors = next.spans[1..=10]
        .iter()
        .map(|span| span.style.fg)
        .collect::<Vec<_>>();
    assert_ne!(first_colors, next_colors);
    assert!(
        first.spans[1..=10]
            .iter()
            .all(|span| { span.style.add_modifier.contains(Modifier::BOLD) })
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
    assert!(
        screen.contains("Working... (5s • esc to interrupt)"),
        "{screen}"
    );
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
    let dark = theme::Theme::builtin_dark();
    let expected_user_bg = dark.bg_color(theme::BgToken::UserMessageBg).unwrap();

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    let buffer = terminal.backend().buffer();
    let user_y = find_buffer_row(buffer, 80, 12, "dark request").unwrap();
    let composer_y = find_buffer_row(buffer, 80, 12, "Ask pi to do anything").unwrap();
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
fn assistant_code_block_keeps_a_full_width_background() {
    let backend = TestBackend::new(40, 6);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "```rust\nfn main() {}\n```".to_string(),
        streaming: false,
        error: None,
    }];
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    let code_y = find_buffer_row(buffer, 40, 6, "fn main").expect("rendered Rust code");
    for x in 0..40 {
        assert_eq!(buffer[(x, code_y)].bg, Color::Rgb(242, 242, 244));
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
    let light = theme::Theme::builtin_light();
    let expected_user_bg = light.bg_color(theme::BgToken::UserMessageBg).unwrap();

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    let buffer = terminal.backend().buffer();
    let user_y = find_buffer_row(buffer, 80, 12, "submitted prompt").unwrap();
    let composer_y = find_buffer_row(buffer, 80, 12, "Ask pi to do anything").unwrap();
    assert_eq!(composer_y.saturating_sub(user_y), 4);
    for y in user_y.saturating_sub(1)..=user_y.saturating_add(1) {
        assert_eq!(buffer[(0, y)].bg, expected_user_bg);
        assert_eq!(buffer[(79, y)].bg, expected_user_bg);
    }
}

#[test]
fn transcript_status_dot_aligns_with_the_composer_icon() {
    let mut app = demo_app();
    app.transcript = vec![
        TranscriptItem::User("aligned request".to_string()),
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "response".to_string(),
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
    let (dot_x, _) = find_buffer_position(buffer, 80, 12, STATUS_DOT).unwrap();
    let (_, composer_y) = find_buffer_position(buffer, 80, 12, "Ask pi to do anything").unwrap();
    let composer_icon_x = (0..80)
        .find(|&x| buffer[(x, composer_y)].symbol() == "›")
        .unwrap();
    assert_eq!(dot_x, composer_icon_x);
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
fn empty_state_uses_a_compact_startup_card() {
    let mut app = demo_app();
    app.transcript.clear();
    app.show_startup_header = true;
    app.registered_plugins = RegisteredPluginInventory {
        js_extensions: vec!["clipboard.ts".to_string(), "session-tools.ts".to_string()],
        rust_plugins: vec!["frontend-check".to_string(), "release-audit".to_string()],
    };
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let screen = render_app(&app, 80, 20);
    if std::env::var_os("PI_PRINT_TUI_TEST").is_some() {
        println!("{screen}");
    }

    assert!(screen.contains(&format!(">_ pi (v{})", env!("CARGO_PKG_VERSION"))));
    assert!(screen.contains("model:"));
    assert!(screen.contains("directory:"));
    assert!(screen.contains("gpt-5.6-sol high  /model to change"));
    assert!(screen.contains("js extensions:  clipboard.ts, session-tools.ts"));
    assert!(screen.contains("rust plugins:   frontend-check, release-audit"));
    assert!(screen.contains("Ask pi to do anything"));
    assert!(screen.contains("Tip: type / for commands or ! for shell"));
    let card_top = screen.lines().find(|line| line.contains('╭')).unwrap();
    assert_eq!(UnicodeWidthStr::width(card_top.trim_start()), 54);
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
    assert!(screen.contains("Tip: type / for commands or ! for shell"));
    assert!(screen.contains("Ask pi to do anything"));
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
            streaming: false,
            error: None,
        },
    ];
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let screen = render_app(&app, 80, 30);

    assert!(screen.contains(&format!(">_ pi (v{})", env!("CARGO_PKG_VERSION"))));
    assert!(screen.contains("Tip: type / for commands or ! for shell"));
    assert!(screen.contains("hi"));
    assert!(screen.contains("Hi! How can I help?"));
}

#[test]
fn composer_follows_short_transcript_instead_of_sticking_to_the_bottom() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Short answer".to_string(),
        streaming: false,
        error: None,
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let root = Rect::new(0, 0, 80, 30);

    let areas = ui_areas(root, &app);

    assert_eq!(areas.composer.y, areas.transcript.bottom());
    assert!(areas.footer.bottom() < root.bottom());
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
        app.scroll_from_bottom = frame_index * MOUSE_SCROLL_LINES_PER_TICK;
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
    assert_eq!(completion_slash_x, composer_slash_x);
}

#[test]
fn dismissed_completion_restores_the_passive_footer_until_input_changes() {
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
    assert!(reopened.footer.is_empty());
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
    let previous = pi_session::SessionStore::create(
        &previous_path,
        pi_session::SessionHeader::new("previous", &cwd),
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
        .provider_plugin(pi_test_support::ScriptedProviderPlugin::scripted(
            std::iter::empty::<pi_test_support::ScriptedTurn>(),
        ))
        .agent_options(pi_agent::AgentOptions {
            cwd: cwd.clone(),
            ..pi_agent::AgentOptions::default()
        })
        .build()
        .unwrap();
    let current_path = sessions.join("current.jsonl");
    let session = AgentSession::create(runtime, &current_path, Default::default())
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

    let screen = render_app(&app, 90, 16);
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
