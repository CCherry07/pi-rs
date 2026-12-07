use super::*;

#[test]
fn trust_prompt_replaces_chat_and_applies_the_selected_option() {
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

    let screen = render_app(&app, 100, 24);

    assert!(screen.contains("Trust project folder?"));
    assert!(screen.contains("→ Trust"));
    assert!(!screen.contains("把插件 reload"));
    assert!(handle_trust_prompt_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut app,
        &service,
    ));
    assert!(app.trust_prompt.is_none());
    assert_eq!(
        service.evaluate(&project).unwrap(),
        pi_coding::ProjectTrustEvaluation::Known(true)
    );
}

#[test]
fn multiline_command_results_are_added_to_the_transcript() {
    let mut app = demo_app();

    app.update(AppMessage::EffectCompleted(EffectDone {
        epoch: app.epoch,
        status: Ok("Session Info\n\nID: session-1".to_string()),
        refresh_transcript: false,
    }));

    assert_eq!(
        app.transcript.last(),
        Some(&TranscriptItem::Notice(
            "Session Info\n\nID: session-1".to_string()
        ))
    );
    assert_eq!(app.status, "Ready");
}

#[test]
fn common_session_commands_are_suggested_with_pi_compatible_arguments() {
    let plugin_commands = [
        CommandSpec {
            name: "export".to_string(),
            description: "Export session".to_string(),
            argument_hint: Some("[file]".to_string()),
        },
        CommandSpec {
            name: "import".to_string(),
            description: "Import session".to_string(),
            argument_hint: Some("<file.jsonl>".to_string()),
        },
        CommandSpec {
            name: "share".to_string(),
            description: "Share session".to_string(),
            argument_hint: None,
        },
    ];
    let suggestions = command_suggestions("/", &plugin_commands);

    let compact = suggestions
        .iter()
        .find(|suggestion| suggestion.invocation == "/compact")
        .unwrap();
    assert_eq!(compact.argument_hint.as_deref(), Some("[instructions]"));
    assert!(suggestions.iter().any(|item| item.invocation == "/name"));
    assert!(suggestions.iter().any(|item| item.invocation == "/session"));
    assert!(suggestions.iter().any(|item| item.invocation == "/copy"));
    assert!(suggestions.iter().any(|item| item.invocation == "/fork"));
    assert!(suggestions.iter().any(|item| item.invocation == "/clone"));
    assert!(suggestions.iter().any(|item| item.invocation == "/tree"));
    assert!(suggestions.iter().any(|item| item.invocation == "/export"));
    assert!(suggestions.iter().any(|item| item.invocation == "/import"));
    assert!(suggestions.iter().any(|item| item.invocation == "/share"));
}

#[test]
fn help_text_is_a_readable_multiline_command_list() {
    let help = builtin_help_text(&[]);

    assert!(help.starts_with("Commands\n\n"));
    assert!(help.lines().any(|line| line.starts_with("- `/new [path]`")));
    assert!(help.lines().any(|line| line.starts_with("- `/help`")));
    assert!(help.lines().any(|line| line.starts_with("- `!cmd`")));
    assert!(help.lines().count() > 10);
}

#[tokio::test]
async fn image_attachments_reach_provider_and_storage_in_each_frontend() {
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};

    for mode in ["tui", "print", "json"] {
        let directory = tempfile::tempdir().unwrap();
        let png = pi_media::image::encode_rgba_png(1, 1, vec![1, 2, 3, 255]).unwrap();
        std::fs::write(directory.path().join("a.png"), png).unwrap();
        let input = crate::modes::input::prepare_input(
            &["@a.png".to_string(), "inspect".to_string()],
            None,
            directory.path(),
            &pi_media::image::ImagePolicy::default(),
        )
        .unwrap()
        .unwrap();
        let image = input.images()[0].clone();
        let plugin = Arc::new(ScriptedProviderPlugin::scripted([ScriptedTurn::Text(
            "done".to_string(),
        )]));
        let provider = plugin.provider();
        let sessions = MultiSessionManager::new(move |_request: SessionGenerationRequest| {
            let plugin = plugin.clone();
            async move {
                let runtime = pi_runtime::PiRuntime::builder()
                    .provider_arc(plugin)
                    .agent_options(pi_agent::AgentOptions {
                        provider_id: ProviderId::new("scripted"),
                        model_id: ModelId::new("test"),
                        ..pi_agent::AgentOptions::default()
                    })
                    .system_prompt(pi_runtime::SystemPrompt::Final("test".to_string()))
                    .build()?;
                Ok(PreparedSessionGeneration::new(
                    runtime,
                    AgentSessionOptions::default(),
                ))
            }
        });
        let path = directory.path().join("session.jsonl");
        let handle = sessions
            .create_session(
                pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_coding::jsonl_session_options(&path),
                    directory.path(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let session = handle.current();
        assert!(!path.exists());
        match mode {
            "tui" => {
                run_effect(&handle, &session, input, EffectMode::Submit)
                    .await
                    .unwrap();
            }
            "print" => crate::modes::print::run_print(handle.clone(), input)
                .await
                .unwrap(),
            "json" => crate::modes::json::run_json(handle.clone(), input)
                .await
                .unwrap(),
            _ => unreachable!(),
        }
        let requests = provider.requests();
        assert_eq!(requests.len(), 1, "{mode}");
        assert!(matches!(&requests[0].messages[0], Message::User(user) if
            user.content.iter().any(|block| matches!(block, ContentBlock::Image(actual) if actual == &image))));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains(&image.data)
        );
        let document = session.history().load().unwrap();
        assert!(
            matches!(document.messages()[0].as_standard(), Some(Message::User(user)) if
            user.content.iter().any(|block| matches!(block, ContentBlock::Image(actual) if actual == &image)))
        );
        sessions.shutdown().await.unwrap();
    }
}

#[test]
fn image_path_paste_edits_at_cursor_and_respects_focused_views() {
    let mut app = demo_app();
    app.input.set_text("look: ");
    assert!(can_paste_to_composer(&app));
    paste_into_composer(&mut app, "/tmp/pi-clipboard-test.png");
    assert_eq!(app.input.text(), "look: /tmp/pi-clipboard-test.png");
    app.push_bottom_view(BottomPaneView::Model);
    assert!(!can_paste_to_composer(&app));
    app.pop_bottom_view();
    assert!(can_paste_to_composer(&app));
}

#[tokio::test]
async fn name_and_session_commands_use_the_active_session_log() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = MultiSessionManager::new(|_request: SessionGenerationRequest| async move {
        let pi_runtime = pi_runtime::PiRuntime::builder()
            .provider(
                pi_plugin_openai::OpenAiCompatiblePlugin::new(
                    pi_plugin_openai::OpenAiCompatibleConfig::without_api_key(
                        "https://example.invalid/v1",
                    ),
                )
                .unwrap(),
            )
            .agent_options(pi_agent::AgentOptions {
                provider_id: ProviderId::new("openai-compatible"),
                ..pi_agent::AgentOptions::default()
            })
            .system_prompt(pi_runtime::SystemPrompt::Final("test".to_string()))
            .build()?;
        Ok(PreparedSessionGeneration::new(
            pi_runtime,
            AgentSessionOptions::default(),
        ))
    });
    let runtime = sessions
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(directory.path().join("session.jsonl")),
                directory.path(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let session = runtime.current();

    let named = run_effect(
        &runtime,
        &session,
        "/name release polish".to_string(),
        EffectMode::Submit,
    )
    .await
    .unwrap();
    let info = run_effect(
        &runtime,
        &session,
        "/session".to_string(),
        EffectMode::Submit,
    )
    .await
    .unwrap();

    assert_eq!(named, "Session name set: release polish");
    assert_eq!(session.history().name().as_deref(), Some("release polish"));
    assert!(info.contains("Session Info"));
    assert!(info.contains("Name: release polish"));
    assert!(info.contains("Messages: 0"));
    sessions.shutdown().await.unwrap();
}

#[test]
fn copy_command_copies_the_last_completed_assistant_message() {
    let mut app = demo_app();
    app.transcript.push(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "latest answer".to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    });
    let mut clipboard = RecordingClipboard::default();

    assert!(handle_copy_command(&mut app, &mut clipboard));

    assert_eq!(clipboard.text.as_deref(), Some("latest answer"));
    assert_eq!(app.status, "Copied last assistant message to clipboard");
}

