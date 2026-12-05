//! Declarative plugin UI. The frontend owns layout, editing, focus and terminal rendering.
use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Stable identity plus semantic content. IDs retain frontend state across document revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiNode {
    pub id: String,
    #[serde(flatten)]
    pub kind: UiNodeKind,
}

impl UiNode {
    pub fn new(id: impl Into<String>, kind: UiNodeKind) -> Self {
        Self {
            id: id.into(),
            kind,
        }
    }

    /// Rejects ambiguous state identities before a tree reaches a frontend.
    ///
    /// Node identities are scoped to one region or transcript tree. Every node requires a
    /// nonempty ID, including presentation-only nodes that may later become interactive.
    pub fn validate(&self) -> Result<(), String> {
        let mut pending = vec![self];
        let mut ids = HashSet::new();
        while let Some(node) = pending.pop() {
            if node.id.trim().is_empty() {
                return Err("UI node ID must not be empty".into());
            }
            if !ids.insert(node.id.as_str()) {
                return Err(format!("duplicate UI node ID: {}", node.id));
            }
            match &node.kind {
                UiNodeKind::Column { children, .. } | UiNodeKind::Row { children, .. } => {
                    pending.extend(children.iter().rev());
                }
                UiNodeKind::Panel { child, .. } | UiNodeKind::Scroll { child, .. } => {
                    pending.push(child)
                }
                UiNodeKind::MultiSelect { request } => request.validate()?,
                _ => {}
            }
        }
        Ok(())
    }

    pub fn text(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(
            id,
            UiNodeKind::Text {
                text: text.into(),
                tone: UiTone::Default,
            },
        )
    }
}

/// Shared components implemented by the Rust frontend, never by the plugin VM.
///
/// Initial values seed a new node. Publishing the same ID and kind preserves frontend-owned
/// editing/selection state; changing the ID intentionally mounts fresh state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum UiNodeKind {
    Text {
        text: String,
        #[serde(default)]
        tone: UiTone,
    },
    /// Plugin-drawn content in a frontend-owned region.
    /// Frontends parse styling and clip these rows; they never write them as terminal commands.
    Custom {
        lines: Vec<String>,
        #[serde(default)]
        interactive: bool,
        /// Receives structured mouse requests independently of keyboard focus.
        #[serde(default)]
        mouse: bool,
        /// Identifies the retained component, independently of its rendered document revision.
        #[serde(default)]
        instance_id: String,
        #[serde(default)]
        key_release: bool,
        /// Component-local (row, column), in terminal cells.
        #[serde(default)]
        cursor: Option<(u16, u16)>,
    },
    Markdown {
        text: String,
    },
    Link {
        text: String,
        url: String,
    },
    Column {
        children: Vec<UiNode>,
        #[serde(default)]
        gap: u16,
    },
    Row {
        children: Vec<UiNode>,
        #[serde(default)]
        gap: u16,
    },
    Panel {
        #[serde(default)]
        title: String,
        child: Box<UiNode>,
    },
    Scroll {
        child: Box<UiNode>,
        height: u16,
    },
    Spacer {
        height: u16,
    },
    Select {
        options: Vec<String>,
        #[serde(default)]
        initial_selected: usize,
    },
    /// A frontend-owned searchable, filterable and sortable multi-selector.
    /// Initial values seed a new node; the frontend retains live state while ID and kind survive.
    MultiSelect {
        request: Box<UiMultiSelectRequest>,
    },
    Input {
        #[serde(default)]
        initial_value: String,
        #[serde(default)]
        placeholder: String,
        #[serde(default)]
        completions: Vec<UiCompletion>,
    },
    Editor {
        #[serde(default)]
        initial_value: String,
        #[serde(default)]
        placeholder: String,
        height: u16,
        #[serde(default)]
        completions: Vec<UiCompletion>,
    },
    Button {
        text: String,
    },
    Progress {
        text: String,
    },
    Image {
        /// Base64-encoded image content. Terminal escape sequences are never part of this API.
        data: String,
        mime_type: String,
        #[serde(default)]
        alt: String,
        width: u16,
        height: u16,
    },
}

/// Candidate content for the frontend-owned input/editor completion menu.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCompletion {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// One row in the shared searchable multi-selection control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiMultiSelectOption {
    pub label: String,
    pub search_text: String,
    pub category: Option<String>,
    pub detail_lines: Vec<String>,
    pub read_only: bool,
    /// Lexicographically sortable keys for each configured sort mode.
    pub sort_values: Vec<Vec<String>>,
}

/// One action exposed by the shared searchable multi-selection control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiMultiSelectAction {
    pub id: String,
    pub key: char,
    pub label: String,
    pub enabled: bool,
    /// `{count}`, `{plural}`, and `{read_only_note}` are expanded from the selection.
    pub confirmation: Option<String>,
}

