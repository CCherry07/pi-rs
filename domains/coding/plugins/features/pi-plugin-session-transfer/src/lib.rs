#![forbid(unsafe_code)]

pub mod export;
pub mod import;

use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::Arc;

use self::export::{export_html_file, export_jsonl_file, resolve_user_path};
use self::import::{PreparedImport, stage_session_import};
use async_trait::async_trait;
use pi_core::PluginId;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel, Plugin,
    RegisterContext, SessionReplacement,
};
use pi_workspace::{CodingContextExt, SessionHeaderWorkspaceExt};

const DEFAULT_SHARE_VIEWER_URL: &str = "https://pi.dev/session/";

/// First-party session portability commands.
///
/// The plugin owns command policy and presentation. Session History owns the
/// portability codecs and staged file transaction; managed replacement owns
/// publication. Confirmation rendering stays behind `UiContext`.
pub struct SessionTransferPlugin {
    uploader: Arc<dyn GistUploader>,
}

impl Default for SessionTransferPlugin {
    fn default() -> Self {
        Self {
            uploader: Arc::new(GitHubCliUploader),
        }
    }
}

#[pi_plugin::plugin]
impl Plugin for SessionTransferPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("session-transfer")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_command(Arc::new(ExportCommand))?;
        context.register_command(Arc::new(ImportCommand))?;
        context.register_command(Arc::new(ShareCommand {
            uploader: Arc::clone(&self.uploader),
        }))?;
        Ok(())
    }
}

struct ExportCommand;

#[async_trait]
impl Command for ExportCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "export".to_string(),
            description: "Export the active session branch as HTML or JSONL".to_string(),
            argument_hint: Some("[file]".to_string()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        ensure_not_aborted(&context)?;
        let requested = parse_path_argument(&arguments, "export")?;
        let source = materialized_session_file(&context)?;
        let session_id = context.session.id()?;
        let cwd = context
            .require_cwd()
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        let destination = requested.map_or_else(
            || cwd.join(format!("pi-rs-session-{session_id}.html")),
            |path| resolve_user_path(&cwd, &path),
        );
        let export_jsonl = destination
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"));
        let exported = tokio::task::spawn_blocking(move || {
            if export_jsonl {
                export_jsonl_file(&source, &destination)
            } else {
                export_html_file(&source, &destination)
            }
        })
        .await
        .map_err(|error| CommandError::Execution(format!("session export task failed: {error}")))?
        .map_err(CommandError::Execution)?;
        ensure_not_aborted(&context)?;
        context.ui.notify(
            NoticeLevel::Info,
            format!("Session exported to: {}", exported.display()),
        )?;
        Ok(CommandOutcome::Handled)
    }
}

struct ImportCommand;

#[async_trait]
impl Command for ImportCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "import".to_string(),
            description: "Import and switch to a Pi session file".to_string(),
            argument_hint: Some("<file.jsonl>".to_string()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        ensure_not_aborted(&context)?;
        let requested = parse_path_argument(&arguments, "import")?
            .ok_or_else(|| CommandError::InvalidArguments("usage: /import <path.jsonl>".into()))?;
        let cwd = context
            .require_cwd()
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        let source = resolve_user_path(&cwd, &requested);

        let confirmed = context
            .ui
            .confirm(
                "Import session?",
                format!(
                    "{}\n\nThe current session in this view will be replaced. The source file is kept.",
                    source.display()
                ),
            )
            .await?;
        if !confirmed {
            context
                .ui
                .notify(NoticeLevel::Info, "Session import cancelled")?;
            return Ok(CommandOutcome::Handled);
        }
        ensure_not_aborted(&context)?;

        let destination = import_destination(&context.session.directory()?, &source);
        let staged_source = source.clone();
        let staged_destination = destination.clone();
        let staged = tokio::task::spawn_blocking(move || {
            let staged = stage_session_import(&staged_source, &staged_destination)?;
            staged
                .store()
                .header()
                .workspace()
                .map_err(|error| pi_session::SessionError::Runtime(error.to_string()))?;
            Ok::<_, pi_session::SessionError>(staged)
        })
        .await
        .map_err(|error| CommandError::Execution(format!("session import task failed: {error}")))?
        .map_err(|error| CommandError::Execution(error.to_string()))?;

        match context
            .session
            .switch_prepared(Box::new(PreparedImport::new(staged)))
            .await
        {
            Ok(SessionReplacement::Replaced(replacement)) => {
                replacement.ui.notify(
                    NoticeLevel::Info,
                    format!("Session imported from: {}", source.display()),
                )?;
            }
            Ok(SessionReplacement::Cancelled) => {
                context
                    .ui
                    .notify(NoticeLevel::Info, "Session import cancelled")?;
            }
            Err(error) => {
                return Err(error.into());
            }
        }
        Ok(CommandOutcome::Handled)
    }
}

