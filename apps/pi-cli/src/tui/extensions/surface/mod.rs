//! One Rust UI runtime for native and JavaScript plugin descriptions.
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use crossterm::event::Event;
use pi_plugin::{
    UiCommand, UiHostOperation, UiHostRequest, UiProductCommand, UiRegionPlacement,
    UiSurfaceCommand, UiSurfaceEvent, UiSurfaceFrame, UiSurfaceSnapshot,
};
use ratatui::{layout::Rect, text::Line};
use tokio::sync::oneshot;

use super::super::{UiPalette, terminal::TerminalAppearance, theme::Theme};
use super::bridge::SurfaceRequest;
mod custom;
#[cfg(test)]
mod mouse_tests;
mod overlay;
mod owners;
mod runtime;

pub(in crate::tui) struct ExtensionSurface {
    graphics: RefCell<super::graphics::Graphics>,
    frame: UiSurfaceFrame,
    host_statuses: std::collections::BTreeMap<String, String>,
    owners: owners::SurfaceOwners,
    forwarded: VecDeque<Event>,
    expected_transcript: HashMap<usize, String>,
    transcript_revision: u64,
    snapshot: UiSurfaceSnapshot,
    palette: Cell<UiPalette>,
    theme: RefCell<Arc<Theme>>,
}