#[test]
fn vertical_navigation_prefers_command_suggestions_over_input_history() {
    let mut app = demo_app();
    app.input.set_text("/h");
    app.input_history.record("historic prompt");

    assert!(handle_vertical_navigation(KeyCode::Down, &mut app));
    assert_eq!(app.input.text(), "/h");
    assert!(!app.input_history.is_browsing());
}

#[tokio::test]
async fn slash_commands_do_not_show_working_before_agent_execution() {
    struct Commands;
    #[pi_plugin::plugin]
    impl pi_plugin::Plugin for Commands {
        fn id(&self) -> pi_core::PluginId {
            pi_core::PluginId::new("command-feedback")
        }
        fn register(&self, context: &mut pi_plugin::RegisterContext<'_>) -> pi_plugin::Result<()> {
            context.register_command(Arc::new(LocalCommand(false)))?;
            context.register_command(Arc::new(LocalCommand(true)))
        }
    }
    struct LocalCommand(bool);
    #[async_trait::async_trait]
    impl pi_plugin::Command for LocalCommand {
        fn spec(&self) -> CommandSpec {
            CommandSpec {
                name: if self.0 { "ask" } else { "inspect" }.into(),
                description: "Command feedback fixture".into(),
                argument_hint: None,
            }
        }
        async fn execute(
            &self,
            _: pi_plugin::CommandContext,
            _: String,
        ) -> Result<pi_plugin::CommandOutcome, pi_plugin::CommandError> {
            Ok(if self.0 {
                pi_plugin::CommandOutcome::TransformInput("hello".into())
            } else {
                pi_plugin::CommandOutcome::Handled
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let plugin = Arc::new(pi_test_support::ScriptedProviderPlugin::scripted(
        (0..5).map(|_| pi_test_support::ScriptedTurn::Text("done".into())),
    ));
    let provider = plugin.provider();
    let sessions = MultiSessionManager::new(move |_request: SessionGenerationRequest| {
        let plugin = plugin.clone();
        async move {
            let runtime = pi_runtime::PiRuntime::builder()
                .provider_arc(plugin)
                .plugin(Commands)
                .agent_options(pi_agent::AgentOptions {
                    provider_id: ProviderId::new("scripted"),
                    model_id: ModelId::new("test"),
                    ..pi_agent::AgentOptions::default()
                })
                .system_prompt(pi_runtime::SystemPrompt::Final("test".into()))
                .build()?;
            Ok(PreparedSessionGeneration::new(
                runtime,
                AgentSessionOptions::default(),
            ))
        }
    });
    let handle = sessions
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(directory.path().join("session.jsonl")),
                directory.path(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let session = handle.current();
    let (trust, _) = ProjectTrustService::new(
        &directory.path().join("agent"),
        Some(false),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut clipboard = RecordingClipboard::default();

    for from_editor in [true, false] {
        for (input, starts_agent) in [
            ("/help", false),
            ("/session", false),
            ("/inspect", false),
            ("/ask", true),
            ("hello", true),
        ] {
            let mut app = App::new(&session, &session.snapshot());
            let mut events = session.subscribe().events;
            let requests_before = provider.requests().len();
            if from_editor {
                app.input.set_text(input);
                submit_editor(
                    &mut app,
                    &session,
                    &handle,
                    &trust,
                    &sender,
                    &mut clipboard,
                    EffectMode::Submit,
                );
            } else {
                spawn_effect(
                    &mut app,
                    session.clone(),
                    handle.clone(),
                    input,
                    EffectMode::Submit,
                    sender.clone(),
                );
            }
            let screen = render_app(&app, 100, 24);
            let immediate_feedback = input == "hello";
            assert_eq!(
                screen.contains("Working"),
                immediate_feedback,
                "{input}, from_editor={from_editor}:\n{screen}"
            );
            assert_eq!(app.awaiting_assistant, immediate_feedback, "{input}");
            assert_eq!(app.has_active_animation(), immediate_feedback, "{input}");
            let done = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(done.status.is_ok(), "{:?}", done.status);
            let mut saw_agent_start = false;
            while let Ok(event) = events.try_recv() {
                let is_start = matches!(
                    &event.event,
                    AgentSessionEvent::Agent(event) if matches!(event.as_ref(), AgentEvent::AgentStart)
                );
                app.apply_session_event(event.event);
                if is_start {
                    saw_agent_start = true;
                    assert!(
                        render_app(&app, 100, 24).contains("Working"),
                        "{input} should show actual agent work"
                    );
                    assert!(app.has_active_animation());
                }
            }
            assert_eq!(saw_agent_start, starts_agent, "{input}");
            assert_eq!(
                provider.requests().len() - requests_before,
                usize::from(starts_agent),
                "{input}"
            );
            app.update(AppMessage::EffectCompleted(done));
            app.sync_snapshot(&session.snapshot());
            assert!(!render_app(&app, 100, 24).contains("Working..."), "{input}");
        }
    }

    let mut app = App::new(&session, &session.snapshot());
    app.apply_agent_event(AgentEvent::AgentStart);
    let started_at = app.working_started_at;
    let status = app.status.clone();
    app.input.set_text("/help");
    submit_editor(
        &mut app,
        &session,
        &handle,
        &trust,
        &sender,
        &mut clipboard,
        EffectMode::Submit,
    );
    assert_eq!(
        app.working_started_at, started_at,
        "commands must not restart an existing timer"
    );
    assert_eq!(app.status, status);
    assert!(app.has_active_animation());
    assert!(receiver.recv().await.unwrap().status.is_ok());

    let mut app = App::new(&session, &session.snapshot());
    let prompt = SessionInput::new("/help").with_images([pi_core::ImageContent {
        data: "fixture".into(),
        mime_type: "image/png".into(),
    }]);
    spawn_effect(
        &mut app,
        session.clone(),
        handle.clone(),
        prompt,
        EffectMode::Submit,
        sender.clone(),
    );
    assert!(render_app(&app, 100, 24).contains("Working"));
    assert!(receiver.recv().await.unwrap().status.is_ok());
    assert_eq!(
        provider.requests().len(),
        5,
        "image-bearing startup input remains a prompt"
    );
    sessions.shutdown().await.unwrap();
}

#[test]
fn bottom_pane_view_replaces_the_composer_without_losing_its_draft() {
    let mut app = demo_app();
    app.input.set_text("draft that must survive");
    app.model_specs = vec![ModelSpec::new("custom", "alpha", "Alpha", "test")];
    app.push_bottom_view(BottomPaneView::Model);

    let areas = ui_areas(Rect::new(0, 0, 80, 20), &app);
    let screen = render_app(&app, 80, 20);

    assert!(areas.context.is_empty());
    // Footer remains visible underneath inline DynamicBorder selectors (matching legacy/pi).
    assert!(!areas.footer.is_empty());
    assert!(screen.contains("Select model"));
    assert!(screen.contains("Search models..."));
    assert!(!screen.contains("draft that must survive"));
    app.pop_bottom_view();
    assert_eq!(app.input.text(), "draft that must survive");
}

#[test]
fn login_and_logout_commands_open_provider_specific_pickers() {
    let mut app = demo_app();
    app.login_providers = vec![
        AuthProviderInfo {
            id: "anthropic".to_string(),
            supports_oauth: true,
            stored_kind: Some("oauth"),
        },
        AuthProviderInfo {
            id: "private-gateway".to_string(),
            supports_oauth: false,
            stored_kind: None,
        },
    ];
    app.logout_providers = vec![app.login_providers[0].clone()];

    assert!(activate_bottom_view_for_command(&mut app, "/login"));
    assert_eq!(app.active_bottom_view(), Some(BottomPaneView::Login));
    let login = render_app(&app, 90, 20);
    assert!(login.contains("Select provider to configure"));
    assert!(login.contains("anthropic"));
    assert!(login.contains("[subscription/API key]"));
    assert!(login.contains("oauth configured"));
    assert!(login.contains("private-gateway"));
    assert!(login.contains("[API key]"));
    assert!(login.contains("not configured"));

    app.pop_bottom_view();
    assert!(activate_bottom_view_for_command(&mut app, "/logout"));
    assert_eq!(app.active_bottom_view(), Some(BottomPaneView::Logout));
    let logout = render_app(&app, 90, 20);
    assert!(logout.contains("Select provider to log out"));
    assert!(logout.contains("stored oauth"));
}

#[test]
fn auth_commands_only_queue_known_or_stored_providers() {
    let mut app = demo_app();
    app.login_providers = vec![AuthProviderInfo {
        id: "openai-codex".to_string(),
        supports_oauth: true,
        stored_kind: None,
    }];
    app.logout_providers = vec![AuthProviderInfo {
        id: "anthropic".to_string(),
        supports_oauth: true,
        stored_kind: Some("oauth"),
    }];

    assert_eq!(
        auth_request_for_input(&app, "/login OPENAI-CODEX").unwrap(),
        Some(AuthRequest {
            operation: AuthOperation::Login,
            provider: "openai-codex".to_string(),
        })
    );
    assert_eq!(
        auth_request_for_input(&app, "/logout anthropic").unwrap(),
        Some(AuthRequest {
            operation: AuthOperation::Logout,
            provider: "anthropic".to_string(),
        })
    );
    assert_eq!(
        auth_request_for_input(&app, "/logout openai-codex").unwrap_err(),
        "No stored credential for openai-codex"
    );
    assert_eq!(auth_request_for_input(&app, "/login").unwrap(), None);
}

#[test]
fn auth_commands_are_discoverable_from_completion_and_help() {
    let suggestions = command_suggestions("/log", &[]);
    assert_eq!(
        suggestions
            .iter()
            .map(|suggestion| suggestion.invocation.as_str())
            .collect::<Vec<_>>(),
        vec!["/login", "/logout"]
    );
    let help = builtin_help_text(&[]);
    assert!(help.contains("`/login [provider]`"));
    assert!(help.contains("`/logout`"));
}

#[test]
fn selected_completion_row_uses_pi_arrow_and_theme_accent() {
    let mut app = demo_app();
    app.input.set_text("/");
    let backend = TestBackend::new(80, 20);
    let mut terminal = Terminal::new(backend).unwrap();
    let palette = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));

    terminal.draw(|frame| draw(frame, &app, palette)).unwrap();
    let active_theme = app.active_theme(palette.terminal_appearance);
    let expected_accent = active_theme.fg_color(theme::FgToken::Accent).unwrap();

    let buffer = terminal.backend().buffer();
    let (arrow_x, selected_y) =
        find_buffer_position(buffer, 80, 20, "→ /new").expect("selected command with arrow");
    let (selected_x, _) = find_buffer_position(buffer, 80, 20, "/new").expect("selected command");
    let (description_x, description_y) =
        find_buffer_position(buffer, 80, 20, "new session").expect("selected description");
    let (plain_x, plain_y) =
        find_buffer_position(buffer, 80, 20, "/resume").expect("plain command");

    assert_eq!(buffer[(arrow_x, selected_y)].fg, expected_accent);
    assert_eq!(buffer[(selected_x, selected_y)].fg, expected_accent);
    assert_eq!(buffer[(description_x, description_y)].fg, expected_accent);
    assert!(
        !buffer[(selected_x, selected_y)]
            .modifier
            .contains(Modifier::BOLD),
        "legacy/pi autocomplete selection uses theme Accent without bold"
    );
    assert_ne!(buffer[(plain_x, plain_y)].fg, expected_accent);
}

#[test]
fn skill_palette_never_shortens_the_skill_name_with_an_ellipsis() {
    let mut app = demo_app();
    app.command_specs = vec![CommandSpec {
        name: "skill:a-very-long-skill-name".to_string(),
        description: "A description that may be shortened instead".to_string(),
        argument_hint: Some("[task]".to_string()),
    }];
    app.input.set_text("/skill:");

    let screen = render_app(&app, 42, 12);

    assert!(screen.contains("/skill:a-very-long-skill-name"));
    assert!(!screen.contains("/skill:a-very-long-s…"));
}

#[test]
fn skill_prefix_exposes_discovered_skill_commands() {
    let specs = vec![CommandSpec {
        name: "skill:code-review".to_string(),
        description: "Review the current changes".to_string(),
        argument_hint: Some("[task]".to_string()),
    }];
    let suggestions = command_suggestions("/skill:", &specs);
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].invocation, "/skill:code-review");
    assert_eq!(suggestions[0].description, "Review the current changes");

    let mut app = demo_app();
    app.input.set_text("/skill:");
    let screen = render_app(&app, 100, 24);
    assert!(screen.contains("/skill:code-review"));
    assert!(screen.contains("Review changes against repository standards"));
    assert!(!screen.contains("↑↓ select"));
    complete_selected_command(&mut app);
    assert_eq!(app.input.text(), "/skill:code-review ");
}

#[test]
fn command_selection_moves_and_wraps() {
    let mut app = demo_app();
    app.input.set_text("/");
    let suggestion_count = command_suggestions(&app.input.text(), &app.command_specs).len();

    move_command_selection(&mut app, -1);
    assert_eq!(
        app.command_palette.borrow().selected(),
        Some(suggestion_count - 1)
    );

    move_command_selection(&mut app, 1);
    assert_eq!(app.command_palette.borrow().selected(), Some(0));

    move_command_selection(&mut app, 1);
    assert_eq!(app.command_palette.borrow().selected(), Some(1));
}

#[test]
fn completion_uses_the_selected_command() {
    let mut app = demo_app();
    app.input.set_text("/");
    let suggestions = suggestions_for_app(&app);
    let reload = suggestions
        .iter()
        .position(|suggestion| suggestion.invocation == "/reload")
        .unwrap();
    app.command_palette
        .get_mut()
        .reconcile_len(suggestions.len());
    app.command_palette.get_mut().select(reload);

    assert!(complete_selected_command(&mut app));
    assert_eq!(app.input.text(), "/reload");
    assert_eq!(app.command_palette.borrow().selected(), Some(0));
}

#[test]
fn command_panel_scrolls_to_keep_the_selection_visible() {
    let mut app = demo_app();
    app.command_specs = (0..12)
        .map(|index| CommandSpec {
            name: format!("custom:command-{index}"),
            description: format!("Custom command number {index}"),
            argument_hint: None,
        })
        .collect();
    app.input.set_text("/custom:");
    app.command_palette.get_mut().reconcile_len(12);
    app.command_palette.get_mut().select(8);

    let screen = render_app(&app, 100, 24);

    assert!(screen.contains("→ /custom:command-8"));
    assert!(!screen.contains("/custom:command-0"));
    assert!(screen.contains("(9/12)"));
    assert!(!screen.contains("↑↓ select"));
}

#[test]
fn at_file_autocomplete_and_tab_path_completion_resolve_workspace_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.path().join("README.md"), "# Demo\n").unwrap();

    let mut app = demo_app();
    app.cwd = dir.path().display().to_string();
    app.input.set_text("check @mai");
    let suggestions = suggestions_for_app(&app);
    assert!(
        suggestions
            .iter()
            .any(|s| s.label.as_deref() == Some("src/main.rs"))
    );
    assert!(complete_selected_command(&mut app));
    assert_eq!(app.input.text(), "check @src/main.rs ");

    app.input.set_text("read src/ma");
    assert!(complete_selected_command(&mut app));
    assert_eq!(app.input.text(), "read src/main.rs ");
}

