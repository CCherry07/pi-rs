#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
extern crate self as pi_plugin;
#[doc(hidden)]
pub use async_trait::async_trait as __plugin_async_trait;
pub use pi_core::json::{JsonError, JsonErrorKind, JsonKind};
pub use pi_core::{
    AbortError, AbortHandle, AbortSignal, AgentContext, AgentEvent, AnyModelSpec, AssistantMessage,
    AssistantStream, AssistantStreamId, AssistantStreamView, ClassifierAnswer,
    ClassifierBoolCriteria, ClassifierContext, ClassifierModelSpec, ClassifierOptions,
    ClassifierQuestion, ClassifierResult, ConstrainedSampling, ContentBlock, ContentMetadata,
    ContextBudget, ContextCategory, ContextCategoryUsage, ContextRequestUsage, ContextUsageItem,
    CustomMessage, CustomMessageContent, CustomMessageInput, DeferredHandle, Environment,
    EnvironmentBuilder, GrammarFormat, ImageContent, ImageModelSpec, ImagesContext, ImagesOptions,
    ImagesResult, Message, ModelCallStopReason, ModelCost, ModelCostTier, ModelId, ModelInput,
    ModelSelection, ModelSpec, ModelType, PluginId, PromptContribution, ProviderId,
    ResponseMetadata, ResponseMetadataPatch, RunId, StopReason, StreamEvent, SystemMessage,
    TextContent, ThinkingBudgets, ThinkingContent, ThinkingLevel, ToolCall, ToolCallId,
    ToolExecutionMode, ToolResult, ToolResultMessage, ToolSchemaStrict, ToolSpec, ToolUpdate,
    Usage, UsageCost, UserMessage, session,
};
mod activity;
mod command;
mod error;
mod model_runtime;
mod plugin;
mod prepare;
mod presentation;
mod prompt;
mod provider;
#[allow(dead_code)] // Prepared privately for the Task 11 raw-path cutover.
mod raw_codec;
mod registry;
mod tool;
mod unwind;
pub use activity::{
    ActivityId, ActivityLookup, ActivitySnapshot, ActivityStatus, EmptyActivityLookup,
    IsolatedSessionProgressEvent, IsolatedSessionProgressSnapshot,
    IsolatedSessionProgressSubscription, IsolatedToolProgressStatus, IsolatedToolProgressStep,
};
pub use command::{
    Command, CommandCatalogEntry, CommandCompletions, CommandContext, CommandError,
    CommandMetadata, CommandOutcome, CommandSource, CommandSourceInfo, CommandSourceOrigin,
    CommandSourceScope, CommandSpec,
};
pub use error::{CoreError, Result};
pub use model_runtime::{ModelRuntime, ProviderStatus};
pub use pi_plugin_macros::{plugin, provider_plugin};
pub use plugin::{
    AfterProviderResponseEvent, AgentActivityOutcome, AgentBeforeSettleEvent, AgentEndEvent,
    AgentHook, AgentHookInterests, AgentPluginContext, AgentSettledEvent, AgentStartEvent,
    BashOutputSink, BeforeAgentStartEvent, BeforeAgentStartPatch, BeforeProviderHeadersEvent,
    BeforeProviderRequestEvent, BoundaryCompaction, BoundaryContextPreview, BoundaryResult,
    BoundaryState, CommandContextParts, CommandModelsContext, CommandSessionContext,
    CompactOptions, ContextEvent, ContextHookBatch, ContextParts, ContextPatch, ContextUsage,
    CustomEntryInput, CustomEntryReceipt, DirectCompletionRequest, EphemeralCompactionOptions,
    EphemeralSessionOutcome, EphemeralSessionRequest, EphemeralSessionStatus, ForkOptions,
    ForkPosition, InputContext, InputEvent, InputPatch, InputSource, InputStreamingBehavior,
    IsolatedContextMode, IsolatedFollowUp, IsolatedFollowUpReceipt, IsolatedForkPoint,
    IsolatedMessageDelivery, IsolatedMessageReceipt, IsolatedSessionHandle, IsolatedSessionId,
    IsolatedSessionOptions, IsolatedSessionOutcome, IsolatedSessionRequest,
    IsolatedSessionTurnHandle, IsolatedSessionTurnId, MessageDelivery, MessageEndEvent,
    MessageEndPatch, MessageStartEvent, MessageUpdateEvent, ModelSelectEvent, ModelSelectSource,
    ModelsContext, ModelsContextAccess, NavigateTreeOptions, NewSessionOptions, NoticeLevel,
    Plugin, PluginContext, PluginContextEpoch, PluginContextError, PluginContextHandle,
    PluginContextReplacement, PluginContextResult, PluginContextScope, PluginDiagnostic,
    PluginDiagnosticObserver, PluginDiagnosticSubscription, PluginDriver, PluginError, PluginHook,
    PreparedSessionSwitch, PresentationMode, ProviderHook, ProviderPlugin, ProviderPluginContext,
    ProviderPluginDriver, ProviderRegisterContext, RegisterContext, ReplacedSessionContext,
    ScopedModel, SendMessageOptions, SendUserMessageOptions, SessionBeforeCompactEvent,
    SessionBeforeCompactResult, SessionBeforeForkEvent, SessionBeforeForkResult,
    SessionBeforeSwitchEvent, SessionBeforeSwitchResult, SessionBeforeTreeEvent,
    SessionBeforeTreeResult, SessionBoundaryDraft, SessionBoundaryDraftView, SessionBoundaryEvent,
    SessionCompactEvent, SessionCompactFailedEvent, SessionContext, SessionContextAccess,
    SessionDispatchContext, SessionEntryKind, SessionEntryView, SessionExecutionOrigin,
    SessionForkPosition, SessionHook, SessionHookInterests, SessionIdentity,
    SessionInfoChangedEvent, SessionPluginContext, SessionReplacement, SessionShutdownEvent,
    SessionShutdownReason, SessionSnapshot, SessionStartEvent, SessionStartReason,
    SessionSwitchReason, SessionTreeEvent, SessionTreeSummary, SessionTreeWireNode,
    ThinkingLevelSelectEvent, ToolCallBlock, ToolCallEvent, ToolCallPatch, ToolExecutionEndEvent,
    ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent, ToolResultPatch,
    TreePreparation, TurnEndEvent, TurnStartEvent, UiAppAction, UiCommand, UiCompletion, UiContext,
    UiContextAccess, UiDialogRequest, UiDialogResponse, UiFocusTarget, UiHostOperation,
    UiHostRequest, UiInteraction, UiMouseButton, UiMouseEvent, UiMouseEventKind, UiMouseResult,
    UiMultiSelectAction, UiMultiSelectOption, UiMultiSelectRequest, UiMultiSelectResponse, UiNode,
    UiNodeKind, UiNotification, UiOverlayAnchor, UiOverlayMargin, UiOverlayOptions,
    UiOverlayPosition, UiProductCommand, UiRegion, UiRegionBounds, UiRegionPlacement,
    UiRegionSnapshot, UiShortcut, UiSurfaceArea, UiSurfaceCommand, UiSurfaceEvent, UiSurfaceFrame,
    UiSurfaceSnapshot, UiTone, UiTranscriptItem, UiTranscriptRender, UiWidgetPlacement,
    UnavailablePluginContext, UserBashEvent, UserBashOperations, UserBashOverride, UserBashRequest,
    UserBashResult,
};
pub use presentation::{
    FrameStyle, MessagePresentationContext, MessagePresenter, Presentation, PresentationDensity,
    PresentationIconSet, PresentationPreferences, PresentationRegistry, SemanticColor, StatusIcon,
    StyleColor, StyleModifiers, ToolPresentationContext, ToolPresenter, TreeNode, ViewBlock,
    ViewLine, ViewSpan, ViewStyle,
};
pub use prompt::{RenderedSystemPrompt, RunSystemPrompt, SystemPromptResolver};

