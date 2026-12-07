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
    assert!(contains_bytes(&enter, b"\x1b[?7l"));
    assert!(contains_bytes(&enter, b"\x1b[?1000h"));
    assert!(contains_bytes(&enter, b"\x1b[?1006h"));
    #[cfg(unix)]
    assert!(
        !contains_bytes(&enter, b"\x1b[?1015h"),
        "avoid legacy URXVT mouse mode (?1015h) when SGR (?1006h) is active"
    );
    assert!(
        !contains_bytes(&enter, b"\x1b[?1007h"),
        "alternate-scroll turns wheel gestures into arrow keys and conflicts with input history"
    );
    assert!(contains_bytes(&enter, b"\x1b[?2004h"));
    assert!(contains_bytes(&enter, b"\x1b[>1u"));
    assert!(!contains_bytes(&enter, b"\x1b[>9u"));

    let mut leave = Vec::new();
    leave_fullscreen(&mut leave).unwrap();
    assert!(contains_bytes(&leave, b"\x1b[?7h"));
    assert!(contains_bytes(&leave, b"\x1b[?1000l"));
    assert!(contains_bytes(&leave, b"\x1b[?1006l"));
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
    assert_eq!(app.transcript_scroll_from_bottom(), 0);

    handle_mouse(mouse_event(MouseEventKind::ScrollUp), &mut app, &surface);
    assert_eq!(
        app.transcript_scroll_from_bottom(),
        MOUSE_SCROLL_LINES_PER_TICK
    );

    handle_mouse(mouse_event(MouseEventKind::Moved), &mut app, &surface);
    assert_eq!(
        app.transcript_scroll_from_bottom(),
        MOUSE_SCROLL_LINES_PER_TICK
    );

    handle_mouse(mouse_event(MouseEventKind::ScrollDown), &mut app, &surface);
    assert_eq!(app.transcript_scroll_from_bottom(), 0);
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
    app.scroll_transcript_up(5);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        &mut app,
        10,
    ));
    assert_eq!(app.transcript_scroll_from_bottom(), 11);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        &mut app,
        10,
    ));
    assert_eq!(app.transcript_scroll_from_bottom(), 5);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        &mut app,
        3,
    ));
    assert_eq!(app.transcript_scroll_from_bottom(), 6);

    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
        &mut app,
        10,
    ));
    assert_eq!(app.transcript_scroll_from_bottom(), 0);
}

