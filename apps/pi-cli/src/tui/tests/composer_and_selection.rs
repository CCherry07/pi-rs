use super::*;

#[test]
fn input_history_navigates_older_and_newer_then_restores_draft() {
    let mut history = InputHistory::default();
    history.record("first prompt");
    history.record("second prompt");

    assert_eq!(
        history.older("unfinished draft"),
        Some("second prompt".into())
    );
    assert_eq!(history.older("second prompt"), Some("first prompt".into()));
    assert_eq!(history.older("first prompt"), Some("first prompt".into()));
    assert_eq!(history.newer(), Some("second prompt".into()));
    assert_eq!(history.newer(), Some("unfinished draft".into()));
    assert_eq!(history.newer(), None);
}

#[test]
fn input_history_ignores_empty_and_consecutive_duplicate_entries() {
    let mut history = InputHistory::default();
    history.record("  ");
    history.record("same prompt");
    history.record(" same prompt ");

    assert_eq!(history.entries, vec!["same prompt"]);
}

#[test]
fn fullscreen_modes_capture_mouse_without_translating_scroll_to_arrow_keys() {
    let mut enter = Vec::new();
    enter_fullscreen(&mut enter).unwrap();
    assert!(contains_bytes(&enter, b"\x1b[?1049h"));
    assert!(contains_bytes(&enter, b"\x1b[?1000h"));
    assert!(
        !contains_bytes(&enter, b"\x1b[?1007h"),
        "alternate-scroll turns wheel gestures into arrow keys and conflicts with input history"
    );
    assert!(contains_bytes(&enter, b"\x1b[?2004h"));
    assert!(contains_bytes(&enter, b"\x1b[>1u"));
    assert!(!contains_bytes(&enter, b"\x1b[>9u"));

    let mut leave = Vec::new();
    leave_fullscreen(&mut leave).unwrap();
    assert!(contains_bytes(&leave, b"\x1b[?1000l"));
    assert!(!contains_bytes(&leave, b"\x1b[?1007l"));
    assert!(contains_bytes(&leave, b"\x1b[?2004l"));
    assert!(contains_bytes(&leave, b"\x1b[<1u"));
    assert!(contains_bytes(&leave, b"\x1b[?1049l"));
}

#[test]
fn terminal_restore_attempts_every_cleanup_after_an_output_error() {
    struct FailingWriter;

    impl io::Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("terminal output failed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("terminal flush failed"))
        }
    }

    let raw_mode_disabled = std::cell::Cell::new(false);
    let result = restore_terminal_writer(&mut FailingWriter, true, || {
        raw_mode_disabled.set(true);
        Ok(())
    });

    assert!(result.is_err());
    assert!(raw_mode_disabled.get());
}

#[test]
fn terminal_restore_leaves_fullscreen_and_shows_the_cursor() {
    let mut output = Vec::new();
    let raw_mode_disabled = std::cell::Cell::new(false);

    restore_terminal_writer(&mut output, true, || {
        raw_mode_disabled.set(true);
        Ok(())
    })
    .unwrap();

    assert!(raw_mode_disabled.get());
    assert!(contains_bytes(&output, b"\x1b[?1049l"));
    assert!(contains_bytes(&output, b"\x1b[?25h"));
    assert!(contains_bytes(&output, b"\x1b]9;4;0;0\x07"));
    assert!(contains_bytes(&output, b"\x1b]7501;state=clear\x1b\\"));
}

#[test]
fn active_terminal_mode_claims_once_for_panic_hook_or_drop() {
    let _ = take_active_terminal_fullscreen();
    mark_raw_terminal_active(true);
    assert_eq!(take_active_terminal_fullscreen(), Some(true));
    assert_eq!(take_active_terminal_fullscreen(), None);

    mark_raw_terminal_active(false);
    assert_eq!(take_active_terminal_fullscreen(), Some(false));
    assert_eq!(take_active_terminal_fullscreen(), None);
}

