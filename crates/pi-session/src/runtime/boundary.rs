use std::sync::Arc;

use pi_core::Message;
use pi_plugin::{
    AgentActivityOutcome, AgentHook, BoundaryContextPreview, SessionBoundaryDraft,
    SessionBoundaryDraftView, TurnEndEvent,
};

use super::AgentSession;
use super::context::ContextActivation;
use crate::{
    AgentMessage, CompactionEntry, ContextEditEntry, ContextEditReplacement, ProjectedSessionEntry,
    SessionEntry, SessionError, SharedSessionEntry, SharedSessionRecord,
    estimate_session_context_tokens, next_unique_id, normalize_entry_for_commit, now_ms,
    project_session_entries,
};

#[derive(Clone)]
struct BoundaryProjection {
    entries: Arc<Vec<ProjectedSessionEntry>>,
    messages: Arc<Vec<AgentMessage>>,
    llm_messages: Arc<Vec<Message>>,
}

// Entries are immutable and a leaf identifies the entire selected parent chain.
// Keep this cache within one dispatch. Prepared draft payloads are canonicalized
// once so the preview records and eventual commit share the exact entry handles.
#[derive(Default)]
struct BoundaryPreviewCache {
    default_projection: Option<(Option<String>, BoundaryProjection)>,
    prepared: Option<PreparedBoundary>,
}

type PreparedBoundaryParts = (Vec<SharedSessionRecord>, Vec<(SharedSessionEntry, i64)>);

#[derive(Clone)]
struct PreparedBoundary {
    drafts: Vec<SessionBoundaryDraft>,
    base_leaf_id: Option<String>,
    path: Vec<SharedSessionRecord>,
    entries: Vec<(SharedSessionEntry, i64)>,
}

impl AgentSession {
    /// Append a branch-local content edit without changing the stored original message.
    pub fn edit_context(
        &self,
        target_id: impl Into<String>,
        replacement: Option<ContextEditReplacement>,
    ) -> Result<String, SessionError> {
        let _operation = self.try_begin_operation()?;
        let edit = ContextEditEntry {
            target_id: target_id.into(),
            replacement,
        };
        let path = self.store.branch_entries()?;
        crate::history::validate_context_edit(&edit, &path)?;
        let committed = self.context_updates.append(
            SessionEntry::ContextEdit(edit),
            ContextActivation::KeepConfiguration,
        )?;
        Ok(committed.record.id.clone())
    }

    fn prepare_boundary(
        &self,
        drafts: &[SessionBoundaryDraft],
    ) -> Result<PreparedBoundaryParts, SessionError> {
        let mut path = self.store.branch_entries()?;
        let mut prepared = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let timestamp_ms = now_ms();
            let entry = match draft.view() {
                SessionBoundaryDraftView::Invalid(_) => {
                    return Err(SessionError::InvalidEntry(
                        "invalid boundary draft shape".into(),
                    ));
                }
                SessionBoundaryDraftView::Custom(value) => SessionEntry::Custom(
                    pi_core::json::clone_with_max_depth(
                        value,
                        crate::history::SESSION_JSON_MAX_DEPTH,
                    )
                    .map_err(|error| SessionError::InvalidPayload(error.to_string()))?,
                ),
                SessionBoundaryDraftView::CustomMessage(value) => SessionEntry::CustomMessage(
                    pi_core::json::clone_with_max_depth(
                        value,
                        crate::history::SESSION_JSON_MAX_DEPTH,
                    )
                    .map_err(|error| SessionError::InvalidPayload(error.to_string()))?,
                ),
                SessionBoundaryDraftView::ContextEdit(value) => {
                    crate::history::validate_context_edit(value, &path)?;
                    SessionEntry::ContextEdit(
                        pi_core::json::clone_with_max_depth(
                            value,
                            crate::history::SESSION_JSON_MAX_DEPTH,
                        )
                        .map_err(|error| SessionError::InvalidPayload(error.to_string()))?,
                    )
                }
                SessionBoundaryDraftView::Compaction(value) => {
                    let value = pi_core::json::clone_with_max_depth(
                        value,
                        crate::history::SESSION_JSON_MAX_DEPTH,
                    )
                    .map_err(|error| SessionError::InvalidPayload(error.to_string()))?;
                    let context =
                        crate::build_session_context(&path, self.context_updates.options())?;
                    let retained_tail = if let Some(id) = &value.first_kept_entry_id {
                        let start = path
                            .iter()
                            .position(|entry| &entry.id == id)
                            .ok_or_else(|| SessionError::NotFound(id.clone()))?;
                        let retained = path[start..]
                            .iter()
                            .map(|entry| entry.id.as_str())
                            .collect::<std::collections::HashSet<_>>();
                        project_session_entries(&path, self.context_updates.options())?
                            .into_iter()
                            .filter(|entry| {
                                retained.contains(entry.source_entry.id.as_str())
                                    && !matches!(
                                        entry.source_entry.entry.as_ref(),
                                        SessionEntry::Compaction(_)
                                    )
                            })
                            .flat_map(|entry| entry.messages)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let mut compaction = CompactionEntry {
                        first_kept_entry_id: value.first_kept_entry_id.clone(),
                        from_hook: Some(true),
                        system_message: crate::history::current_system_snapshot(&context.messages)?,
                        retained_entry_ids: Vec::new(),
                        summary: value.summary,
                        retained_tail,
                        tokens_before: estimate_session_context_tokens(&path, &context.messages)?
                            .tokens,
                        details: value.details,
                        usage: value.usage,
                    };
                    crate::history::annotate_compaction(
                        &mut compaction,
                        &path,
                        self.context_updates.options(),
                    )?;
                    SessionEntry::Compaction(compaction)
                }
            };
            let entry = normalize_entry_for_commit(&Arc::new(entry), timestamp_ms)?;
            let record = Arc::new(crate::SessionRecord {
                id: next_unique_id("boundary-preview"),
                seq: path.last().map_or(1, |entry| entry.seq + 1),
                parent_id: path.last().map(|entry| entry.id.clone()),
                timestamp_ms,
                entry: Arc::clone(&entry),
            });
            path.push(record);
            prepared.push((entry, timestamp_ms));
        }
        Ok((path, prepared))
    }