#[test]
fn mouse_wheel_changes_the_visible_transcript_viewport() {
    let mut app = demo_app();
    app.transcript = (0..20)
        .map(|index| TranscriptItem::Assistant {
            thinking: String::new(),
            text: format!("message-{index:02}"),
            segments: Vec::new(),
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
        segments: Vec::new(),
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
        segments: Vec::new(),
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
        assert!(
            buffer[(selected_x, y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }
    assert!(!buffer[(x + 9, y)].modifier.contains(Modifier::REVERSED));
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
        assert!(
            terminal.backend().buffer()[(selected_x, y)]
                .modifier
                .contains(Modifier::REVERSED)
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
    let (x, y) = find_buffer_position(buffer, 100, 24, "Select model").expect("bottom view title");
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
            segments: Vec::new(),
            streaming: false,
            error: None,
        })
        .collect();
    app.scroll_transcript_to_end();
    app.ui_settings.fullscreen_scrollbar = pi_settings::FullscreenScrollbarSetting::Always;

    let backend = TestBackend::new(40, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal
        .draw(|frame| draw_transcript(frame, frame.area(), &app, 0, palette))
        .unwrap();

    let buffer = terminal.backend().buffer();
    let thumb_rows = (0..10)
        .filter(|&y| buffer[(39, y)].symbol() == "┃")
        .collect::<Vec<_>>();
    let track_rows = (0..10)
        .filter(|&y| buffer[(39, y)].symbol() == "│")
        .collect::<Vec<_>>();

    assert!(!thumb_rows.is_empty(), "expected a visible scrollbar thumb");
    assert!(!track_rows.is_empty(), "expected a visible scrollbar track");
    assert_eq!(thumb_rows.last(), Some(&9));
}

#[test]
fn jump_to_latest_pill_and_scrollbar_drag_control_scroll_position() {
    let mut app = demo_app();
    app.transcript = (0..30)
        .map(|index| TranscriptItem::Assistant {
            thinking: String::new(),
            text: format!("line-{index:02}"),
            segments: Vec::new(),
            streaming: false,
            error: None,
        })
        .collect();
    app.input.clear();
    app.queue = QueueSnapshot::default();
    app.scroll_transcript_up(12);
    app.ui_settings.fullscreen_scrollbar = pi_settings::FullscreenScrollbarSetting::Always;

    let backend = TestBackend::new(60, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let surface = ScreenTextSurface::capture(buffer);

    let pill_rect = app.jump_to_latest_rect.get().expect("jump pill visible");
    assert!(find_buffer_row(buffer, 60, 14, "Jump to latest message").is_some());

    // Hover over scrollbar column activates bold block thumb (`█`).
    handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: 59,
            row: 2,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
    );
    assert!(app.scrollbar_interaction.hovered);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert!((0..14).any(|y| terminal.backend().buffer()[(59, y)].symbol() == "█"));

    // Clicking the jump-to-latest pill snaps back to the bottom.
    handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: pill_rect.x + 2,
            row: pill_rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut app,
        &surface,
    );
    assert_eq!(app.transcript_scroll_from_bottom(), 0);
    assert!(app.is_transcript_following_end());
}

#[test]
fn copy_shows_inverse_top_right_flash_toast_and_ctrl_up_jumps_prompts() {
    let mut app = demo_app();
    app.transcript = (0..12)
        .flat_map(|i| {
            [
                TranscriptItem::User(format!("prompt-{i:02}")),
                TranscriptItem::Assistant {
                    thinking: String::new(),
                    text: format!("answer-{i:02}\nextra line"),
                    segments: Vec::new(),
                    streaming: false,
                    error: None,
                },
            ]
        })
        .collect();
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let mut clipboard = RecordingClipboard::default();
    assert!(handle_copy_command(&mut app, &mut clipboard));
    assert_eq!(app.active_flash(Instant::now()), Some("Copied!"));

    let backend = TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(0, 0, 0)));
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buffer = terminal.backend().buffer();
    let (toast_x, toast_y) =
        find_buffer_position(buffer, 60, 12, " Copied! ").expect("flash toast");
    assert_eq!(toast_y, 0);
    assert!(
        buffer[(toast_x, toast_y)]
            .modifier
            .contains(Modifier::REVERSED)
    );

    assert_eq!(app.transcript_scroll_from_bottom(), 0);
    assert!(handle_transcript_navigation(
        KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL),
        &mut app,
        8,
    ));
    assert!(app.transcript_scroll_from_bottom() > 0);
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

    terminal
        .draw(|frame| draw_composer(frame, frame.area(), &app, palette))
        .unwrap();
    let active_theme = app.active_theme(palette.terminal_appearance);

    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 0)].symbol(), "─");
    assert_eq!(buffer[(39, 2)].symbol(), "─");
    assert_eq!(
        Some(buffer[(0, 0)].fg),
        active_theme.fg_color(theme::FgToken::ThinkingHigh)
    );

    app.input.set_text("!git status");
    terminal
        .draw(|frame| draw_composer(frame, frame.area(), &app, palette))
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(
        Some(buffer[(0, 0)].fg),
        active_theme.fg_color(theme::FgToken::BashMode)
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
    // With default editor_padding_x = 0: "你" occupies x=0..2; deleted "好" occupied x=2..4.
    let col2 = updates
        .iter()
        .find(|(x, y, _)| *x == 2 && *y == 1)
        .map(|(_, _, cell)| *cell)
        .expect("cursor cell x=2 emitted");
    let col3 = updates
        .iter()
        .find(|(x, y, _)| *x == 3 && *y == 1)
        .map(|(_, _, cell)| *cell)
        .expect("trailing half cell x=3 of deleted CJK char must be force-emitted");
    assert!(col2.modifier.contains(Modifier::REVERSED));
    assert_eq!(col3.symbol(), " ");
    assert!(!col3.modifier.contains(Modifier::REVERSED));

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

#[test]
fn ime_hardware_cursor_parks_at_composer_and_extension_inputs_after_always_update_flush() {
    use pi_plugin::{
        UiNode, UiNodeKind, UiRegion, UiRegionPlacement, UiSurfaceFrame, UiSurfaceSnapshot,
    };

    let mut app = demo_app();
    app.queue = QueueSnapshot::default();
    app.input.clear();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    // 1. Software-cursor mode (`show_hardware_cursor = false`, via `showHardwareCursor: false` or
    //    `PI_HARDWARE_CURSOR=0`): fake REVERSED cursor stays visible, hardware cursor stays hidden,
    //    AND terminal cursor parks at the exact composer cell rather than remaining at the
    //    rightmost AlwaysUpdate column of the composer row.
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let mut areas = UiAreas::default();
    terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();
    sync_ime_cursor(&mut terminal, areas.ime_cursor, false).unwrap();

    let expected_empty = Position::new(COMPOSER_TEXT_OFFSET, areas.composer.y + 1);
    assert_eq!(areas.ime_cursor, Some(expected_empty));
    assert_eq!(terminal.get_cursor_position().unwrap(), expected_empty);
    assert!(!terminal.backend().cursor_visible());
    assert!(
        terminal.backend().buffer()[(expected_empty.x, expected_empty.y)]
            .modifier
            .contains(Modifier::REVERSED)
    );

    // Verify raw ANSI bytes emitted by CrosstermBackend on a repeat frame where only
    // `CellDiffOption::AlwaysUpdate` cells on the composer row are rewritten: the final
    // CUP sequence (`\x1b[{row};{col}H`) must park at column 3 (1-based x=2), not column 79/80.
    #[derive(Clone, Default)]
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let sink = SharedBuf::default();
    let mut ansi_terminal = Terminal::with_options(
        CrosstermBackend::new(sink.clone()),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 20)),
        },
    )
    .unwrap();
    for _ in 0..2 {
        sink.0.lock().unwrap().clear();
        let mut frame_areas = UiAreas::default();
        ansi_terminal
            .draw(|frame| {
                frame_areas = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
            })
            .unwrap();
        sync_ime_cursor(&mut ansi_terminal, frame_areas.ime_cursor, false).unwrap();
    }
    let second_frame = String::from_utf8_lossy(&sink.0.lock().unwrap()).into_owned();
    let expected_cup = format!("\x1b[{};{}H", expected_empty.y + 1, expected_empty.x + 1);
    assert!(
        second_frame.contains(&expected_cup),
        "expected final IME CUP {expected_cup:?} in second frame output: {second_frame:?}"
    );
    let last_cup_pos = second_frame.rfind(&expected_cup).unwrap();
    assert!(
        !second_frame[last_cup_pos + expected_cup.len()..].contains(' '),
        "no trailing composer spaces may be emitted after the final IME cursor move"
    );

    // 2. Typing wide CJK characters advances the IME cursor by display width (2 cells per char).
    app.input.set_text("你好");
    terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();
    sync_ime_cursor(&mut terminal, areas.ime_cursor, false).unwrap();
    let expected_cjk = Position::new(COMPOSER_TEXT_OFFSET + 4, areas.composer.y + 1);
    assert_eq!(areas.ime_cursor, Some(expected_cjk));
    assert_eq!(terminal.get_cursor_position().unwrap(), expected_cjk);

    // 3. Default hardware cursor mode (`show_hardware_cursor = true` by default unless opted out
    //    via `showHardwareCursor: false` or `PI_HARDWARE_CURSOR=0`): strips the fake REVERSED
    //    block cursor and shows the real terminal cursor at `expected_cjk`.
    if std::env::var_os("PI_HARDWARE_CURSOR").is_none() {
        assert!(crate::tui::terminal::hardware_cursor_enabled());
    }
    terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, &app, palette, true);
        })
        .unwrap();
    sync_ime_cursor(&mut terminal, areas.ime_cursor, true).unwrap();
    assert_eq!(terminal.get_cursor_position().unwrap(), expected_cjk);
    assert!(terminal.backend().cursor_visible());
    assert!(
        !terminal.backend().buffer()[(expected_cjk.x, expected_cjk.y)]
            .modifier
            .contains(Modifier::REVERSED)
    );

    // 4. Passive JS extension status regions (e.g. Footer / BelowEditor without focus) must keep
    //    the IME cursor anchored to the main composer.
    let (tx, _rx) = tokio::sync::oneshot::channel();
    app.extension_surface.exchange(
        UiSurfaceFrame {
            owner: "status-ext".into(),
            revision: 1,
            regions: vec![UiRegion {
                id: "footer-info".into(),
                placement: UiRegionPlacement::BelowEditor,
                root: UiNode {
                    id: "model-line".into(),
                    kind: UiNodeKind::Text {
                        text: "Model: custom".into(),
                        tone: pi_plugin::UiTone::Muted,
                    },
                },
                overlay: None,
            }],
            ..UiSurfaceFrame::default()
        },
        tx,
        &UiSurfaceSnapshot {
            columns: 80,
            rows: 20,
            ..UiSurfaceSnapshot::default()
        },
    );
    app.extension_surface.begin_frame();
    terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();
    sync_ime_cursor(&mut terminal, areas.ime_cursor, false).unwrap();
    assert!(!app.extension_surface.has_focused_region());
    assert_eq!(
        areas.ime_cursor,
        Some(Position::new(
            COMPOSER_TEXT_OFFSET + 4,
            areas.composer.y + 1
        ))
    );

    // 5. Focused extension overlay Input moves the IME cursor to the overlay input field.
    let (tx2, _rx2) = tokio::sync::oneshot::channel();
    app.extension_surface.exchange(
        UiSurfaceFrame {
            owner: "dialog-ext".into(),
            revision: 1,
            regions: vec![UiRegion {
                id: "prompt-dialog".into(),
                placement: UiRegionPlacement::Overlay,
                root: UiNode {
                    id: "query".into(),
                    kind: UiNodeKind::Input {
                        initial_value: "abc".into(),
                        placeholder: String::new(),
                        completions: Vec::new(),
                    },
                },
                overlay: None,
            }],
            ..UiSurfaceFrame::default()
        },
        tx2,
        &UiSurfaceSnapshot {
            columns: 80,
            rows: 20,
            ..UiSurfaceSnapshot::default()
        },
    );
    app.extension_surface.begin_frame();
    terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();
    sync_ime_cursor(&mut terminal, areas.ime_cursor, false).unwrap();
    assert!(app.extension_surface.has_focused_region());
    let overlay_cursor = areas.ime_cursor.expect("focused overlay input cursor");
    assert_ne!(
        overlay_cursor,
        Position::new(COMPOSER_TEXT_OFFSET + 4, areas.composer.y + 1)
    );
    assert_eq!(terminal.get_cursor_position().unwrap(), overlay_cursor);

    // 6. Non-text bottom pane picker (`/model`) clears `ime_cursor` and keeps cursor hidden.
    app.push_bottom_view(BottomPaneView::Model);
    terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();
    sync_ime_cursor(&mut terminal, areas.ime_cursor, false).unwrap();
    assert_eq!(areas.ime_cursor, None);
    assert!(!terminal.backend().cursor_visible());
}

