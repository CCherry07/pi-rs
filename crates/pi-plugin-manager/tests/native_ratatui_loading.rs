//! Cross-feature `cdylib` native plugin loading integration tests.
//!
//! Exercises:
//! 1. Under `feature = "ratatui"` (TUI host):
//!    - A plain native `cdylib` (`native-ui`, compiled WITHOUT `ratatui`) loads cleanly alongside
//!      Ratatui plugins without any ABI mismatch.
//!    - A Ratatui native `cdylib` (`native-ratatui`, compiled WITH `native,ratatui`) registers both
//!      its `Plugin` command (`/demo-overlay`) AND its `TuiPlugin` hooks (Header `TuiRegionWidget`
//!      and `TranscriptMiddleware`) from the same shared `Arc<Self>` instance, and `/demo-overlay`
//!      launches an interactive `TuiOverlay` through the host's `TuiOverlayLauncher`.
//! 2. Under `not(feature = "ratatui")` (headless host):
//!    - The exact same `native-ratatui` `cdylib` loads cleanly via `pi_plugin_create_v42` and
//!      executes `/demo-overlay` in headless mode.

use std::path::{Path, PathBuf};
use std::process::Command;

use pi_plugin_manager::loader::{NativePluginLoader, NativePluginLoaderOptions};
use pi_runtime::PiRuntime;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("pi-plugin-manager must live under workspace root")
        .to_path_buf()
}

fn fixture_target_dir(subdir: &str) -> PathBuf {
    let executable = std::env::current_exe().unwrap();
    executable
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join(subdir)
}

fn build_pi_plugin_example(example: &str, features: &str, cache_dir: &Path) -> PathBuf {
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "pi-plugin",
            "--example",
            example,
            "--features",
            features,
            "--locked",
            "--quiet",
        ])
        .current_dir(workspace_root())
        .arg("--target-dir")
        .arg(cache_dir)
        .status()
        .expect("spawn cargo build for native example");
    assert!(
        status.success(),
        "failed to build pi-plugin example `{example}` with features `{features}`"
    );
    let lib_stem = example.replace('-', "_");
    let path = cache_dir.join("debug/examples").join(format!(
        "{}{lib_stem}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    assert!(
        path.is_file(),
        "expected compiled cdylib example at {}",
        path.display()
    );
    path
}

