//! First-class Ratatui TUI implementation of [`crate::TidyPlugin`] (`features = ["ratatui"]`).

pub(crate) mod chrome;
pub(crate) mod groups;
pub(crate) mod markdown;
pub(crate) mod settings_overlay;
pub(crate) mod state;
pub(crate) mod tools;
pub(crate) mod turns;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use pi_plugin::ratatui::{TuiCopyFilter, TuiCopyRange, TuiPlugin, TuiRegisterContext};

use crate::TidyPlugin;
use crate::clean_copy::clean_selected_rows;

use self::markdown::TidyMarkdownMiddleware;
use self::state::TidyUiState;
use self::tools::{TidyMessageWidgetRenderer, TidyToolWidgetRenderer};
use self::turns::TidyTranscriptMiddleware;

/// Copy filter wrapping [`clean_selected_rows`] to strip tidy frames and rails when copying.
struct TidyCopyFilter {
    ui_state: Arc<TidyUiState>,
}

impl TuiCopyFilter for TidyCopyFilter {
    fn filter_copy(
        &self,
        _text: &str,
        screen_rows: &[&str],
        range: TuiCopyRange,
    ) -> Option<String> {
        let cfg = self.ui_state.config();
        if !cfg.enabled || !cfg.clean_copy {
            return None;
        }
        clean_selected_rows(
            screen_rows,
            range.start_row,
            range.start_col,
            range.end_row,
            range.end_col,
        )
    }
}

impl TuiPlugin for TidyPlugin {
    fn register_tui(&self, ctx: &mut TuiRegisterContext<'_>) -> pi_plugin::Result<()> {
        self.ui_state.mark_tui_active();
        self.ui_state.set_launcher(ctx.overlay_launcher());
        ctx.register_transcript_middleware(Arc::new(TidyTranscriptMiddleware::new(Arc::clone(
            &self.ui_state,
        ))));
        ctx.register_tool_widget_renderer(Arc::new(TidyToolWidgetRenderer::new(Arc::clone(
            &self.ui_state,
        ))));
        ctx.register_message_widget_renderer(Arc::new(TidyMessageWidgetRenderer::new(Arc::clone(
            &self.ui_state,
        ))));
        ctx.register_markdown_middleware(Arc::new(TidyMarkdownMiddleware::new(Arc::clone(
            &self.ui_state,
        ))));
        ctx.register_copy_filter(Arc::new(TidyCopyFilter {
            ui_state: Arc::clone(&self.ui_state),
        }));
        Ok(())
    }
}
