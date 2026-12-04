//! Plugin contracts, drivers, and generation-bound product capabilities.

// Keep typed hooks, diagnostic names, and their wire representation in one declaration.
macro_rules! define_hooks {
    ($(#[$meta:meta])* $kind:ident { $($variant:ident => $name:literal),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[repr(u8)]
        pub enum $kind {
            $(#[serde(rename = $name)] $variant,)*
        }

        impl $kind {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name,)* }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)* _ => None }
            }
        }
    };
}

mod agent;
mod boundary;
pub use boundary::*;
mod capabilities;
mod diagnostics;
mod provider;

pub use agent::{
    AgentEndEvent, AgentHook, AgentHookInterests, AgentPluginContext, AgentSettledEvent,
    AgentStartEvent, BeforeAgentStartEvent, BeforeAgentStartPatch, ContextEvent, ContextHookBatch,
    ContextPatch, InputContext, InputEvent, InputPatch, InputSource, InputStreamingBehavior,
    MessageEndEvent, MessageEndPatch, MessageStartEvent, MessageUpdateEvent, Plugin, PluginDriver,
    RegisterContext, ToolCallBlock, ToolCallEvent, ToolCallPatch, ToolExecutionEndEvent,
    ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent, ToolResultPatch,
    TurnEndEvent, TurnStartEvent,
};
pub use capabilities::{
    CommandContextParts, CommandModelsContext, CommandSessionContext, CompactOptions, ContextParts,
    ContextUsage, CustomEntryInput, CustomEntryReceipt, DirectCompletionRequest,
    EphemeralCompactionOptions, EphemeralSessionOutcome, EphemeralSessionRequest,
    EphemeralSessionStatus, ForkOptions, ForkPosition, IsolatedContextMode, IsolatedFollowUp,
    IsolatedFollowUpReceipt, IsolatedForkPoint, IsolatedMessageDelivery, IsolatedMessageReceipt,
    IsolatedSessionHandle, IsolatedSessionId, IsolatedSessionOptions, IsolatedSessionOutcome,
    IsolatedSessionRequest, IsolatedSessionTurnHandle, IsolatedSessionTurnId, MessageDelivery,
    ModelsContext, ModelsContextAccess, NavigateTreeOptions, NewSessionOptions, NoticeLevel,
    PluginContext, PluginContextEpoch, PluginContextError, PluginContextHandle,
    PluginContextReplacement, PluginContextResult, PluginContextScope, PreparedSessionSwitch,
    PresentationMode, ReplacedSessionContext, ScopedModel, SendMessageOptions,
    SendUserMessageOptions, SessionContext, SessionContextAccess, SessionEntryKind,
    SessionEntryView, SessionExecutionOrigin, SessionReplacement, SessionSnapshot, UiAppAction,
    UiCommand, UiCompletion, UiContext, UiContextAccess, UiDialogRequest, UiDialogResponse,
    UiFocusTarget, UiHostOperation, UiHostRequest, UiInteraction, UiMouseButton, UiMouseEvent,
    UiMouseEventKind, UiMouseResult, UiMultiSelectAction, UiMultiSelectOption,
    UiMultiSelectRequest, UiMultiSelectResponse, UiNode, UiNodeKind, UiNotification,
    UiOverlayAnchor, UiOverlayMargin, UiOverlayOptions, UiOverlayPosition, UiProductCommand,
    UiRegion, UiRegionBounds, UiRegionPlacement, UiRegionSnapshot, UiShortcut, UiSurfaceArea,
    UiSurfaceCommand, UiSurfaceEvent, UiSurfaceFrame, UiSurfaceSnapshot, UiTone, UiTranscriptItem,
    UiTranscriptRender, UiWidgetPlacement, UnavailablePluginContext,
};
pub use provider::{
    AfterProviderResponseEvent, BeforeProviderHeadersEvent, BeforeProviderRequestEvent,
    ProviderPlugin, ProviderPluginContext, ProviderPluginDriver, ProviderRegisterContext,
};

mod session;
mod session_dispatch;
pub use session::*;

pub use diagnostics::{
    PluginDiagnostic, PluginDiagnosticObserver, PluginDiagnosticSubscription, PluginError,
    PluginHook, ProviderHook,
};