pub use provider::{
    CacheRetention, Provider, ProviderAvailability, ProviderCallContext, ProviderError,
    ProviderRequest, ProviderStream, is_retryable_provider_error_message,
};
pub use registry::{FrozenRegistries, RegisteredExtension, RegistriesBuilder};
pub use tool::{
    NestedToolExecutor, NestedToolResult, PreparedToolLoadout, Tool, ToolContext, ToolDiscovery,
    ToolError, ToolExposure, ToolInfo, ToolLoadout, ToolLoadoutChanges, ToolNamespace, ToolOrigin,
    ToolUpdateSink,
};

pub use prepare::{PrepareContext, PrepareError, PrepareResult};

pub mod ui;
pub use ui::{UiComponent, UiComponentUpdate, UiComponentWaker};
#[doc(hidden)]
pub use unwind::{catch_async_unwind, catch_sync_unwind};
/// Native export contracts; enable only when building or loading a native plugin.
#[cfg(feature = "native")]
#[allow(unsafe_code)]
pub mod native;

/// First-class Ratatui TUI plugin SDK (`ratatui-core` + `ratatui-widgets`, zero `crossterm`).
#[cfg(feature = "ratatui")]
pub mod ratatui;

/// Daemon-level external touchpoint contracts and atomic generation driver (zero network/vendor I/O).
#[cfg(feature = "channel")]
pub mod channel;
#[cfg(feature = "channel")]
pub use pi_plugin_macros::channel_plugin;

#[cfg(all(feature = "native", feature = "channel"))]
pub use pi_plugin_macros::{channel, channel as native_channel};
#[cfg(feature = "native")]
pub use pi_plugin_macros::{native_plugin, provider as native_provider};

/// Author-facing contracts and callbacks for static and native plugins.
pub mod prelude {
    pub use crate::*;
    pub use async_trait::async_trait;
    pub use pi_core::session::*;
    pub use serde_json::{Value, json};
}