#[cfg(feature = "ratatui")]
#[tokio::test]
async fn tui_host_loads_plain_and_ratatui_native_cdylib_plugins_with_live_overlay() {
    use std::sync::{Arc, Mutex};

    use pi_core::AbortHandle;
    use pi_plugin::ratatui::prelude::{Buffer, Rect};
    use pi_plugin::ratatui::{
        DefaultTuiTheme, DiffRenderRequest, ErasedOverlayUpdate, ErasedTuiOverlay, MarkdownOpts,
        RenderedBlock, RenderedView, TranscriptLayout, TuiHost, TuiKeyCode, TuiKeyEvent,
        TuiLayoutEnv, TuiOverlayHost, TuiOverlayLauncher, TuiRegionPlacement, TuiTheme,
    };
    use pi_plugin::{
        CommandContext, CommandOutcome, PluginContextResult, PresentationDensity,
        PresentationIconSet,
    };

    struct DummyHost(DefaultTuiTheme);
    impl TuiHost for DummyHost {
        fn theme(&self) -> &dyn TuiTheme {
            &self.0
        }
        fn render_entry_default(&self, _index: usize, _width: usize) -> Option<RenderedBlock> {
            None
        }
        fn render_tool_body(
            &self,
            _index: usize,
            _width: usize,
            _expanded: bool,
            _unframed: bool,
        ) -> Option<RenderedView> {
            None
        }
        fn render_markdown(&self, _source: &str, _opts: MarkdownOpts<'_>) -> RenderedView {
            RenderedView::default()
        }
        fn render_diff(
            &self,
            _req: DiffRenderRequest<'_>,
        ) -> Option<Vec<pi_plugin::ratatui::text::Line<'static>>> {
            None
        }
        fn highlight_code(
            &self,
            _lang: &str,
            _source: &str,
        ) -> Vec<pi_plugin::ratatui::text::Line<'static>> {
            Vec::new()
        }
        fn render_latex(
            &self,
            _source: &str,
            _render_math: bool,
            _width: usize,
        ) -> Vec<pi_plugin::ratatui::text::Line<'static>> {
            Vec::new()
        }
    }

    struct EmptyActivities;
    impl pi_plugin::ActivityLookup for EmptyActivities {
        fn get(&self, _id: &pi_plugin::ActivityId) -> Option<&pi_plugin::ActivitySnapshot> {
            None
        }
        fn by_tool_call(&self, _id: &pi_core::ToolCallId) -> Option<&pi_plugin::ActivitySnapshot> {
            None
        }
        fn all(&self) -> Vec<&pi_plugin::ActivitySnapshot> {
            Vec::new()
        }
    }

    struct CapturingOverlayHost {
        tx: tokio::sync::mpsc::UnboundedSender<Box<dyn ErasedTuiOverlay>>,
        seen_titles: Arc<Mutex<Vec<String>>>,
    }

    impl TuiOverlayHost for CapturingOverlayHost {
        fn open_overlay(
            &self,
            overlay: Box<dyn ErasedTuiOverlay>,
            _signal: pi_core::AbortSignal,
        ) -> PluginContextResult<()> {
            self.seen_titles
                .lock()
                .unwrap()
                .push(overlay.title().to_string());
            let _ = self.tx.send(overlay);
            Ok(())
        }
    }

    // Build plain `native-ui` (WITHOUT ratatui) and `native-ratatui` (WITH native,ratatui)
    // in separate target directories so feature unification cannot leak between them.
    let plain_artifact = build_pi_plugin_example(
        "native-ui",
        "native",
        &fixture_target_dir("native-plain-example-cache"),
    );
    let ratatui_artifact = build_pi_plugin_example(
        "native-ratatui",
        "native,ratatui",
        &fixture_target_dir("native-ratatui-example-cache"),
    );

    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().join("agent");
    let mut options = NativePluginLoaderOptions::new(temp.path(), &agent_dir);
    options.explicit_paths = vec![plain_artifact, ratatui_artifact];
    let loaded = NativePluginLoader::new(options).discover().unwrap();
    assert_eq!(loaded.plugin_factories().len(), 2);
    assert!(!loaded.plugin_factories()[0].has_tui());
    assert!(loaded.plugin_factories()[1].has_tui());

    let (overlay_tx, mut overlay_rx) = tokio::sync::mpsc::unbounded_channel();
    let seen_titles = Arc::new(Mutex::new(Vec::new()));
    let launcher = TuiOverlayLauncher::new(Arc::new(CapturingOverlayHost {
        tx: overlay_tx,
        seen_titles: Arc::clone(&seen_titles),
    }));

    let runtime = loaded
        .apply_runtime(PiRuntime::builder().with_tui_overlay_launcher(launcher))
        .build()
        .expect("build TUI runtime with plain + ratatui native plugins");

    let registries = runtime.registries();
    assert!(registries.command("rust-ui").is_some());
    let demo_cmd = registries
        .command("demo-overlay")
        .expect("demo-overlay command registered");
    let tui_registry = registries.tui_registry();
    assert!(
        tui_registry.has_transcript_middleware(),
        "native Ratatui plugin should register TranscriptMiddleware"
    );
    let headers = tui_registry.regions_for(TuiRegionPlacement::Header);
    assert_eq!(
        headers.len(),
        1,
        "native Ratatui plugin should register Header TuiRegionWidget"
    );

    // Exercise direct Ratatui rendering across the cdylib ABI boundary (Region + TranscriptMiddleware).
    let host = DummyHost(DefaultTuiTheme::default());
    let activities = EmptyActivities;
    let env_store = pi_core::Environment::empty();
    let layout_env = TuiLayoutEnv {
        width: 60,
        pad: 0,
        tools_expanded: false,
        hide_thinking: false,
        is_running: false,
        animation_frame: 0,
        now_ms: 0,
        hovered_spot: None,
        activities: &activities,
        density: PresentationDensity::Compact,
        icon_set: PresentationIconSet::Unicode,
        active_provider: "test",
        active_model: "test",
        expand_hint: "ctrl+o",
        code_block_indent: "  ",
        hyperlinks: false,
        show_images: false,
        cwd: ".",
        env: &env_store,
    };
    let mut header_buf = Buffer::empty(Rect::new(0, 0, 40, 1));
    headers[0].render(Rect::new(0, 0, 40, 1), &mut header_buf, &layout_env, &host);
    let header_row: String = (0..40).map(|x| header_buf[(x, 0)].symbol()).collect();
    assert!(
        header_row.contains("native-ratatui demo active"),
        "expected header widget text across cdylib boundary, got: {header_row:?}"
    );
    let tx_layout = tui_registry.run_transcript_middleware(&[], &layout_env, &host, &|_, _, _| {
        TranscriptLayout::default()
    });
    assert_eq!(tx_layout.blocks.len(), 1);
    assert!(
        tx_layout.blocks[0].lines[0]
            .to_string()
            .contains("[native-ratatui transcript middleware]")
    );

    // Execute `/demo-overlay` and verify the native cdylib opens, renders, and completes its TuiOverlay
    // through the same `Arc<Self>` instance whose `TuiPlugin::register_tui` received `launcher`.
    let (_abort, signal) = AbortHandle::new();
    let cmd_ctx = CommandContext::standalone(signal);
    let exec_task = tokio::spawn({
        let demo_cmd = Arc::clone(&demo_cmd);
        async move { demo_cmd.execute(cmd_ctx, String::new()).await }
    });

    let mut overlay = overlay_rx
        .recv()
        .await
        .expect("native cdylib should launch TuiOverlay");
    assert_eq!(overlay.title(), "native-ratatui demo");
    assert_eq!(
        overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Char('+'))),
        ErasedOverlayUpdate::Handled
    );
    assert_eq!(
        overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Char('+'))),
        ErasedOverlayUpdate::Handled
    );
    let mut overlay_buf = Buffer::empty(Rect::new(0, 0, 60, 1));
    overlay.render(Rect::new(0, 0, 60, 1), &mut overlay_buf, &host);
    let overlay_row: String = (0..60).map(|x| overlay_buf[(x, 0)].symbol()).collect();
    assert!(
        overlay_row.contains("Counter: 2"),
        "expected overlay buffer text across cdylib boundary, got: {overlay_row:?}"
    );
    assert!(matches!(
        overlay.handle_key(TuiKeyEvent::plain(TuiKeyCode::Enter)),
        ErasedOverlayUpdate::Closed { .. }
    ));

    let outcome = exec_task.await.unwrap().expect("command succeeds");
    assert_eq!(outcome, CommandOutcome::Handled);
    assert_eq!(*seen_titles.lock().unwrap(), vec!["native-ratatui demo"]);
}