/// Product work left after the surface has consumed protocol-local state changes.
///
/// The TUI and startup adapters execute these effects; they never interpret `UiCommand`
/// directly. This keeps owner admission, retirement, focus and wake semantics inside the surface.
pub(in crate::tui) enum Effect {
    ClearOwner {
        owner: String,
    },
    HostOperation {
        owner: String,
        id: u64,
        operation: UiHostOperation,
    },
    Product {
        owner: String,
        command: UiProductCommand,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum InputDisposition {
    Ignored,
    /// Consumed by a local Rust control or focus change; screen needs redraw.
    Handled,
    /// Dispatched asynchronously to a remote extension component (e.g. CustomInput / Shortcut);
    /// the rendered surface has not changed yet.
    Dispatched,
    /// Deferred pending an async custom mouse reply; the rendered surface has not changed yet.
    Deferred,
}

impl InputDisposition {
    pub(in crate::tui) fn consumed(self) -> bool {
        self != Self::Ignored
    }

    pub(in crate::tui) fn needs_redraw(self) -> bool {
        self == Self::Handled
    }
}

pub(in crate::tui) struct SurfaceRequestOutcome {
    pub(in crate::tui) effect: Option<Effect>,
    pub(in crate::tui) visual_dirty: bool,
    pub(in crate::tui) snapshot_dirty: bool,
}

impl Default for ExtensionSurface {
    fn default() -> Self {
        Self {
            graphics: RefCell::default(),
            frame: UiSurfaceFrame::default(),
            host_statuses: std::collections::BTreeMap::new(),
            owners: owners::SurfaceOwners::default(),
            forwarded: VecDeque::new(),
            expected_transcript: HashMap::new(),
            transcript_revision: 0,
            snapshot: UiSurfaceSnapshot::default(),
            palette: Cell::new(UiPalette::from_background(None)),
            theme: RefCell::new(Arc::new(Theme::system(TerminalAppearance::Dark))),
        }
    }
}

impl ExtensionSurface {
    pub(in crate::tui) fn handle_request(
        &mut self,
        request: SurfaceRequest,
        snapshot: &UiSurfaceSnapshot,
    ) -> Option<Effect> {
        self.handle_request_tracked(request, snapshot).effect
    }

    pub(in crate::tui) fn handle_request_tracked(
        &mut self,
        request: SurfaceRequest,
        snapshot: &UiSurfaceSnapshot,
    ) -> SurfaceRequestOutcome {
        match request {
            SurfaceRequest::Status { key, text } => {
                let normalized = text
                    .as_deref()
                    .map(|raw| raw.split_whitespace().collect::<Vec<_>>().join(" "))
                    .filter(|clean| !clean.is_empty());
                let changed = match normalized {
                    Some(clean) => {
                        self.host_statuses.insert(key, clean.clone()).as_deref()
                            != Some(clean.as_str())
                    }
                    None => self.host_statuses.remove(&key).is_some(),
                };
                SurfaceRequestOutcome {
                    effect: None,
                    visual_dirty: changed,
                    snapshot_dirty: false,
                }
            }
            SurfaceRequest::Exchange(frame, response) => {
                let changed = self.exchange(frame, response, snapshot);
                SurfaceRequestOutcome {
                    effect: None,
                    visual_dirty: changed,
                    snapshot_dirty: changed,
                }
            }
            SurfaceRequest::Command(owner, UiCommand::Surface(UiSurfaceCommand::Close)) => {
                self.retire(owner.clone());
                let mut refreshed = snapshot.clone();
                refreshed.regions = self.region_snapshots();
                self.refresh(&refreshed);
                SurfaceRequestOutcome {
                    effect: Some(Effect::ClearOwner { owner }),
                    visual_dirty: true,
                    snapshot_dirty: true,
                }
            }
            SurfaceRequest::Command(owner, _) if !self.accepts(&owner) => SurfaceRequestOutcome {
                effect: None,
                visual_dirty: false,
                snapshot_dirty: false,
            },
            SurfaceRequest::Command(owner, UiCommand::Surface(command)) => match command {
                UiSurfaceCommand::Wake => {
                    self.wake(&owner, snapshot);
                    SurfaceRequestOutcome {
                        effect: None,
                        visual_dirty: false,
                        snapshot_dirty: false,
                    }
                }
                UiSurfaceCommand::Focus { region_id, node_id } => {
                    let changed = self.focus(&owner, &region_id, &node_id);
                    SurfaceRequestOutcome {
                        effect: None,
                        visual_dirty: changed,
                        snapshot_dirty: changed,
                    }
                }
                UiSurfaceCommand::Unfocus { region_id, target } => {
                    self.owners.unfocus(&owner, &region_id, target.as_ref());
                    SurfaceRequestOutcome {
                        effect: None,
                        visual_dirty: true,
                        snapshot_dirty: true,
                    }
                }
                UiSurfaceCommand::MouseResult { id, result } => {
                    let changed = self.owners.mouse_result(&owner, id, result, snapshot);
                    SurfaceRequestOutcome {
                        effect: None,
                        visual_dirty: changed,
                        snapshot_dirty: changed,
                    }
                }
                UiSurfaceCommand::Close => unreachable!("close handled before owner admission"),
            },
            SurfaceRequest::Command(owner, UiCommand::Host(UiHostRequest { id, operation })) => {
                if matches!(
                    &operation,
                    UiHostOperation::ExternalEditor { .. } | UiHostOperation::Suspend
                ) {
                    self.cancel_mouse();
                }
                SurfaceRequestOutcome {
                    effect: Some(Effect::HostOperation {
                        owner,
                        id,
                        operation,
                    }),
                    visual_dirty: true,
                    snapshot_dirty: true,
                }
            }
            SurfaceRequest::Command(owner, UiCommand::Product(command)) => SurfaceRequestOutcome {
                effect: Some(Effect::Product { owner, command }),
                visual_dirty: true,
                snapshot_dirty: true,
            },
        }
    }

    pub(in crate::tui) fn finish_host_operation(
        &mut self,
        owner: &str,
        id: u64,
        result: Result<Option<String>, String>,
        snapshot: &UiSurfaceSnapshot,
    ) {
        self.reset_graphics();
        self.host_result(owner, id, result, snapshot);
    }
    pub(in crate::tui) fn hide_working(&self) -> bool {
        self.frame.hide_working
    }
    pub(in crate::tui) fn has_header(&self) -> bool {
        self.frame
            .regions
            .iter()
            .any(|region| region.placement == UiRegionPlacement::Header)
    }
    pub(in crate::tui) fn renders_transcript(&self) -> bool {
        self.frame.render_transcript
    }
    pub(in crate::tui) fn transcript_revision(&self) -> u64 {
        self.transcript_revision
    }
    pub(in crate::tui) fn pop_input(&mut self) -> Option<(Event, bool)> {
        self.forwarded
            .pop_front()
            .map(|event| (event, true))
            .or_else(|| self.owners.pop_mouse_input())
    }
    pub(in crate::tui) fn forward(&mut self, event: Event) {
        self.forwarded.push_back(event);
    }
    pub(in crate::tui) fn set_images_enabled(&self, enabled: bool) {
        self.graphics.borrow_mut().set_enabled(enabled);
    }
    pub(in crate::tui) fn image_protocol_supported() -> bool {
        super::graphics::Graphics::protocol_supported()
    }
    pub(in crate::tui) fn record_image(
        &self,
        data: &str,
        mime_type: &str,
        alt: &str,
        area: Rect,
    ) -> bool {
        self.graphics
            .borrow_mut()
            .record_image(data, mime_type, alt, area)
    }
    pub(in crate::tui) fn record_link(&self, url: &str, area: Rect) {
        self.graphics.borrow_mut().record_link(url, area);
    }
    pub(in crate::tui) fn begin_frame(&self) {
        self.owners.begin_frame();
        self.graphics.borrow_mut().begin();
    }
    pub(in crate::tui) fn reset_graphics(&self) {
        self.graphics.borrow_mut().reset();
    }
    pub(in crate::tui) fn prepare_frame(
        &self,
        buffer: &ratatui::buffer::Buffer,
    ) -> super::graphics::Paint {
        self.graphics.borrow_mut().prepare(buffer)
    }
    #[cfg(test)]
    pub(in crate::tui) fn push_region(&mut self, region: pi_plugin::UiRegion) {
        self.frame.regions.push(region);
    }
    pub(in crate::tui) fn set_palette(&self, palette: UiPalette) {
        self.palette.set(palette);
    }
    pub(in crate::tui) fn set_theme(&self, theme: Arc<Theme>) {
        *self.theme.borrow_mut() = theme;
    }
    pub(in crate::tui) fn exchange(
        &mut self,
        frame: UiSurfaceFrame,
        response: oneshot::Sender<UiSurfaceEvent>,
        snapshot: &UiSurfaceSnapshot,
    ) -> bool {
        self.snapshot = snapshot.clone();
        let changed = self.owners.exchange(frame, response, snapshot);
        if changed {
            self.compose();
        }
        changed
    }
    pub(in crate::tui) fn refresh(&mut self, snapshot: &UiSurfaceSnapshot) {
        let expected: HashMap<_, _> = snapshot
            .transcript
            .iter()
            .map(|item| (item.index, item.fingerprint.clone()))
            .collect();
        if expected != self.expected_transcript
            || snapshot.transcript_width != self.snapshot.transcript_width
        {
            self.expected_transcript = expected;
            self.transcript_revision = self.transcript_revision.wrapping_add(1);
        }
        self.snapshot = snapshot.clone();
        self.owners.refresh(snapshot);
    }
    pub(in crate::tui) fn wake(&mut self, owner: &str, snapshot: &UiSurfaceSnapshot) {
        self.owners.wake(owner, snapshot);
    }
    pub(in crate::tui) fn host_result(
        &mut self,
        owner: &str,
        id: u64,
        result: Result<Option<String>, String>,
        snapshot: &UiSurfaceSnapshot,
    ) {
        self.owners.host_result(owner, id, result, snapshot);
    }
    fn compose(&mut self) {
        let frame = self.owners.compose();
        if self.frame.transcript != frame.transcript {
            self.transcript_revision = self.transcript_revision.wrapping_add(1);
        }
        self.frame = frame;
    }
    #[cfg(test)]
    pub(in crate::tui) fn input(&mut self, event: Event, snapshot: &UiSurfaceSnapshot) -> bool {
        self.input_packet(Some(event), None, snapshot).consumed()
    }
    pub(in crate::tui) fn input_packet(
        &mut self,
        event: Option<Event>,
        _raw: Option<&str>,
        snapshot: &UiSurfaceSnapshot,
    ) -> InputDisposition {
        event.map_or(InputDisposition::Ignored, |event| {
            self.owners.input_packet(&event, snapshot)
        })
    }
    // The terminal loop stays live while a custom mouse reply is pending. Only ordered input is
    // deferred; provider output, painting, cancellation and terminal events continue normally.
    pub(in crate::tui) fn can_accept_input(&self) -> bool {
        true
    }
    pub(in crate::tui) fn mouse_deadline(&self) -> Option<std::time::Instant> {
        self.owners.mouse_deadline()
    }
    pub(in crate::tui) fn expire_mouse(&mut self) {
        self.owners.expire_mouse(std::time::Instant::now());
    }
    pub(in crate::tui) fn cancel_mouse(&mut self) {
        self.owners.cancel_mouse();
    }
    pub(in crate::tui) fn take_mouse_selection_reset(&mut self) -> bool {
        self.owners.take_mouse_selection_reset()
    }
    pub(in crate::tui) fn wants_mouse_event(&self, raw: crossterm::event::MouseEvent) -> bool {
        self.owners.wants_mouse_event(raw)
    }
    pub(in crate::tui) fn focus(&mut self, owner: &str, region_id: &str, node_id: &str) -> bool {
        self.owners.focus(owner, region_id, node_id)
    }
    pub(in crate::tui) fn accepts(&self, owner: &str) -> bool {
        self.owners.accepts(owner)
    }
    pub(in crate::tui) fn region_snapshots(&self) -> Vec<pi_plugin::UiRegionSnapshot> {
        self.owners.snapshots()
    }
    pub(in crate::tui) fn retire(&mut self, owner: String) {
        self.owners.retire(owner);
        self.compose();
    }
    pub(in crate::tui) fn close(&mut self) {
        self.owners.close();
        self.frame = UiSurfaceFrame::default();
        self.expected_transcript.clear();
        self.transcript_revision = self.transcript_revision.wrapping_add(1);
    }
    pub(in crate::tui) fn has_regions(&self) -> bool {
        !self.frame.regions.is_empty()
    }
    pub(in crate::tui) fn has_active_input_targets(&self) -> bool {
        self.owners.has_active_input_targets()
    }
    pub(in crate::tui) fn has_focused_region(&self) -> bool {
        self.owners.has_focused_region()
    }
    pub(in crate::tui) fn ime_cursor_position(&self) -> Option<ratatui::layout::Position> {
        self.owners.focused_cursor_position()
    }
    pub(in crate::tui) fn has_spinning_presentation(&self) -> bool {
        self.frame.transcript.iter().any(|item| {
            self.expected_transcript.get(&item.index) == Some(&item.fingerprint)
                && item
                    .presentation
                    .as_ref()
                    .is_some_and(pi_plugin::Presentation::contains_spinner)
        })
    }
    pub(in crate::tui) fn transcript_presentation(
        &self,
        index: usize,
    ) -> Option<&pi_plugin::Presentation> {
        self.frame
            .transcript
            .iter()
            .find(|item| {
                item.index == index
                    && self.expected_transcript.get(&index) == Some(&item.fingerprint)
            })
            .and_then(|item| item.presentation.as_ref())
    }
    pub(in crate::tui) fn transcript_lines(&self, index: usize) -> Option<Vec<Line<'static>>> {
        let theme = self.theme.borrow();
        self.frame
            .transcript
            .iter()
            .find(|item| {
                item.index == index
                    && self.expected_transcript.get(&index) == Some(&item.fingerprint)
                    && item.presentation.is_none()
            })
            .and_then(|item| item.root.as_ref())
            .map(|root| runtime::render_lines(root, self.snapshot.transcript_width.max(1), &theme))
    }
    pub(in crate::tui) fn record_transcript_graphics(
        &self,
        index: usize,
        area: Rect,
        scroll: usize,
    ) {
        let theme = self.theme.borrow();
        if let Some(root) = self
            .frame
            .transcript
            .iter()
            .find(|item| {
                item.index == index
                    && self.expected_transcript.get(&index) == Some(&item.fingerprint)
                    && item.presentation.is_none()
            })
            .and_then(|item| item.root.as_ref())
        {
            runtime::visit_paint_nodes(root, area.width, &theme, &mut |node, image| {
                let scroll = scroll.min(usize::from(u16::MAX)) as u16;
                if image.y < scroll {
                    return;
                }
                let target = Rect::new(
                    area.x.saturating_add(image.x),
                    area.y.saturating_add(image.y - scroll),
                    image.width,
                    image.height,
                );
                if target.intersection(area) == target {
                    runtime::paint_graphics(node, target, &mut self.graphics.borrow_mut());
                }
            });
        }
    }
    pub(in crate::tui) fn has_custom_footer(&self) -> bool {
        self.frame
            .regions
            .iter()
            .any(|region| region.placement == UiRegionPlacement::Footer && region.id != "_statuses")
    }

    pub(in crate::tui) fn extension_statuses(&self) -> Vec<(String, String)> {
        let mut statuses = Vec::new();
        for region in &self.frame.regions {
            if region.placement == UiRegionPlacement::Footer
                && region.id == "_statuses"
                && let pi_plugin::UiNodeKind::Text { text, .. } = &region.root.kind
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    statuses.push((region.id.clone(), trimmed.to_string()));
                }
            }
        }
        for (key, text) in &self.host_statuses {
            statuses.push((key.clone(), text.clone()));
        }
        statuses
    }

    pub(in crate::tui) fn height(&self, placement: UiRegionPlacement, max: u16) -> u16 {
        let theme = self.theme.borrow();
        let inline_editor = placement == UiRegionPlacement::Editor;
        self.frame
            .regions
            .iter()
            .filter(|region| {
                region.placement == placement
                    && !(placement == UiRegionPlacement::Footer && region.id == "_statuses")
            })
            .map(|region| {
                usize::from(runtime::measure(
                    &region.root,
                    self.snapshot.columns,
                    &theme,
                    inline_editor,
                ))
            })
            .sum::<usize>()
            .min(usize::from(max)) as u16
    }
    pub(in crate::tui) fn startup_areas(
        &self,
        columns: u16,
        rows: u16,
    ) -> Vec<pi_plugin::UiSurfaceArea> {
        use UiRegionPlacement as P;
        let theme = self.theme.borrow();
        let mut row = 0;
        [
            P::Header,
            P::AboveEditor,
            P::Editor,
            P::BelowEditor,
            P::Footer,
        ]
        .into_iter()
        .map(|placement| {
            let inline_editor = placement == P::Editor;
            let height = self
                .frame
                .regions
                .iter()
                .filter(|region| region.placement == placement)
                .map(|region| {
                    usize::from(runtime::measure(
                        &region.root,
                        columns,
                        &theme,
                        inline_editor,
                    ))
                })
                .sum::<usize>()
                .min(usize::from(rows.saturating_sub(row))) as u16;
            let area = pi_plugin::UiSurfaceArea {
                placement,
                row,
                column: 0,
                width: columns,
                height,
            };
            row += height;
            area
        })
        .collect()
    }
    pub(in crate::tui) fn draw_regions(
        &self,
        frame: &mut ratatui::Frame<'_>,
        placement: UiRegionPlacement,
        area: Rect,
    ) {
        let theme = self.theme.borrow();
        self.owners.draw_regions(
            frame,
            placement,
            area,
            &theme,
            &mut self.graphics.borrow_mut(),
        );
    }
    pub(in crate::tui) fn draw_overlays(&self, frame: &mut ratatui::Frame<'_>) {
        let theme = self.theme.borrow();
        self.owners
            .draw_overlays(frame, &theme, &mut self.graphics.borrow_mut());
    }
}