/// Presentation-neutral configuration for the shared searchable multi-selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiMultiSelectRequest {
    pub title: String,
    pub options: Vec<UiMultiSelectOption>,
    pub actions: Vec<UiMultiSelectAction>,
    pub categories: Vec<(String, String)>,
    /// `(label, descending)` pairs matching each option's `sort_values`.
    pub sort_modes: Vec<(String, bool)>,
    pub initially_selected: Vec<usize>,
    pub initial_query: String,
    pub initial_active_categories: Vec<String>,
    pub initial_sort_mode: usize,
    pub summary_lines: Vec<String>,
}

impl UiMultiSelectRequest {
    fn validate(&self) -> Result<(), String> {
        let mut categories = HashSet::new();
        for (id, _) in &self.categories {
            if id.trim().is_empty() || !categories.insert(id) {
                return Err(format!("invalid or duplicate multi-select category: {id}"));
            }
        }
        if self
            .initial_active_categories
            .iter()
            .any(|category| !categories.contains(category))
        {
            return Err("multi-select initial category is not registered".into());
        }
        if self.options.iter().any(|option| {
            option
                .category
                .as_ref()
                .is_some_and(|category| !categories.contains(category))
        }) {
            return Err("multi-select option category is not registered".into());
        }
        if self
            .initially_selected
            .iter()
            .any(|index| *index >= self.options.len())
        {
            return Err("multi-select initial selection is out of range".into());
        }
        if self.sort_modes.is_empty() {
            if self.initial_sort_mode != 0 {
                return Err("multi-select initial sort mode is out of range".into());
            }
        } else if self.initial_sort_mode >= self.sort_modes.len() {
            return Err("multi-select initial sort mode is out of range".into());
        }
        let mut action_ids = HashSet::new();
        let mut action_keys = HashSet::new();
        for action in &self.actions {
            if action.id.trim().is_empty() || !action_ids.insert(&action.id) {
                return Err(format!(
                    "invalid or duplicate multi-select action: {}",
                    action.id
                ));
            }
            if !action_keys.insert(action.key) {
                return Err(format!("duplicate multi-select action key: {}", action.key));
            }
            if matches!(action.key, ' ' | '/' | 'a' | 'n' | 's' | 'f') {
                return Err(format!(
                    "multi-select action key is reserved by the control: {}",
                    action.key
                ));
            }
        }
        Ok(())
    }
}