    fn prepare_boundary_cached(
        &self,
        drafts: &[SessionBoundaryDraft],
        cache: &mut BoundaryPreviewCache,
    ) -> Result<PreparedBoundaryParts, SessionError> {
        let base_leaf_id = self.store.leaf_id();
        if let Some(prepared) = &cache.prepared
            && prepared.base_leaf_id == base_leaf_id
            && prepared.drafts.len() == drafts.len()
            && prepared
                .drafts
                .iter()
                .zip(drafts)
                .all(|(left, right)| left.ptr_eq(right))
        {
            return Ok((prepared.path.clone(), prepared.entries.clone()));
        }
        let (path, entries) = self.prepare_boundary(drafts)?;
        cache.prepared = Some(PreparedBoundary {
            drafts: drafts.to_vec(),
            base_leaf_id,
            path: path.clone(),
            entries: entries.clone(),
        });
        Ok((path, entries))
    }

    fn boundary_preview(
        &self,
        drafts: &[SessionBoundaryDraft],
        hook: AgentHook,
        cache: &mut BoundaryPreviewCache,
    ) -> Result<BoundaryContextPreview, String> {
        let options = self.context_updates.options();
        if options.entry_transforms.is_empty() && options.entry_projectors.is_empty() {
            return self.default_boundary_preview(drafts, hook, cache);
        }
        // Arbitrary extension projection callbacks need not be pure. Preserve
        // both their invocation count and ordering relative to queue reads.
        let (path, _) = self
            .prepare_boundary_cached(drafts, cache)
            .map_err(|error| error.to_string())?;
        let context = crate::build_session_context(&path, self.context_updates.options())
            .map_err(|error| error.to_string())?;
        let llm_messages = context.provider_messages();
        let pending_messages = self.runtime.agent().peek_queued_messages();
        let final_assistant = matches!(llm_messages.last(), Some(Message::Assistant(_)));
        let can_continue = (!llm_messages.is_empty() && !final_assistant)
            || ((hook == AgentHook::TurnEnd || final_assistant)
                && self.runtime.agent().has_queued_messages());
        let context_entries = project_session_entries(&path, self.context_updates.options())
            .map_err(|error| error.to_string())?;
        Ok(BoundaryContextPreview {
            context_entries: Arc::new(context_entries),
            context_messages: Arc::new(context.messages),
            llm_messages: Arc::new(llm_messages),
            pending_messages,
            can_continue,
        })
    }

    fn default_boundary_preview(
        &self,
        drafts: &[SessionBoundaryDraft],
        hook: AgentHook,
        cache: &mut BoundaryPreviewCache,
    ) -> Result<BoundaryContextPreview, String> {
        let cached = if drafts.is_empty() {
            let leaf = self
                .store
                .leaf_id_for_lane(crate::MAIN_LANE)
                .map_err(|error| error.to_string())?;
            cache
                .default_projection
                .as_ref()
                .filter(|(cached_leaf, _)| *cached_leaf == leaf)
                .map(|(_, projection)| projection.clone())
        } else {
            None
        };
        let projection = match cached {
            Some(projection) => projection,
            None => {
                let (path, _) = self
                    .prepare_boundary_cached(drafts, cache)
                    .map_err(|error| error.to_string())?;
                let (context, entries) = crate::history::build_session_context_and_entries(
                    &path,
                    self.context_updates.options(),
                )
                .map_err(|error| error.to_string())?;
                let projection = BoundaryProjection {
                    llm_messages: Arc::new(context.provider_messages()),
                    messages: Arc::new(context.messages),
                    entries: Arc::new(entries),
                };
                if drafts.is_empty() {
                    cache.default_projection = Some((
                        path.last().map(|entry| entry.id.clone()),
                        projection.clone(),
                    ));
                }
                projection
            }
        };
        let pending_messages = self.runtime.agent().peek_queued_messages();
        let final_assistant = matches!(projection.llm_messages.last(), Some(Message::Assistant(_)));
        let can_continue = (!projection.llm_messages.is_empty() && !final_assistant)
            || ((hook == AgentHook::TurnEnd || final_assistant)
                && self.runtime.agent().has_queued_messages());
        Ok(BoundaryContextPreview {
            context_entries: projection.entries,
            context_messages: projection.messages,
            llm_messages: projection.llm_messages,
            pending_messages,
            can_continue,
        })
    }