#[test]
fn mouse_wheel_scrolls_only_the_tui_transcript() {
    let mut app = demo_app();
    let surface = blank_surface(80, 24);
    assert_eq!(app.scroll_from_bottom, 0);

    handle_mouse(mouse_event(MouseEventKind::ScrollUp), &mut app, &surface);
    assert_eq!(app.scroll_from_bottom, MOUSE_SCROLL_LINES_PER_TICK);

    handle_mouse(mouse_event(MouseEventKind::Moved), &mut app, &surface);
    assert_eq!(app.scroll_from_bottom, MOUSE_SCROLL_LINES_PER_TICK);

    handle_mouse(mouse_event(MouseEventKind::ScrollDown), &mut app, &surface);
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn scroll_input_normalizes_raw_terminal_event_density() {
    let mut one_event = ScrollInputNormalizer::with_events_per_tick(1);
    assert_eq!(one_event.lines(ScrollDirection::Up), 3);

    let mut three_events = ScrollInputNormalizer::with_events_per_tick(3);
    assert_eq!(three_events.lines(ScrollDirection::Up), 1);
    assert_eq!(three_events.lines(ScrollDirection::Up), 1);
    assert_eq!(three_events.lines(ScrollDirection::Up), 1);

    let mut nine_events = ScrollInputNormalizer::with_events_per_tick(9);
    let lines = (0..9)
        .map(|_| nine_events.lines(ScrollDirection::Up))
        .sum::<usize>();
    assert_eq!(lines, 3);
    assert_eq!(nine_events.lines(ScrollDirection::Down), 0);
}

#[test]
fn transcript_page_navigation_tracks_the_rendered_viewport_height() {
    let mut app = demo_app();
    app.scroll_from_bottom = 5;

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        &mut app,
        10,
    ));
    assert_eq!(app.scroll_from_bottom, 11);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        &mut app,
        10,
    ));
    assert_eq!(app.scroll_from_bottom, 5);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        &mut app,
        3,
    ));
    assert_eq!(app.scroll_from_bottom, 6);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
        &mut app,
        10,
    ));
    assert_eq!(app.scroll_from_bottom, 0);
}

#[test]
fn mouse_wheel_changes_the_visible_transcript_viewport() {
    let mut app = demo_app();
    app.transcript = (0..20)
        .map(|index| TranscriptItem::Assistant {
            thinking: String::new(),
            text: format!("message-{index:02}"),
            streaming: false,
            error: None,
        })
        .collect();
    app.input.clear();
    app.queue = QueueSnapshot::default();

    let bottom = render_app(&app, 80, 12);
    assert!(bottom.contains("message-19"));

    handle_mouse(
        mouse_event(MouseEventKind::ScrollUp),
        &mut app,
        &blank_surface(80, 12),
    );
    let scrolled = render_app(&app, 80, 12);
    assert_ne!(scrolled, bottom);
    assert!(!scrolled.contains("message-19"));
    assert!(scrolled.contains("message-17"));
}

#[test]
fn mouse_drag_release_requests_copy_of_visible_assistant_text() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "copy me".to_string(),
        streaming: false,
        error: None,
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let backend = TestBackend::new(40, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (x, y) = find_buffer_position(buffer, 40, 8, "copy me").expect("assistant text");
    let surface = ScreenTextSurface::capture(buffer);
    let mut clipboard = RecordingClipboard::default();

    handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    );
    handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: x + 3,
            row: y,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    );
    handle_mouse_event(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: x + 3,
            row: y,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
        &mut clipboard,
    );

    let selection = app.screen_selection.expect("finished selection");
    assert_eq!(surface.selected_text(selection).as_deref(), Some("copy"));
    assert_eq!(clipboard.text.as_deref(), Some("copy"));
    assert_eq!(app.status, "Copied 4 characters");
    let screen = render_app(&app, 140, 12);
    assert!(!screen.contains("Ctrl+Shift+C copy"));
    assert!(!screen.contains("drag to copy"));
}