#[tokio::test]
async fn app_reads_skill_commands_from_the_active_runtime_generation() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = pi_runtime::PiRuntime::builder()
        .provider(
            pi_plugin_openai::OpenAiCompatiblePlugin::new(
                pi_plugin_openai::OpenAiCompatibleConfig::without_api_key(
                    "https://example.invalid/v1",
                ),
            )
            .unwrap(),
        )
        .plugin(pi_plugin_skills::SkillsPlugin::from_skills([
            pi_plugin_skills::SkillInfo::from_file(
                "runtime-skill",
                "Loaded by the active runtime",
                directory.path().join("runtime-skill/SKILL.md"),
                "runtime body",
            ),
        ]))
        .agent_options(pi_agent::AgentOptions {
            provider_id: pi_core::ProviderId::new("openai-compatible"),
            ..pi_agent::AgentOptions::default()
        })
        .build()
        .unwrap();
    let session = AgentSession::create_with_spec(
        runtime,
        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
            directory.path().join("session.jsonl"),
        ),
        Default::default(),
    )
    .await
    .unwrap();

    let app = App::new(&session, &session.snapshot());
    let suggestions = command_suggestions("/skill:", &app.command_specs);

    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].invocation, "/skill:runtime-skill");
    assert_eq!(suggestions[0].description, "Loaded by the active runtime");
    session.shutdown().await;
}