struct ShareCommand {
    uploader: Arc<dyn GistUploader>,
}

#[async_trait]
impl Command for ShareCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "share".to_string(),
            description: "Share the active session as a secret GitHub gist".to_string(),
            argument_hint: None,
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        if !arguments.trim().is_empty() {
            return Err(CommandError::InvalidArguments("usage: /share".into()));
        }
        ensure_not_aborted(&context)?;
        let source = materialized_session_file(&context)?;
        let uploader = Arc::clone(&self.uploader);
        let shared = tokio::task::spawn_blocking(move || share_session_file(&source, uploader))
            .await
            .map_err(|error| {
                CommandError::Execution(format!("session share task failed: {error}"))
            })?
            .map_err(CommandError::Execution)?;
        ensure_not_aborted(&context)?;
        context.ui.notify(
            NoticeLevel::Info,
            format!(
                "Share URL: {}\nGist: {}",
                shared.viewer_url, shared.gist_url
            ),
        )?;
        Ok(CommandOutcome::Handled)
    }
}

fn materialized_session_file(context: &CommandContext) -> Result<PathBuf, CommandError> {
    context.session.file()?.ok_or_else(|| {
        CommandError::Execution(
            "nothing to export yet; wait for the first assistant response".to_string(),
        )
    })
}

fn ensure_not_aborted(context: &CommandContext) -> Result<(), CommandError> {
    if context.signal().is_aborted() {
        Err(CommandError::Aborted)
    } else {
        Ok(())
    }
}

fn parse_path_argument(arguments: &str, command: &str) -> Result<Option<String>, CommandError> {
    let argument = arguments.trim();
    if argument.is_empty() {
        return Ok(None);
    }
    let Some(quote) = argument
        .chars()
        .next()
        .filter(|character| matches!(character, '\'' | '"'))
    else {
        return Ok(Some(argument.to_string()));
    };
    let quoted = &argument[quote.len_utf8()..];
    let closing = quoted.find(quote).ok_or_else(|| {
        CommandError::InvalidArguments(format!("unterminated quoted path for /{command}"))
    })?;
    if !quoted[closing + quote.len_utf8()..].trim().is_empty() {
        return Err(CommandError::InvalidArguments(format!(
            "unexpected arguments after /{command} path"
        )));
    }
    Ok(Some(quoted[..closing].to_string()))
}

fn import_destination(directory: &Path, source: &Path) -> PathBuf {
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("imported-session");
    directory.join(format!("{stem}.imported-{}.jsonl", uuid::Uuid::now_v7()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SharedSession {
    viewer_url: String,
    gist_url: String,
}

trait GistUploader: Send + Sync + 'static {
    fn upload_html(&self, path: &Path) -> Result<SharedSession, String>;
}

struct GitHubCliUploader;

impl GistUploader for GitHubCliUploader {
    fn upload_html(&self, path: &Path) -> Result<SharedSession, String> {
        let authentication = ProcessCommand::new("gh")
            .args(["auth", "status"])
            .output()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    "GitHub CLI (gh) is not installed; install it and run `gh auth login`"
                        .to_string()
                } else {
                    format!("failed to check GitHub CLI authentication: {error}")
                }
            })?;
        if !authentication.status.success() {
            return Err("GitHub CLI is not logged in; run `gh auth login` first".to_string());
        }

        let created = ProcessCommand::new("gh")
            .args(["gist", "create", "--public=false"])
            .arg(path)
            .output()
            .map_err(|error| format!("failed to start GitHub CLI: {error}"))?;
        if !created.status.success() {
            let stderr = String::from_utf8_lossy(&created.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("failed to create secret gist: {}", created.status)
            } else {
                format!("failed to create secret gist: {stderr}")
            });
        }
        let stdout = String::from_utf8_lossy(&created.stdout);
        let gist_url = extract_gist_url(&stdout)
            .ok_or_else(|| "GitHub CLI did not return a gist URL".to_string())?;
        let gist_id =
            gist_id(&gist_url).ok_or_else(|| format!("could not parse gist ID from {gist_url}"))?;
        let base = std::env::var("PI_SHARE_VIEWER_URL")
            .unwrap_or_else(|_| DEFAULT_SHARE_VIEWER_URL.to_string());
        Ok(SharedSession {
            viewer_url: viewer_url(&base, gist_id),
            gist_url,
        })
    }
}