impl Drop for ExtensionSurface {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pi_plugin::{
        UiInteraction, UiMultiSelectAction, UiMultiSelectOption, UiMultiSelectRequest,
        UiMultiSelectResponse, UiNode, UiNodeKind, UiRegion,
    };
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    fn json_value(value: &serde_json::value::RawValue) -> serde_json::Value {
        serde_json::from_str(value.get()).unwrap()
    }

    fn description(owner: &str, revision: u64, kind: UiNodeKind) -> UiSurfaceFrame {
        UiSurfaceFrame {
            owner: owner.into(),
            revision,
            regions: vec![UiRegion {
                id: "dialog".into(),
                placement: UiRegionPlacement::Overlay,
                root: UiNode {
                    id: "control".into(),
                    kind,
                },
                overlay: None,
            }],
            ..Default::default()
        }
    }
    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn mount(
        surface: &mut ExtensionSurface,
        frame: UiSurfaceFrame,
    ) -> oneshot::Receiver<UiSurfaceEvent> {
        let (sender, receiver) = oneshot::channel();
        surface.exchange(frame, sender, &UiSurfaceSnapshot::default());
        receiver
    }
    fn visible(surface: &ExtensionSurface) -> String {
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal.draw(|frame| surface.draw_overlays(frame)).unwrap();
        use unicode_width::UnicodeWidthStr;
        let buffer = terminal.backend().buffer();
        let mut result = String::new();
        for row in 0..8 {
            let mut column = 0;
            while column < 20 {
                let symbol = buffer[(column, row)].symbol();
                result.push_str(symbol);
                column += symbol.width().max(1) as u16;
            }
        }
        result
    }