#[test]
fn deleting_wide_cjk_in_custom_editor_emits_unreversed_trailing_cell_for_xtermjs() {
    use pi_plugin::{
        UiNode, UiNodeKind, UiRegion, UiRegionPlacement, UiSurfaceFrame, UiSurfaceSnapshot,
    };

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut app = demo_app();
    app.queue = QueueSnapshot::default();
    let palette = UiPalette::from_background(Some(RgbColor::new(25, 26, 27)));

    let sink = SharedBuf::default();
    let mut ansi_terminal = Terminal::with_options(
        CrosstermBackend::new(sink.clone()),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 20)),
        },
    )
    .unwrap();

    let push_editor = |app: &mut App, revision: u64, draft: &str, cursor_col: u16| {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.extension_surface.exchange(
            UiSurfaceFrame {
                owner: "starline".into(),
                revision,
                regions: vec![UiRegion {
                    id: "editor".into(),
                    placement: UiRegionPlacement::Editor,
                    root: UiNode {
                        id: "slot-content".into(),
                        kind: UiNodeKind::Custom {
                            lines: vec![
                                "──────────".into(),
                                "│ ".into(),
                                format!("│ {draft}\x1b[7m \x1b[27m"),
                                "│ ".into(),
                                "──────────".into(),
                            ],
                            interactive: true,
                            mouse: true,
                            instance_id: "starline-editor".into(),
                            key_release: false,
                            cursor: Some((2, cursor_col)),
                        },
                    },
                    overlay: None,
                }],
                ..UiSurfaceFrame::default()
            },
            tx,
            &UiSurfaceSnapshot {
                columns: 80,
                rows: 20,
                ..UiSurfaceSnapshot::default()
            },
        );
    };

    // Frame 1: 4 wide CJK characters ("你好世界") occupying columns 2..10, REVERSED cursor at col 10.
    push_editor(&mut app, 1, "你好世界", 10);
    app.extension_surface.begin_frame();
    ansi_terminal
        .draw(|frame| {
            let _ = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();

    // Frame 2: Backspace deletes "界" (cols 8..9), moving REVERSED cursor onto col 8.
    // In xterm.js (VS Code), writing SGR 7 " " onto col 8 splits "界" and paints col 9 with SGR 7
    // unless col 9 is explicitly redrawn with SGR 27 ("NoReverse") + space right after col 8.
    sink.0.lock().unwrap().clear();
    push_editor(&mut app, 2, "你好世", 8);
    app.extension_surface.begin_frame();
    ansi_terminal
        .draw(|frame| {
            let _ = draw_with_areas_and_cursor_mode(frame, &app, palette, false);
        })
        .unwrap();
    let frame2_ansi = String::from_utf8_lossy(&sink.0.lock().unwrap()).into_owned();
    assert!(
        frame2_ansi.contains("\x1b[7m \x1b[27m ")
            || frame2_ansi.contains("\x1b[7m \x1b[27m\x1b[39m\x1b[49m ")
            || frame2_ansi.contains("\x1b[7m \x1b[27m\x1b[0m "),
        "expected un-reversed space immediately after REVERSED cursor to clear xterm.js split CJK trailing cell; got: {frame2_ansi:?}"
    );

    // Also prove guard_styled_wide_glyph_trailing_cells protects non-composer areas (e.g. overlays):
    // replacing normal wide "界" (cols 4..5) with REVERSED " " at col 4 must yield col 5 in Buffer::diff.
    let area = Rect::new(0, 0, 12, 1);
    let mut prev = ratatui::buffer::Buffer::empty(area);
    prev.set_string(4, 0, "界", Style::default());
    let mut next = ratatui::buffer::Buffer::empty(area);
    next[(4, 0)]
        .set_symbol(" ")
        .set_style(Style::default().add_modifier(Modifier::REVERSED));
    // Without the guard, ratatui-core 0.1.2 omits col 5 because prev[5] == next[5].
    let raw_diff_cols: Vec<u16> = prev.diff(&next).into_iter().map(|(x, _, _)| x).collect();
    assert_eq!(raw_diff_cols, vec![4]);
    view::guard_styled_wide_glyph_trailing_cells(&mut next);
    let guarded_diff: Vec<(u16, Modifier)> = prev
        .diff(&next)
        .into_iter()
        .map(|(x, _, cell)| (x, cell.modifier))
        .collect();
    assert_eq!(
        guarded_diff,
        vec![(4, Modifier::REVERSED), (5, Modifier::empty())]
    );
}

#[test]
fn composer_input_caches_text_rows_and_matches_input_cursor_position() {
    let mut input = ComposerInput::from_text("hello world");
    let first = input.text_arc();
    let second = input.text_arc();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(!input.has_non_ascii());
    assert_eq!(input.first_non_whitespace_char(), Some('h'));
    assert!(!input.starts_with_trimmed("/resume "));

    let samples = [
        "",
        "abcd",
        "abcdefgh",
        "line1\nline2\n\nline4",
        "  !ls -la",
        "   /resume foo",
        "你好世界abc中文测试\n第二行emoji🚀text",
    ];
    for sample in samples {
        input.set_text(sample);
        for width in [1u16, 4, 7, 16, 80] {
            assert_eq!(
                input.visual_max_row(width),
                view::input_cursor_position(sample, width).0,
                "mismatch for sample={sample:?} width={width}"
            );
        }
    }

    input.set_text("hello");
    let rev_before = input.revision();
    input.insert_str(" 世界");
    assert_ne!(input.revision(), rev_before);
    assert!(input.has_non_ascii());
    assert_eq!(input.text(), "hello 世界");
    assert!(input.delete_char_before_cursor());
    assert_eq!(input.text(), "hello 世");
}

#[test]
fn at_file_completion_caches_workspace_inventory_and_skips_plain_typing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/tui")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(dir.path().join("src/tui/mod.rs"), "").unwrap();

    let mut app = demo_app();
    app.cwd = dir.path().to_string_lossy().into_owned();

    // Plain typing takes the zero-allocation fast path without populating caches.
    app.input.set_text("hello plain prompt");
    let plain = super::slash_commands::cached_suggestions_for_app(&app);
    assert!(plain.is_empty());
    assert!(app.suggestions_cache.borrow().is_none());
    assert!(app.workspace_files_cache.borrow().is_none());

    // `@m` scans workspace once and caches both the file inventory and suggestions.
    app.input.set_text("check @m");
    let first = super::slash_commands::cached_suggestions_for_app(&app);
    assert!(!first.is_empty());
    let second = super::slash_commands::cached_suggestions_for_app(&app);
    assert!(Arc::ptr_eq(&first, &second));
    let inventory_first = Arc::clone(
        &app.workspace_files_cache
            .borrow()
            .as_ref()
            .expect("workspace file cache populated")
            .entries,
    );

    // Refining `@m` -> `@main` reuses the cached workspace file inventory without re-scanning disk.
    app.input.insert_str("ain");
    let refined = super::slash_commands::cached_suggestions_for_app(&app);
    assert!(
        refined
            .iter()
            .any(|s| s.label.as_deref() == Some("src/main.rs"))
    );
    let inventory_second = Arc::clone(
        &app.workspace_files_cache
            .borrow()
            .as_ref()
            .expect("workspace file cache still populated")
            .entries,
    );
    assert!(Arc::ptr_eq(&inventory_first, &inventory_second));
}