/// Semantic result returned by the shared searchable multi-selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiMultiSelectResponse {
    pub selected: Vec<usize>,
    pub action_id: String,
    pub query: String,
    pub active_categories: Vec<String>,
    pub sort_mode: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiTone {
    #[default]
    Default,
    Accent,
    Muted,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiRegionPlacement {
    Header,
    AboveEditor,
    BelowEditor,
    Footer,
    Editor,
    Overlay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiRegion {
    pub id: String,
    pub placement: UiRegionPlacement,
    pub root: UiNode,
    #[serde(default)]
    pub overlay: Option<UiOverlayOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiOverlayOptions {
    pub width: Option<u16>,
    pub max_height: Option<u16>,
    #[serde(default = "default_modal")]
    pub modal: bool,
    #[serde(default)]
    pub anchor: UiOverlayAnchor,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
    #[serde(default)]
    pub row: Option<UiOverlayPosition>,
    #[serde(default)]
    pub col: Option<UiOverlayPosition>,
    #[serde(default)]
    pub margin: UiOverlayMargin,
    /// Retain component state without drawing or accepting input.
    #[serde(default)]
    pub hidden: bool,
    /// Showing this overlay does not take keyboard focus.
    #[serde(default)]
    pub non_capturing: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiOverlayAnchor {
    TopLeft,
    TopCenter,
    TopRight,
    LeftCenter,
    #[default]
    Center,
    RightCenter,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

/// Absolute viewport cells or a percentage of the remaining travel after size and margins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum UiOverlayPosition {
    Cells(u16),
    /// Hundredths of a percent: 0 is the start, 10_000 is the end.
    Percent(u16),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiOverlayMargin {
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub left: u16,
}

fn default_modal() -> bool {
    true
}

impl Default for UiOverlayOptions {
    fn default() -> Self {
        Self {
            width: None,
            max_height: None,
            modal: true,
            anchor: UiOverlayAnchor::Center,
            offset_x: 0,
            offset_y: 0,
            row: None,
            col: None,
            margin: UiOverlayMargin::default(),
            hidden: false,
            non_capturing: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiShortcut {
    pub key: String,
}

/// Desired UI document. Only a newer revision replaces a live owner's document; an equal
/// revision may attach the next event waiter without resetting frontend state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSurfaceFrame {
    pub owner: String,
    pub revision: u64,
    #[serde(default)]
    pub regions: Vec<UiRegion>,
    #[serde(default)]
    pub hide_working: bool,
    #[serde(default)]
    pub render_transcript: bool,
    #[serde(default)]
    pub transcript: Vec<UiTranscriptRender>,
    #[serde(default)]
    pub shortcuts: Vec<UiShortcut>,
}

impl UiSurfaceFrame {
    /// Checks the identities used to retain control state and route semantic events.
    /// No frontend state should change until this complete validation succeeds.
    pub fn validate(&self) -> Result<(), String> {
        if self.owner.trim().is_empty() {
            return Err("UI owner must not be empty".into());
        }
        let mut regions = HashSet::new();
        for region in &self.regions {
            if let Some(options) = &region.overlay {
                for position in [options.row, options.col].into_iter().flatten() {
                    if matches!(position, UiOverlayPosition::Percent(value) if value > 10_000) {
                        return Err("UI overlay percentage must be between 0 and 100".into());
                    }
                }
            }
            if region.id.trim().is_empty() {
                return Err("UI region ID must not be empty".into());
            }
            if !regions.insert(region.id.as_str()) {
                return Err(format!("duplicate UI region ID: {}", region.id));
            }
            region
                .root
                .validate()
                .map_err(|error| format!("UI region {}: {error}", region.id))?;
        }
        let mut transcript = HashSet::new();
        for item in &self.transcript {
            if !transcript.insert(item.index) {
                return Err(format!("duplicate UI transcript index: {}", item.index));
            }
            if item.root.is_none() && item.presentation.is_none() {
                return Err(format!(
                    "UI transcript {} must provide either `root` or `presentation`",
                    item.index
                ));
            }
            if let Some(root) = &item.root {
                root.validate()
                    .map_err(|error| format!("UI transcript {}: {error}", item.index))?;
            }
        }
        Ok(())
    }
}

/// A semantic transcript row and its content identity, used by presentation callbacks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiTranscriptItem {
    pub index: usize,
    pub fingerprint: String,
    pub payload: Arc<RawValue>,
}

impl PartialEq for UiTranscriptItem {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index
            && self.fingerprint == other.fingerprint
            && crate::raw_codec::document_eq(&self.payload, &other.payload)
    }
}

impl Eq for UiTranscriptItem {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiTranscriptRender {
    pub index: usize,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<UiNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<crate::Presentation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSurfaceSnapshot {
    pub columns: u16,
    pub rows: u16,
    pub editor_text: String,
    pub tools_expanded: bool,
    #[serde(default)]
    pub is_running: bool,
    #[serde(default)]
    pub transcript: Vec<UiTranscriptItem>,
    #[serde(default)]
    pub transcript_width: u16,
    #[serde(default)]
    pub areas: Vec<UiSurfaceArea>,
    #[serde(default)]
    pub regions: Vec<UiRegionSnapshot>,
    #[serde(default)]
    pub presentation_preferences: crate::PresentationPreferences,
}

/// Last frontend layout and focus of a mounted region, including hidden overlays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiRegionSnapshot {
    pub owner: String,
    pub region_id: String,
    pub focused: bool,
    pub bounds: Option<UiRegionBounds>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiRegionBounds {
    pub row: u16,
    pub col: u16,
    pub width: u16,
    pub height: u16,
}

/// Read-only geometry of frontend-allocated slots; plugins do not return cell coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSurfaceArea {
    pub placement: UiRegionPlacement,
    pub row: u16,
    pub column: u16,
    pub width: u16,
    pub height: u16,
}
impl Default for UiSurfaceSnapshot {
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
            editor_text: String::new(),
            tools_expanded: false,
            is_running: false,
            transcript: Vec::new(),
            transcript_width: 0,
            areas: Vec::new(),
            regions: Vec::new(),
            presentation_preferences: crate::PresentationPreferences::default(),
        }
    }
}

/// A component-local mouse event in terminal cells. Captured coordinates may be negative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiMouseEvent {
    #[serde(rename = "type")]
    pub kind: UiMouseEventKind,
    pub button: UiMouseButton,
    pub x: i32,
    pub y: i32,
    pub screen_x: u16,
    pub screen_y: u16,
    pub width: u16,
    pub height: u16,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    #[serde(default)]
    pub wheel_delta: Option<i32>,
    #[serde(default)]
    pub click_count: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiMouseEventKind {
    Press,
    Release,
    Move,
    Drag,
    Click,
    Wheel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiMouseButton {
    Left,
    Middle,
    Right,
    None,
}

/// Reply to one mouse request. Capture and focus imply handled. An opaque target identifies a
/// nested component retained by the adapter; executable objects never cross the transport.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiMouseResult {
    #[serde(default)]
    pub handled: bool,
    #[serde(default)]
    pub capture: bool,
    #[serde(default)]
    pub focus: bool,
    #[serde(default)]
    pub render: Option<bool>,
    #[serde(default)]
    pub target: Option<u64>,
    /// The mount disappeared or the callback failed. Never replay this event into the app.
    #[serde(default)]
    pub cancelled: bool,
}

/// Semantic control notifications and requests to plugin-owned custom components.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum UiInteraction {
    Change {
        value: Arc<RawValue>,
    },
    Submit {
        value: Arc<RawValue>,
    },
    Activate,
    Cancel,
    Shortcut {
        key: String,
    },
    /// Keyboard/paste input delivered only to a focused custom component.
    CustomInput {
        data: String,
    },
    /// Must be answered with MouseResult, including when an adapter discards a stale request.
    CustomMouse {
        id: u64,
        instance_id: String,
        #[serde(default)]
        target: Option<u64>,
        event: UiMouseEvent,
    },
}

impl PartialEq for UiInteraction {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Change { value: left }, Self::Change { value: right })
            | (Self::Submit { value: left }, Self::Submit { value: right }) => {
                crate::raw_codec::document_eq(left, right)
            }
            (Self::Activate, Self::Activate) | (Self::Cancel, Self::Cancel) => true,
            (Self::Shortcut { key: left }, Self::Shortcut { key: right }) => left == right,
            (Self::CustomInput { data: left }, Self::CustomInput { data: right }) => left == right,
            (
                Self::CustomMouse {
                    id: left_id,
                    instance_id: left_instance,
                    target: left_target,
                    event: left_event,
                },
                Self::CustomMouse {
                    id: right_id,
                    instance_id: right_instance,
                    target: right_target,
                    event: right_event,
                },
            ) => {
                left_id == right_id
                    && left_instance == right_instance
                    && left_target == right_target
                    && left_event == right_event
            }
            _ => false,
        }
    }
}

