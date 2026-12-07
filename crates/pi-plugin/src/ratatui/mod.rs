//! First-class Ratatui TUI Plugin SDK (`features = ["ratatui"]`).
//!
//! Backed directly by `ratatui-core` + `ratatui-widgets` (zero `crossterm` or OS terminal I/O
//! dependencies). Every trait signature across plugin boundaries uses `ratatui-core` types only
//! (`Line`, `Span`, `Style`, `Color`, `Rect`, `Buffer`), while `widgets` re-exports
//! `ratatui-widgets` for direct widget rendering inside plugins.

pub use ratatui_core::widgets::{StatefulWidget, Widget};
pub use ratatui_core::{buffer, layout, style, symbols, text};
pub use ratatui_widgets as widgets;

mod interaction;
mod markdown;
mod plugin;
mod theme;
mod transcript;

pub use interaction::{
    ErasedOverlayUpdate, ErasedTuiOverlay, TuiCopyFilter, TuiCopyRange, TuiCursor, TuiEffect,
    TuiHoverBand, TuiKeyCode, TuiKeyEvent, TuiKeyModifiers, TuiMouseButton, TuiMouseEvent,
    TuiMouseEventKind, TuiOverlay, TuiOverlayUpdate, TuiRegionPlacement, TuiRegionWidget, TuiSpot,
    TuiSpotEvent, TuiSpotKey, erase_tui_overlay,
};
pub use markdown::{DiffRenderRequest, MarkdownContext, MarkdownMiddleware, MarkdownOpts};
pub use plugin::{
    TUI_REGISTRY_SLOT, TuiOverlayHost, TuiOverlayLauncher, TuiPlugin, TuiRegisterContext,
    TuiRegistry, TuiRegistryBuilder,
};
pub use theme::{
    DefaultTuiTheme, ThemeBgToken, ThemeToken, TuiAppearance, TuiTheme, parse_hex_rgb,
    rgb_to_ansi256,
};
pub use transcript::{
    MessageWidgetRenderer, NextMessageWidget, NextToolWidget, NextTranscriptLayout, RenderedBlock,
    RenderedView, ToolWidgetRenderer, TranscriptAssistantSegment, TranscriptEntry,
    TranscriptEntryKind, TranscriptEntryMeta, TranscriptLayout, TranscriptMiddleware,
    TranscriptShellState, TranscriptToolState, TuiHost, TuiLayoutEnv, TuiLifecycleEvent,
    TuiResetReason,
};

/// Ergonomic imports for Ratatui TUI plugin authors.
pub mod prelude {
    pub use super::{
        DiffRenderRequest, MarkdownContext, MarkdownMiddleware, MarkdownOpts,
        MessageWidgetRenderer, NextMessageWidget, NextToolWidget, NextTranscriptLayout,
        RenderedBlock, RenderedView, StatefulWidget, ThemeBgToken, ThemeToken, ToolWidgetRenderer,
        TranscriptAssistantSegment, TranscriptEntry, TranscriptEntryKind, TranscriptEntryMeta,
        TranscriptLayout, TranscriptMiddleware, TranscriptShellState, TranscriptToolState,
        TuiAppearance, TuiCopyFilter, TuiCopyRange, TuiCursor, TuiEffect, TuiHost, TuiHoverBand,
        TuiKeyCode, TuiKeyEvent, TuiKeyModifiers, TuiLayoutEnv, TuiLifecycleEvent, TuiMouseButton,
        TuiMouseEvent, TuiMouseEventKind, TuiOverlay, TuiOverlayLauncher, TuiOverlayUpdate,
        TuiPlugin, TuiRegionPlacement, TuiRegionWidget, TuiRegisterContext, TuiResetReason,
        TuiSpot, TuiSpotEvent, TuiSpotKey, TuiTheme, Widget,
    };
    pub use ratatui_core::buffer::Buffer;
    pub use ratatui_core::layout::{Alignment, Constraint, Direction, Layout, Rect};
    pub use ratatui_core::style::{Color, Modifier, Style};
    pub use ratatui_core::text::{Line, Span, Text};
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::{AbortHandle, PluginId, RegistriesBuilder};

