//! Actionable session boundaries. Storage validation and projection are supplied by the owner.
use super::{AgentHook, PluginDriver, TurnEndEvent};
use crate::{AbortSignal, AgentPluginContext, Message, RunId};
use pi_core::session::{ContextEditEntry, CustomEntry, CustomMessageEntry};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_BOUNDARY_DISPATCH_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq)]
pub struct SessionBoundaryDraft(Arc<SessionBoundaryDraftInner>);

#[derive(Debug)]
enum SessionBoundaryDraftInner {
    Custom(CustomEntry),
    CustomMessage(CustomMessageEntry),
    ContextEdit(ContextEditEntry),
    Compaction(BoundaryCompaction),
    /// Preserves a malformed adapter proposal for a later handler to repair.
    Invalid(Arc<RawValue>),
}

impl PartialEq for SessionBoundaryDraftInner {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Custom(left), Self::Custom(right)) => left == right,
            (Self::CustomMessage(left), Self::CustomMessage(right)) => left == right,
            (Self::ContextEdit(left), Self::ContextEdit(right)) => left == right,
            (Self::Compaction(left), Self::Compaction(right)) => left == right,
            (Self::Invalid(left), Self::Invalid(right)) => {
                crate::raw_codec::document_eq(left, right)
            }
            _ => false,
        }
    }
}