#[test]
fn mouse_drag_release_reports_clipboard_failures() {
    let mut app = demo_app();
    let area = Rect::new(0, 0, 8, 1);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    buffer.set_string(0, 0, "copy me", Style::default());
    let surface = ScreenTextSurface::capture(&buffer);
    let mut clipboard = FailingClipboard;

    for (kind, column) in [
        (MouseEventKind::Down(MouseButton::Left), 0),
        (MouseEventKind::Drag(MouseButton::Left), 3),
        (MouseEventKind::Up(MouseButton::Left), 3),
    ] {
        handle_mouse_event(
            MouseEvent {
                kind,
                column,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
            &mut clipboard,
        );
    }

    assert_eq!(app.status, "Copy failed: clipboard denied");
}

#[test]
fn dragged_screen_selection_is_visibly_highlighted() {
    let mut app = demo_app();
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: "highlight me".to_string(),
        streaming: false,
        error: None,
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let backend = TestBackend::new(40, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (x, y) = find_buffer_position(buffer, 40, 8, "highlight me").expect("assistant text");
    let surface = ScreenTextSurface::capture(buffer);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        handle_mouse(
            MouseEvent {
                kind,
                column: if matches!(kind, MouseEventKind::Down(_)) {
                    x
                } else {
                    x + 8
                },
                row: y,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
        );
    }

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    for selected_x in x..=x + 8 {
        assert_eq!(buffer[(selected_x, y)].bg, Color::Rgb(10, 78, 152));
    }
    assert_ne!(buffer[(x + 9, y)].bg, Color::Rgb(10, 78, 152));
}

#[test]
fn copy_shortcut_writes_the_visible_selection_to_the_clipboard() {
    let mut app = demo_app();
    let area = Rect::new(0, 0, 12, 1);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    buffer.set_string(0, 0, "copy me", Style::default());
    let surface = ScreenTextSurface::capture(&buffer);
    app.screen_selection = Some(ScreenSelection::new(
        Position::new(0, 0),
        Position::new(3, 0),
    ));
    let mut clipboard = RecordingClipboard::default();

    let consumed = handle_copy_shortcut(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER),
        &mut app,
        &surface,
        &mut clipboard,
    );

    assert!(consumed);
    assert_eq!(clipboard.text.as_deref(), Some("copy"));
    assert_eq!(app.status, "Copied 4 characters");
}

#[test]
fn screen_selection_copies_composer_text_outside_the_transcript() {
    let mut app = demo_app();
    app.input.set_text("draft to copy");
    let backend = TestBackend::new(80, 16);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (x, y) = find_buffer_position(buffer, 80, 16, "draft to copy").expect("composer text");
    let surface = ScreenTextSurface::capture(buffer);

    drag_screen_selection(&mut app, &surface, (x, y), (x + 4, y));

    let selection = app.screen_selection.expect("composer selection");
    assert_eq!(surface.selected_text(selection).as_deref(), Some("draft"));
}

#[test]
fn screen_selection_highlight_is_painted_after_the_footer() {
    let mut app = demo_app();
    app.status = "footer copy target".to_string();
    let backend = TestBackend::new(140, 16);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (x, y) =
        find_buffer_position(buffer, 140, 16, "footer copy target").expect("footer status");
    let surface = ScreenTextSurface::capture(buffer);
    drag_screen_selection(&mut app, &surface, (x, y), (x + 5, y));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();

    for selected_x in x..=x + 5 {
        assert_eq!(
            terminal.backend().buffer()[(selected_x, y)].bg,
            Color::Rgb(10, 78, 152)
        );
    }
}

#[test]
fn screen_selection_copies_bottom_view_text() {
    let mut app = demo_app();
    app.view_stack.push(BottomPaneView::Model);
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (x, y) = find_buffer_position(buffer, 100, 24, "Select Model and Effort")
        .expect("bottom view title");
    let surface = ScreenTextSurface::capture(buffer);

    drag_screen_selection(&mut app, &surface, (x, y), (x + 5, y));

    let selection = app.screen_selection.expect("bottom view selection");
    assert_eq!(surface.selected_text(selection).as_deref(), Some("Select"));
}

#[test]
fn screen_selection_and_copy_work_on_the_trust_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir_all(project.join(".pi/skills")).unwrap();
    let (service, _) = ProjectTrustService::new(
        &directory.path().join("agent"),
        None,
        true,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let mut app = demo_app();
    app.trust_prompt = Some(TrustPromptState {
        cwd: project.clone(),
        options: service.manual_options(&project).unwrap(),
        selected: 0,
        response: None,
    });
    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (x, y) =
        find_buffer_position(buffer, 100, 24, "Trust project folder?").expect("trust title");
    let surface = ScreenTextSurface::capture(buffer);
    drag_screen_selection(&mut app, &surface, (x, y), (x + 4, y));
    let mut clipboard = RecordingClipboard::default();

    assert!(handle_copy_shortcut(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER),
        &mut app,
        &surface,
        &mut clipboard,
    ));
    assert_eq!(clipboard.text.as_deref(), Some("Trust"));
    assert!(app.trust_prompt.is_some());
}

#[test]
fn active_screen_selection_suppresses_animation_ticks() {
    let mut app = demo_app();
    app.awaiting_assistant = true;
    assert!(app.has_active_animation());
    app.screen_selection = Some(ScreenSelection::new(
        Position::new(0, 0),
        Position::new(1, 0),
    ));

    assert!(!app.has_active_animation());
}

#[test]
fn copy_shortcuts_support_command_and_ctrl_shift_without_stealing_ctrl_c() {
    assert!(is_copy_shortcut(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::SUPER
    )));
    assert!(is_copy_shortcut(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));
    assert!(!is_copy_shortcut(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL
    )));
}