#[test]
fn composer_ascii_skips_forced_cell_diff_while_cjk_deletion_still_clears_trailing_cell() {
    let mut app = demo_app();
    app.show_startup_header = false;
    app.input.set_text("pure ascii draft");
    let palette = UiPalette::from_background(Some(RgbColor::new(18, 18, 24)));
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();

    // 1. Pure ASCII composer does not force AlwaysUpdate across non-cursor cells.
    let areas = ui_areas(Rect::new(0, 0, 80, 16), &app);
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let buf = terminal.backend().buffer();
    assert!(!app.composer_had_wide_glyphs.get());
    let inner_y = areas.composer.y + 1;
    assert_eq!(
        buf[(areas.composer.x, inner_y)].diff_option,
        ratatui::buffer::CellDiffOption::None
    );

    // 2. Typing CJK enables wide-glyph forced updates across composer cells.
    app.input.set_text("你好");
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert!(app.composer_had_wide_glyphs.get());
    assert_eq!(
        terminal.backend().buffer()[(areas.composer.x, inner_y)].diff_option,
        ratatui::buffer::CellDiffOption::AlwaysUpdate
    );

    // 3. Clearing CJK back to ASCII runs one final cleanup frame, then returns to normal diffing.
    app.input.clear();
    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert!(!app.composer_had_wide_glyphs.get());
    assert_eq!(
        terminal.backend().buffer()[(areas.composer.x, inner_y)].diff_option,
        ratatui::buffer::CellDiffOption::AlwaysUpdate
    );

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    assert_eq!(
        terminal.backend().buffer()[(areas.composer.x + 10, inner_y)].diff_option,
        ratatui::buffer::CellDiffOption::None
    );
}