#[test]
fn slash_command_autocomplete_prefixes_non_builtin_source_tags_like_legacy_pi() {
    let mut app = demo_app();
    let specs = vec![
        CommandSpec {
            name: "proj".to_string(),
            description: "Project review".to_string(),
            argument_hint: Some("<file>".to_string()),
        },
        CommandSpec {
            name: "user-cmd".to_string(),
            description: "User helper".to_string(),
            argument_hint: None,
        },
        CommandSpec {
            name: "cli-cmd".to_string(),
            description: String::new(),
            argument_hint: None,
        },
        CommandSpec {
            name: "pkg-npm".to_string(),
            description: "From npm".to_string(),
            argument_hint: None,
        },
        CommandSpec {
            name: "pkg-git".to_string(),
            description: "From git".to_string(),
            argument_hint: None,
        },
        CommandSpec {
            name: "features".to_string(),
            description: "Built-in plugin command".to_string(),
            argument_hint: None,
        },
    ];
    let catalog = vec![
        pi_plugin::CommandCatalogEntry {
            spec: specs[0].clone(),
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/repo/.pi/prompts/proj.md".to_string(),
                    source: "auto".to_string(),
                    scope: pi_plugin::CommandSourceScope::Project,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some("/repo/.pi".to_string()),
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: specs[1].clone(),
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/home/.pi/agent/prompts/user-cmd.md".to_string(),
                    source: "auto".to_string(),
                    scope: pi_plugin::CommandSourceScope::User,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some("/home/.pi/agent".to_string()),
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: specs[2].clone(),
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/tmp/cli-cmd.md".to_string(),
                    source: "cli".to_string(),
                    scope: pi_plugin::CommandSourceScope::Temporary,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some("/tmp".to_string()),
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: specs[3].clone(),
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/pkg/prompts/pkg-npm.md".to_string(),
                    source: "npm:@acme/prompts".to_string(),
                    scope: pi_plugin::CommandSourceScope::User,
                    origin: pi_plugin::CommandSourceOrigin::Package,
                    base_dir: Some("/pkg".to_string()),
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: specs[4].clone(),
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/git/prompts/pkg-git.md".to_string(),
                    source: "git:github.com/acme/prompts@v1".to_string(),
                    scope: pi_plugin::CommandSourceScope::Project,
                    origin: pi_plugin::CommandSourceOrigin::Package,
                    base_dir: Some("/git".to_string()),
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: specs[5].clone(),
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Extension,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "builtin:features".to_string(),
                    source: "builtin".to_string(),
                    scope: pi_plugin::CommandSourceScope::Temporary,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
            },
        },
    ];
    app.command_specs = specs;
    app.command_catalog = catalog;
    app.input.set_text("/");

    let suggestions = suggestions_for_app(&app);
    let desc = |invocation: &str| {
        suggestions
            .iter()
            .find(|s| s.invocation == invocation)
            .unwrap()
            .description
            .clone()
    };

    // Built-in TUI commands and built-in Rust plugin commands stay untagged.
    assert_eq!(desc("/new"), "new session");
    assert_eq!(desc("/features"), "Built-in plugin command");
    // Non-builtin commands show [p], [u], [t], [u:npm:...], [p:git:...].
    assert_eq!(desc("/proj"), "[p] Project review");
    assert_eq!(desc("/user-cmd"), "[u] User helper");
    assert_eq!(desc("/cli-cmd"), "[t]");
    assert_eq!(desc("/pkg-npm"), "[u:npm:@acme/prompts] From npm");
    assert_eq!(
        desc("/pkg-git"),
        "[p:git:github.com/acme/prompts@v1] From git"
    );

    // Rendering /proj shows both the [p] source tag and completes with argument-hint trailing space.
    app.input.set_text("/proj");
    let screen = render_app(&app, 100, 20);
    assert!(screen.contains("/proj"));
    assert!(screen.contains("[p] Project review"));
    assert!(complete_selected_command(&mut app));
    assert_eq!(app.input.text(), "/proj ");
}

#[test]
fn enable_skill_commands_setting_only_toggles_interactive_autocomplete_visibility() {
    let mut app = demo_app();
    let skill_spec = CommandSpec {
        name: "skill:code-review".to_string(),
        description: "Review code".to_string(),
        argument_hint: Some("[task]".to_string()),
    };
    let ext_skill_spec = CommandSpec {
        name: "skill:ext-owned".to_string(),
        description: "Extension command with skill prefix".to_string(),
        argument_hint: None,
    };
    let prompt_spec = CommandSpec {
        name: "check".to_string(),
        description: "Prompt template".to_string(),
        argument_hint: None,
    };
    app.command_specs = vec![
        skill_spec.clone(),
        ext_skill_spec.clone(),
        prompt_spec.clone(),
    ];
    app.command_catalog = vec![
        pi_plugin::CommandCatalogEntry {
            spec: skill_spec,
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Skill,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/project/.pi/skills/code-review/SKILL.md".to_string(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::Project,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some("/project/.pi/skills".to_string()),
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: ext_skill_spec,
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Extension,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/project/.pi/extensions/ext.ts".to_string(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::Project,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
            },
        },
        pi_plugin::CommandCatalogEntry {
            spec: prompt_spec,
            metadata: pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: pi_plugin::CommandSourceInfo {
                    path: "/project/.pi/prompts/check.md".to_string(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::Project,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some("/project/.pi/prompts".to_string()),
                    changelog_path: None,
                },
            },
        },
    ];

    app.input.set_text("/skill:");
    app.ui_settings.enable_skill_commands = true;
    let enabled_names: Vec<String> = suggestions_for_app(&app)
        .into_iter()
        .map(|s| s.invocation)
        .collect();
    assert_eq!(
        enabled_names,
        vec!["/skill:code-review", "/skill:ext-owned"]
    );

    // Toggling off hides CommandSource::Skill immediately while keeping Extension commands visible.
    app.ui_settings.enable_skill_commands = false;
    let disabled_names: Vec<String> = suggestions_for_app(&app)
        .into_iter()
        .map(|s| s.invocation)
        .collect();
    assert_eq!(disabled_names, vec!["/skill:ext-owned"]);

    app.input.set_text("/check");
    assert!(
        suggestions_for_app(&app)
            .iter()
            .any(|s| s.invocation == "/check")
    );
}