#[test]
fn transcript_scrollbar_thumb_reaches_bottom_with_the_viewport() {
    let mut app = demo_app();
    app.transcript = (0..20)
        .map(|index| TranscriptItem::Assistant {
            thinking: String::new(),
            text: format!("message-{index:02}"),
            streaming: false,
            error: None,
        })
        .collect();
    app.scroll_from_bottom = 0;

    let backend = TestBackend::new(40, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    let thumb_rows = (0..9)
        .filter(|&y| buffer[(39, y)].symbol() == "▐")
        .collect::<Vec<_>>();

    assert!(!thumb_rows.is_empty(), "expected a visible scrollbar thumb");
    assert_eq!(thumb_rows.last(), Some(&8));
}

#[test]
fn arrows_browse_input_history_but_preserve_command_navigation() {
    let mut app = demo_app();
    app.input_history.record("/resume previous.jsonl");
    app.input.clear();

    assert!(handle_vertical_navigation(KeyCode::Up, &mut app));
    assert_eq!(app.input.text(), "/resume previous.jsonl");
    assert!(handle_vertical_navigation(KeyCode::Down, &mut app));
    assert!(app.input.is_empty());

    app.input.set_text("/");
    assert!(handle_vertical_navigation(KeyCode::Down, &mut app));
    assert_eq!(app.command_palette.borrow().selected(), Some(1));
}

#[test]
fn composer_surface_is_applied_to_the_whole_input_area() {
    let backend = TestBackend::new(40, 3);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = demo_app();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));
    let light = theme::Theme::builtin_light();

    terminal
        .draw(|frame| draw_composer(frame, frame.area(), &app, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 0)].symbol(), "─");
    assert_eq!(buffer[(39, 2)].symbol(), "─");
    assert_eq!(
        Some(buffer[(0, 0)].fg),
        light.fg_color(theme::FgToken::ThinkingHigh)
    );

    app.input.set_text("!git status");
    terminal
        .draw(|frame| draw_composer(frame, frame.area(), &app, palette))
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(
        Some(buffer[(0, 0)].fg),
        light.fg_color(theme::FgToken::BashMode)
    );
}

#[test]
fn composer_component_edits_at_the_cursor() {
    let mut input = ComposerInput::from_text("ac");

    input.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    input.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));

    assert_eq!(input.text(), "abc");
    assert_eq!(input.editor.cursor(), (0, 2));
}

#[test]
fn composer_newline_shortcuts_match_pi() {
    assert!(is_newline_key(KeyEvent::new(
        KeyCode::Char('j'),
        KeyModifiers::CONTROL
    )));
    assert!(is_newline_key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::SHIFT
    )));
    assert!(!is_newline_key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE
    )));
}

#[test]
fn composer_ctrl_u_deletes_to_the_start_of_the_line() {
    let mut input = ComposerInput::from_text("keep this");

    input.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));

    assert_eq!(input.text(), "");
}

#[test]
fn composer_ctrl_minus_undoes_the_last_edit() {
    let mut input = ComposerInput::default();
    input.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));

    input.handle_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::CONTROL));

    assert_eq!(input.text(), "");
}

#[test]
fn ctrl_c_clears_a_draft_interrupts_work_and_only_quits_when_idle() {
    let mut app = demo_app();
    assert_eq!(ctrl_c_action(&app), CtrlCAction::ClearComposer);

    app.input.clear();
    app.is_running = true;
    assert_eq!(ctrl_c_action(&app), CtrlCAction::Interrupt);

    app.is_running = false;
    assert_eq!(ctrl_c_action(&app), CtrlCAction::Quit);
}

#[test]
fn cursor_math_uses_terminal_cell_width() {
    assert_eq!(input_cursor_position("你好", 8), (0, 4));
    assert_eq!(input_cursor_position("你好", 3), (1, 2));
    assert_eq!(input_cursor_position("abc", 3), (1, 0));
    assert_eq!(input_cursor_position("a\n好", 8), (1, 2));
}

#[test]
fn truncation_preserves_requested_display_width() {
    let end = truncate_end("你好 world", 7);
    let start = truncate_start("/workspace/project", 12);
    assert!(UnicodeWidthStr::width(end.as_str()) <= 7);
    assert!(UnicodeWidthStr::width(start.as_str()) <= 12);
    assert!(end.ends_with('…'));
    assert!(start.starts_with('…'));
}