    struct DemoOverlay {
        cancelled: Arc<AtomicBool>,
    }

    impl TuiOverlay for DemoOverlay {
        type Output = String;

        fn title(&self) -> &str {
            "demo"
        }

        fn desired_height(&self, _width: u16, max_height: u16) -> u16 {
            max_height.min(4)
        }

        fn render(&self, _area: layout::Rect, _buf: &mut buffer::Buffer, _host: &dyn TuiHost) {}

        fn handle_key(&mut self, key: TuiKeyEvent) -> TuiOverlayUpdate<Self::Output> {
            match key.code {
                TuiKeyCode::Enter => TuiOverlayUpdate::Complete("saved".to_string()),
                TuiKeyCode::Esc => TuiOverlayUpdate::Cancel,
                _ => TuiOverlayUpdate::Ignored,
            }
        }

        fn on_cancel(&mut self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn erased_overlay_completes_and_cancels_cleanly() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (mut erased, mut rx) = erase_tui_overlay(DemoOverlay {
            cancelled: Arc::clone(&cancelled),
        });
        assert_eq!(
            erased.handle_key(TuiKeyEvent::plain(TuiKeyCode::Enter)),
            ErasedOverlayUpdate::Closed {
                effect: TuiEffect::None
            }
        );
        assert_eq!(rx.try_recv().unwrap(), Some("saved".to_string()));
        assert!(!cancelled.load(Ordering::SeqCst));

        let cancelled2 = Arc::new(AtomicBool::new(false));
        let (erased2, mut rx2) = erase_tui_overlay(DemoOverlay {
            cancelled: Arc::clone(&cancelled2),
        });
        drop(erased2);
        assert!(cancelled2.load(Ordering::SeqCst));
        assert_eq!(rx2.try_recv().unwrap(), None);
    }

    #[test]
    fn tui_registry_round_trips_through_frozen_registries() {
        struct BannerPlugin;
        impl TuiPlugin for BannerPlugin {
            fn register_tui(&self, ctx: &mut TuiRegisterContext<'_>) -> crate::Result<()> {
                struct Banner;
                impl TuiRegionWidget for Banner {
                    fn id(&self) -> &str {
                        "banner"
                    }
                    fn placement(&self) -> TuiRegionPlacement {
                        TuiRegionPlacement::Header
                    }
                    fn desired_height(
                        &self,
                        _width: u16,
                        _env: &TuiLayoutEnv<'_>,
                        _host: &dyn TuiHost,
                    ) -> u16 {
                        1
                    }
                    fn render(
                        &self,
                        _area: layout::Rect,
                        _buf: &mut buffer::Buffer,
                        _env: &TuiLayoutEnv<'_>,
                        _host: &dyn TuiHost,
                    ) {
                    }
                }
                ctx.register_tui_region(Arc::new(Banner));
                Ok(())
            }
        }

        let mut tui_builder = TuiRegistryBuilder::new();
        tui_builder
            .register_plugin(
                PluginId::new("banner"),
                &BannerPlugin,
                TuiOverlayLauncher::unavailable(),
            )
            .unwrap();
        let mut registries = RegistriesBuilder::new();
        tui_builder.install_into(&mut registries);
        let frozen = registries.freeze();
        let tui = frozen.tui_registry();
        assert_eq!(tui.regions_for(TuiRegionPlacement::Header).len(), 1);
        assert_eq!(
            tui.regions_for(TuiRegionPlacement::Header)[0].id(),
            "banner"
        );
    }

    #[tokio::test]
    async fn unavailable_overlay_launcher_fails_gracefully() {
        let (_handle, signal) = AbortHandle::new();
        let launcher = TuiOverlayLauncher::unavailable();
        let cancelled = Arc::new(AtomicBool::new(false));
        let res = launcher
            .run_overlay(
                DemoOverlay {
                    cancelled: Arc::clone(&cancelled),
                },
                signal,
            )
            .await;
        assert!(res.is_err());
    }
}
