//! Example external native `cdylib` Ratatui plugin using `#[pi_plugin::native_plugin(ratatui)]`.
//!
//! Build with:
//! `cargo build -p pi-plugin --example native-ratatui --features native,ratatui`
//!
//! Load the resulting library in the interactive TUI with:
//! `pi --native-plugin /absolute/path/to/libnative_ratatui.dylib`
//! (use `.so` on Linux or `.dll` on Windows), then run `/demo-overlay`.
//!
//! Because `#[pi_plugin::native_plugin(ratatui)]` emits both `pi_plugin_create_v42` and
//! `pi_plugin_create_tui_v42`, the same compiled library also loads cleanly in headless hosts
//! (without `feature = "ratatui"`) where `/demo-overlay` gracefully degrades to a status message.

use std::sync::{Arc, OnceLock};

use pi_plugin::prelude::*;
use pi_plugin::ratatui::prelude::*;

#[derive(Default)]
struct NativeRatatuiDemoPlugin {
    launcher: Arc<OnceLock<TuiOverlayLauncher>>,
}

#[pi_plugin::native_plugin(ratatui, id = "native-ratatui-demo")]
impl Plugin for NativeRatatuiDemoPlugin {
    fn register(&self, context: &mut RegisterContext<'_>) -> Result<()> {
        context.register_command(Arc::new(DemoOverlayCommand {
            launcher: Arc::clone(&self.launcher),
        }))?;
        Ok(())
    }
}

impl TuiPlugin for NativeRatatuiDemoPlugin {
    fn register_tui(&self, ctx: &mut TuiRegisterContext<'_>) -> Result<()> {
        let _ = self.launcher.set(ctx.overlay_launcher());
        ctx.register_tui_region(Arc::new(DemoHeaderBanner));
        ctx.register_transcript_middleware(Arc::new(DemoTranscriptBanner));
        Ok(())
    }
}

struct DemoHeaderBanner;

impl TuiRegionWidget for DemoHeaderBanner {
    fn id(&self) -> &str {
        "native-ratatui-demo:header"
    }

    fn placement(&self) -> TuiRegionPlacement {
        TuiRegionPlacement::Header
    }

    fn desired_height(&self, _width: u16, _env: &TuiLayoutEnv<'_>, _host: &dyn TuiHost) -> u16 {
        1
    }

    fn render(&self, area: Rect, buf: &mut Buffer, _env: &TuiLayoutEnv<'_>, host: &dyn TuiHost) {
        let style = host
            .theme()
            .fg(ThemeToken::Accent)
            .add_modifier(Modifier::BOLD);
        buf.set_string(area.x, area.y, "native-ratatui demo active", style);
    }
}

struct DemoTranscriptBanner;

impl TranscriptMiddleware for DemoTranscriptBanner {
    fn layout(
        &self,
        entries: &[TranscriptEntry],
        env: &TuiLayoutEnv<'_>,
        host: &dyn TuiHost,
        next: NextTranscriptLayout<'_>,
    ) -> TranscriptLayout {
        let mut layout = next(entries, env, host);
        let style = host.theme().fg(ThemeToken::Muted);
        layout.blocks.insert(
            0,
            RenderedBlock::from_view(
                None,
                RenderedView::from_lines(vec![Line::from(Span::styled(
                    "[native-ratatui transcript middleware]",
                    style,
                ))]),
            ),
        );
        layout
    }
}

struct DemoOverlayCommand {
    launcher: Arc<OnceLock<TuiOverlayLauncher>>,
}

#[async_trait]
impl Command for DemoOverlayCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "demo-overlay".into(),
            description: "Open a native Ratatui counter overlay".into(),
            argument_hint: None,
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        _args: String,
    ) -> std::result::Result<CommandOutcome, CommandError> {
        let Some(launcher) = self
            .launcher
            .get()
            .filter(|launcher| launcher.is_available())
        else {
            let _ = context.ui.notify(
                NoticeLevel::Info,
                "native-ratatui demo running headless (no interactive TUI overlay host)",
            );
            return Ok(CommandOutcome::Handled);
        };
        let result = launcher
            .run_overlay(DemoCounterOverlay { count: 0 }, context.signal().clone())
            .await
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        if let Some(value) = result {
            let _ = context.ui.notify(
                NoticeLevel::Info,
                format!("Native Ratatui overlay confirmed: {value}"),
            );
        }
        Ok(CommandOutcome::Handled)
    }
}

struct DemoCounterOverlay {
    count: u32,
}

impl TuiOverlay for DemoCounterOverlay {
    type Output = u32;

    fn title(&self) -> &str {
        "native-ratatui demo"
    }

    fn desired_height(&self, _width: u16, max_height: u16) -> u16 {
        3.min(max_height)
    }

    fn render(&self, area: Rect, buf: &mut Buffer, host: &dyn TuiHost) {
        if area.is_empty() {
            return;
        }
        let accent = host
            .theme()
            .fg(ThemeToken::Accent)
            .add_modifier(Modifier::BOLD);
        let text = format!(
            "Counter: {}  (+/- to adjust, Enter to confirm, Esc to cancel)",
            self.count
        );
        buf.set_string(area.x, area.y, text, accent);
    }

    fn handle_key(&mut self, key: TuiKeyEvent) -> TuiOverlayUpdate<Self::Output> {
        match key.code {
            TuiKeyCode::Char('+') | TuiKeyCode::Up | TuiKeyCode::Right => {
                self.count = self.count.saturating_add(1);
                TuiOverlayUpdate::Handled
            }
            TuiKeyCode::Char('-') | TuiKeyCode::Down | TuiKeyCode::Left => {
                self.count = self.count.saturating_sub(1);
                TuiOverlayUpdate::Handled
            }
            TuiKeyCode::Enter => TuiOverlayUpdate::Complete(self.count),
            TuiKeyCode::Esc => TuiOverlayUpdate::Cancel,
            _ => TuiOverlayUpdate::Ignored,
        }
    }
}