    fn visible_at(surface: &ExtensionSurface, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| surface.draw_overlays(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|row| {
                (0..width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hidden_overlays_keep_edits_and_restore_focus_across_owners() {
        let input = || UiNodeKind::Input {
            initial_value: String::new(),
            placeholder: String::new(),
            completions: Vec::new(),
        };
        let mut surface = ExtensionSurface::default();
        let mut lower = mount(&mut surface, description("lower", 1, input()));
        let mut upper_frame = description("upper", 1, input());
        let mut upper = mount(&mut surface, upper_frame.clone());
        assert!(surface.input(key(KeyCode::Char('b')), &UiSurfaceSnapshot::default()));
        assert!(matches!(
            upper.try_recv().unwrap(),
            UiSurfaceEvent::Interaction {
                event: UiInteraction::Change { .. },
                ..
            }
        ));
        upper_frame.revision = 2;
        upper_frame.regions[0].overlay = Some(pi_plugin::UiOverlayOptions {
            hidden: true,
            ..Default::default()
        });
        let _hidden = mount(&mut surface, upper_frame.clone());
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "lower" && region.focused)
        );
        assert!(surface.input(key(KeyCode::Char('a')), &UiSurfaceSnapshot::default()));
        assert!(matches!(
            lower.try_recv().unwrap(),
            UiSurfaceEvent::Interaction {
                event: UiInteraction::Change { .. },
                ..
            }
        ));
        upper_frame.revision = 3;
        upper_frame.regions[0].overlay.as_mut().unwrap().hidden = false;
        let mut shown = mount(&mut surface, upper_frame);
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "upper" && region.focused)
        );
        surface.input(key(KeyCode::Enter), &UiSurfaceSnapshot::default());
        assert!(
            matches!(shown.try_recv().unwrap(), UiSurfaceEvent::Interaction { event: UiInteraction::Submit { value }, .. } if json_value(value.as_ref()) == json!("b"))
        );
        surface.retire("upper".into());
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "lower" && region.focused)
        );
    }

    #[test]
    fn passive_overlays_can_be_focused_raised_and_released_to_the_composer() {
        let input = || UiNodeKind::Input {
            initial_value: String::new(),
            placeholder: String::new(),
            completions: Vec::new(),
        };
        let mut surface = ExtensionSurface::default();
        let _lower = mount(&mut surface, description("lower", 1, input()));
        let mut passive = description("passive", 1, input());
        passive.regions[0].overlay = Some(pi_plugin::UiOverlayOptions {
            non_capturing: true,
            modal: false,
            ..Default::default()
        });
        let _passive = mount(&mut surface, passive);
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "lower" && region.focused)
        );
        surface.focus("passive", "dialog", "control");
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "passive" && region.focused)
        );
        visible(&surface);
        assert!(
            surface
                .region_snapshots()
                .iter()
                .all(|region| region.bounds.is_some())
        );
        surface.handle_request(
            SurfaceRequest::Command(
                "passive".into(),
                UiCommand::Surface(UiSurfaceCommand::Unfocus {
                    region_id: "dialog".into(),
                    target: None,
                }),
            ),
            &UiSurfaceSnapshot::default(),
        );
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "lower" && region.focused)
        );
        surface.handle_request(
            SurfaceRequest::Command(
                "lower".into(),
                UiCommand::Surface(UiSurfaceCommand::Unfocus {
                    region_id: "dialog".into(),
                    target: Some(pi_plugin::UiFocusTarget::App),
                }),
            ),
            &UiSurfaceSnapshot::default(),
        );
        assert!(!surface.input(key(KeyCode::Char('c')), &UiSurfaceSnapshot::default()));
        assert!(
            surface
                .region_snapshots()
                .iter()
                .all(|region| !region.focused)
        );
    }

    #[test]
    fn unfocus_transfers_only_the_callers_current_focus_to_a_visible_target() {
        let mut surface = ExtensionSurface::default();
        let mut frame = description(
            "owner",
            1,
            UiNodeKind::Input {
                initial_value: String::new(),
                placeholder: String::new(),
                completions: Vec::new(),
            },
        );
        for id in ["passive", "target"] {
            let mut region = frame.regions[0].clone();
            region.id = id.into();
            region.overlay = Some(pi_plugin::UiOverlayOptions {
                non_capturing: true,
                modal: false,
                ..Default::default()
            });
            frame.regions.push(region);
        }
        let mut receiver = mount(&mut surface, frame.clone());
        let transfer = |surface: &mut ExtensionSurface, source: &str, target: &str| {
            surface.handle_request(
                SurfaceRequest::Command(
                    "owner".into(),
                    UiCommand::Surface(UiSurfaceCommand::Unfocus {
                        region_id: source.into(),
                        target: Some(pi_plugin::UiFocusTarget::Region {
                            region_id: target.into(),
                        }),
                    }),
                ),
                &UiSurfaceSnapshot::default(),
            );
        };
        let focused = |surface: &ExtensionSurface| {
            surface
                .region_snapshots()
                .into_iter()
                .find(|region| region.focused)
                .map(|region| region.region_id)
        };
        transfer(&mut surface, "passive", "target");
        assert_eq!(focused(&surface).as_deref(), Some("dialog"));
        surface.focus("owner", "passive", "control");
        transfer(&mut surface, "passive", "target");
        assert_eq!(focused(&surface).as_deref(), Some("target"));
        surface.input(key(KeyCode::Char('t')), &UiSurfaceSnapshot::default());
        assert!(
            matches!(receiver.try_recv().unwrap(), UiSurfaceEvent::Interaction { region_id, .. } if region_id == "target")
        );
        frame.revision = 2;
        frame.regions[1].overlay.as_mut().unwrap().hidden = true;
        let _next = mount(&mut surface, frame);
        transfer(&mut surface, "target", "passive");
        assert_eq!(focused(&surface).as_deref(), Some("target"));
    }

    #[test]
    fn hiding_an_overlay_discards_its_queued_input() {
        let mut surface = ExtensionSurface::default();
        let mut frame = description(
            "owner",
            1,
            UiNodeKind::Input {
                initial_value: String::new(),
                placeholder: String::new(),
                completions: Vec::new(),
            },
        );
        let mut first = mount(&mut surface, frame.clone());
        surface.input(key(KeyCode::Char('a')), &UiSurfaceSnapshot::default());
        first.try_recv().unwrap();
        surface.input(key(KeyCode::Enter), &UiSurfaceSnapshot::default());
        frame.revision = 2;
        frame.regions[0].overlay = Some(pi_plugin::UiOverlayOptions {
            hidden: true,
            ..Default::default()
        });
        let mut hidden = mount(&mut surface, frame);
        assert!(matches!(
            hidden.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(!surface.input(key(KeyCode::Enter), &UiSurfaceSnapshot::default()));
        assert!(!surface.has_regions());
    }

    #[test]
    fn multi_selection_uses_the_shared_surface_runtime() {
        let request = UiMultiSelectRequest {
            title: "Procedural Skills".into(),
            options: vec![
                UiMultiSelectOption {
                    label: "[G] Alpha".into(),
                    search_text: "Alpha global".into(),
                    category: Some("G".into()),
                    detail_lines: vec!["Global alpha procedure".into()],
                    read_only: false,
                    sort_values: vec![vec!["2026-01-01".into()], vec!["alpha".into()]],
                },
                UiMultiSelectOption {
                    label: "[P] Beta".into(),
                    search_text: "Beta project".into(),
                    category: Some("P".into()),
                    detail_lines: vec!["Project beta procedure".into()],
                    read_only: false,
                    sort_values: vec![vec!["2026-02-01".into()], vec!["beta".into()]],
                },
            ],
            actions: vec![UiMultiSelectAction {
                id: "delete".into(),
                key: 'd',
                label: "delete".into(),
                enabled: true,
                confirmation: Some("Delete {count} item{plural}?{read_only_note}".into()),
            }],
            categories: vec![
                ("G".into(), "Global [G]".into()),
                ("P".into(), "Project [P]".into()),
            ],
            sort_modes: vec![("Updated".into(), true), ("Name".into(), false)],
            initially_selected: Vec::new(),
            initial_query: String::new(),
            initial_active_categories: Vec::new(),
            initial_sort_mode: 0,
            summary_lines: vec!["Select items with space.".into()],
        };
        let mut surface = ExtensionSurface::default();
        let mut result = mount(
            &mut surface,
            description(
                "native-or-js",
                1,
                UiNodeKind::MultiSelect {
                    request: Box::new(request),
                },
            ),
        );
        let snapshot = UiSurfaceSnapshot::default();
        assert!(visible_at(&surface, 110, 24).contains("2 visible · 2 total · 0 selected"));
        for code in [
            KeyCode::Char('f'),
            KeyCode::Char(' '),
            KeyCode::Enter,
            KeyCode::Char('s'),
            KeyCode::Char(' '),
            KeyCode::Char('/'),
            KeyCode::Char('b'),
            KeyCode::Char('e'),
            KeyCode::Char('t'),
            KeyCode::Tab,
            KeyCode::Char('d'),
        ] {
            assert!(surface.input(key(code), &snapshot));
        }
        let rendered = visible_at(&surface, 110, 24);
        assert!(rendered.contains("1 visible · 2 total · 1 selected"));
        assert!(rendered.contains("Confirm delete: y yes"));
        assert!(surface.input(key(KeyCode::Char('y')), &snapshot));
        let UiSurfaceEvent::Interaction {
            event: UiInteraction::Submit { value },
            ..
        } = result.try_recv().unwrap()
        else {
            panic!("expected multi-selection submission")
        };
        assert_eq!(
            serde_json::from_str::<UiMultiSelectResponse>(value.get()).unwrap(),
            UiMultiSelectResponse {
                selected: vec![1],
                action_id: "delete".into(),
                query: "bet".into(),
                active_categories: vec!["P".into()],
                sort_mode: 1,
            }
        );
    }

    #[test]
    fn native_and_serialized_descriptions_have_identical_rust_rendering() {
        let frame = description(
            "native",
            1,
            UiNodeKind::Column {
                gap: 1,
                children: vec![
                    UiNode {
                        id: "heading".into(),
                        kind: UiNodeKind::Text {
                            text: "选择环境".into(),
                            tone: pi_plugin::UiTone::Accent,
                        },
                    },
                    UiNode {
                        id: "choice".into(),
                        kind: UiNodeKind::Select {
                            options: vec!["测试".into(), "生产".into()],
                            initial_selected: 0,
                        },
                    },
                ],
            },
        );
        let serialized = serde_json::to_string(&frame).unwrap();
        let mut native = ExtensionSurface::default();
        let _native = mount(&mut native, frame);
        let mut js = ExtensionSurface::default();
        let _js = mount(&mut js, serde_json::from_str(&serialized).unwrap());
        assert_eq!(visible(&native), visible(&js));
        native.input(key(KeyCode::Down), &UiSurfaceSnapshot::default());
        js.input(key(KeyCode::Down), &UiSurfaceSnapshot::default());
        assert_eq!(visible(&native), visible(&js));
    }

    #[test]
    fn modal_panels_dim_the_composer_without_dimming_the_selected_option() {
        use ratatui::style::{Color, Modifier, Style};
        use ratatui::widgets::Block;
        for modal in [false, true] {
            let mut frame = description(
                "dialog",
                1,
                UiNodeKind::Panel {
                    title: "Tasks".into(),
                    child: Box::new(UiNode::new(
                        "choice",
                        UiNodeKind::Select {
                            options: vec!["View all tasks".into(), "Create task".into()],
                            initial_selected: 0,
                        },
                    )),
                },
            );
            frame.regions[0].overlay = Some(pi_plugin::UiOverlayOptions {
                width: Some(40),
                modal,
                ..Default::default()
            });
            let mut surface = ExtensionSurface::default();
            let _pending = mount(&mut surface, frame);
            let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
            let composer_background = Color::Rgb(30, 30, 30);
            terminal
                .draw(|frame| {
                    frame.render_widget(
                        Block::default().style(Style::default().bg(composer_background)),
                        frame.area(),
                    );
                    surface.draw_overlays(frame);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(
                buffer[(0, 0)].bg,
                if modal {
                    Color::Reset
                } else {
                    composer_background
                }
            );
            assert_eq!(buffer[(0, 0)].modifier.contains(Modifier::DIM), modal);
            let selected = buffer
                .content
                .iter()
                .find(|cell| cell.symbol() == "→")
                .unwrap();
            let expected_accent = Theme::system(TerminalAppearance::Dark)
                .fg(crate::tui::theme::FgToken::Accent)
                .fg
                .unwrap();
            assert_eq!(selected.fg, expected_accent);
            assert!(!selected.modifier.contains(Modifier::DIM));
            surface.input(key(KeyCode::Down), &UiSurfaceSnapshot::default());
            assert!(visible_at(&surface, 80, 16).contains("→ Create task"));
        }
    }

    #[test]
    fn local_editing_continues_without_plugin_round_trips() {
        let mut surface = ExtensionSurface::default();
        let frame = description(
            "js",
            1,
            UiNodeKind::Input {
                initial_value: String::new(),
                placeholder: "type".into(),
                completions: Vec::new(),
            },
        );
        let mut first = mount(&mut surface, frame.clone());
        let snapshot = UiSurfaceSnapshot::default();
        surface.input(Event::Paste("中文".into()), &snapshot);
        assert!(
            matches!(first.try_recv().unwrap(), UiSurfaceEvent::Interaction { event: UiInteraction::Change { value }, .. } if json_value(value.as_ref()) == json!("中文"))
        );
        surface.input(key(KeyCode::Char('a')), &snapshot);
        surface.input(key(KeyCode::Char('b')), &snapshot);
        surface.input(key(KeyCode::Left), &snapshot);
        surface.input(key(KeyCode::Backspace), &snapshot);
        assert!(visible(&surface).contains("中文b"));
        let mut next = mount(&mut surface, frame.clone());
        assert!(
            matches!(next.try_recv().unwrap(), UiSurfaceEvent::Interaction { event: UiInteraction::Change { value }, .. } if json_value(value.as_ref()) == json!("中文b"))
        );
        surface.input(key(KeyCode::Enter), &snapshot);
        let mut next = mount(&mut surface, frame);
        assert!(
            matches!(next.try_recv().unwrap(), UiSurfaceEvent::Interaction { event: UiInteraction::Submit { value }, .. } if json_value(value.as_ref()) == json!("中文b"))
        );
    }

    #[test]
    fn stale_updates_and_retired_generations_cannot_replace_local_ui() {
        let mut surface = ExtensionSurface::default();
        let frame = description(
            "old",
            2,
            UiNodeKind::Input {
                initial_value: "new".into(),
                placeholder: String::new(),
                completions: Vec::new(),
            },
        );
        let _pending = mount(&mut surface, frame);
        let mut stale = mount(
            &mut surface,
            description(
                "old",
                1,
                UiNodeKind::Input {
                    initial_value: "stale".into(),
                    placeholder: String::new(),
                    completions: Vec::new(),
                },
            ),
        );
        assert!(matches!(
            stale.try_recv().unwrap(),
            UiSurfaceEvent::Refresh { .. }
        ));
        assert!(visible(&surface).contains("new"));
        surface.retire("old".into());
        let mut closed = mount(
            &mut surface,
            description("old", 3, UiNodeKind::Button { text: "bad".into() }),
        );
        assert_eq!(closed.try_recv().unwrap(), UiSurfaceEvent::Closed);
        assert!(!surface.has_regions());
    }

    #[test]
    fn tab_focus_and_selection_emit_semantic_values() {
        let mut surface = ExtensionSurface::default();
        let frame = description(
            "test",
            1,
            UiNodeKind::Column {
                gap: 1,
                children: vec![
                    UiNode {
                        id: "choice".into(),
                        kind: UiNodeKind::Select {
                            options: vec!["A".into(), "B".into()],
                            initial_selected: 0,
                        },
                    },
                    UiNode {
                        id: "button".into(),
                        kind: UiNodeKind::Button { text: "OK".into() },
                    },
                ],
            },
        );
        let mut response = mount(&mut surface, frame.clone());
        let snapshot = UiSurfaceSnapshot::default();
        surface.input(key(KeyCode::Down), &snapshot);
        assert!(
            matches!(response.try_recv().unwrap(), UiSurfaceEvent::Interaction { node_id, event: UiInteraction::Change { value }, .. } if node_id == "choice" && json_value(value.as_ref()) == json!(1))
        );
        surface.input(key(KeyCode::Tab), &snapshot);
        surface.input(key(KeyCode::Enter), &snapshot);
        let mut response = mount(&mut surface, frame);
        assert!(
            matches!(response.try_recv().unwrap(), UiSurfaceEvent::Interaction { node_id, event: UiInteraction::Activate, .. } if node_id == "button")
        );
    }

    #[test]
    fn queued_submission_survives_a_new_revision_of_the_same_component() {
        let mut surface = ExtensionSurface::default();
        let mut frame = description(
            "busy",
            1,
            UiNodeKind::Input {
                initial_value: String::new(),
                placeholder: "before".into(),
                completions: Vec::new(),
            },
        );
        let mut first = mount(&mut surface, frame.clone());
        surface.input(key(KeyCode::Char('a')), &UiSurfaceSnapshot::default());
        assert!(matches!(
            first.try_recv().unwrap(),
            UiSurfaceEvent::Interaction {
                event: UiInteraction::Change { .. },
                ..
            }
        ));
        surface.input(key(KeyCode::Enter), &UiSurfaceSnapshot::default());
        frame.revision = 2;
        frame.regions[0].root.kind = UiNodeKind::Input {
            initial_value: "reset is ignored".into(),
            placeholder: "after".into(),
            completions: Vec::new(),
        };
        let mut response = mount(&mut surface, frame);
        assert!(
            matches!(response.try_recv().unwrap(), UiSurfaceEvent::Interaction { revision: 2, event: UiInteraction::Submit { value }, .. } if json_value(value.as_ref()) == json!("a"))
        );
        assert!(visible(&surface).contains('a'));
    }

    #[test]
    fn completions_and_explicit_focus_are_owned_by_rust() {
        let mut surface = ExtensionSurface::default();
        let frame = description(
            "complete",
            1,
            UiNodeKind::Column {
                gap: 1,
                children: vec![
                    UiNode::new(
                        "name",
                        UiNodeKind::Input {
                            initial_value: "pr".into(),
                            placeholder: String::new(),
                            completions: vec![
                                pi_plugin::UiCompletion {
                                    value: "production".into(),
                                    label: "Production".into(),
                                    description: None,
                                },
                                pi_plugin::UiCompletion {
                                    value: "preview".into(),
                                    label: "Preview".into(),
                                    description: None,
                                },
                            ],
                        },
                    ),
                    UiNode::new(
                        "submit",
                        UiNodeKind::Button {
                            text: "Apply".into(),
                        },
                    ),
                ],
            },
        );
        let mut response = mount(&mut surface, frame.clone());
        surface.input(key(KeyCode::Down), &UiSurfaceSnapshot::default());
        surface.input(key(KeyCode::Tab), &UiSurfaceSnapshot::default());
        assert!(
            matches!(response.try_recv().unwrap(), UiSurfaceEvent::Interaction { node_id, event: UiInteraction::Change { value }, .. } if node_id == "name" && json_value(value.as_ref()) == json!("preview"))
        );
        surface.focus("complete", "dialog", "submit");
        surface.input(key(KeyCode::Enter), &UiSurfaceSnapshot::default());
        let mut response = mount(&mut surface, frame);
        assert!(
            matches!(response.try_recv().unwrap(), UiSurfaceEvent::Interaction { node_id, event: UiInteraction::Activate, .. } if node_id == "submit")
        );
    }

    #[test]
    fn scroll_containers_keep_offsets_in_rust_without_plugin_events() {
        let mut surface = ExtensionSurface::default();
        let mut frame = description(
            "scroll",
            1,
            UiNodeKind::Scroll {
                height: 3,
                child: Box::new(UiNode::text(
                    "content",
                    (0..10)
                        .map(|index| format!("line{index}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
            },
        );
        let mut response = mount(&mut surface, frame.clone());
        assert!(visible(&surface).contains("line0"));
        assert!(!visible(&surface).contains("line3"));
        surface.input(key(KeyCode::PageDown), &UiSurfaceSnapshot::default());
        assert!(!visible(&surface).contains("line0"));
        assert!(visible(&surface).contains("line3"));
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        frame.revision = 2;
        let _response = mount(&mut surface, frame);
        assert!(visible(&surface).contains("line3"));
        surface.input(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 3,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            &UiSurfaceSnapshot::default(),
        );
        assert!(visible(&surface).contains("line6"));
        surface.input(key(KeyCode::Home), &UiSurfaceSnapshot::default());
        assert!(visible(&surface).contains("line0"));
    }

    #[test]
    fn focus_requested_before_mount_targets_the_new_component() {
        let mut surface = ExtensionSurface::default();
        surface.focus("early", "dialog", "second");
        let frame = description(
            "early",
            1,
            UiNodeKind::Column {
                gap: 0,
                children: vec![
                    UiNode::new(
                        "first",
                        UiNodeKind::Button {
                            text: "First".into(),
                        },
                    ),
                    UiNode::new(
                        "second",
                        UiNodeKind::Button {
                            text: "Second".into(),
                        },
                    ),
                ],
            },
        );
        let mut response = mount(&mut surface, frame);
        surface.input(key(KeyCode::Enter), &UiSurfaceSnapshot::default());
        assert!(
            matches!(response.try_recv().unwrap(), UiSurfaceEvent::Interaction { node_id, event: UiInteraction::Activate, .. } if node_id == "second")
        );
    }

    #[test]
    fn request_handling_keeps_protocol_state_inside_the_surface() {
        let snapshot = UiSurfaceSnapshot::default();
        let mut surface = ExtensionSurface::default();
        let frame = description("owner", 1, UiNodeKind::Button { text: "Run".into() });
        let (response, _events) = oneshot::channel();
        assert!(
            surface
                .handle_request(SurfaceRequest::Exchange(frame, response), &snapshot)
                .is_none()
        );
        assert!(surface.has_regions());

        assert!(matches!(
            surface.handle_request(
                SurfaceRequest::Command("owner".into(), UiCommand::Host(UiHostRequest {
                    id: 7,
                    operation: UiHostOperation::Clipboard { text: "copied".into() },
                })),
                &snapshot,
            ),
            Some(Effect::HostOperation { owner, id: 7, operation: UiHostOperation::Clipboard { text } })
                if owner == "owner" && text == "copied"
        ));

        assert!(matches!(
            surface.handle_request(
                SurfaceRequest::Command(
                    "owner".into(),
                    UiCommand::Product(UiProductCommand::Theme {
                        name: "dark".into(),
                    }),
                ),
                &snapshot,
            ),
            Some(Effect::Product { owner, command: UiProductCommand::Theme { name } })
                if owner == "owner" && name == "dark"
        ));
        assert!(
            surface
                .handle_request(
                    SurfaceRequest::Command(
                        "owner".into(),
                        UiCommand::Surface(UiSurfaceCommand::Wake),
                    ),
                    &snapshot,
                )
                .is_none(),
            "wake is consumed by the surface"
        );
        assert!(matches!(
            surface.handle_request(
                SurfaceRequest::Command(
                    "owner".into(),
                    UiCommand::Surface(UiSurfaceCommand::Close),
                ),
                &snapshot,
            ),
            Some(Effect::ClearOwner { owner }) if owner == "owner"
        ));
        assert!(!surface.has_regions());
        assert!(
            surface
                .handle_request(
                    SurfaceRequest::Command(
                        "owner".into(),
                        UiCommand::Product(UiProductCommand::Title {
                            title: "stale".into(),
                        }),
                    ),
                    &snapshot,
                )
                .is_none(),
            "retired owners cannot emit product effects"
        );
        assert!(
            surface
                .handle_request(
                    SurfaceRequest::Command(
                        "owner".into(),
                        UiCommand::Host(UiHostRequest {
                            id: 8,
                            operation: UiHostOperation::Suspend,
                        })
                    ),
                    &snapshot,
                )
                .is_none(),
            "retired owners cannot request physical host operations"
        );
    }

    #[test]
    fn closing_cross_owner_editor_dialog_restores_focus_to_custom_editor() {
        let custom_editor = |revision: u64| UiSurfaceFrame {
            owner: "starline".into(),
            revision,
            regions: vec![UiRegion {
                id: "editor".into(),
                placement: UiRegionPlacement::Editor,
                root: UiNode {
                    id: "editor-content".into(),
                    kind: UiNodeKind::Custom {
                        lines: vec!["│ ".into()],
                        interactive: true,
                        mouse: true,
                        instance_id: "starline-ed".into(),
                        key_release: false,
                        cursor: Some((0, 2)),
                    },
                },
                overlay: None,
            }],
            ..Default::default()
        };
        let workspace_dialog = |owner: &str| UiSurfaceFrame {
            owner: owner.into(),
            revision: 1,
            regions: vec![UiRegion {
                id: "dialog".into(),
                placement: UiRegionPlacement::Editor,
                root: UiNode::new(
                    "dialog",
                    UiNodeKind::Panel {
                        title: "Switch workspace".into(),
                        child: Box::new(UiNode::new(
                            "value",
                            UiNodeKind::Select {
                                options: vec!["alpha".into(), "beta".into()],
                                initial_selected: 0,
                            },
                        )),
                    },
                ),
                overlay: None,
            }],
            ..Default::default()
        };

        let snapshot = UiSurfaceSnapshot {
            columns: 80,
            rows: 24,
            ..Default::default()
        };
        let mut surface = ExtensionSurface::default();
        let _starline_rx = mount(&mut surface, custom_editor(1));
        assert!(surface.has_focused_region());
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "starline"
                    && region.region_id == "editor"
                    && region.focused)
        );

        // Open `/workspace` selector from a distinct native-ui owner in the Editor slot.
        let mut dialog_rx = mount(&mut surface, workspace_dialog("native-ui:workspace-1"));
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "native-ui:workspace-1"
                    && region.region_id == "dialog"
                    && region.focused)
        );
        assert!(
            surface
                .region_snapshots()
                .iter()
                .all(|region| region.owner != "starline" || !region.focused)
        );

        // Starline re-renders (e.g. unfocused cursor/status tick) while dialog is open.
        let mut starline_rx = mount(&mut surface, custom_editor(2));
        let _ = starline_rx.try_recv();

        // Dismiss the workspace selector with Esc without choosing anything.
        assert!(surface.input(key(KeyCode::Esc), &snapshot));
        assert!(matches!(
            dialog_rx.try_recv().unwrap(),
            UiSurfaceEvent::Interaction {
                region_id,
                event: UiInteraction::Cancel,
                ..
            } if region_id == "dialog"
        ));

        // Native component drops its SurfaceLease and sends Close.
        let mut stale_snapshot = snapshot.clone();
        stale_snapshot.regions = surface.region_snapshots();
        let outcome = surface.handle_request_tracked(
            SurfaceRequest::Command(
                "native-ui:workspace-1".into(),
                UiCommand::Surface(UiSurfaceCommand::Close),
            ),
            &stale_snapshot,
        );
        assert!(matches!(
            outcome.effect,
            Some(Effect::ClearOwner { ref owner }) if owner == "native-ui:workspace-1"
        ));

        // Focus must immediately return to Starline's custom editor and its refresh must reflect it.
        assert!(surface.has_focused_region());
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "starline"
                    && region.region_id == "editor"
                    && region.focused)
        );
        assert!(matches!(
            starline_rx.try_recv().unwrap(),
            UiSurfaceEvent::Refresh { ref snapshot }
                if snapshot.regions.iter().any(|region| region.owner == "starline"
                    && region.region_id == "editor"
                    && region.focused)
        ));

        // Subsequent typing must route back into Starline's custom editor.
        let mut starline_rx = mount(&mut surface, custom_editor(3));
        let disposition = surface.input_packet(Some(key(KeyCode::Char('x'))), None, &snapshot);
        assert_eq!(disposition, InputDisposition::Dispatched);
        assert!(matches!(
            starline_rx.try_recv().unwrap(),
            UiSurfaceEvent::Interaction {
                region_id,
                event: UiInteraction::CustomInput { ref data },
                ..
            } if region_id == "editor" && data == "x"
        ));

        // Opening and cancelling a second time must keep restoring focus cleanly.
        let _dialog2 = mount(&mut surface, workspace_dialog("native-ui:workspace-2"));
        surface.retire("native-ui:workspace-2".into());
        assert!(
            surface
                .region_snapshots()
                .iter()
                .any(|region| region.owner == "starline"
                    && region.region_id == "editor"
                    && region.focused)
        );
    }

    #[test]
    fn nested_editor_dialogs_and_overlay_retirement_restore_custom_editor_focus() {
        let custom_editor = || UiSurfaceFrame {
            owner: "starline".into(),
            revision: 1,
            regions: vec![UiRegion {
                id: "editor".into(),
                placement: UiRegionPlacement::Editor,
                root: UiNode {
                    id: "editor-content".into(),
                    kind: UiNodeKind::Custom {
                        lines: vec!["│ ".into()],
                        interactive: true,
                        mouse: false,
                        instance_id: "ed-1".into(),
                        key_release: false,
                        cursor: None,
                    },
                },
                overlay: None,
            }],
            ..Default::default()
        };
        let editor_dialog = |owner: &str| UiSurfaceFrame {
            owner: owner.into(),
            revision: 1,
            regions: vec![UiRegion {
                id: "dialog".into(),
                placement: UiRegionPlacement::Editor,
                root: UiNode::new(
                    "value",
                    UiNodeKind::Select {
                        options: vec!["one".into(), "two".into()],
                        initial_selected: 0,
                    },
                ),
                overlay: None,
            }],
            ..Default::default()
        };
        let focused_owner = |surface: &ExtensionSurface| {
            surface
                .region_snapshots()
                .into_iter()
                .find(|region| region.focused)
                .map(|region| (region.owner, region.region_id))
        };

        // 1. Nested Editor dialogs: starline -> dialog-1 -> dialog-2, unwind in reverse order.
        let mut surface = ExtensionSurface::default();
        let _starline = mount(&mut surface, custom_editor());
        let _d1 = mount(&mut surface, editor_dialog("dialog-1"));
        let _d2 = mount(&mut surface, editor_dialog("dialog-2"));
        assert_eq!(
            focused_owner(&surface),
            Some(("dialog-2".into(), "dialog".into()))
        );
        surface.retire("dialog-2".into());
        assert_eq!(
            focused_owner(&surface),
            Some(("dialog-1".into(), "dialog".into()))
        );
        surface.retire("dialog-1".into());
        assert_eq!(
            focused_owner(&surface),
            Some(("starline".into(), "editor".into()))
        );

        // 2. Custom editor mounted while a capturing overlay is open receives focus once the
        //    overlay retires.
        let mut surface = ExtensionSurface::default();
        let _overlay = mount(
            &mut surface,
            description("overlay-owner", 1, UiNodeKind::Button { text: "OK".into() }),
        );
        let _starline = mount(&mut surface, custom_editor());
        assert_eq!(
            focused_owner(&surface),
            Some(("overlay-owner".into(), "dialog".into()))
        );
        surface.retire("overlay-owner".into());
        assert_eq!(
            focused_owner(&surface),
            Some(("starline".into(), "editor".into()))
        );

        // 3. When focus moved from an earlier overlay to Starline's editor, opening a
        //    cross-owner Editor dialog focuses the dialog instead of jumping back to the overlay.
        let mut surface = ExtensionSurface::default();
        let _overlay = mount(
            &mut surface,
            description("overlay-owner", 1, UiNodeKind::Button { text: "OK".into() }),
        );
        let _starline = mount(&mut surface, custom_editor());
        assert!(surface.focus("starline", "editor", "editor-content"));
        assert_eq!(
            focused_owner(&surface),
            Some(("starline".into(), "editor".into()))
        );
        let _dialog = mount(&mut surface, editor_dialog("native-ui:workspace"));
        assert_eq!(
            focused_owner(&surface),
            Some(("native-ui:workspace".into(), "dialog".into()))
        );
        surface.retire("native-ui:workspace".into());
        assert_eq!(
            focused_owner(&surface),
            Some(("starline".into(), "editor".into()))
        );
    }

    #[test]
    fn host_status_notifications_set_update_clear_and_coexist_with_js_statuses() {
        let mut surface = ExtensionSurface::default();
        let snapshot = UiSurfaceSnapshot::default();

        let first = surface.handle_request_tracked(
            SurfaceRequest::Status {
                key: "budget".into(),
                text: Some("budget 7d $12.4/$30\n· $82.4/$200".into()),
            },
            &snapshot,
        );
        assert!(first.visual_dirty);
        assert!(!first.snapshot_dirty);
        assert_eq!(
            surface.extension_statuses(),
            vec![("budget".into(), "budget 7d $12.4/$30 · $82.4/$200".into())]
        );

        // Identical sanitized update does not mark visual_dirty.
        let same = surface.handle_request_tracked(
            SurfaceRequest::Status {
                key: "budget".into(),
                text: Some("budget 7d $12.4/$30 · $82.4/$200".into()),
            },
            &snapshot,
        );
        assert!(!same.visual_dirty);

        // Coexists with JS `_statuses` footer region.
        let (sender, _rx) = oneshot::channel();
        surface.handle_request_tracked(
            SurfaceRequest::Exchange(
                UiSurfaceFrame {
                    owner: "js-host".into(),
                    revision: 1,
                    regions: vec![UiRegion {
                        id: "_statuses".into(),
                        placement: UiRegionPlacement::Footer,
                        root: UiNode::text("status-root", "js-pill"),
                        overlay: None,
                    }],
                    ..UiSurfaceFrame::default()
                },
                sender,
            ),
            &snapshot,
        );
        assert_eq!(
            surface.extension_statuses(),
            vec![
                ("_statuses".into(), "js-pill".into()),
                ("budget".into(), "budget 7d $12.4/$30 · $82.4/$200".into()),
            ]
        );

        // Clearing with None or whitespace-only removes the host entry while keeping JS `_statuses`.
        let cleared = surface.handle_request_tracked(
            SurfaceRequest::Status {
                key: "budget".into(),
                text: None,
            },
            &snapshot,
        );
        assert!(cleared.visual_dirty);
        assert_eq!(
            surface.extension_statuses(),
            vec![("_statuses".into(), "js-pill".into())]
        );
    }
}