#[test]
fn live_usage_counts_entries_and_detached_adjustments_once() {
    let mut app = demo_app();
    app.session_tokens = 0;
    let mut tool_usage = billed_usage(20, 5, 6, 7);
    tool_usage.total_tokens = 0;
    app.apply_session_event(AgentSessionEvent::EntryAppended {
        origin: pi_session::EntryAppendOrigin::Agent,
        entry: Arc::new(SessionRecord {
            id: "tool-entry".to_string(),
            seq: 1,
            parent_id: None,
            timestamp_ms: 2,
            entry: Arc::new(SessionEntry::message(agent_message(Message::tool_result(
                pi_core::ToolResultMessage {
                    duration_ms: None,
                    tool_call_id: ToolCallId::new("metered-call"),
                    tool_name: "metered".to_string(),
                    content: vec![ContentBlock::Text(pi_core::TextContent::new("result"))],
                    details: None,
                    usage: Some(tool_usage),
                    added_tool_names: None,
                    is_error: false,
                    timestamp_ms: 2,
                },
            )))),
            raw: None,
        }),
    });
    let compaction = CompactionEntry {
        first_kept_entry_id: None,
        from_hook: None,
        system_message: None,
        retained_entry_ids: Vec::new(),
        summary: "summary".to_string(),
        retained_tail: Vec::new(),
        tokens_before: 1_000,
        details: None,
        usage: Some(billed_usage(30, 8, 9, 10)),
    };
    app.apply_session_event(AgentSessionEvent::EntryAppended {
        origin: pi_session::EntryAppendOrigin::Explicit,
        entry: Arc::new(SessionRecord {
            id: "compaction-entry".to_string(),
            seq: 2,
            parent_id: Some("tool-entry".to_string()),
            timestamp_ms: 3,
            entry: Arc::new(SessionEntry::Compaction(compaction.clone())),
            raw: None,
        }),
    });
    app.apply_session_event(AgentSessionEvent::CompactionEnd {
        estimated_tokens_after: None,
        reason: pi_session::CompactionReason::Manual,
        result: Some(Arc::new(SessionRecord {
            id: "compaction-entry".to_string(),
            seq: 2,
            parent_id: Some("tool-entry".to_string()),
            timestamp_ms: 3,
            entry: Arc::new(SessionEntry::Compaction(compaction)),
            raw: None,
        })),
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    app.apply_session_event(AgentSessionEvent::UsageRecorded {
        usage: billed_usage(2, 3, 4, 5),
    });

    assert_eq!(app.session_tokens, 109);
    assert_eq!(app.context_tokens, None);
    app.input.clear();
    app.queue = QueueSnapshot::default();
    let screen = render_app(&app, 100, 14);
    assert!(screen.contains("? (auto)"), "{screen}");
}

#[tokio::test]
async fn resumed_app_restores_all_entry_usage_and_unknown_compacted_context() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("session.jsonl");
    let log = pi_session_jsonl::create_jsonl(
        &path,
        pi_coding::SessionHeaderWorkspaceExt::with_cwd(
            SessionHeader::new("usage-resume"),
            directory.path(),
        )
        .unwrap(),
    )
    .unwrap();
    let assistant = Message::assistant(pi_core::AssistantMessage {
        duration_ms: None,
        thinking_level: None,
        provider_thinking_level: None,
        content: vec![ContentBlock::Text(pi_core::TextContent::new("answer"))],
        api: "openai-completions".to_string(),
        provider: ProviderId::new("openai-compatible"),
        model: ModelId::new("default"),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: billed_usage(10, 2, 3, 4),
        stop_reason: StopReason::Stop,
        error_message: None,
        deferred: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp_ms: 2,
    });
    log.append_message(Message::User(pi_core::UserMessage::text("hello", 1)))
        .unwrap();
    log.append_message(assistant.clone()).unwrap();
    log.append_message(Message::tool_result(pi_core::ToolResultMessage {
        duration_ms: None,
        tool_call_id: ToolCallId::new("metered-call"),
        tool_name: "metered".to_string(),
        content: vec![ContentBlock::Text(pi_core::TextContent::new("result"))],
        details: None,
        usage: Some(billed_usage(20, 5, 6, 7)),
        added_tool_names: None,
        is_error: false,
        timestamp_ms: 3,
    }))
    .unwrap();
    log.append(SessionEntry::Compaction(CompactionEntry {
        first_kept_entry_id: None,
        from_hook: None,
        system_message: None,
        retained_entry_ids: Vec::new(),
        summary: "summary".to_string(),
        retained_tail: vec![agent_message(assistant.clone())],
        tokens_before: 10_000,
        details: None,
        usage: Some(billed_usage(30, 8, 9, 10)),
    }))
    .unwrap();
    drop(log);

    let runtime = pi_runtime::PiRuntime::builder()
        .provider(
            pi_plugin_openai::OpenAiCompatiblePlugin::new(
                pi_plugin_openai::OpenAiCompatibleConfig::without_api_key(
                    "https://example.invalid/v1",
                ),
            )
            .unwrap(),
        )
        .agent_options(pi_agent::AgentOptions {
            provider_id: ProviderId::new("openai-compatible"),
            ..pi_agent::AgentOptions::default()
        })
        .system_prompt(pi_runtime::SystemPrompt::Final("test".to_string()))
        .build()
        .unwrap();
    let session = AgentSession::open_store(
        runtime,
        pi_session_jsonl::open_jsonl_handle(&path).unwrap(),
        Default::default(),
    )
    .await
    .unwrap();

    let mut app = App::new(&session, &session.snapshot());

    assert_eq!(app.session_tokens, 114);
    assert_eq!(app.context_tokens, None);
    let mut stale_snapshot = session.snapshot();
    stale_snapshot.agent.messages = Arc::new(vec![assistant]);
    app.sync_snapshot(&stale_snapshot);
    assert_eq!(app.context_tokens, None);
    session.shutdown().await;
}

#[tokio::test]
async fn model_command_opens_models_from_the_active_runtime_registry() {
    let directory = tempfile::tempdir().unwrap();
    let models_path = directory.path().join("models.json");
    std::fs::write(
        &models_path,
        r#"{
          "providers": {
            "custom": {
              "baseUrl": "https://example.invalid/v1",
              "api": "openai-completions",
              "apiKey": "test-key",
              "models": [
                { "id": "alpha", "name": "Alpha Registered" },
                { "id": "beta", "name": "Beta Registered" }
              ]
            }
          }
        }"#,
    )
    .unwrap();
    let runtime = pi_runtime::PiRuntime::builder()
        .provider(
            pi_plugin_models::ModelsPlugin::load(pi_plugin_models::ModelsPluginOptions::new(
                &models_path,
            ))
            .unwrap(),
        )
        .agent_options(pi_agent::AgentOptions {
            provider_id: ProviderId::new("custom"),
            model_id: ModelId::new("alpha"),
            ..pi_agent::AgentOptions::default()
        })
        .system_prompt(pi_runtime::SystemPrompt::Final("test".to_string()))
        .build()
        .unwrap();
    let session = AgentSession::create_with_spec(
        runtime,
        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
            directory.path().join("session.jsonl"),
        ),
        Default::default(),
    )
    .await
    .unwrap();
    let mut app = App::new(&session, &session.snapshot());
    app.input.set_text("/model");
    assert!(activate_bottom_view_for_command(&mut app, "/model"));

    let screen = render_app(&app, 100, 24);

    assert!(screen.contains("Select model"));
    assert!(screen.contains("custom/alpha"));
    assert!(screen.contains("Alpha Registered"));
    assert!(screen.contains("custom/beta"));
    assert!(screen.contains("Beta Registered"));
    assert!(screen.contains("Model Name:"));
    assert!(screen.contains("enter"));
    assert!(screen.contains("esc"));
    session.shutdown().await;
}

#[test]
fn resume_catalog_discovers_session_information_for_the_current_cwd() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = directory.path().join("sessions");
    let cwd = directory.path().join("workspace");
    let other_cwd = directory.path().join("other-workspace");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&other_cwd).unwrap();

    let current_path = sessions.join("current.jsonl");
    let current = pi_session_jsonl::create_jsonl(
        &current_path,
        pi_coding::SessionHeaderWorkspaceExt::with_cwd(
            pi_session::SessionHeader::new("current"),
            &cwd,
        )
        .unwrap(),
    )
    .unwrap();
    current
        .append_message(Message::User(pi_core::UserMessage::text(
            "Current conversation",
            0,
        )))
        .unwrap();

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
            "Fix the resume selector",
            0,
        )))
        .unwrap();
    previous
        .set_name(Some("Resume polish".to_string()))
        .unwrap();

    pi_session_jsonl::create_jsonl(
        sessions.join("other.jsonl"),
        pi_coding::SessionHeaderWorkspaceExt::with_cwd(
            pi_session::SessionHeader::new("other"),
            &other_cwd,
        )
        .unwrap(),
    )
    .unwrap();

    let choices = discover_session_choices(&current_path, &cwd);

    assert_eq!(choices.len(), 2);
    assert!(choices.iter().any(|choice| choice.current));
    let previous = choices
        .iter()
        .find(|choice| choice.id == "previous")
        .unwrap();
    assert_eq!(previous.name.as_deref(), Some("Resume polish"));
    assert_eq!(previous.first_message, "Fix the resume selector");
    assert_eq!(previous.message_count, 1);
    assert_eq!(previous.path, previous_path);
}