#[test]
fn mouse_left_click_toggles_individual_cards_without_breaking_drag_selection() {
    let mut app = demo_app();
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let twelve_lines = (1..=12)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.transcript = vec![
        TranscriptItem::Tool {
            render_result: None,
            id: ToolCallId::new("call-write"),
            name: "write".to_string(),
            detail: Some("notes.txt".to_string()),
            input: Some(
                serde_json::json!({ "path": "notes.txt", "content": twelve_lines }).to_string(),
            ),
            output: Some("Wrote notes.txt".to_string()),
            state: ToolState::Succeeded,
        },
        TranscriptItem::CompactionSummary {
            tokens_before: 42_000,
            summary: "Detailed compacted history body".to_string(),
        },
    ];

    let mut terminal = Terminal::new(TestBackend::new(90, 26)).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (write_x, write_y) =
        find_buffer_position(buffer, 90, 26, "write notes.txt").expect("write card");
    assert!(find_buffer_position(buffer, 90, 26, "line-12").is_none());

    // Single left-click toggles only the write card (index 0), leaving compaction collapsed.
    let surface = ScreenTextSurface::capture(buffer);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        handle_mouse(
            MouseEvent {
                kind,
                column: write_x,
                row: write_y,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
            &surface,
        );
    }
    assert!(app.item_expanded(0));
    assert!(!app.item_expanded(1));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    assert!(find_buffer_position(buffer, 90, 26, "line-12").is_some());
    assert!(find_buffer_position(buffer, 90, 26, "Detailed compacted history body").is_none());

    // Dragging across compaction card selects text instead of toggling expansion.
    let (comp_x, comp_y) =
        find_buffer_position(buffer, 90, 26, "[compaction]").expect("compaction card");
    let surface = ScreenTextSurface::capture(buffer);
    drag_screen_selection(&mut app, &surface, (comp_x, comp_y), (comp_x + 11, comp_y));
    assert!(!app.item_expanded(1));
    let selected = app.screen_selection.expect("drag selection");
    assert_eq!(
        surface.selected_text(selected).as_deref(),
        Some("[compaction]")
    );
}

#[test]
fn composer_cjk_backspace_force_updates_trailing_half_and_supports_multiline_editing() {
    let mut app = demo_app();
    app.queue = QueueSnapshot::default();
    app.input.set_text("你好");
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    let area = Rect::new(0, 0, 40, 3);

    let mut t1 = Terminal::new(TestBackend::new(40, 3)).unwrap();
    t1.draw(|frame| draw_composer(frame, area, &app, palette))
        .unwrap();
    let frame1 = t1.backend().buffer().clone();

    // Delete '好' via Backspace: cursor moves to column 4 (x=2 + 2) and trailing half x=5 must
    // be explicitly emitted as an un-reversed space in BufferDiff (preventing xterm.js blocks).
    app.input
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "你");

    let mut t2 = Terminal::new(TestBackend::new(40, 3)).unwrap();
    t2.draw(|frame| draw_composer(frame, area, &app, palette))
        .unwrap();
    let frame2 = t2.backend().buffer().clone();

    let updates = frame1.diff(&frame2);
    // "› " occupies x=0..2; "你" occupies x=2..4; deleted "好" occupied x=4..6.
    let col4 = updates
        .iter()
        .find(|(x, y, _)| *x == 4 && *y == 1)
        .map(|(_, _, cell)| *cell)
        .expect("cursor cell x=4 emitted");
    let col5 = updates
        .iter()
        .find(|(x, y, _)| *x == 5 && *y == 1)
        .map(|(_, _, cell)| *cell)
        .expect("trailing half cell x=5 of deleted CJK char must be force-emitted");
    assert!(col4.modifier.contains(Modifier::REVERSED));
    assert_eq!(col5.symbol(), " ");
    assert!(!col5.modifier.contains(Modifier::REVERSED));

    // Multiline cursor movement does not get hijacked by input_history until reaching row 0.
    app.input_history.record("older prompt");
    app.input.set_text("line1\\");
    assert!(app.input.ends_line_with_backslash_before_cursor());
    app.input.delete_char_before_cursor();
    app.input.insert_newline();
    app.input.insert_str("line2");
    assert_eq!(app.input.text(), "line1\nline2");
    assert_eq!(ui_areas(Rect::new(0, 0, 80, 20), &app).composer.height, 4);
    assert_eq!(app.input.cursor_row(), 1);
    assert!(!handle_vertical_navigation(KeyCode::Up, &mut app));
    app.input
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input.cursor_row(), 0);
    assert!(handle_vertical_navigation(KeyCode::Up, &mut app));
    assert_eq!(app.input.text(), "older prompt");
}