/// Borrowed proposal payload for host-side validation and normalization.
#[derive(Debug, Clone, Copy)]
pub enum SessionBoundaryDraftView<'a> {
    Custom(&'a CustomEntry),
    CustomMessage(&'a CustomMessageEntry),
    ContextEdit(&'a ContextEditEntry),
    Compaction(&'a BoundaryCompaction),
    Invalid(&'a Arc<RawValue>),
}

impl SessionBoundaryDraft {
    pub fn custom(value: CustomEntry) -> Self {
        Self(Arc::new(SessionBoundaryDraftInner::Custom(value)))
    }

    pub fn custom_message(value: CustomMessageEntry) -> Self {
        Self(Arc::new(SessionBoundaryDraftInner::CustomMessage(value)))
    }

    pub fn context_edit(value: ContextEditEntry) -> Self {
        Self(Arc::new(SessionBoundaryDraftInner::ContextEdit(value)))
    }

    pub fn compaction(value: BoundaryCompaction) -> Self {
        Self(Arc::new(SessionBoundaryDraftInner::Compaction(value)))
    }

    pub fn invalid(value: Arc<RawValue>) -> Self {
        Self(Arc::new(SessionBoundaryDraftInner::Invalid(value)))
    }

    /// Whether two draft handles refer to the same immutable proposal payload.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn view(&self) -> SessionBoundaryDraftView<'_> {
        match self.0.as_ref() {
            SessionBoundaryDraftInner::Custom(value) => SessionBoundaryDraftView::Custom(value),
            SessionBoundaryDraftInner::CustomMessage(value) => {
                SessionBoundaryDraftView::CustomMessage(value)
            }
            SessionBoundaryDraftInner::ContextEdit(value) => {
                SessionBoundaryDraftView::ContextEdit(value)
            }
            SessionBoundaryDraftInner::Compaction(value) => {
                SessionBoundaryDraftView::Compaction(value)
            }
            SessionBoundaryDraftInner::Invalid(value) => SessionBoundaryDraftView::Invalid(value),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ValidBoundaryDraftRef<'a> {
    Custom(&'a CustomEntry),
    CustomMessage(&'a CustomMessageEntry),
    ContextEdit(&'a ContextEditEntry),
    Compaction(&'a BoundaryCompaction),
}

impl Serialize for SessionBoundaryDraft {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.view() {
            SessionBoundaryDraftView::Custom(value) => {
                ValidBoundaryDraftRef::Custom(value).serialize(serializer)
            }
            SessionBoundaryDraftView::CustomMessage(value) => {
                ValidBoundaryDraftRef::CustomMessage(value).serialize(serializer)
            }
            SessionBoundaryDraftView::ContextEdit(value) => {
                ValidBoundaryDraftRef::ContextEdit(value).serialize(serializer)
            }
            SessionBoundaryDraftView::Compaction(value) => {
                ValidBoundaryDraftRef::Compaction(value).serialize(serializer)
            }
            SessionBoundaryDraftView::Invalid(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SessionBoundaryDraft {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let document = Arc::<RawValue>::deserialize(deserializer)?;
        Ok(decode_boundary_draft(&document).unwrap_or_else(|| Self::invalid(document)))
    }
}

fn decode_boundary_draft(document: &Arc<RawValue>) -> Option<SessionBoundaryDraft> {
    #[derive(Deserialize)]
    struct Head {
        #[serde(rename = "type")]
        kind: String,
    }

    let kind = serde_json::from_str::<Head>(document.get()).ok()?.kind;
    match kind.as_str() {
        "custom" => decode_document(document).map(SessionBoundaryDraft::custom),
        "custom_message" => decode_document(document).map(SessionBoundaryDraft::custom_message),
        "context_edit" => decode_document(document).map(SessionBoundaryDraft::context_edit),
        "compaction" => decode_document(document).map(SessionBoundaryDraft::compaction),
        _ => None,
    }
}

fn decode_document<T: for<'de> Deserialize<'de>>(document: &Arc<RawValue>) -> Option<T> {
    let mut deserializer = serde_json::Deserializer::from_str(document.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(value)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryCompaction {
    pub summary: String,
    #[serde(deserialize_with = "required_kept_id")]
    pub first_kept_entry_id: Option<String>,
    #[serde(default)]
    pub details: Option<Arc<RawValue>>,
    pub usage: Option<crate::Usage>,
}

impl PartialEq for BoundaryCompaction {
    fn eq(&self, other: &Self) -> bool {
        self.summary == other.summary
            && self.first_kept_entry_id == other.first_kept_entry_id
            && match (&self.details, &other.details) {
                (Some(left), Some(right)) => crate::raw_codec::document_eq(left, right),
                (None, None) => true,
                _ => false,
            }
            && self.usage == other.usage
    }
}

fn required_kept_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentActivityOutcome {
    Completed,
    Error,
    Aborted,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryContextPreview {
    /// Provenance-preserving entries before provider conversion.
    pub context_entries: Arc<Vec<pi_core::session::ProjectedSessionEntry>>,
    pub context_messages: Arc<Vec<pi_core::session::AgentMessage>>,
    pub llm_messages: Arc<Vec<Message>>,
    pub pending_messages: Vec<Message>,
    pub can_continue: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryState {
    pub entries: Vec<SessionBoundaryDraft>,
    #[serde(rename = "continue")]
    pub continue_run: bool,
    pub context: BoundaryContextPreview,
    pub outcome: AgentActivityOutcome,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BoundaryResult {
    pub entries: Option<Vec<SessionBoundaryDraft>>,
    #[serde(rename = "continue")]
    pub continue_run: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentBeforeSettleEvent {
    pub boundary: BoundaryState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionBoundaryEvent {
    TurnEnd(TurnEndEvent),
    BeforeSettle(AgentBeforeSettleEvent),
}

impl SessionBoundaryEvent {
    pub fn state(&self) -> &BoundaryState {
        match self {
            Self::TurnEnd(event) => event.boundary.as_ref().expect("session boundary state"),
            Self::BeforeSettle(event) => &event.boundary,
        }
    }
}

impl PluginDriver {
    pub fn has_boundary_hook(&self, hook: AgentHook) -> bool {
        self.interested_plugins(hook).next().is_some()
    }
    /// Rebuild the preview after each handler, including failed handlers. Invalid proposals
    /// remain visible to later handlers for repair; a final invalid batch is discarded.
    pub async fn dispatch_boundary(
        &self,
        run_id: &RunId,
        cwd: &std::path::Path,
        signal: &AbortSignal,
        turn: Option<TurnEndEvent>,
        outcome: AgentActivityOutcome,
        mut preview: impl FnMut(&[SessionBoundaryDraft]) -> Result<BoundaryContextPreview, String>
        + Send,
    ) -> BoundaryResult {
        let hook = if turn.is_some() {
            AgentHook::TurnEnd
        } else {
            AgentHook::AgentBeforeSettle
        };
        let Ok(context) = preview(&[]) else {
            return BoundaryResult::default();
        };
        let mut state = BoundaryState {
            entries: Vec::new(),
            continue_run: false,
            context,
            outcome,
        };
        let mut valid = true;
        for registered in self.interested_plugins(hook) {
            let dispatch_id = NEXT_BOUNDARY_DISPATCH_ID.fetch_add(1, Ordering::Relaxed);
            let count_context = self.agent_plugin_context(registered, run_id, cwd, signal);
            let count_outcome = crate::unwind::catch_async_unwind(|| {
                registered
                    .plugin
                    .boundary_hook_count(count_context, hook, dispatch_id)
            })
            .await
            .unwrap_or_else(|panic_msg| {
                Err(crate::unwind::hook_panic_error(
                    registered.id.clone(),
                    hook.as_str(),
                    panic_msg,
                ))
            });
            let count = match count_outcome {
                Ok(count) => count,
                Err(error) => {
                    self.diagnostics
                        .record_failure(registered.id.clone(), hook, None, &error);
                    continue;
                }
            };
            for index in 0..count {
                let event = match &turn {
                    Some(turn) => {
                        let mut turn = turn.clone();
                        turn.boundary = Some(state.clone());
                        SessionBoundaryEvent::TurnEnd(turn)
                    }
                    None => SessionBoundaryEvent::BeforeSettle(AgentBeforeSettleEvent {
                        boundary: state.clone(),
                    }),
                };
                let context: AgentPluginContext =
                    self.agent_plugin_context(registered, run_id, cwd, signal);
                let outcome = crate::unwind::catch_async_unwind(|| {
                    registered
                        .plugin
                        .boundary_hook(context, event, dispatch_id, index)
                })
                .await
                .unwrap_or_else(|panic_msg| {
                    Err(crate::unwind::hook_panic_error(
                        registered.id.clone(),
                        hook.as_str(),
                        panic_msg,
                    ))
                });
                match outcome {
                    Ok(result) => {
                        if let Some(entries) = result.entries {
                            state.entries = entries;
                        }
                        if let Some(value) = result.continue_run {
                            state.continue_run = value;
                        }
                    }
                    Err(error) => {
                        self.diagnostics
                            .record_failure(registered.id.clone(), hook, None, &error)
                    }
                }
                match preview(&state.entries) {
                    Ok(context) => {
                        state.context = context;
                        valid = true;
                    }
                    Err(error) => {
                        valid = false;
                        self.diagnostics.record(
                            registered.id.clone(),
                            hook,
                            None,
                            format!("Invalid boundary entries: {error}"),
                        );
                    }
                }
            }
            if let Err(panic_msg) = crate::unwind::catch_sync_unwind(|| {
                registered.plugin.boundary_hook_finished(dispatch_id);
            }) {
                self.diagnostics.record_failure(
                    registered.id.clone(),
                    hook,
                    None,
                    &crate::unwind::hook_panic_error(
                        registered.id.clone(),
                        hook.as_str(),
                        panic_msg,
                    ),
                );
            }
        }
        if valid {
            BoundaryResult {
                entries: Some(state.entries),
                continue_run: Some(state.continue_run),
            }
        } else {
            BoundaryResult::default()
        }
    }

    pub fn report_boundary_error(&self, hook: AgentHook, message: impl Into<String>) {
        self.diagnostics.record(
            crate::PluginId::new("session-boundary"),
            hook,
            None,
            message,
        );
    }
}