#[test]
fn resume_session_catalog_isolates_same_cwd_workspace_presets_and_shows_all_on_toggle() {
    use crate::tui::session_catalog::discover_session_choices_for_workspace;

    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let cwd = root.join("repo");
    let sessions = root.join("agent/sessions");
    let review_dir = sessions.join("--workspace-review--");
    let impl_dir = sessions.join("--workspace-impl--");
    let cwd_dir = sessions.join("--plain-repo--");
    for dir in [&cwd, &review_dir, &impl_dir, &cwd_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let review_path = review_dir.join("review.jsonl");
    let impl_path = impl_dir.join("impl.jsonl");
    let plain_path = cwd_dir.join("plain.jsonl");

    let write_session = |path: &PathBuf, id: &str, preset: Option<&str>| {
        let mut header = pi_coding::SessionHeaderWorkspaceExt::with_cwd(
            pi_session::SessionHeader::new(id),
            &cwd,
        )
        .unwrap();
        if let Some(preset) = preset {
            let encoded = std::sync::Arc::from(
                serde_json::value::to_raw_value(&serde_json::json!(preset)).unwrap(),
            );
            header
                .set_metadata_field("pi-rs.workspace-preset", Some(encoded))
                .unwrap();
        }
        drop(pi_session_jsonl::create_jsonl(path, header).unwrap());
    };
    write_session(&review_path, "s-review", Some("review"));
    write_session(&impl_path, "s-impl", Some("impl"));
    write_session(&plain_path, "s-plain", None);

    let review_only =
        discover_session_choices_for_workspace(&review_path, &cwd, Some("review"), false);
    assert_eq!(review_only.len(), 1);
    assert_eq!(review_only[0].id, "s-review");
    assert_eq!(review_only[0].workspace_preset.as_deref(), Some("review"));

    let impl_only = discover_session_choices_for_workspace(&impl_path, &cwd, Some("impl"), false);
    assert_eq!(impl_only.len(), 1);
    assert_eq!(impl_only[0].id, "s-impl");

    let plain_only = discover_session_choices_for_workspace(&plain_path, &cwd, None, false);
    assert_eq!(plain_only.len(), 1);
    assert_eq!(plain_only[0].id, "s-plain");
    assert_eq!(plain_only[0].workspace_preset, None);

    let all = discover_session_choices_for_workspace(&review_path, &cwd, Some("review"), true);
    assert_eq!(all.len(), 3);
}

#[test]
fn resume_command_lists_filters_and_applies_session_information() {
    let mut app = demo_app();
    app.session_choices = vec![
        SessionChoice {
            path: PathBuf::from("/tmp/sessions/resume polish.jsonl"),
            id: "resume-polish".to_string(),
            parent_session_id: None,
            cwd: PathBuf::from("/workspace/project"),
            workspace_preset: None,
            name: Some("Resume polish".to_string()),
            first_message: "Improve the session picker".to_string(),
            message_count: 12,
            modified_at_ms: unix_time_ms(),
            current: false,
        },
        SessionChoice {
            path: PathBuf::from("/tmp/sessions/older.jsonl"),
            id: "older".to_string(),
            parent_session_id: None,
            cwd: PathBuf::from("/workspace/project"),
            workspace_preset: None,
            name: None,
            first_message: "Older conversation".to_string(),
            message_count: 4,
            modified_at_ms: 0,
            current: true,
        },
    ];
    app.input.set_text("/resume");
    assert!(activate_bottom_view_for_command(&mut app, "/resume"));

    let screen = render_app(&app, 100, 24);

    assert!(screen.contains("Resume Session"));
    assert!(screen.contains("Resume polish"));
    assert!(screen.contains("Older conversation (current)"));
    assert!(screen.contains("12 msgs"));
    assert!(screen.contains("enter"));
    assert!(screen.contains("esc"));

    app.pop_bottom_view();
    app.input.set_text("/resume polish");
    let suggestions = suggestions_for_app(&app);
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].label.as_deref(), Some("Resume polish"));
    assert!(
        suggestions[0]
            .description
            .starts_with("resume-polish · now · ")
    );
    assert!(!suggestions[0].description.contains("msgs"));
    assert!(!complete_selected_command_for_enter(&mut app));
    assert_eq!(
        app.input.text(),
        "/resume /tmp/sessions/resume polish.jsonl"
    );
}

#[test]
fn thinking_command_opens_an_option_picker_for_the_current_model() {
    let mut app = demo_app();
    let mut model = ModelSpec::new("openai-compatible", "gpt-5.6-sol", "GPT", "test");
    model.reasoning = true;
    model
        .thinking_level_map
        .insert("max".to_string(), Some("max".to_string()));
    app.model_specs = vec![model];
    app.input.set_text("/thinking");

    assert!(activate_bottom_view_for_command(&mut app, "/thinking"));
    assert_eq!(app.active_bottom_view(), Some(BottomPaneView::Thinking));
    assert_eq!(app.view_selection.borrow().selected(), Some(4));

    let screen = render_app(&app, 80, 20);
    assert!(screen.contains("Select Thinking Level"));
    assert!(screen.contains("No reasoning"));
    assert!(screen.contains("Deep reasoning (~16k tokens)"));
    assert!(screen.contains("Maximum reasoning"));
    assert!(!screen.contains("Extra-high reasoning"));
}

#[test]
fn non_reasoning_model_only_offers_thinking_off() {
    let mut app = demo_app();
    app.model_specs = vec![ModelSpec::new(
        "openai-compatible",
        "gpt-5.6-sol",
        "GPT",
        "test",
    )];

    let choices = app.thinking_choices();

    assert_eq!(choices, vec![THINKING_CHOICES[0]]);
}

#[test]
fn model_selector_filters_and_applies_the_selected_registered_model() {
    let mut app = demo_app();
    app.provider = "custom".to_string();
    app.model = "alpha".to_string();
    app.model_specs = vec![
        ModelSpec::new("custom", "alpha", "Alpha Registered", "openai-completions"),
        ModelSpec::new("custom", "beta", "Beta Registered", "openai-completions"),
    ];
    app.input.set_text("/model beta");

    let suggestions = suggestions_for_app(&app);

    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].invocation, "/model custom/beta");
    assert!(suggestions[0].apply_on_enter);
    assert!(!complete_selected_command_for_enter(&mut app));
    assert_eq!(app.input.text(), "/model custom/beta");
}

#[test]
fn unmatched_command_query_uses_the_generic_empty_state() {
    let mut app = demo_app();
    app.command_specs.clear();
    app.input.set_text("/missing");
    let screen = render_app(&app, 80, 20);
    assert!(screen.contains("No matching commands"));
    assert!(!screen.contains("skill"));
    assert_eq!(
        incomplete_command_status(&app.input.text(), &app.command_specs),
        Some("No matching commands")
    );
}

#[test]
fn command_submission_feedback_is_generic_for_every_registered_prefix() {
    let specs = vec![CommandSpec {
        name: "custom:deploy".to_string(),
        description: "Deploy the project".to_string(),
        argument_hint: None,
    }];

    assert_eq!(
        incomplete_command_status("/custom:", &specs),
        Some("Choose a command · ↑↓ select · Tab complete")
    );
    assert_eq!(incomplete_command_status("/custom:deploy", &specs), None);
}