impl Eq for UiInteraction {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum UiSurfaceEvent {
    HostResult {
        id: u64,
        result: Option<String>,
        error: Option<String>,
        snapshot: UiSurfaceSnapshot,
    },
    Refresh {
        snapshot: UiSurfaceSnapshot,
    },
    Interaction {
        region_id: String,
        node_id: String,
        event: UiInteraction,
        snapshot: UiSurfaceSnapshot,
        revision: u64,
    },
    Closed,
}

/// One transport envelope with explicit command categories. The frontend owns admission and
/// execution; the channel discriminant does not grant a new permission or callback capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "channel",
    content = "command",
    rename_all = "camelCase",
    deny_unknown_fields
)]
pub enum UiCommand {
    Surface(UiSurfaceCommand),
    Product(UiProductCommand),
    Host(UiHostRequest),
}

/// Lifecycle and focus commands interpreted entirely by the shared surface runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum UiSurfaceCommand {
    Wake,
    Close,
    Focus {
        region_id: String,
        node_id: String,
    },
    Unfocus {
        region_id: String,
        #[serde(default)]
        target: Option<UiFocusTarget>,
    },
    MouseResult {
        id: u64,
        result: UiMouseResult,
    },
}

/// Explicit focus destination when releasing a region. Omission restores eligible prior focus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum UiFocusTarget {
    App,
    /// Another visible region belonging to the same surface owner.
    Region {
        region_id: String,
    },
}

/// Product presentation commands executed outside the surface runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum UiProductCommand {
    AppAction {
        action: UiAppAction,
    },
    EditorText {
        text: String,
        append: bool,
    },
    ToolsExpanded {
        expanded: bool,
    },
    Title {
        title: String,
    },
    Theme {
        name: String,
    },
    Progress {
        active: bool,
    },
    ProgramStatus {
        state: String,
        text: Option<String>,
        progress: Option<u8>,
    },
    Submit {
        text: String,
    },
}

/// One correlated request for a physical terminal or operating-system operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiHostRequest {
    pub id: u64,
    pub operation: UiHostOperation,
}

/// Physical terminal/system operations are executed by the owning frontend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum UiHostOperation {
    Clipboard {
        text: String,
    },
    ExternalEditor {
        text: String,
        command: Option<String>,
    },
    Suspend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiAppAction {
    Clear,
    Interrupt,
    Exit,
    Paste,
    Copy,
    FollowUp,
    Dequeue,
    NewSession,
    Tree,
    Fork,
    Resume,
    ModelSelect,
    ModelCycleForward,
    ModelCycleBackward,
    ThinkingCycle,
    ThinkingToggle,
    ThinkingSave,
    ToolsExpand,
}