    pub(super) async fn run_boundary(
        &self,
        run_id: &pi_core::RunId,
        mut turn: Option<TurnEndEvent>,
        outcome: AgentActivityOutcome,
        signal: &pi_core::AbortSignal,
    ) -> Result<bool, SessionError> {
        let hook = if turn.is_some() {
            AgentHook::TurnEnd
        } else {
            AgentHook::AgentBeforeSettle
        };
        if !self.plugin_driver.has_boundary_hook(hook) {
            return Ok(
                hook == AgentHook::AgentBeforeSettle && self.runtime.agent().has_queued_messages()
            );
        }
        if let Some(turn) = &mut turn {
            let branch = self.store.branch_entries()?;
            turn.message_entry_id = None;
            for entry in branch.iter().rev() {
                let SessionEntry::Message(message) = entry.entry.as_ref() else {
                    continue;
                };
                let Some(Message::Assistant(actual)) = message.message.as_standard() else {
                    continue;
                };
                let matches = pi_core::json::semantically_equal_with_max_depth(
                    actual.as_ref(),
                    turn.message.as_ref(),
                    crate::history::SESSION_JSON_MAX_DEPTH,
                )
                .map_err(|error| SessionError::InvalidPayload(error.to_string()))?;
                if matches {
                    turn.message_entry_id = Some(entry.id.clone());
                    break;
                }
            }
            if turn.message_entry_id.is_none() {
                self.plugin_driver.report_boundary_error(
                    hook,
                    "turn_end could not resolve the persisted assistant entry ID",
                );
                return Ok(false);
            }
            let mut tool_result_entry_ids = Vec::new();
            for result in &turn.tool_results {
                let mut matching_id = None;
                for entry in branch.iter().rev() {
                    let SessionEntry::Message(message) = entry.entry.as_ref() else {
                        continue;
                    };
                    let Some(Message::ToolResult(actual)) = message.message.as_standard() else {
                        continue;
                    };
                    let matches = pi_core::json::semantically_equal_with_max_depth(
                        actual.as_ref(),
                        result,
                        crate::history::SESSION_JSON_MAX_DEPTH,
                    )
                    .map_err(|error| SessionError::InvalidPayload(error.to_string()))?;
                    if matches {
                        matching_id = Some(entry.id.clone());
                        break;
                    }
                }
                if let Some(id) = matching_id {
                    tool_result_entry_ids.push(id);
                }
            }
            turn.tool_result_entry_ids = tool_result_entry_ids;
        }
        let mut preview_cache = BoundaryPreviewCache::default();
        let result = self
            .plugin_driver
            .dispatch_boundary(
                run_id,
                self.runtime.cwd(),
                signal,
                turn,
                outcome,
                |drafts| self.boundary_preview(drafts, hook, &mut preview_cache),
            )
            .await;
        let drafts = result.entries.unwrap_or_default();
        if !drafts.is_empty() {
            // Revalidate against the current journal after callbacks; no partial draft commits.
            let (_, entries) = self.prepare_boundary_cached(&drafts, &mut preview_cache)?;
            let activation = match hook {
                AgentHook::TurnEnd => ContextActivation::AfterRun,
                _ => ContextActivation::KeepConfiguration,
            };
            self.context_updates
                .append_normalized_batch(entries, activation)?;
        }
        let requested = result.continue_run.unwrap_or(false)
            || (hook == AgentHook::AgentBeforeSettle && self.runtime.agent().has_queued_messages());
        let runnable = self
            .boundary_preview(&[], hook, &mut preview_cache)
            .map_err(SessionError::Runtime)?
            .can_continue;
        if requested && !runnable {
            self.plugin_driver.report_boundary_error(
                hook,
                format!(
                    "{} requested continuation without runnable model context",
                    hook.as_str()
                ),
            );
        }
        Ok(runnable && requested && !signal.is_aborted() && !self.activity.is_aborted())
    }
}