fn share_session_file(
    source: &Path,
    uploader: Arc<dyn GistUploader>,
) -> Result<SharedSession, String> {
    let temporary = tempfile::tempdir()
        .map_err(|error| format!("failed to create temporary share directory: {error}"))?;
    let html_path = temporary.path().join("session.html");
    export_html_file(source, &html_path)?;
    uploader.upload_html(&html_path)
}

fn extract_gist_url(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .rev()
        .find(|part| part.starts_with("https://gist.github.com/"))
        .map(|part| part.trim_end_matches('/').to_string())
}

fn gist_id(url: &str) -> Option<&str> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|part| part.split(['?', '#']).next())
        .filter(|part| !part.is_empty())
}

fn viewer_url(base: &str, gist_id: &str) -> String {
    format!("{}#{gist_id}", base.trim_end_matches('#'))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use pi_agent::AgentOptions;
    use pi_core::{Message, UserMessage};
    use pi_plugin::{PluginContext, PresentationMode};
    use pi_runtime::{PiRuntime, SystemPrompt};
    use pi_session::{
        AgentSessionOptions, MultiSessionManager, PiPluginContext, PiSession, PluginContextBinding,
        PluginUiBridge, PreparedSessionGeneration, PromptOutcome, SessionBeforeSwitchEvent,
        SessionBeforeSwitchResult, SessionError, SessionGenerationFactory,
        SessionGenerationRequest, SessionPluginContext, SessionShutdownEvent, SessionStartEvent,
    };
    use pi_test_support::{ScriptedProviderPlugin, raw_json_value};

    use super::*;

    struct RecordingUi {
        answer: bool,
        requests: Mutex<Vec<(String, String)>>,
    }

    impl Default for RecordingUi {
        fn default() -> Self {
            Self {
                answer: true,
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl RecordingUi {
        fn rejecting() -> Self {
            Self {
                answer: false,
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl PluginUiBridge for RecordingUi {
        fn ui_command(&self, _owner: String, _command: pi_plugin::UiCommand) -> Result<(), String> {
            Ok(())
        }
        async fn surface_exchange(
            &self,
            frame: pi_plugin::UiSurfaceFrame,
        ) -> Result<pi_plugin::UiSurfaceEvent, String> {
            let pi_plugin::UiNodeKind::Panel { title, child } = &frame.regions[0].root.kind else {
                panic!("expected dialog panel");
            };
            let pi_plugin::UiNodeKind::Column { children, .. } = &child.kind else {
                panic!("expected dialog content");
            };
            let pi_plugin::UiNodeKind::Text { text: message, .. } = &children[0].kind else {
                panic!("expected confirmation description");
            };
            self.requests
                .lock()
                .unwrap()
                .push((title.into(), message.into()));
            Ok(pi_plugin::UiSurfaceEvent::Interaction {
                region_id: "dialog".into(),
                node_id: "value".into(),
                event: pi_plugin::UiInteraction::Submit {
                    value: raw_json_value(&(if self.answer { 0 } else { 1 })),
                },
                snapshot: pi_plugin::UiSurfaceSnapshot::default(),
                revision: frame.revision,
            })
        }
    }

    #[derive(Default)]
    struct RecordingUploader {
        html: Mutex<Option<String>>,
    }

    impl GistUploader for RecordingUploader {
        fn upload_html(&self, path: &Path) -> Result<SharedSession, String> {
            *self.html.lock().unwrap() =
                Some(std::fs::read_to_string(path).map_err(|error| error.to_string())?);
            Ok(SharedSession {
                viewer_url: "https://viewer.invalid/#abc".to_string(),
                gist_url: "https://gist.github.com/example/abc".to_string(),
            })
        }
    }

    #[derive(Clone)]
    struct TestFactory {
        binding: PluginContextBinding,
        ui: Arc<RecordingUi>,
        uploader: Arc<RecordingUploader>,
        lifecycle: Arc<RecordingLifecycle>,
    }

    #[derive(Default)]
    struct RecordingLifecycle {
        events: Mutex<Vec<String>>,
        cancel_switch: AtomicBool,
        fail_prepare: AtomicBool,
        pause_prepare: AtomicBool,
        pause_shutdown: AtomicBool,
        prepare_entered: tokio::sync::Notify,
        prepare_release: tokio::sync::Notify,
        shutdown_entered: tokio::sync::Notify,
        shutdown_release: tokio::sync::Notify,
        prepared_candidate: Mutex<Option<Arc<pi_session::AgentSession>>>,
    }

    impl RecordingLifecycle {
        fn record(&self, event: String) {
            self.events.lock().unwrap().push(event);
        }
    }

    struct LifecyclePlugin(Arc<RecordingLifecycle>);

    #[pi_plugin::plugin]
    impl Plugin for LifecyclePlugin {
        fn id(&self) -> PluginId {
            PluginId::new("transfer-test-lifecycle")
        }

        async fn session_before_switch(
            &self,
            _context: &SessionPluginContext,
            event: &SessionBeforeSwitchEvent,
        ) -> Result<Option<SessionBeforeSwitchResult>, pi_session::PluginError> {
            self.0.record(format!("before:{:?}", event.reason));
            Ok(Some(SessionBeforeSwitchResult {
                cancel: self.0.cancel_switch.load(Ordering::Acquire),
            }))
        }

        async fn session_start(
            &self,
            _context: &SessionPluginContext,
            event: &SessionStartEvent,
        ) -> Result<(), pi_session::PluginError> {
            self.0.record(format!("start:{:?}", event.reason));
            Ok(())
        }

        async fn session_shutdown(
            &self,
            _context: &SessionPluginContext,
            event: &SessionShutdownEvent,
        ) -> Result<(), pi_session::PluginError> {
            self.0.record(format!("shutdown:{:?}", event.reason));
            if event.reason == pi_session::SessionShutdownReason::Resume
                && self.0.pause_shutdown.load(Ordering::Acquire)
            {
                self.0.shutdown_entered.notify_one();
                self.0.shutdown_release.notified().await;
            }
            Ok(())
        }
    }

    #[async_trait]
    impl SessionGenerationFactory for TestFactory {
        fn session_registered(&self, session: &PiSession) {
            self.binding.bind(session.clone());
        }

        fn open_session_store(
            &self,
            locator: &str,
        ) -> Result<pi_session::SessionStore, SessionError> {
            pi_session_jsonl::open_jsonl_handle(locator).map_err(SessionError::from)
        }

        fn normalize_storage_key(&self, locator: &str) -> String {
            pi_session_jsonl::comparable_path(Path::new(locator))
                .to_string_lossy()
                .into_owned()
        }

        async fn prepare_generation(
            &self,
            request: SessionGenerationRequest,
        ) -> Result<PreparedSessionGeneration, SessionError> {
            self.lifecycle
                .record(format!("prepare:{:?}", request.reason));
            let capture_prepared_candidate =
                request.reason == pi_session::SessionStartReason::Resume;
            if request.reason == pi_session::SessionStartReason::Resume
                && self.lifecycle.pause_prepare.load(Ordering::Acquire)
            {
                self.lifecycle.prepare_entered.notify_one();
                self.lifecycle.prepare_release.notified().await;
            }
            if self.lifecycle.fail_prepare.load(Ordering::Acquire) {
                return Err(SessionError::Runtime(
                    "fixture preparation failed".to_string(),
                ));
            }
            let plugin_context = Arc::new(
                PiPluginContext::new(PresentationMode::Tui, self.binding.clone())
                    .with_ui_bridge(self.ui.clone()),
            );
            let context_access: Arc<dyn PluginContext> = plugin_context.clone();
            let workspace = pi_workspace::decode_workspace_from_header_parts(
                request.header_metadata.as_deref(),
                &request.header_wire_fields,
            )
            .map_err(|error| SessionError::Runtime(error.to_string()))?
            .unwrap_or_else(|| pi_workspace::WorkspaceSpec::from_cwd("/"));
            let runtime = PiRuntime::builder()
                .env(pi_workspace::workspace_environment(workspace))
                .plugin(LifecyclePlugin(self.lifecycle.clone()))
                .plugin(SessionTransferPlugin {
                    uploader: self.uploader.clone(),
                })
                .provider(ScriptedProviderPlugin::scripted([]))
                .plugin_context(context_access)
                .agent_options(AgentOptions::default())
                .system_prompt(SystemPrompt::Final("test".to_string()))
                .build()?;
            let lifecycle = Arc::clone(&self.lifecycle);
            Ok(
                PreparedSessionGeneration::new(runtime, AgentSessionOptions::default())
                    .bind_session(move |session| {
                        if capture_prepared_candidate {
                            *lifecycle.prepared_candidate.lock().unwrap() =
                                Some(Arc::clone(&session));
                        }
                        plugin_context.bind_generation_session(session);
                    }),
            )
        }
    }

    #[test]
    fn parses_quoted_paths_without_splitting_spaces() {
        assert_eq!(
            parse_path_argument("\"path with spaces/session.jsonl\"", "import").unwrap(),
            Some("path with spaces/session.jsonl".to_string())
        );
        assert!(
            parse_path_argument("\"unterminated", "import")
                .unwrap_err()
                .to_string()
                .contains("unterminated")
        );
    }

    #[test]
    fn parses_gist_output_and_builds_the_pi_viewer_url() {
        let output = "Created secret gist: https://gist.github.com/example/abc123\n";
        let url = extract_gist_url(output).unwrap();

        assert_eq!(url, "https://gist.github.com/example/abc123");
        assert_eq!(gist_id(&url), Some("abc123"));
        assert_eq!(
            viewer_url("https://pi.dev/session/", "abc123"),
            "https://pi.dev/session/#abc123"
        );
    }

    #[tokio::test]
    async fn registered_commands_export_share_and_import_through_plugin_context() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let session_directory = directory.path().join("sessions");
        let export_directory = directory.path().join("portable files");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&session_directory).unwrap();

        let binding = PluginContextBinding::new();
        let ui = Arc::new(RecordingUi::default());
        let uploader = Arc::new(RecordingUploader::default());
        let lifecycle = Arc::new(RecordingLifecycle::default());
        let sessions = MultiSessionManager::new(TestFactory {
            binding,
            ui: ui.clone(),
            uploader: uploader.clone(),
            lifecycle: lifecycle.clone(),
        });
        let initial_path = session_directory.join("current.jsonl");
        let initial_log = pi_session_jsonl::create_jsonl(
            &initial_path,
            pi_session::SessionHeader::new("transfer-fixture")
                .with_cwd(&workspace)
                .unwrap(),
        )
        .unwrap();
        initial_log
            .append_message(Message::User(UserMessage::text("portable conversation", 1)))
            .unwrap();
        drop(initial_log);
        let handle = sessions
            .open_session(&initial_path, Default::default())
            .await
            .unwrap();
        let current = handle.current();
        assert_eq!(
            current
                .catalog()
                .command_specs()
                .into_iter()
                .map(|spec| spec.name)
                .collect::<Vec<_>>(),
            vec!["export", "import", "share"]
        );

        let jsonl = export_directory.join("portable session.jsonl");
        let html = export_directory.join("portable session.html");
        assert!(matches!(
            current
                .prompt(format!("/export \"{}\"", jsonl.display()))
                .await
                .unwrap(),
            PromptOutcome::Handled
        ));
        assert!(matches!(
            current
                .prompt(format!("/export \"{}\"", html.display()))
                .await
                .unwrap(),
            PromptOutcome::Handled
        ));
        assert!(
            std::fs::read_to_string(&html)
                .unwrap()
                .contains("portable conversation")
        );

        assert!(matches!(
            current.prompt("/share").await.unwrap(),
            PromptOutcome::Handled
        ));
        assert!(
            uploader
                .html
                .lock()
                .unwrap()
                .as_deref()
                .unwrap()
                .contains("portable conversation")
        );

        let previous_path = handle.session_file().unwrap();
        let import = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            current.prompt(format!("/import \"{}\"", jsonl.display())),
        )
        .await
        .expect("plugin import should not deadlock")
        .unwrap();
        assert!(matches!(import, PromptOutcome::Handled));
        let imported_path = handle.session_file().unwrap();
        assert_ne!(imported_path, previous_path);
        assert!(imported_path.starts_with(&session_directory));
        assert!(jsonl.exists(), "import keeps the portable source file");
        assert_eq!(
            handle.current().history().load().unwrap().messages().len(),
            1
        );
        assert!(current.is_closed());
        assert_eq!(
            *lifecycle.events.lock().unwrap(),
            [
                "prepare:Startup",
                "start:Startup",
                "before:Resume",
                "prepare:Resume",
                "shutdown:Resume",
                "start:Resume"
            ]
        );
        {
            let requests = ui.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, "Import session?");
            assert!(requests[0].1.contains(jsonl.to_string_lossy().as_ref()));
        }

        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unsuccessful_import_keeps_the_source_and_current_session_and_removes_staging() {
        for (cancel_switch, fail_prepare, invalid_source) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let session_directory = directory.path().join("sessions");
            std::fs::create_dir(&session_directory).unwrap();
            let source = directory.path().join("portable.jsonl");
            if invalid_source {
                std::fs::write(
                    &source,
                    "{\"type\":\"session\",\"version\":3,\"id\":\"legacy\"}\n",
                )
                .unwrap();
            } else {
                pi_session_jsonl::create_jsonl(
                    &source,
                    pi_session::SessionHeader::new("portable")
                        .with_cwd(directory.path())
                        .unwrap(),
                )
                .unwrap()
                .append_message(Message::User(UserMessage::text("keep me", 1)))
                .unwrap();
            }
            let original_source = std::fs::read(&source).unwrap();
            let lifecycle = Arc::new(RecordingLifecycle::default());
            let sessions = MultiSessionManager::new(TestFactory {
                binding: PluginContextBinding::new(),
                ui: Arc::new(RecordingUi::default()),
                uploader: Arc::new(RecordingUploader::default()),
                lifecycle: lifecycle.clone(),
            });
            let handle = sessions
                .create_session(
                    pi_workspace::CreateSessionOptionsWorkspaceExt::with_cwd(
                        pi_session::CreateSessionOptions::backend_spec(
                            pi_session_jsonl::JsonlJournalBackend::deferred_spec(
                                session_directory.join("current.jsonl"),
                            ),
                        ),
                        directory.path(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let current = handle.current();
            lifecycle
                .cancel_switch
                .store(cancel_switch, Ordering::Release);
            lifecycle
                .fail_prepare
                .store(fail_prepare, Ordering::Release);

            let result = current
                .prompt(format!("/import {}", source.display()))
                .await;

            if cancel_switch {
                assert!(matches!(result.unwrap(), PromptOutcome::Handled));
            } else {
                assert!(result.is_err());
            }
            assert!(Arc::ptr_eq(&current, &handle.current()));
            assert!(!current.is_closed());
            assert_eq!(std::fs::read(&source).unwrap(), original_source);
            assert_eq!(std::fs::read_dir(&session_directory).unwrap().count(), 0);
            sessions.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn dropped_import_command_keeps_the_stage_owned_until_detached_replacement_publishes() {
        let directory = tempfile::tempdir().unwrap();
        let session_directory = directory.path().join("sessions");
        std::fs::create_dir(&session_directory).unwrap();
        let source = directory.path().join("portable.jsonl");
        pi_session_jsonl::create_jsonl(
            &source,
            pi_session::SessionHeader::new("portable")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap()
        .append_message(Message::User(UserMessage::text("keep me", 1)))
        .unwrap();

        let lifecycle = Arc::new(RecordingLifecycle::default());
        lifecycle.pause_prepare.store(true, Ordering::Release);
        let sessions = MultiSessionManager::new(TestFactory {
            binding: PluginContextBinding::new(),
            ui: Arc::new(RecordingUi::default()),
            uploader: Arc::new(RecordingUploader::default()),
            lifecycle: lifecycle.clone(),
        });
        let handle = sessions
            .create_session(
                pi_workspace::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_session::CreateSessionOptions::backend_spec(
                        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
                            session_directory.join("current.jsonl"),
                        ),
                    ),
                    directory.path(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let mut replacements = handle.subscribe();
        let command = tokio::spawn({
            let current = handle.current();
            let source = source.clone();
            async move {
                current
                    .prompt(format!("/import {}", source.display()))
                    .await
            }
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lifecycle.prepare_entered.notified(),
        )
        .await
        .expect("import did not pause during replacement preparation");
        let staged_path = std::fs::read_dir(&session_directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .expect("import did not create a staged destination");

        command.abort();
        assert!(command.await.unwrap_err().is_cancelled());
        assert!(
            staged_path.exists(),
            "the detached replacement must retain publication ownership"
        );

        lifecycle.prepare_release.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(5), replacements.changed())
            .await
            .expect("detached replacement did not publish")
            .unwrap();
        assert_eq!(
            handle.session_file().as_deref(),
            Some(staged_path.as_path())
        );
        assert!(staged_path.exists());
        pi_session_jsonl::open_jsonl_handle(&staged_path)
            .unwrap()
            .append_message(Message::User(UserMessage::text("still writable", 2)))
            .unwrap();

        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn prepared_import_preserves_no_final_lf_until_the_active_store_appends() {
        let directory = tempfile::tempdir().unwrap();
        let session_directory = directory.path().join("sessions");
        std::fs::create_dir(&session_directory).unwrap();
        let source = directory.path().join("portable.jsonl");
        pi_session_jsonl::create_jsonl(
            &source,
            pi_session::SessionHeader::new("portable")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap()
        .append_message(Message::User(UserMessage::text("keep me", 1)))
        .unwrap();
        let mut original = std::fs::read(&source).unwrap();
        assert_eq!(original.pop(), Some(b'\n'));
        std::fs::write(&source, &original).unwrap();

        let lifecycle = Arc::new(RecordingLifecycle::default());
        lifecycle.pause_prepare.store(true, Ordering::Release);
        let sessions = MultiSessionManager::new(TestFactory {
            binding: PluginContextBinding::new(),
            ui: Arc::new(RecordingUi::default()),
            uploader: Arc::new(RecordingUploader::default()),
            lifecycle: lifecycle.clone(),
        });
        let handle = sessions
            .create_session(
                pi_workspace::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_session::CreateSessionOptions::backend_spec(
                        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
                            session_directory.join("current.jsonl"),
                        ),
                    ),
                    directory.path(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let command = tokio::spawn({
            let current = handle.current();
            let source = source.clone();
            async move {
                current
                    .prompt(format!("/import {}", source.display()))
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lifecycle.prepare_entered.notified(),
        )
        .await
        .expect("import did not pause during replacement preparation");
        let staged_path = std::fs::read_dir(&session_directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .expect("import did not create a staged destination");
        assert_eq!(std::fs::read(&staged_path).unwrap(), original);

        lifecycle.prepare_release.notify_waiters();
        assert!(matches!(
            command.await.unwrap().unwrap(),
            PromptOutcome::Handled
        ));
        handle
            .current()
            .set_name(Some("continued".to_string()))
            .await
            .unwrap();
        let mut expected_prefix = original;
        expected_prefix.push(b'\n');
        assert!(
            std::fs::read(&staged_path)
                .unwrap()
                .starts_with(&expected_prefix)
        );
        let document = pi_session_jsonl::read_jsonl(&staged_path).unwrap();
        assert_eq!(document.name.as_deref(), Some("continued"));
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn prepared_import_failure_removes_a_staged_v4_torn_tail() {
        let directory = tempfile::tempdir().unwrap();
        let session_directory = directory.path().join("sessions");
        std::fs::create_dir(&session_directory).unwrap();
        let source = directory.path().join("portable.jsonl");
        pi_session_jsonl::create_jsonl(
            &source,
            pi_session::SessionHeader::new("portable")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap()
        .append_message(Message::User(UserMessage::text("keep me", 1)))
        .unwrap();
        let mut original = std::fs::read(&source).unwrap();
        original.extend_from_slice(b"{\"kind\":\"entry\"");
        std::fs::write(&source, &original).unwrap();

        let lifecycle = Arc::new(RecordingLifecycle::default());
        let sessions = MultiSessionManager::new(TestFactory {
            binding: PluginContextBinding::new(),
            ui: Arc::new(RecordingUi::default()),
            uploader: Arc::new(RecordingUploader::default()),
            lifecycle: lifecycle.clone(),
        });
        let handle = sessions
            .create_session(
                pi_workspace::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_session::CreateSessionOptions::backend_spec(
                        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
                            session_directory.join("current.jsonl"),
                        ),
                    ),
                    directory.path(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        lifecycle.fail_prepare.store(true, Ordering::Release);

        assert!(
            handle
                .current()
                .prompt(format!("/import {}", source.display()))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&source).unwrap(), original);
        assert_eq!(std::fs::read_dir(&session_directory).unwrap().count(), 0);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn prepared_import_rollback_retires_a_retained_candidate_store() {
        let directory = tempfile::tempdir().unwrap();
        let session_directory = directory.path().join("sessions");
        std::fs::create_dir(&session_directory).unwrap();
        let source = directory.path().join("portable.jsonl");
        pi_session_jsonl::create_jsonl(
            &source,
            pi_session::SessionHeader::new("portable")
                .with_cwd(directory.path())
                .unwrap(),
        )
        .unwrap()
        .append_message(Message::User(UserMessage::text("keep me", 1)))
        .unwrap();

        let lifecycle = Arc::new(RecordingLifecycle::default());
        lifecycle.pause_shutdown.store(true, Ordering::Release);
        let sessions = MultiSessionManager::new(TestFactory {
            binding: PluginContextBinding::new(),
            ui: Arc::new(RecordingUi::default()),
            uploader: Arc::new(RecordingUploader::default()),
            lifecycle: lifecycle.clone(),
        });
        let handle = sessions
            .create_session(
                pi_workspace::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_session::CreateSessionOptions::backend_spec(
                        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
                            session_directory.join("current.jsonl"),
                        ),
                    ),
                    directory.path(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let command = tokio::spawn({
            let current = handle.current();
            let source = source.clone();
            async move {
                current
                    .prompt(format!("/import {}", source.display()))
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lifecycle.shutdown_entered.notified(),
        )
        .await
        .expect("import did not pause during the old session shutdown");
        let staged_path = std::fs::read_dir(&session_directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .expect("import did not create a staged destination");
        let preserved_inode = directory.path().join("preserved-stage.jsonl");
        std::fs::hard_link(&staged_path, &preserved_inode).unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            sessions.close_session(&handle),
        )
        .await
        .expect("close did not cancel the prepared import")
        .unwrap();
        assert!(!staged_path.exists());
        std::fs::rename(&preserved_inode, &staged_path).unwrap();
        let candidate = lifecycle
            .prepared_candidate
            .lock()
            .unwrap()
            .take()
            .expect("resume candidate was not retained by the generation binding");
        let error = candidate
            .set_name(Some("must stay retired".to_string()))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, pi_session::SessionError::Io(error) if error.kind() == std::io::ErrorKind::BrokenPipe),
            "restoring the prepared inode must not revive its retained candidate: {error:?}"
        );
        assert!(command.await.unwrap().is_err());
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejected_import_reaches_confirmation_without_synchronous_validation() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let session_directory = directory.path().join("sessions");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&session_directory).unwrap();
        let source = directory.path().join("source.jsonl");
        let source_bytes = b"{\"type\":\"session\",\"version\":3,\"id\":\"legacy\"}\n";
        std::fs::write(&source, source_bytes).unwrap();

        let binding = PluginContextBinding::new();
        let ui = Arc::new(RecordingUi::rejecting());
        let sessions = MultiSessionManager::new(TestFactory {
            binding,
            ui: ui.clone(),
            uploader: Arc::new(RecordingUploader::default()),
            lifecycle: Arc::new(RecordingLifecycle::default()),
        });
        let handle = sessions
            .create_session(
                pi_workspace::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_session::CreateSessionOptions::backend_spec(
                        pi_session_jsonl::JsonlJournalBackend::deferred_spec(
                            session_directory.join("current.jsonl"),
                        ),
                    ),
                    &workspace,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let original = handle.session_file();

        assert!(matches!(
            handle
                .current()
                .prompt(format!("/import {}", source.display()))
                .await
                .unwrap(),
            PromptOutcome::Handled
        ));
        assert_eq!(handle.session_file(), original);
        assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
        assert_eq!(
            std::fs::read_dir(&session_directory)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
                .count(),
            0
        );
        {
            let requests = ui.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, "Import session?");
        }

        sessions.shutdown().await.unwrap();
    }
}
