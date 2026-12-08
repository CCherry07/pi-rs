//! First-class Ratatui TUI implementation of [`crate::StarlinePlugin`] (`features = ["ratatui"]`).

pub(crate) mod footer;
pub(crate) mod overlays;
pub(crate) mod state;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use pi_plugin::ratatui::{TuiPlugin, TuiRegisterContext};

use crate::StarlinePlugin;

use self::footer::{StarlineEditorHint, StarlineFooterRegion};

impl TuiPlugin for StarlinePlugin {
    fn register_tui(&self, ctx: &mut TuiRegisterContext<'_>) -> pi_plugin::Result<()> {
        self.ui_state.mark_tui_active();
        self.ui_state.set_launcher(ctx.overlay_launcher());
        ctx.register_tui_region(Arc::new(StarlineFooterRegion::new(Arc::clone(
            &self.ui_state,
        ))));
        ctx.register_editor_hint(Arc::new(StarlineEditorHint::new(Arc::clone(
            &self.ui_state,
        ))));
        Ok(())
    }
}