#[test]
fn composer_paste_collapse_folds_arms_repaste_expand_and_expands_on_submit() {
    let mut app = demo_app();
    app.show_startup_header = false;
    app.queue = QueueSnapshot::default();
    app.input.clear();

    // 1. Default threshold (11): 10 lines stay inline; 12 lines fold into `[paste #1 +12 lines]`.
    let ten_lines = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    paste_into_composer(&mut app, &ten_lines);
    assert_eq!(app.input.text(), ten_lines);
    assert!(app.input.paste_expand_hint().is_none());
    app.input.clear();

    let twelve_lines = (1..=12)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    paste_into_composer(&mut app, &twelve_lines);
    assert_eq!(app.input.text(), "[paste #1 +12 lines]");
    assert_eq!(
        app.input.paste_expand_hint(),
        Some(super::super::components::PASTE_EXPAND_HINT)
    );
    assert_eq!(app.input.expand_text(), twelve_lines);

    // Top composer border renders the armed expand hint without overflowing.
    let screen = render_app(&app, 80, 16);
    assert!(screen.contains("[paste #1 +12 lines]"));
    assert!(screen.contains("paste again to expand"));

    // 2. Re-pasting the exact same content immediately expands in place and clears the hint.
    paste_into_composer(&mut app, &twelve_lines);
    assert_eq!(app.input.text(), twelve_lines);
    assert_eq!(app.input.expand_text(), twelve_lines);
    assert!(app.input.paste_expand_hint().is_none());

    // 3. Lower custom threshold (`pasteCollapseLines = 3`) folds a 3-line paste, while single-line
    //    file paths stay inline and single-line >1000-char pastes fold with char count.
    app.input.clear();
    app.ui_settings.paste_collapse_lines = 3;
    paste_into_composer(&mut app, "/Users/demo/project/file.rs");
    assert_eq!(app.input.text(), "/Users/demo/project/file.rs");
    app.input.clear();

    let three_lines = "alpha\nbeta\ngamma";
    paste_into_composer(&mut app, three_lines);
    assert_eq!(app.input.text(), "[paste #1 +3 lines]");
    // Typing a key disarms the expand hint while keeping the paste stored for expansion.
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    assert!(app.input.paste_expand_hint().is_none());
    assert_eq!(app.input.expand_text(), format!("{three_lines} "));

    // Single-line >1000 chars folds with char count and single-pass expansion avoids double-expansion.
    let long_single = format!("[paste #1 +3 lines] {}", "x".repeat(1005));
    paste_into_composer(&mut app, &long_single);
    assert!(app.input.text().contains("[paste #2 "));
    assert!(app.input.text().contains(" chars]"));
    assert_eq!(
        app.input.expand_text(),
        format!("{three_lines} {long_single}")
    );

    // 4. Setting `pasteCollapseLines = 0` disables paste folding completely.
    app.input.clear();
    app.ui_settings.paste_collapse_lines = 0;
    paste_into_composer(&mut app, &twelve_lines);
    assert_eq!(app.input.text(), twelve_lines);
    assert!(app.input.paste_expand_hint().is_none());
}