#[cfg(not(feature = "ratatui"))]
#[tokio::test]
async fn headless_host_loads_ratatui_native_cdylib_and_runs_core_command() {
    use pi_core::AbortHandle;
    use pi_plugin::{CommandContext, CommandOutcome};

    let ratatui_artifact = build_pi_plugin_example(
        "native-ratatui",
        "native,ratatui",
        &fixture_target_dir("native-ratatui-example-cache"),
    );

    let temp = tempfile::tempdir().unwrap();
    let agent_dir = temp.path().join("agent");
    let mut options = NativePluginLoaderOptions::new(temp.path(), &agent_dir);
    options.explicit_paths = vec![ratatui_artifact];
    let loaded = NativePluginLoader::new(options).discover().unwrap();
    assert_eq!(loaded.plugin_factories().len(), 1);

    let runtime = loaded
        .apply_runtime(PiRuntime::builder())
        .build()
        .expect("headless host loads Ratatui cdylib via pi_plugin_create_v42");

    let demo_cmd = runtime
        .registries()
        .command("demo-overlay")
        .expect("demo-overlay registered in headless mode");
    let (_abort, signal) = AbortHandle::new();
    let cmd_ctx = CommandContext::standalone(signal);
    let outcome = demo_cmd
        .execute(cmd_ctx, String::new())
        .await
        .expect("headless command executes cleanly");
    assert_eq!(outcome, CommandOutcome::Handled);
}