#[tokio::test]
async fn pi_hotkeys_theme_preview_and_settings_picker_persist_and_revert_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();

    let sessions = pi_session::MultiSessionManager::new(
        |_request: pi_session::SessionGenerationRequest| async move {
            let runtime = pi_runtime::PiRuntime::builder()
                .provider(pi_test_support::ScriptedProviderPlugin::scripted(
                    std::iter::empty::<pi_test_support::ScriptedTurn>(),
                ))
                .agent_options(pi_agent::AgentOptions {
                    provider_id: ProviderId::new("scripted"),
                    model_id: ModelId::new("test"),
                    ..pi_agent::AgentOptions::default()
                })
                .system_prompt(pi_runtime::SystemPrompt::Final("test".into()))
                .build()?;
            Ok(pi_session::PreparedSessionGeneration::new(
                runtime,
                pi_session::AgentSessionOptions::default(),
            ))
        },
    );
    let session_handle = sessions
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(cwd.join("session.jsonl")),
                &cwd,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let session = session_handle.current();
    let (project_trust, _) = ProjectTrustService::new(
        &agent_dir,
        Some(false),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let (sender, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut clipboard = RecordingClipboard::default();

    let mut app = App::new(&session, &session.snapshot());
    app.agent_dir = Some(agent_dir.clone());
    app.appearance.set(TerminalAppearance::Dark);
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: "Deep internal chain of thought".to_string(),
        text: "Visible final answer".to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();

    // 1. Ctrl+T hides thinking blocks and persists hideThinkingBlock: true.
    assert!(render_app(&app, 90, 14).contains("Deep internal chain of thought"));
    {
        let mut ui = KeyUi {
            clipboard: &mut clipboard,
            transcript_viewport_height: 10,
        };
        handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &mut app,
            &session,
            &session_handle,
            &project_trust,
            &sender,
            &mut ui,
        );
    }
    assert!(app.hide_thinking_block);
    let hidden_screen = render_app(&app, 90, 14);
    assert!(!hidden_screen.contains("Deep internal chain of thought"));
    assert!(hidden_screen.contains("Thinking..."));
    let saved = std::fs::read_to_string(agent_dir.join("settings.json")).unwrap();
    assert!(saved.contains("\"hideThinkingBlock\": true"), "{saved}");

    // 2. /theme previews live on Down and reverts on Esc without persisting.
    assert!(activate_bottom_view_for_command(&mut app, "/theme"));
    assert_eq!(app.active_bottom_view(), Some(BottomPaneView::Theme));
    let original_theme = app.ui_settings.theme_name.clone();
    controller::handle_bottom_pane_view_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut app,
        &session,
        &session_handle,
        &project_trust,
        &sender,
        &mut clipboard,
    );
    assert_ne!(app.ui_settings.theme_name, original_theme);
    controller::handle_bottom_pane_view_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut app,
        &session,
        &session_handle,
        &project_trust,
        &sender,
        &mut clipboard,
    );
    assert_eq!(app.active_bottom_view(), None);
    assert_eq!(app.ui_settings.theme_name, original_theme);

    // 3. /settings toggles Hide thinking back to false and updates settings.json.
    assert!(activate_bottom_view_for_command(&mut app, "/settings"));
    assert_eq!(app.active_bottom_view(), Some(BottomPaneView::Settings));
    // Move to row index 2 (HideThinking: Theme=0, ThinkingLevel=1, HideThinking=2)
    for _ in 0..2 {
        controller::handle_bottom_pane_view_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut app,
            &session,
            &session_handle,
            &project_trust,
            &sender,
            &mut clipboard,
        );
    }
    controller::handle_bottom_pane_view_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut app,
        &session,
        &session_handle,
        &project_trust,
        &sender,
        &mut clipboard,
    );
    assert!(!app.hide_thinking_block);
    let saved_after = std::fs::read_to_string(agent_dir.join("settings.json")).unwrap();
    assert!(
        !saved_after.contains("\"hideThinkingBlock\": true"),
        "{saved_after}"
    );
}

#[test]
fn resume_scanner_handles_multibyte_cjk_at_128_and_256_byte_boundaries() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(directory.path()).unwrap();
    let sessions = cwd.join("sessions");
    let current_path = sessions.join("current.jsonl");

    // Test every padding length 0..80 so multi-byte UTF-8 ('吗', 3 bytes) lands directly on
    // both the `message_start + 128` slice boundary and the `256` head slice boundary.
    for pad in 0..80 {
        let candidate_path = sessions.join(format!("cjk-{pad}.jsonl"));
        let store = pi_session_jsonl::create_jsonl(
            &candidate_path,
            pi_coding::SessionHeaderWorkspaceExt::with_cwd(
                pi_session::SessionHeader::new(format!("cjk-{pad}")),
                &cwd,
            )
            .unwrap(),
        )
        .unwrap();
        let prefix = "a".repeat(pad);
        let cjk_prompt = format!("{prefix}tui 这部分的功能OK吗？diff信息为啥不在tui中展示呢？");
        store
            .append_message(Message::System(pi_core::SystemMessage::text(
                format!("{prefix}系统提示词检查吗？"),
                1,
            )))
            .unwrap();
        store
            .append_message(Message::User(pi_core::UserMessage::text(&cjk_prompt, 2)))
            .unwrap();
        drop(store);
        use std::io::Write as _;
        let mut raw = std::fs::OpenOptions::new()
            .append(true)
            .open(&candidate_path)
            .unwrap();
        writeln!(
            raw,
            r#"{{"kind":"entry","id":"lbl-{pad}","seq":3,"timestamp":"2026-01-01T00:00:00Z","type":"label","label":"{prefix}标签内容正常吗？测试256字节切片边界对齐"}}"#
        )
        .unwrap();
    }

    let choices = discover_session_choices(&current_path, &cwd);
    assert_eq!(choices.len(), 80);
    assert!(
        choices
            .iter()
            .all(|choice| choice.first_message.contains("OK吗？"))
    );
}

#[test]
fn light_theme_applies_to_transcript_markdown_even_when_terminal_palette_is_unknown() {
    let mut app = demo_app();
    app.show_startup_header = false;
    app.transcript = vec![TranscriptItem::Assistant {
        thinking: String::new(),
        text: concat!(
            "这条。保留文件里的其他绑定：\n\n",
            "```json\n{\n  \"key\": \"shift+enter\"\n}\n```\n\n",
            "保存后，在 VS Code 的集成终端里试一下。"
        )
        .to_string(),
        segments: Vec::new(),
        streaming: false,
        error: None,
    }];
    app.input.clear();
    app.queue = QueueSnapshot::default();

    // Simulate a terminal (such as macOS Terminal.app) that does not answer OSC 11 or set COLORFGBG.
    let unknown_palette = UiPalette::from_background(None);
    assert_eq!(
        unknown_palette.terminal_appearance,
        TerminalAppearance::Dark
    );

    // 1. Default `system` theme on an unknown terminal must use terminal-default foreground
    //    (`Color::Reset`) and no opaque dark code card so both light and dark profiles stay readable.
    app.set_theme_by_name("system", unknown_palette.terminal_appearance);
    let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
    terminal
        .draw(|frame| draw(frame, &app, unknown_palette))
        .unwrap();
    let sys_buf = terminal.backend().buffer();
    let (prose_x, prose_y) =
        find_buffer_position(sys_buf, 90, 20, "保").expect("assistant prose rendered");
    let (code_x, code_y) =
        find_buffer_position(sys_buf, 90, 20, "\"shift+enter\"").expect("code block rendered");
    assert_eq!(
        sys_buf[(prose_x, prose_y)].fg,
        Color::Reset,
        "system theme without reported terminal background must use Color::Reset instead of near-white RGB"
    );
    assert_eq!(
        sys_buf[(code_x, code_y)].bg,
        Color::Reset,
        "system theme without reported terminal background must not paint an opaque black code card"
    );

    // 2. Selecting `/theme light` must render dark readable prose and transparent code
    //    using builtin light theme tokens even when `unknown_palette.terminal_appearance` is Dark.
    app.set_theme_by_name("light", app.appearance.get());
    let builtin_light = theme::Theme::builtin_light();
    terminal
        .draw(|frame| draw(frame, &app, unknown_palette))
        .unwrap();
    let light_buf = terminal.backend().buffer();
    let (prose_x, prose_y) =
        find_buffer_position(light_buf, 90, 20, "保").expect("assistant prose rendered");
    let (code_x, code_y) =
        find_buffer_position(light_buf, 90, 20, "\"shift+enter\"").expect("code block rendered");
    assert_eq!(
        Some(light_buf[(prose_x, prose_y)].fg),
        builtin_light.fg_color(theme::FgToken::Text),
        "light theme prose must use builtin_light Text color"
    );
    assert_eq!(
        light_buf[(code_x, code_y)].bg,
        Color::Reset,
        "light theme code block matches legacy/pi transparent background"
    );
    assert_eq!(
        Some(light_buf[(code_x, code_y)].fg),
        builtin_light.fg_color(theme::FgToken::SyntaxString),
        "light theme syntax string must follow Theme::builtin_light"
    );

    // 3. `host::theme("system")` must not overwrite an OSC-11 detected palette, and
    //    switching `/theme dark` -> `/theme system` must restore the detected Light appearance.
    assert_eq!(extensions::host::theme("system"), None);
    let light_detected = UiPalette::from_background(Some(RgbColor::new(255, 255, 255)));
    let builtin_dark = theme::Theme::builtin_dark();
    app.set_theme_by_name("dark", light_detected.terminal_appearance);
    terminal
        .draw(|frame| draw(frame, &app, light_detected))
        .unwrap();
    let dark_buf = terminal.backend().buffer();
    assert_eq!(
        Some(dark_buf[(code_x, code_y)].fg),
        builtin_dark.fg_color(theme::FgToken::SyntaxString)
    );
    assert_eq!(dark_buf[(code_x, code_y)].bg, Color::Reset);

    app.set_theme_by_name("system", light_detected.terminal_appearance);
    terminal
        .draw(|frame| draw(frame, &app, light_detected))
        .unwrap();
    let restored_buf = terminal.backend().buffer();
    let adaptive_light = app.active_theme(light_detected.terminal_appearance);
    assert_eq!(
        Some(restored_buf[(prose_x, prose_y)].fg),
        adaptive_light.fg_color(theme::FgToken::Text)
    );
    assert_eq!(restored_buf[(code_x, code_y)].bg, Color::Reset);
}

#[tokio::test]
async fn execute_app_action_dispatches_model_thinking_and_tools_actions() {
    let directory = tempfile::tempdir().unwrap();
    let plugin = Arc::new(pi_test_support::ScriptedProviderPlugin::scripted([
        pi_test_support::ScriptedTurn::Text("ok".into()),
    ]));
    let sessions = MultiSessionManager::new(move |_request: SessionGenerationRequest| {
        let plugin = plugin.clone();
        async move {
            let runtime = pi_runtime::PiRuntime::builder()
                .provider_arc(plugin)
                .agent_options(pi_agent::AgentOptions {
                    provider_id: ProviderId::new("scripted"),
                    model_id: ModelId::new("test"),
                    ..pi_agent::AgentOptions::default()
                })
                .system_prompt(pi_runtime::SystemPrompt::Final("test".into()))
                .build()?;
            Ok(PreparedSessionGeneration::new(
                runtime,
                AgentSessionOptions::default(),
            ))
        }
    });
    let handle = sessions
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(directory.path().join("session.jsonl")),
                directory.path(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let session = handle.current();
    let (trust, _) = ProjectTrustService::new(
        &directory.path().join("agent"),
        Some(false),
        false,
        pi_settings::DefaultProjectTrust::Ask,
    )
    .unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut clipboard = RecordingClipboard::default();
    let mut app = App::new(&session, &session.snapshot());

    assert!(!app.tools_expanded);
    assert!(controller::execute_app_action(
        keybindings::AppAction::ToolsExpand,
        &mut app,
        &session,
        &handle,
        &trust,
        &sender,
        &mut clipboard,
    ));
    assert!(app.tools_expanded);
    assert_eq!(app.status, "Tool output: expanded");

    assert!(!app.hide_thinking_block);
    assert!(controller::execute_app_action(
        keybindings::AppAction::ThinkingToggle,
        &mut app,
        &session,
        &handle,
        &trust,
        &sender,
        &mut clipboard,
    ));
    assert!(app.hide_thinking_block);

    assert!(controller::execute_app_action(
        keybindings::AppAction::ModelSelect,
        &mut app,
        &session,
        &handle,
        &trust,
        &sender,
        &mut clipboard,
    ));
    assert_eq!(app.active_bottom_view(), Some(BottomPaneView::Model));
    sessions.shutdown().await.unwrap();
}

#[test]
fn phase5_selectors_support_dynamic_border_search_scope_and_inline_trust() {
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

    // 1. Inline /trust keeps transcript + footer visible and uses DynamicBorder.
    let mut app = demo_app();
    app.trust_prompt = Some(TrustPromptState {
        cwd: project.clone(),
        options: service.manual_options(&project).unwrap(),
        selected: 0,
        response: None,
    });
    app.push_bottom_view(BottomPaneView::Trust);
    let areas = ui_areas(Rect::new(0, 0, 100, 24), &app);
    assert!(!areas.transcript.is_empty());
    assert!(!areas.footer.is_empty());
    let trust_screen = render_app(&app, 100, 24);
    assert!(trust_screen.contains("Project trust"));
    assert!(trust_screen.contains("───"));
    assert!(trust_screen.contains("→ "));
    app.pop_bottom_view();
    app.trust_prompt = None;

    // 2. /model scope toggle, fuzzy search, and Model Name detail.
    app.model_specs = vec![
        ModelSpec::new(
            "anthropic",
            "claude-sonnet-4",
            "Claude Sonnet 4",
            "anthropic",
        ),
        ModelSpec::new("openai", "gpt-5", "GPT-5", "openai"),
    ];
    app.ui_settings.enabled_models = Some(vec!["anthropic/claude-sonnet-4".to_string()]);
    assert!(activate_bottom_view_for_command(&mut app, "/model"));
    app.selector_state.model_scope_all = false;
    let scoped = render_app(&app, 100, 24);
    assert!(scoped.contains("Scope:"));
    assert!(scoped.contains("anthropic/claude-sonnet-4"));
    assert!(!scoped.contains("openai/gpt-5"));
    app.selector_state.model_scope_all = true;
    app.selector_state.query = "gpt".to_string();
    let filtered = render_app(&app, 100, 24);
    assert!(filtered.contains("openai/gpt-5"));
    assert!(filtered.contains("Model Name: GPT-5"));
    assert!(!filtered.contains("anthropic/claude-sonnet-4"));
    app.pop_bottom_view();

    // 3. /settings fuzzy search + 2-column alignment + description row.
    app.selector_state.reset_transient();
    assert!(activate_bottom_view_for_command(&mut app, "/settings"));
    app.selector_state.query = "scrollbar".to_string();
    let settings_screen = render_app(&app, 100, 24);
    assert!(settings_screen.contains("Fullscreen scrollbar"));
    assert!(settings_screen.contains("───"));
    app.pop_bottom_view();

    // 4. /tree connectors, folding glyph, filter modes, and label display.
    app.selector_state.reset_transient();
    app.tree_choices = vec![
        SessionEntryChoice {
            id: "u1".to_string(),
            parent_id: None,
            role: "user".to_string(),
            label_tag: Some("checkpoint".to_string()),
            seq: 1,
            is_active_path: true,
            current: false,
            label: "First question".to_string(),
            description: "user".to_string(),
        },
        SessionEntryChoice {
            id: "a1".to_string(),
            parent_id: Some("u1".to_string()),
            role: "assistant".to_string(),
            label_tag: None,
            seq: 2,
            is_active_path: true,
            current: true,
            label: "First answer".to_string(),
            description: "assistant".to_string(),
        },
        SessionEntryChoice {
            id: "a2".to_string(),
            parent_id: Some("u1".to_string()),
            role: "assistant".to_string(),
            label_tag: None,
            seq: 3,
            is_active_path: false,
            current: false,
            label: "Branch answer".to_string(),
            description: "assistant".to_string(),
        },
    ];
    app.push_bottom_view(BottomPaneView::Tree);
    let tree_screen = render_app(&app, 100, 24);
    assert!(tree_screen.contains("[checkpoint]"));
    assert!(tree_screen.contains("First question"));
    assert!(tree_screen.contains("├─") || tree_screen.contains("└─"));
    assert!(tree_screen.contains("Filter:"));
    // Folding root hides its children and shows collapsed ⊞ indicator.
    app.selector_state.tree_folded.insert("u1".to_string());
    let folded_screen = render_app(&app, 100, 24);
    assert!(folded_screen.contains("⊞"));
    assert!(!folded_screen.contains("Branch answer"));
    app.pop_bottom_view();
}

#[test]
fn phase5_extension_standard_dialog_mounts_inline_in_editor_with_dynamic_border() {
    let frame = pi_plugin::UiSurfaceFrame {
        owner: "ext".into(),
        revision: 1,
        regions: vec![pi_plugin::UiRegion {
            id: "dialog".into(),
            placement: pi_plugin::UiRegionPlacement::Editor,
            overlay: None,
            root: pi_plugin::UiNode::new(
                "dialog",
                pi_plugin::UiNodeKind::Panel {
                    title: "Pick target".into(),
                    child: Box::new(pi_plugin::UiNode::new(
                        "body",
                        pi_plugin::UiNodeKind::Column {
                            gap: 1,
                            children: vec![
                                pi_plugin::UiNode::text("description", "Choose an option below"),
                                pi_plugin::UiNode::new(
                                    "value",
                                    pi_plugin::UiNodeKind::Select {
                                        options: vec!["Alpha".into(), "Beta".into()],
                                        initial_selected: 0,
                                    },
                                ),
                            ],
                        },
                    )),
                },
            ),
        }],
        ..Default::default()
    };

    let mut app = demo_app();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    app.extension_surface
        .exchange(frame, tx, &pi_plugin::UiSurfaceSnapshot::default());
    let screen = render_app(&app, 80, 24);
    assert!(screen.contains("Pick target"));
    assert!(screen.contains("→ Alpha"));
    assert!(screen.contains("───"));
    // Inline editor dialog must not draw a rounded box corner.
    assert!(!screen.contains("╭"));
}
