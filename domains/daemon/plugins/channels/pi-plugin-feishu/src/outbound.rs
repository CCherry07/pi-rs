use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pi_plugin::AbortSignal;
use pi_plugin::channel::{
    ChannelDeliveryError, LiveProgressTarget, OutboundAttachment, OutboundAttachmentKind,
    OutboundDelivery, OutboundLevel, OutboundReceipt, RunProgressStage, RunProgressView, ThreadKey,
};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;
use uuid::Uuid;

use crate::attachments::FeishuAttachmentStore;
use crate::auth::{FeishuApiError, FeishuAuthClient};
use crate::cards::{
    ASSISTANT_BODY_ELEMENT_ID, EmbeddedCardImage, MAX_CARD_MARKDOWN_BYTES,
    PROGRESS_STATUS_ELEMENT_ID, build_approval_card_json, build_continuation_card_json,
    build_final_reply_card_json, build_streaming_progress_card_json, format_progress_body_markdown,
    format_progress_status_markdown, is_terminal_progress_stage, split_markdown_chunks,
};
use crate::inbound::FeishuInboundRouter;
use crate::{FeishuCardMode, FeishuOptions};

/// Minimum non-terminal update interval when running in `PATCH /im/v1/messages/:id` mode
/// (Feishu enforces 5 QPS per message on message PATCH).
const PATCH_MIN_THROTTLE_MS: u64 = 1_000;
/// Bounded uncancelled timeout for best-effort `streaming_mode: false` cleanup calls.
const STREAMING_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Total bounded budget for closing all active CardKit streaming cards during channel shutdown/reload
/// so cleanup fits cleanly inside `DaemonEngineOptions::channel_drain_timeout` (5s default).
const SHUTDOWN_STREAMING_CLOSE_BUDGET: Duration = Duration::from_millis(3_500);
/// Maximum number of recently retired `run_id` tombstones retained per thread to prevent late
/// in-flight `update_live_progress` calls from spawning a duplicate card after `DirectReply`.
const MAX_RETIRED_RUN_IDS_PER_THREAD: usize = 16;
/// Maximum window during which a `Completed` progress card may be replaced in-place by an
/// arriving `DirectReply` (prevents silent-run cards from being overwritten hours later).
const COMPLETED_SLOT_REUSE_TTL: Duration = Duration::from_secs(30);
/// Opportunistic cleanup watermark for idle per-thread slot entries.
const MAX_CACHED_THREAD_SLOTS: usize = 1_024;

/// Feishu permission/scope error codes indicating missing `cardkit:card:write` capability.
const CARDKIT_PERMISSION_CODES: &[i64] = &[
    99_991_672, // Missing app scope (e.g. cardkit:card:write)
    99_991_671, // No permission / scope mismatch
    99_991_679, // Unauthorized scope
];
/// Feishu `/im/v1/messages/:id/reply` error codes indicating `reply_in_thread: true` is
/// unsupported for this chat/message; retry once with `reply_in_thread: false`.
const REPLY_IN_THREAD_UNSUPPORTED_CODES: &[i64] = &[230_071, 230_072];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveCardMode {
    CardKit,
    Patch,
}

struct ActiveProgressCard {
    run_id: String,
    mode: ActiveCardMode,
    card_id: Option<String>,
    message_id: String,
    sequence: i32,
    streaming_closed: bool,
    completed: bool,
    last_status_md: String,
    last_body_md: String,
    last_update_at: Instant,
}

impl ActiveProgressCard {
    fn next_sequence(&mut self) -> i32 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    fn is_expired_completed(&self, ttl: Duration) -> bool {
        self.completed && self.last_update_at.elapsed() > ttl
    }
}

#[derive(Default)]
struct ThreadProgressSlot {
    active: Option<ActiveProgressCard>,
    retired_run_ids: VecDeque<String>,
}

impl ThreadProgressSlot {
    fn is_run_retired(&self, run_id: &str) -> bool {
        self.retired_run_ids.iter().any(|id| id == run_id)
    }

    fn record_retired_run(&mut self, run_id: String) {
        if self.is_run_retired(&run_id) {
            return;
        }
        if self.retired_run_ids.len() >= MAX_RETIRED_RUN_IDS_PER_THREAD {
            self.retired_run_ids.pop_front();
        }
        self.retired_run_ids.push_back(run_id);
    }
}

enum MessageDestination<'a> {
    ReplyInThread(&'a str),
    Chat(&'a str),
}

struct OutboundShared {
    options: FeishuOptions,
    auth: FeishuAuthClient,
    attachments: FeishuAttachmentStore,
    inbound: FeishuInboundRouter,
    fallback_to_patch: AtomicBool,
    thread_slots: StdMutex<HashMap<ThreadKey, Arc<AsyncMutex<ThreadProgressSlot>>>>,
    #[cfg(test)]
    completed_slot_ttl: StdMutex<Duration>,
}

/// Handles Feishu outbound card/file delivery and CardKit v1 (+ PATCH auto-fallback) streaming updates.
#[derive(Clone)]
pub(crate) struct FeishuOutbound {
    shared: Arc<OutboundShared>,
}

impl FeishuOutbound {
    pub(crate) fn new(
        options: FeishuOptions,
        auth: FeishuAuthClient,
        attachments: FeishuAttachmentStore,
        inbound: FeishuInboundRouter,
    ) -> Self {
        Self {
            shared: Arc::new(OutboundShared {
                options,
                auth,
                attachments,
                inbound,
                fallback_to_patch: AtomicBool::new(false),
                thread_slots: StdMutex::new(HashMap::new()),
                #[cfg(test)]
                completed_slot_ttl: StdMutex::new(COMPLETED_SLOT_REUSE_TTL),
            }),
        }
    }

    /// Best-effort closes `streaming_mode: false` on all open CardKit progress cards across threads
    /// within a bounded total budget (leaving `slot.active` intact so an in-flight `DirectReply`
    /// drain can still replace the card in-place). Zero HTTP calls when idle.
    pub(crate) async fn close_all_active_streaming_cards(&self) {
        let slots: Vec<Arc<AsyncMutex<ThreadProgressSlot>>> = {
            let guard = self
                .shared
                .thread_slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().cloned().collect()
        };
        if slots.is_empty() {
            return;
        }

        let deadline = Instant::now() + SHUTDOWN_STREAMING_CLOSE_BUDGET;
        for slot_arc in slots {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let Ok(mut slot) = tokio::time::timeout(remaining, slot_arc.lock()).await else {
                break;
            };
            let Some(active) = slot.active.as_mut() else {
                continue;
            };
            if active.mode != ActiveCardMode::CardKit || active.streaming_closed {
                continue;
            }
            let Some(card_id) = active.card_id.clone() else {
                continue;
            };
            let Some(call_remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if call_remaining.is_zero() {
                break;
            }
            let close_seq = active.next_sequence();
            if self
                .cardkit_close_streaming_mode_with_timeout(
                    &card_id,
                    close_seq,
                    call_remaining.min(STREAMING_CLOSE_TIMEOUT),
                )
                .await
                .is_ok()
            {
                active.streaming_closed = true;
            }
        }
    }

    fn completed_slot_reuse_ttl(&self) -> Duration {
        #[cfg(test)]
        {
            *self
                .shared
                .completed_slot_ttl
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
        #[cfg(not(test))]
        {
            COMPLETED_SLOT_REUSE_TTL
        }
    }

    #[cfg(test)]
    fn set_completed_slot_ttl_for_test(&self, ttl: Duration) {
        *self
            .shared
            .completed_slot_ttl
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ttl;
    }

    /// Updates (or initializes / finalizes) an in-place live progress card for `target.thread`.
    pub(crate) async fn update_live_progress(
        &self,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: AbortSignal,
    ) -> Result<(), ChannelDeliveryError> {
        let is_terminal = is_terminal_progress_stage(snapshot.stage);
        if !is_terminal && signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }

        let slot_arc = self.thread_slot(&target.thread);
        let result = {
            let mut slot = slot_arc.lock().await;
            if is_terminal {
                self.handle_terminal_progress(&mut slot, target, snapshot, &signal)
                    .await
            } else {
                self.handle_non_terminal_progress(&mut slot, target, snapshot, &signal)
                    .await
            }
        };
        drop(slot_arc);
        self.prune_idle_slots_if_needed();
        result
    }

    /// Delivers a persisted Outbox item (final reply, approval card, alert, or digest)
    /// with optional >28KB Markdown chunking, embedded images, and follow-up file messages.
    pub(crate) async fn deliver(
        &self,
        delivery: OutboundDelivery,
        signal: AbortSignal,
    ) -> Result<OutboundReceipt, ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }

        let mut image_attachments: Vec<&OutboundAttachment> = Vec::new();
        let mut file_attachments: Vec<&OutboundAttachment> = Vec::new();
        for att in &delivery.attachments {
            match att.kind {
                OutboundAttachmentKind::Image => image_attachments.push(att),
                OutboundAttachmentKind::File => file_attachments.push(att),
            }
        }

        // Upload outbound images first so their `image_key`s embed directly into the reply card.
        let mut embedded_images = Vec::with_capacity(image_attachments.len());
        for img in image_attachments {
            if signal.is_aborted() {
                return Err(ChannelDeliveryError::Aborted);
            }
            let img_key = tokio::select! {
                _ = signal.wait() => return Err(ChannelDeliveryError::Aborted),
                res = self.shared.attachments.upload_outbound_image(&self.shared.auth, img) => res?,
            };
            embedded_images.push(EmbeddedCardImage {
                img_key,
                alt: img.name.clone(),
            });
        }

        let chunks = split_markdown_chunks(&delivery.body, MAX_CARD_MARKDOWN_BYTES);
        let dest = resolve_destination(&delivery.target, delivery.reply_to_message_id.as_deref());

        let slot_arc = self.thread_slot(&delivery.target);
        let primary_message_id = {
            let mut slot = slot_arc.lock().await;
            match delivery.level {
                OutboundLevel::ApprovalRequest => {
                    // If an active CardKit card is still streaming because ApprovalRequest raced
                    // ahead of `update_live_progress(AwaitingApproval)`, close `streaming_mode`
                    // best-effort while keeping the slot intact for the AwaitingApproval header update.
                    if let Some(active) = slot.active.as_mut()
                        && active.mode == ActiveCardMode::CardKit
                        && !active.streaming_closed
                        && let Some(card_id) = active.card_id.clone()
                    {
                        let close_seq = active.next_sequence();
                        if self
                            .cardkit_close_streaming_mode_guaranteed(&card_id, close_seq)
                            .await
                            .is_ok()
                        {
                            active.streaming_closed = true;
                        }
                    }
                    self.deliver_approval_card(&delivery, &chunks, &embedded_images, &dest, &signal)
                        .await?
                }
                OutboundLevel::DirectReply => {
                    self.deliver_direct_reply(
                        &mut slot,
                        &delivery,
                        &chunks,
                        &embedded_images,
                        &dest,
                        &signal,
                    )
                    .await?
                }
                OutboundLevel::Urgent | OutboundLevel::Digest | OutboundLevel::Progress => {
                    self.deliver_standalone_cards(
                        &delivery,
                        &chunks,
                        &embedded_images,
                        &dest,
                        &signal,
                    )
                    .await?
                }
            }
        };
        drop(slot_arc);
        self.prune_idle_slots_if_needed();

        // Send outbound file attachments immediately after the card(s) in the same thread/chat.
        for file in file_attachments {
            if signal.is_aborted() {
                return Err(ChannelDeliveryError::Aborted);
            }
            let file_key = tokio::select! {
                _ = signal.wait() => return Err(ChannelDeliveryError::Aborted),
                res = self.shared.attachments.upload_outbound_file(&self.shared.auth, file) => res?,
            };
            let content = json!({ "file_key": file_key }).to_string();
            let _ = self
                .send_im_message(&dest, "file", &content, &signal)
                .await
                .map_err(|err| err.to_delivery_error())?;
        }

        if delivery.target.thread_id.is_some() {
            self.shared
                .inbound
                .record_active_bot_thread(&delivery.target);
        }

        Ok(OutboundReceipt {
            external_message_id: Some(primary_message_id),
            delivered_at_ms: Some(current_unix_ms()),
        })
    }

    async fn handle_terminal_progress(
        &self,
        slot: &mut ThreadProgressSlot,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: &AbortSignal,
    ) -> Result<(), ChannelDeliveryError> {
        if slot.is_run_retired(&target.run_id) {
            return if signal.is_aborted() {
                Err(ChannelDeliveryError::Aborted)
            } else {
                Ok(())
            };
        }

        let matches_active = slot
            .active
            .as_ref()
            .is_some_and(|card| card.run_id == target.run_id);
        if !matches_active {
            return if signal.is_aborted() {
                Err(ChannelDeliveryError::Aborted)
            } else {
                Ok(())
            };
        }

        let mut active = slot.active.take().expect("checked matches_active");
        let keep_for_direct_reply = snapshot.stage == RunProgressStage::Completed;
        let terminal_card = build_streaming_progress_card_json(target, snapshot, false);

        let (replace_ok, result) = match active.mode {
            ActiveCardMode::CardKit => {
                let card_id = active
                    .card_id
                    .as_deref()
                    .expect("CardKit active card always has card_id")
                    .to_owned();
                let replace_seq = active.next_sequence();
                let replace_res = self
                    .cardkit_replace_card(&card_id, &terminal_card, replace_seq, signal)
                    .await;

                // Review Focus #5: ALWAYS attempt to close `streaming_mode: false` on every
                // terminal transition, even if `PUT /cardkit/v1/cards/:card_id` failed or `signal`
                // was already aborted! Only latch `streaming_closed = true` when close succeeded.
                let close_res = if !active.streaming_closed {
                    let close_seq = active.next_sequence();
                    let res = self
                        .cardkit_close_streaming_mode_guaranteed(&card_id, close_seq)
                        .await;
                    if res.is_ok() {
                        active.streaming_closed = true;
                    }
                    res
                } else {
                    Ok(())
                };

                let replace_ok = replace_res.is_ok();
                let combined = match (replace_res, close_res) {
                    (Err(err), _) => Err(err.to_delivery_error()),
                    (Ok(()), Err(err)) => Err(err.to_delivery_error()),
                    (Ok(()), Ok(())) => Ok(()),
                };
                (replace_ok, combined)
            }
            ActiveCardMode::Patch => {
                let patch_res = self
                    .patch_im_message_card(&active.message_id, &terminal_card, signal)
                    .await;
                let replace_ok = patch_res.is_ok();
                if replace_ok {
                    active.streaming_closed = true;
                }
                (replace_ok, patch_res.map_err(|err| err.to_delivery_error()))
            }
        };

        if keep_for_direct_reply && replace_ok {
            active.completed = true;
            active.last_update_at = Instant::now();
            slot.active = Some(active);
        } else if !keep_for_direct_reply {
            slot.record_retired_run(active.run_id);
        }

        result
    }

    async fn handle_non_terminal_progress(
        &self,
        slot: &mut ThreadProgressSlot,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: &AbortSignal,
    ) -> Result<(), ChannelDeliveryError> {
        if slot.is_run_retired(&target.run_id) {
            return Ok(());
        }

        // If a previous run's active card is still present, close its streaming mode before starting fresh.
        if let Some(existing) = slot.active.as_ref()
            && existing.run_id != target.run_id
        {
            let mut stale = slot.active.take().expect("checked Some");
            if stale.mode == ActiveCardMode::CardKit
                && !stale.streaming_closed
                && let Some(card_id) = stale.card_id.clone()
            {
                let close_seq = stale.next_sequence();
                let _ = self
                    .cardkit_close_streaming_mode_guaranteed(&card_id, close_seq)
                    .await;
            }
        }

        let new_status_md = format_progress_status_markdown(snapshot);
        let new_body_md = format_progress_body_markdown(snapshot);

        // Update existing active progress card for this run.
        if let Some(active) = slot.active.as_mut() {
            if active.streaming_closed || active.completed {
                return Ok(());
            }
            let throttle = self.effective_throttle(active.mode);
            if !throttle.is_zero() && active.last_update_at.elapsed() < throttle {
                return Ok(());
            }
            if new_status_md == active.last_status_md && new_body_md == active.last_body_md {
                return Ok(());
            }

            match active.mode {
                ActiveCardMode::CardKit => {
                    let card_id = active
                        .card_id
                        .as_deref()
                        .expect("CardKit active card always has card_id")
                        .to_owned();
                    if new_status_md != active.last_status_md {
                        let seq = active.next_sequence();
                        self.cardkit_update_element_content(
                            &card_id,
                            PROGRESS_STATUS_ELEMENT_ID,
                            &new_status_md,
                            seq,
                            signal,
                        )
                        .await
                        .map_err(|err| err.to_delivery_error())?;
                        active.last_status_md = new_status_md;
                    }
                    if new_body_md != active.last_body_md {
                        let seq = active.next_sequence();
                        self.cardkit_update_element_content(
                            &card_id,
                            ASSISTANT_BODY_ELEMENT_ID,
                            &new_body_md,
                            seq,
                            signal,
                        )
                        .await
                        .map_err(|err| err.to_delivery_error())?;
                        active.last_body_md = new_body_md;
                    }
                    active.last_update_at = Instant::now();
                }
                ActiveCardMode::Patch => {
                    let updated_card = build_streaming_progress_card_json(target, snapshot, false);
                    self.patch_im_message_card(&active.message_id, &updated_card, signal)
                        .await
                        .map_err(|err| err.to_delivery_error())?;
                    active.last_status_md = new_status_md;
                    active.last_body_md = new_body_md;
                    active.last_update_at = Instant::now();
                }
            }
            return Ok(());
        }

        // No active card yet -> create initial progress card (CardKit v1 primary or PATCH fallback).
        let dest = resolve_destination(&target.thread, target.external_message_id.as_deref());

        if !self.should_use_patch_mode() {
            let initial_card = build_streaming_progress_card_json(target, snapshot, true);
            match self.cardkit_create_card(&initial_card, signal).await {
                Ok(card_id) => {
                    let card_ref = json!({
                        "type": "card",
                        "data": { "card_id": card_id }
                    })
                    .to_string();
                    match self
                        .send_im_message(&dest, "interactive", &card_ref, signal)
                        .await
                    {
                        Ok(message_id) => {
                            slot.active = Some(ActiveProgressCard {
                                run_id: target.run_id.clone(),
                                mode: ActiveCardMode::CardKit,
                                card_id: Some(card_id),
                                message_id,
                                sequence: 0,
                                streaming_closed: false,
                                completed: false,
                                last_status_md: new_status_md,
                                last_body_md: new_body_md,
                                last_update_at: Instant::now(),
                            });
                            if target.thread.thread_id.is_some() {
                                self.shared.inbound.record_active_bot_thread(&target.thread);
                            }
                            return Ok(());
                        }
                        Err(err) => {
                            // Never leave an unsent streaming card entity open in streaming_mode.
                            let _ = self
                                .cardkit_close_streaming_mode_guaranteed(&card_id, 1)
                                .await;
                            return Err(err.to_delivery_error());
                        }
                    }
                }
                Err(err)
                    if self.shared.options.card_mode == FeishuCardMode::Auto
                        && is_cardkit_permission_error(&err) =>
                {
                    self.shared.fallback_to_patch.store(true, Ordering::Release);
                    // Fall through to PATCH mode seamlessly!
                }
                Err(err) => return Err(err.to_delivery_error()),
            }
        }

        // PATCH mode initial card send.
        let initial_card = build_streaming_progress_card_json(target, snapshot, false);
        let card_str = serialize_card_json(&initial_card)?;
        let message_id = self
            .send_im_message(&dest, "interactive", &card_str, signal)
            .await
            .map_err(|err| err.to_delivery_error())?;

        slot.active = Some(ActiveProgressCard {
            run_id: target.run_id.clone(),
            mode: ActiveCardMode::Patch,
            card_id: None,
            message_id,
            sequence: 0,
            streaming_closed: false,
            completed: false,
            last_status_md: new_status_md,
            last_body_md: new_body_md,
            last_update_at: Instant::now(),
        });
        if target.thread.thread_id.is_some() {
            self.shared.inbound.record_active_bot_thread(&target.thread);
        }
        Ok(())
    }

    async fn deliver_direct_reply(
        &self,
        slot: &mut ThreadProgressSlot,
        delivery: &OutboundDelivery,
        chunks: &[String],
        images: &[EmbeddedCardImage],
        dest: &MessageDestination<'_>,
        signal: &AbortSignal,
    ) -> Result<String, ChannelDeliveryError> {
        let first_chunk = chunks.first().map(String::as_str).unwrap_or_default();
        let first_card = build_final_reply_card_json(delivery, first_chunk, images);

        let completed_ttl = self.completed_slot_reuse_ttl();
        let reusable_active = match slot.active.take() {
            Some(mut active) if active.is_expired_completed(completed_ttl) => {
                // Expired Completed slot (e.g. from a prior SilentRun): do not overwrite ancient
                // history; best-effort close if a prior PATCH /settings failed before discarding.
                if active.mode == ActiveCardMode::CardKit
                    && !active.streaming_closed
                    && let Some(card_id) = active.card_id.clone()
                {
                    let close_seq = active.next_sequence();
                    let _ = self
                        .cardkit_close_streaming_mode_guaranteed(&card_id, close_seq)
                        .await;
                }
                None
            }
            other => other,
        };

        let primary_message_id = if let Some(mut active) = reusable_active {
            match active.mode {
                ActiveCardMode::CardKit => {
                    let card_id = active
                        .card_id
                        .as_deref()
                        .expect("CardKit active card always has card_id")
                        .to_owned();
                    let replace_seq = active.next_sequence();
                    let replace_res = self
                        .cardkit_replace_card(&card_id, &first_card, replace_seq, signal)
                        .await;

                    // Review Focus #5: ALWAYS close `streaming_mode: false` on DirectReply replacement.
                    let close_res = if !active.streaming_closed {
                        let close_seq = active.next_sequence();
                        let res = self
                            .cardkit_close_streaming_mode_guaranteed(&card_id, close_seq)
                            .await;
                        if res.is_ok() {
                            active.streaming_closed = true;
                        }
                        res
                    } else {
                        Ok(())
                    };

                    match (replace_res, close_res) {
                        (Err(err), _) => {
                            let delivery_err = err.to_delivery_error();
                            if !active.streaming_closed
                                || matches!(
                                    delivery_err,
                                    ChannelDeliveryError::Retryable { .. }
                                        | ChannelDeliveryError::Aborted
                                )
                            {
                                active.completed = true;
                                active.last_update_at = Instant::now();
                                slot.active = Some(active);
                            }
                            return Err(delivery_err);
                        }
                        (Ok(()), Err(err)) => {
                            active.completed = true;
                            active.last_update_at = Instant::now();
                            slot.active = Some(active);
                            return Err(err.to_delivery_error());
                        }
                        (Ok(()), Ok(())) => {
                            slot.record_retired_run(active.run_id);
                            active.message_id
                        }
                    }
                }
                ActiveCardMode::Patch => {
                    if let Err(err) = self
                        .patch_im_message_card(&active.message_id, &first_card, signal)
                        .await
                    {
                        let delivery_err = err.to_delivery_error();
                        if !active.streaming_closed
                            || matches!(
                                delivery_err,
                                ChannelDeliveryError::Retryable { .. }
                                    | ChannelDeliveryError::Aborted
                            )
                        {
                            active.completed = true;
                            active.last_update_at = Instant::now();
                            slot.active = Some(active);
                        }
                        return Err(delivery_err);
                    }
                    slot.record_retired_run(active.run_id);
                    active.message_id
                }
            }
        } else {
            let card_str = serialize_card_json(&first_card)?;
            self.send_im_message(dest, "interactive", &card_str, signal)
                .await
                .map_err(|err| err.to_delivery_error())?
        };

        self.send_overflow_chunks(delivery, chunks, dest, signal)
            .await?;

        Ok(primary_message_id)
    }

    async fn deliver_approval_card(
        &self,
        delivery: &OutboundDelivery,
        chunks: &[String],
        images: &[EmbeddedCardImage],
        dest: &MessageDestination<'_>,
        signal: &AbortSignal,
    ) -> Result<String, ChannelDeliveryError> {
        let total = chunks.len().max(1);
        for (idx, chunk) in chunks.iter().take(total.saturating_sub(1)).enumerate() {
            if signal.is_aborted() {
                return Err(ChannelDeliveryError::Aborted);
            }
            let cont = build_continuation_card_json(
                delivery.level,
                delivery.title.as_deref(),
                chunk,
                idx + 1,
                total,
            );
            let cont_str = serialize_card_json(&cont)?;
            let _ = self
                .send_im_message(dest, "interactive", &cont_str, signal)
                .await
                .map_err(|err| err.to_delivery_error())?;
        }

        let last_chunk = chunks.last().map(String::as_str).unwrap_or_default();
        let approval_card = build_approval_card_json(delivery, last_chunk);
        let card_str = serialize_card_json(&approval_card)?;
        let message_id = self
            .send_im_message(dest, "interactive", &card_str, signal)
            .await
            .map_err(|err| err.to_delivery_error())?;

        if !images.is_empty() {
            let img_card = build_final_reply_card_json(delivery, "", images);
            let img_str = serialize_card_json(&img_card)?;
            let _ = self
                .send_im_message(dest, "interactive", &img_str, signal)
                .await
                .map_err(|err| err.to_delivery_error())?;
        }

        Ok(message_id)
    }

    async fn deliver_standalone_cards(
        &self,
        delivery: &OutboundDelivery,
        chunks: &[String],
        images: &[EmbeddedCardImage],
        dest: &MessageDestination<'_>,
        signal: &AbortSignal,
    ) -> Result<String, ChannelDeliveryError> {
        let first_chunk = chunks.first().map(String::as_str).unwrap_or_default();
        let first_card = build_final_reply_card_json(delivery, first_chunk, images);
        let card_str = serialize_card_json(&first_card)?;
        let primary_message_id = self
            .send_im_message(dest, "interactive", &card_str, signal)
            .await
            .map_err(|err| err.to_delivery_error())?;

        self.send_overflow_chunks(delivery, chunks, dest, signal)
            .await?;

        Ok(primary_message_id)
    }

    async fn send_overflow_chunks(
        &self,
        delivery: &OutboundDelivery,
        chunks: &[String],
        dest: &MessageDestination<'_>,
        signal: &AbortSignal,
    ) -> Result<(), ChannelDeliveryError> {
        let total = chunks.len();
        for (idx, chunk) in chunks.iter().enumerate().skip(1) {
            if signal.is_aborted() {
                return Err(ChannelDeliveryError::Aborted);
            }
            let cont = build_continuation_card_json(
                delivery.level,
                delivery.title.as_deref(),
                chunk,
                idx + 1,
                total,
            );
            let cont_str = serialize_card_json(&cont)?;
            let _ = self
                .send_im_message(dest, "interactive", &cont_str, signal)
                .await
                .map_err(|err| err.to_delivery_error())?;
        }
        Ok(())
    }

    async fn cardkit_create_card(
        &self,
        card_json: &Value,
        signal: &AbortSignal,
    ) -> Result<String, FeishuApiError> {
        let url = build_api_url(&self.shared.auth, &["open-apis", "cardkit", "v1", "cards"])?;
        let data_str = serde_json::to_string(card_json)
            .map_err(|err| FeishuApiError::Decode(err.to_string()))?;
        let body = json!({
            "type": "card_json",
            "data": data_str,
        });
        let payload = self
            .shared
            .auth
            .request_json(Method::POST, url, Some(&body), Some(signal))
            .await?;
        payload
            .get("data")
            .and_then(|d| d.get("card_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                FeishuApiError::Decode(
                    "Feishu POST /cardkit/v1/cards response missing non-empty data.card_id"
                        .to_owned(),
                )
            })
    }

    async fn cardkit_update_element_content(
        &self,
        card_id: &str,
        element_id: &str,
        content: &str,
        sequence: i32,
        signal: &AbortSignal,
    ) -> Result<(), FeishuApiError> {
        let url = build_api_url(
            &self.shared.auth,
            &[
                "open-apis",
                "cardkit",
                "v1",
                "cards",
                card_id,
                "elements",
                element_id,
                "content",
            ],
        )?;
        let body = json!({
            "content": content,
            "sequence": sequence,
            "uuid": Uuid::now_v7().to_string(),
        });
        let _ = self
            .shared
            .auth
            .request_json(Method::PUT, url, Some(&body), Some(signal))
            .await?;
        Ok(())
    }

    async fn cardkit_replace_card(
        &self,
        card_id: &str,
        card_json: &Value,
        sequence: i32,
        signal: &AbortSignal,
    ) -> Result<(), FeishuApiError> {
        let url = build_api_url(
            &self.shared.auth,
            &["open-apis", "cardkit", "v1", "cards", card_id],
        )?;
        let data_str = serde_json::to_string(card_json)
            .map_err(|err| FeishuApiError::Decode(err.to_string()))?;
        let body = json!({
            "card": {
                "type": "card_json",
                "data": data_str,
            },
            "sequence": sequence,
            "uuid": Uuid::now_v7().to_string(),
        });
        let _ = self
            .shared
            .auth
            .request_json(Method::PUT, url, Some(&body), Some(signal))
            .await?;
        Ok(())
    }

    /// Closes `streaming_mode: false` on a CardKit card using a bounded uncancelled timeout
    /// so terminal cleanup cannot be silently skipped mid-shutdown.
    async fn cardkit_close_streaming_mode_guaranteed(
        &self,
        card_id: &str,
        sequence: i32,
    ) -> Result<(), FeishuApiError> {
        self.cardkit_close_streaming_mode_with_timeout(card_id, sequence, STREAMING_CLOSE_TIMEOUT)
            .await
    }

    async fn cardkit_close_streaming_mode_with_timeout(
        &self,
        card_id: &str,
        sequence: i32,
        timeout: Duration,
    ) -> Result<(), FeishuApiError> {
        let url = build_api_url(
            &self.shared.auth,
            &["open-apis", "cardkit", "v1", "cards", card_id, "settings"],
        )?;
        let settings_str = json!({
            "config": {
                "streaming_mode": false,
                "update_multi": true
            }
        })
        .to_string();
        let body = json!({
            "settings": settings_str,
            "sequence": sequence,
            "uuid": Uuid::now_v7().to_string(),
        });

        match tokio::time::timeout(
            timeout,
            self.shared
                .auth
                .request_json(Method::PATCH, url, Some(&body), None),
        )
        .await
        {
            Ok(res) => res.map(|_| ()),
            Err(_) => Err(FeishuApiError::Http {
                status: Some(408),
                message: "timed out closing CardKit streaming_mode".to_owned(),
                retry_after_ms: None,
            }),
        }
    }

    async fn send_im_message(
        &self,
        dest: &MessageDestination<'_>,
        msg_type: &str,
        content: &str,
        signal: &AbortSignal,
    ) -> Result<String, FeishuApiError> {
        let payload = match *dest {
            MessageDestination::ReplyInThread(root_msg_id) => {
                let url = build_api_url(
                    &self.shared.auth,
                    &["open-apis", "im", "v1", "messages", root_msg_id, "reply"],
                )?;
                let body = json!({
                    "msg_type": msg_type,
                    "content": content,
                    "reply_in_thread": true,
                    "uuid": Uuid::now_v7().to_string(),
                });
                match self
                    .shared
                    .auth
                    .request_json(Method::POST, url.clone(), Some(&body), Some(signal))
                    .await
                {
                    Ok(payload) => payload,
                    Err(err)
                        if err.api_code().is_some_and(|code| {
                            REPLY_IN_THREAD_UNSUPPORTED_CODES.contains(&code)
                        }) =>
                    {
                        let fallback_body = json!({
                            "msg_type": msg_type,
                            "content": content,
                            "reply_in_thread": false,
                            "uuid": Uuid::now_v7().to_string(),
                        });
                        self.shared
                            .auth
                            .request_json(Method::POST, url, Some(&fallback_body), Some(signal))
                            .await?
                    }
                    Err(err) => return Err(err),
                }
            }
            MessageDestination::Chat(chat_id) => {
                let mut url =
                    build_api_url(&self.shared.auth, &["open-apis", "im", "v1", "messages"])?;
                url.query_pairs_mut()
                    .append_pair("receive_id_type", "chat_id");
                let body = json!({
                    "receive_id": chat_id,
                    "msg_type": msg_type,
                    "content": content,
                    "uuid": Uuid::now_v7().to_string(),
                });
                self.shared
                    .auth
                    .request_json(Method::POST, url, Some(&body), Some(signal))
                    .await?
            }
        };

        payload
            .get("data")
            .and_then(|d| d.get("message_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                FeishuApiError::Decode(
                    "Feishu im/v1/messages response missing non-empty data.message_id".to_owned(),
                )
            })
    }

    async fn patch_im_message_card(
        &self,
        message_id: &str,
        card_json: &Value,
        signal: &AbortSignal,
    ) -> Result<(), FeishuApiError> {
        let url = build_api_url(
            &self.shared.auth,
            &["open-apis", "im", "v1", "messages", message_id],
        )?;
        let content = serde_json::to_string(card_json)
            .map_err(|err| FeishuApiError::Decode(err.to_string()))?;
        let body = json!({ "content": content });
        let _ = self
            .shared
            .auth
            .request_json(Method::PATCH, url, Some(&body), Some(signal))
            .await?;
        Ok(())
    }

    fn should_use_patch_mode(&self) -> bool {
        match self.shared.options.card_mode {
            FeishuCardMode::Patch => true,
            FeishuCardMode::CardKit => false,
            FeishuCardMode::Auto => self.shared.fallback_to_patch.load(Ordering::Acquire),
        }
    }

    fn effective_throttle(&self, mode: ActiveCardMode) -> Duration {
        let configured_ms = self.shared.options.throttle_ms;
        if configured_ms == 0 {
            return Duration::ZERO;
        }
        match mode {
            ActiveCardMode::CardKit => Duration::from_millis(configured_ms),
            ActiveCardMode::Patch => {
                Duration::from_millis(configured_ms.max(PATCH_MIN_THROTTLE_MS))
            }
        }
    }

    fn thread_slot(&self, thread: &ThreadKey) -> Arc<AsyncMutex<ThreadProgressSlot>> {
        let mut guard = self
            .shared
            .thread_slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            guard
                .entry(thread.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(ThreadProgressSlot::default()))),
        )
    }

    fn prune_idle_slots_if_needed(&self) {
        let completed_ttl = self.completed_slot_reuse_ttl();
        let mut guard = self
            .shared
            .thread_slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() <= MAX_CACHED_THREAD_SLOTS {
            return;
        }
        guard.retain(|_, slot_arc| {
            if Arc::strong_count(slot_arc) > 1 {
                return true;
            }
            slot_arc
                .try_lock()
                .map(|slot| {
                    slot.active.as_ref().is_some_and(|active| {
                        !(active.streaming_closed && active.is_expired_completed(completed_ttl))
                    })
                })
                .unwrap_or(true)
        });
    }
}

fn resolve_destination<'a>(
    thread: &'a ThreadKey,
    explicit_reply_to: Option<&'a str>,
) -> MessageDestination<'a> {
    if let Some(tid) = thread
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !tid.starts_with("omt_") {
            return MessageDestination::ReplyInThread(tid);
        }
        if let Some(mid) = explicit_reply_to.map(str::trim).filter(|s| !s.is_empty()) {
            return MessageDestination::ReplyInThread(mid);
        }
    }
    MessageDestination::Chat(thread.conversation_id.trim())
}

fn is_cardkit_permission_error(err: &FeishuApiError) -> bool {
    if err.is_token_invalid() || err.is_rate_limited() {
        return false;
    }
    if err.http_status() == Some(403) {
        return true;
    }
    if let Some(code) = err.api_code()
        && CARDKIT_PERMISSION_CODES.contains(&code)
    {
        return true;
    }
    if let FeishuApiError::Api { msg, .. } = err {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("cardkit:card:write") {
            return true;
        }
    }
    false
}

fn build_api_url(auth: &FeishuAuthClient, segments: &[&str]) -> Result<Url, FeishuApiError> {
    let mut url = Url::parse(auth.base_url())
        .map_err(|err| FeishuApiError::Config(format!("invalid Feishu base URL: {err}")))?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| FeishuApiError::Config("Feishu base URL cannot be a base".to_owned()))?;
        path.pop_if_empty();
        for seg in segments {
            path.push(seg);
        }
    }
    Ok(url)
}

fn serialize_card_json(card: &Value) -> Result<String, ChannelDeliveryError> {
    serde_json::to_string(card).map_err(|err| {
        ChannelDeliveryError::permanent(format!("failed to serialize card JSON: {err}"))
    })
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::{patch, post, put};
    use axum::{Json, Router};
    use pi_plugin::AbortHandle;
    use pi_plugin::channel::{
        ChannelDeliveryError, LiveProgressTarget, OutboundAttachment, OutboundAttachmentKind,
        OutboundDelivery, OutboundLevel, RunProgressStage, RunProgressView, ThreadKey,
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;
    use uuid::Uuid;

    use super::*;
    use crate::FeishuCardMode;
    use crate::cards::MAX_CARD_MARKDOWN_BYTES;

    const TEST_SECRET: &str = "sec_outbound_do_not_leak_998877";
    const TEST_TOKEN: &str = "t-outbound-secret-token-112233";

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("pi-feishu-outbound-{label}-{}", Uuid::now_v7()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedCall {
        method: String,
        path: String,
        #[allow(dead_code)]
        query: Option<String>,
        body: Value,
    }

    struct MockSendError {
        status: StatusCode,
        retry_after: Option<String>,
        payload: Value,
    }

    #[derive(Clone, Default)]
    struct MockOutboundState {
        calls: Arc<Mutex<Vec<RecordedCall>>>,
        next_card_seq: Arc<AtomicUsize>,
        next_msg_seq: Arc<AtomicUsize>,
        cardkit_permission_denied: Arc<AtomicBool>,
        next_cardkit_create_error: Arc<Mutex<Option<(StatusCode, Value)>>>,
        fail_put_card: Arc<AtomicBool>,
        next_put_card_error: Arc<Mutex<Option<(StatusCode, Value)>>>,
        fail_next_settings_patch: Arc<AtomicBool>,
        next_patch_message_error: Arc<Mutex<Option<(StatusCode, Value)>>>,
        next_send_error: Arc<Mutex<Option<MockSendError>>>,
    }

    impl MockOutboundState {
        async fn record(&self, method: &str, path: String, query: Option<String>, body: Value) {
            self.calls.lock().await.push(RecordedCall {
                method: method.to_owned(),
                path,
                query,
                body,
            });
        }

        async fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().await.clone()
        }
    }

    async fn spawn_mock_outbound_server(state: MockOutboundState) -> String {
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "tenant_access_token": TEST_TOKEN,
                            "expire": 7200
                        })),
                    )
                }),
            )
            .route(
                "/open-apis/cardkit/v1/cards",
                post(
                    |State(state): State<MockOutboundState>, Json(body): Json<Value>| async move {
                        state
                            .record("POST", "/open-apis/cardkit/v1/cards".to_owned(), None, body)
                            .await;
                        if let Some((status, payload)) =
                            state.next_cardkit_create_error.lock().await.take()
                        {
                            return (status, Json(payload));
                        }
                        if state.cardkit_permission_denied.load(Ordering::SeqCst) {
                            return (
                                StatusCode::FORBIDDEN,
                                Json(json!({
                                    "code": 99991672,
                                    "msg": format!("Access denied: missing cardkit:card:write ({TEST_SECRET})")
                                })),
                            );
                        }
                        let id = state.next_card_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": { "card_id": format!("card_{id}") }
                            })),
                        )
                    },
                ),
            )
            .route(
                "/open-apis/cardkit/v1/cards/{card_id}/elements/{element_id}/content",
                put(
                    |State(state): State<MockOutboundState>,
                     AxumPath((card_id, element_id)): AxumPath<(String, String)>,
                     Json(body): Json<Value>| async move {
                        state
                            .record(
                                "PUT",
                                format!(
                                    "/open-apis/cardkit/v1/cards/{card_id}/elements/{element_id}/content"
                                ),
                                None,
                                body,
                            )
                            .await;
                        (StatusCode::OK, Json(json!({ "code": 0, "msg": "ok" })))
                    },
                ),
            )
            .route(
                "/open-apis/cardkit/v1/cards/{card_id}",
                put(
                    |State(state): State<MockOutboundState>,
                     AxumPath(card_id): AxumPath<String>,
                     Json(body): Json<Value>| async move {
                        state
                            .record(
                                "PUT",
                                format!("/open-apis/cardkit/v1/cards/{card_id}"),
                                None,
                                body,
                            )
                            .await;
                        if let Some((status, payload)) =
                            state.next_put_card_error.lock().await.take()
                        {
                            return (status, Json(payload));
                        }
                        if state.fail_put_card.load(Ordering::SeqCst) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "code": 500, "msg": "simulated card replace failure" })),
                            );
                        }
                        (StatusCode::OK, Json(json!({ "code": 0, "msg": "ok" })))
                    },
                ),
            )
            .route(
                "/open-apis/cardkit/v1/cards/{card_id}/settings",
                patch(
                    |State(state): State<MockOutboundState>,
                     AxumPath(card_id): AxumPath<String>,
                     Json(body): Json<Value>| async move {
                        state
                            .record(
                                "PATCH",
                                format!("/open-apis/cardkit/v1/cards/{card_id}/settings"),
                                None,
                                body,
                            )
                            .await;
                        if state.fail_next_settings_patch.swap(false, Ordering::SeqCst) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "code": 500, "msg": "simulated settings close failure" })),
                            );
                        }
                        (StatusCode::OK, Json(json!({ "code": 0, "msg": "ok" })))
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/messages",
                post(
                    |State(state): State<MockOutboundState>,
                     Query(params): Query<std::collections::HashMap<String, String>>,
                     Json(body): Json<Value>| async move {
                        let query = params
                            .get("receive_id_type")
                            .map(|v| format!("receive_id_type={v}"));
                        state
                            .record("POST", "/open-apis/im/v1/messages".to_owned(), query, body)
                            .await;
                        if let Some(err) = state.next_send_error.lock().await.take() {
                            let mut headers = HeaderMap::new();
                            if let Some(ra) = err.retry_after {
                                headers.insert(
                                    header::RETRY_AFTER,
                                    HeaderValue::from_str(&ra).unwrap(),
                                );
                            }
                            return (err.status, headers, Json(err.payload)).into_response();
                        }
                        let id = state.next_msg_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": { "message_id": format!("om_sent_{id}") }
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/messages/{message_id}/reply",
                post(
                    |State(state): State<MockOutboundState>,
                     AxumPath(message_id): AxumPath<String>,
                     Json(body): Json<Value>| async move {
                        state
                            .record(
                                "POST",
                                format!("/open-apis/im/v1/messages/{message_id}/reply"),
                                None,
                                body,
                            )
                            .await;
                        if let Some(err) = state.next_send_error.lock().await.take() {
                            let mut headers = HeaderMap::new();
                            if let Some(ra) = err.retry_after {
                                headers.insert(
                                    header::RETRY_AFTER,
                                    HeaderValue::from_str(&ra).unwrap(),
                                );
                            }
                            return (err.status, headers, Json(err.payload)).into_response();
                        }
                        let id = state.next_msg_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": { "message_id": format!("om_reply_{id}") }
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/messages/{message_id}",
                patch(
                    |State(state): State<MockOutboundState>,
                     AxumPath(message_id): AxumPath<String>,
                     Json(body): Json<Value>| async move {
                        state
                            .record(
                                "PATCH",
                                format!("/open-apis/im/v1/messages/{message_id}"),
                                None,
                                body,
                            )
                            .await;
                        if let Some((status, payload)) =
                            state.next_patch_message_error.lock().await.take()
                        {
                            return (status, Json(payload));
                        }
                        (StatusCode::OK, Json(json!({ "code": 0, "msg": "ok" })))
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/images",
                post(
                    |State(state): State<MockOutboundState>, body: Bytes| async move {
                        let raw = String::from_utf8_lossy(&body).into_owned();
                        state
                            .record(
                                "POST",
                                "/open-apis/im/v1/images".to_owned(),
                                None,
                                json!({ "raw": raw }),
                            )
                            .await;
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": { "image_key": "img_v3_uploaded_1" }
                            })),
                        )
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/files",
                post(
                    |State(state): State<MockOutboundState>, body: Bytes| async move {
                        let raw = String::from_utf8_lossy(&body).into_owned();
                        state
                            .record(
                                "POST",
                                "/open-apis/im/v1/files".to_owned(),
                                None,
                                json!({ "raw": raw }),
                            )
                            .await;
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": { "file_key": "file_v3_uploaded_1" }
                            })),
                        )
                    },
                ),
            )
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn build_outbound(
        base_url: String,
        tmp: &Path,
        card_mode: FeishuCardMode,
        throttle_ms: u64,
    ) -> FeishuOutbound {
        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_outbound_test".to_owned(),
            app_secret: Some(TEST_SECRET.to_owned()),
            card_mode,
            throttle_ms,
            attachment_dir: Some(tmp.join("attachments")),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let store = FeishuAttachmentStore::from_options(&options);
        let inbound = FeishuInboundRouter::new(options.clone(), auth.clone(), store.clone());
        FeishuOutbound::new(options, auth, store, inbound)
    }

    #[tokio::test]
    async fn cardkit_streaming_updates_monotonic_sequence_replaces_final_card_with_embedded_images_and_closes_streaming_mode()
     {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("cardkit-full");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::Auto, 0);

        let img_path = tmp.path().join("plot.png");
        fs::write(&img_path, b"\x89PNG\r\n\x1a\nfake-png").unwrap();
        let file_path = tmp.path().join("report.txt");
        fs::write(&file_path, b"diagnostic log content").unwrap();

        let thread = ThreadKey::thread("feishu", "oc_grp_1", "om_root_1");
        let target = LiveProgressTarget {
            thread: thread.clone(),
            external_message_id: Some("om_user_1".to_owned()),
            run_id: "run-cardkit-1".to_owned(),
        };
        let (_abort, signal) = AbortHandle::new();

        // 1. Create streaming card on first progress update.
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Inspecting repo".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect("create CardKit progress card");

        // 2. Two streaming updates -> PUT /elements/:id/content with strictly increasing sequences.
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::StreamingResponse,
                    headline: Some("Writing answer".to_owned()),
                    assistant_preview: Some("Part 1".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect("first streaming element update");

        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::StreamingResponse,
                    headline: Some("Writing answer".to_owned()),
                    assistant_preview: Some("Part 1 + Part 2".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect("second streaming element update");

        // 3. Deliver DirectReply with >28KB body, 1 outbound image, and 1 outbound file.
        let mut long_body = String::new();
        for i in 0..450 {
            long_body.push_str(&format!(
                "Paragraph {i}: detailed diagnosis with Chinese 中文 verification line.\n\n"
            ));
        }
        assert!(long_body.len() > MAX_CARD_MARKDOWN_BYTES);

        let delivery = OutboundDelivery::new(
            "del-final-1",
            thread.clone(),
            OutboundLevel::DirectReply,
            long_body,
        )
        .with_attachments(vec![
            OutboundAttachment {
                name: "plot.png".to_owned(),
                path: img_path.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                kind: OutboundAttachmentKind::Image,
            },
            OutboundAttachment {
                name: "report.txt".to_owned(),
                path: file_path.to_string_lossy().into_owned(),
                mime_type: Some("text/plain".to_owned()),
                kind: OutboundAttachmentKind::File,
            },
        ]);

        let receipt = outbound
            .deliver(delivery, signal.clone())
            .await
            .expect("deliver final reply replacing CardKit card");
        assert_eq!(receipt.external_message_id.as_deref(), Some("om_reply_1"));

        // Late Completed update after DirectReply consumed the active card must be a no-op.
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Completed,
                    ..RunProgressView::default()
                },
                signal,
            )
            .await
            .expect("late completed progress update");

        let calls = state.calls().await;

        // Verify POST /cardkit/v1/cards was called exactly once with streaming_mode: true.
        let create_calls: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.method == "POST" && c.path == "/open-apis/cardkit/v1/cards")
            .collect();
        assert_eq!(create_calls.len(), 1);
        let initial_card: Value =
            serde_json::from_str(create_calls[0].body["data"].as_str().unwrap()).unwrap();
        assert_eq!(initial_card["schema"], "2.0");
        assert_eq!(initial_card["config"]["streaming_mode"], true);
        assert_eq!(initial_card["config"]["update_multi"], true);

        // Verify all sequenced CardKit mutations on card_1 have strictly increasing sequence numbers.
        let cardkit_mutations: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.path.starts_with("/open-apis/cardkit/v1/cards/card_1"))
            .collect();
        assert!(
            cardkit_mutations.len() >= 4,
            "expected element updates + full replace + settings close, got {cardkit_mutations:?}"
        );
        let mut prev_seq = 0_i64;
        for call in &cardkit_mutations {
            let seq = call.body["sequence"]
                .as_i64()
                .expect("CardKit mutation must include integer sequence");
            assert!(
                seq > prev_seq,
                "CardKit sequence must be strictly monotonic: got {seq} after {prev_seq} in {call:?}"
            );
            assert!(
                call.body["uuid"].as_str().is_some_and(|u| !u.is_empty()),
                "CardKit mutation must include non-empty uuid"
            );
            prev_seq = seq;
        }

        // Verify element updates hit PUT /elements/:id/content.
        assert!(cardkit_mutations.iter().any(|c| {
            c.method == "PUT" && c.path.ends_with("/elements/assistant_body/content")
        }));

        // Verify final card replace PUT /cards/card_1 embeds uploaded image key and removes streaming.
        let replace_call = cardkit_mutations
            .iter()
            .find(|c| c.method == "PUT" && c.path == "/open-apis/cardkit/v1/cards/card_1")
            .expect("must replace card via PUT /cardkit/v1/cards/card_1");
        assert_eq!(replace_call.body["card"]["type"], "card_json");
        let replaced_card: Value =
            serde_json::from_str(replace_call.body["card"]["data"].as_str().unwrap()).unwrap();
        assert_eq!(replaced_card["schema"], "2.0");
        let replaced_str = replaced_card.to_string();
        assert!(
            replaced_str.contains("img_v3_uploaded_1"),
            "final card must embed uploaded image key: {replaced_str}"
        );

        // Verify PATCH /cardkit/v1/cards/card_1/settings explicitly closes streaming_mode: false!
        let settings_call = cardkit_mutations
            .iter()
            .find(|c| {
                c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_1/settings"
            })
            .expect("must close streaming_mode via PATCH /cards/card_1/settings");
        let settings_json: Value =
            serde_json::from_str(settings_call.body["settings"].as_str().unwrap()).unwrap();
        assert_eq!(settings_json["config"]["streaming_mode"], false);

        // Verify overflow chunk(s) and outbound file were sent with reply_in_thread: true to om_root_1.
        let reply_calls: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages/om_root_1/reply")
            .collect();
        // 1 initial card send + >=1 overflow card chunk + 1 file message
        assert!(
            reply_calls.len() >= 3,
            "expected initial card + overflow chunk(s) + file message, got {}",
            reply_calls.len()
        );
        for reply in &reply_calls {
            assert_eq!(reply.body["reply_in_thread"], true);
        }
        assert!(
            reply_calls.iter().any(|c| {
                c.body["msg_type"] == "file"
                    && c.body["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("file_v3_uploaded_1"))
            }),
            "must follow up with msg_type=file referencing uploaded file_key"
        );
    }

    #[tokio::test]
    async fn cardkit_closes_streaming_mode_on_failed_interrupted_and_awaiting_approval_stages() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("cardkit-terminals");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        let (_abort, signal) = AbortHandle::new();

        // Test Failed, Interrupted, AwaitingApproval, and Completed (Order B: Completed -> DirectReply).
        for (idx, stage) in [
            RunProgressStage::Failed,
            RunProgressStage::Interrupted,
            RunProgressStage::AwaitingApproval,
            RunProgressStage::Completed,
        ]
        .into_iter()
        .enumerate()
        {
            let target = LiveProgressTarget {
                thread: ThreadKey::new("feishu", format!("oc_p2p_{idx}")),
                external_message_id: None,
                run_id: format!("run-term-{idx}"),
            };

            // Start streaming card.
            outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::Thinking,
                        headline: Some("Working".to_owned()),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await
                .unwrap();

            // Simulate PUT /cards/:id failure on the `Failed` stage to prove PATCH /settings STILL runs!
            if stage == RunProgressStage::Failed {
                state.fail_put_card.store(true, Ordering::SeqCst);
            } else {
                state.fail_put_card.store(false, Ordering::SeqCst);
            }

            let res = outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage,
                        headline: Some(format!("Stage {stage:?}")),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await;

            if stage == RunProgressStage::Failed {
                assert!(res.is_err(), "PUT 500 error should still surface as error");
            } else {
                res.expect("terminal progress transition should succeed");
            }

            let card_id = format!("card_{}", idx + 1);
            let calls = state.calls().await;
            let settings_call = calls
                .iter()
                .find(|c| {
                    c.method == "PATCH"
                        && c.path == format!("/open-apis/cardkit/v1/cards/{card_id}/settings")
                })
                .unwrap_or_else(|| {
                    panic!(
                        "stage {stage:?} MUST close streaming_mode via PATCH /cards/{card_id}/settings; calls: {calls:?}"
                    )
                });
            let settings_json: Value =
                serde_json::from_str(settings_call.body["settings"].as_str().unwrap()).unwrap();
            assert_eq!(settings_json["config"]["streaming_mode"], false);
        }

        // Order B: DirectReply after Completed replaces card_4 in-place without creating a second message.
        state.fail_put_card.store(false, Ordering::SeqCst);
        let order_b_receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-order-b",
                    ThreadKey::new("feishu", "oc_p2p_3"),
                    OutboundLevel::DirectReply,
                    "Final answer after Completed",
                ),
                signal.clone(),
            )
            .await
            .expect("Order B DirectReply replaces completed card in-place");
        assert_eq!(
            order_b_receipt.external_message_id.as_deref(),
            Some("om_sent_4")
        );

        // Verify ApprovalRequest delivered after AwaitingApproval sends a standalone interactive card.
        let appr_delivery = OutboundDelivery::new(
            "del-appr-standalone",
            ThreadKey::new("feishu", "oc_p2p_2"),
            OutboundLevel::ApprovalRequest,
            "Please approve tool execution.",
        )
        .with_approval_id("appr-99");
        outbound
            .deliver(appr_delivery, signal)
            .await
            .expect("deliver standalone approval card");

        let calls = state.calls().await;
        let sent_cards: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
            .collect();
        assert!(
            sent_cards.iter().any(|c| {
                c.body["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("revise_instruction") && s.contains("appr-99"))
            }),
            "ApprovalRequest must be delivered as a standalone interactive card"
        );
    }

    #[tokio::test]
    async fn cardkit_permission_error_auto_falls_back_to_patch_messages_and_maps_rate_limit_vs_permanent_errors()
     {
        let state = MockOutboundState::default();
        state
            .cardkit_permission_denied
            .store(true, Ordering::SeqCst);
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("patch-fallback");
        let outbound = build_outbound(base_url.clone(), tmp.path(), FeishuCardMode::Auto, 0);
        let (_abort, signal) = AbortHandle::new();

        let thread = ThreadKey::new("feishu", "oc_p2p_patch");
        let target = LiveProgressTarget {
            thread: thread.clone(),
            external_message_id: None,
            run_id: "run-patch-1".to_owned(),
        };

        // 1. First progress hits POST /cardkit/v1/cards -> 403 / 99991672 -> auto-fallback to PATCH mode!
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Thinking...".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect(
                "Auto mode must transparently fall back to PATCH on missing cardkit:card:write",
            );

        // 2. Subsequent update uses PATCH /im/v1/messages/:id.
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::StreamingResponse,
                    assistant_preview: Some("Streaming via PATCH".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect("PATCH progress update");

        // 3. DirectReply replaces in-place via PATCH /im/v1/messages/:id.
        let receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-patch-1",
                    thread.clone(),
                    OutboundLevel::DirectReply,
                    "Final PATCH reply",
                ),
                signal.clone(),
            )
            .await
            .expect("PATCH DirectReply replacement");
        assert_eq!(receipt.external_message_id.as_deref(), Some("om_sent_1"));

        let calls = state.calls().await;
        let cardkit_attempts = calls
            .iter()
            .filter(|c| c.path == "/open-apis/cardkit/v1/cards")
            .count();
        assert_eq!(
            cardkit_attempts, 1,
            "Auto fallback must latch PATCH mode after first permission error"
        );
        let patch_calls: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.method == "PATCH" && c.path == "/open-apis/im/v1/messages/om_sent_1")
            .collect();
        assert_eq!(
            patch_calls.len(),
            2,
            "expected 1 progress PATCH + 1 final DirectReply PATCH"
        );
        assert!(
            patch_calls[1].body["content"]
                .as_str()
                .unwrap()
                .contains("Final PATCH reply")
        );

        // 3b. Verify PATCH mode throttles rapid non-terminal updates to >= 1s while terminal bypasses throttle.
        let throttled_outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::Patch, 300);
        let throttled_target = LiveProgressTarget {
            thread: ThreadKey::new("feishu", "oc_p2p_throttled"),
            external_message_id: None,
            run_id: "run-patch-throttle".to_owned(),
        };
        throttled_outbound
            .update_live_progress(
                &throttled_target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Step 1".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();
        // Immediate non-terminal update inside 1s PATCH throttle window is coalesced (0 PATCH calls).
        throttled_outbound
            .update_live_progress(
                &throttled_target,
                &RunProgressView {
                    stage: RunProgressStage::StreamingResponse,
                    assistant_preview: Some("Throttled interim".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();
        let patches_before_terminal = state
            .calls()
            .await
            .iter()
            .filter(|c| c.method == "PATCH" && c.path == "/open-apis/im/v1/messages/om_sent_2")
            .count();
        assert_eq!(
            patches_before_terminal, 0,
            "rapid non-terminal PATCH update within 1s window must be throttled"
        );
        // Terminal update MUST bypass throttle immediately.
        throttled_outbound
            .update_live_progress(
                &throttled_target,
                &RunProgressView {
                    stage: RunProgressStage::Completed,
                    headline: Some("Done".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();
        let patches_after_terminal = state
            .calls()
            .await
            .iter()
            .filter(|c| c.method == "PATCH" && c.path == "/open-apis/im/v1/messages/om_sent_2")
            .count();
        assert_eq!(
            patches_after_terminal, 1,
            "terminal PATCH update must bypass 1s throttle"
        );

        // 4. Error mapping: 429 / 99991400 / 230020 -> Retryable; 230002 / 230011 -> Permanent.
        let retryable_cases = [
            (
                StatusCode::TOO_MANY_REQUESTS,
                Some("3".to_owned()),
                json!({ "code": 99991400, "msg": format!("rate limited {TEST_SECRET} {TEST_TOKEN}") }),
                Some(3_000_u64),
            ),
            (
                StatusCode::OK,
                None,
                json!({ "code": 99991400, "msg": "frequency limit" }),
                None,
            ),
            (
                StatusCode::OK,
                None,
                json!({ "code": 230020, "msg": "bot send frequency limit" }),
                None,
            ),
        ];

        for (status, retry_after, payload, expected_ra) in retryable_cases {
            *state.next_send_error.lock().await = Some(MockSendError {
                status,
                retry_after,
                payload,
            });
            let err = outbound
                .deliver(
                    OutboundDelivery::new(
                        "del-err-retry",
                        thread.clone(),
                        OutboundLevel::Urgent,
                        "alert",
                    ),
                    signal.clone(),
                )
                .await
                .expect_err("expected retryable delivery error");
            assert!(
                matches!(
                    err,
                    ChannelDeliveryError::Retryable { retry_after_ms, .. } if retry_after_ms == expected_ra
                ),
                "expected Retryable(retry_after_ms={expected_ra:?}), got {err:?}"
            );
            let msg = err.to_string();
            assert!(!msg.contains(TEST_SECRET), "error leaked app_secret: {msg}");
            assert!(!msg.contains(TEST_TOKEN), "error leaked token: {msg}");
        }

        for code in [230002_i64, 230011_i64] {
            *state.next_send_error.lock().await = Some(MockSendError {
                status: StatusCode::BAD_REQUEST,
                retry_after: None,
                payload: json!({ "code": code, "msg": format!("permanent error {code} {TEST_SECRET}") }),
            });
            let err = outbound
                .deliver(
                    OutboundDelivery::new(
                        "del-err-perm",
                        thread.clone(),
                        OutboundLevel::Urgent,
                        "alert",
                    ),
                    signal.clone(),
                )
                .await
                .expect_err("expected permanent delivery error");
            assert!(
                matches!(err, ChannelDeliveryError::Permanent { .. }),
                "Feishu code {code} must map to Permanent, got {err:?}"
            );
            assert!(!err.to_string().contains(TEST_SECRET));
        }
    }

    #[tokio::test]
    async fn failed_settings_close_does_not_latch_closed_and_retries_on_followup() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("settings-retry");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        let (_abort, signal) = AbortHandle::new();

        // Case A: ApprovalRequest races ahead and its best-effort PATCH /settings fails ->
        // subsequent AwaitingApproval MUST retry PATCH /settings and succeed!
        let thread_a = ThreadKey::new("feishu", "oc_retry_appr");
        let target_a = LiveProgressTarget {
            thread: thread_a.clone(),
            external_message_id: None,
            run_id: "run-appr-retry".to_owned(),
        };
        outbound
            .update_live_progress(
                &target_a,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Working".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        state.fail_next_settings_patch.store(true, Ordering::SeqCst);
        outbound
            .deliver(
                OutboundDelivery::new(
                    "del-appr-race",
                    thread_a,
                    OutboundLevel::ApprovalRequest,
                    "Need approval",
                )
                .with_approval_id("appr-race-1"),
                signal.clone(),
            )
            .await
            .unwrap();

        outbound
            .update_live_progress(
                &target_a,
                &RunProgressView {
                    stage: RunProgressStage::AwaitingApproval,
                    headline: Some("Paused".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect(
                "AwaitingApproval must retry PATCH /settings after ApprovalRequest close failed",
            );

        let calls_a: Vec<RecordedCall> = state
            .calls()
            .await
            .into_iter()
            .filter(|c| {
                c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_1/settings"
            })
            .collect();
        assert_eq!(
            calls_a.len(),
            2,
            "AwaitingApproval must retry PATCH /settings when ApprovalRequest's close failed"
        );

        // Case B: Completed PUT succeeds while PATCH /settings fails ->
        // slot MUST be retained with streaming_closed=false so arriving DirectReply replaces in-place & retries PATCH /settings!
        let thread_b = ThreadKey::new("feishu", "oc_retry_done");
        let target_b = LiveProgressTarget {
            thread: thread_b.clone(),
            external_message_id: None,
            run_id: "run-done-retry".to_owned(),
        };
        outbound
            .update_live_progress(
                &target_b,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Working".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        state.fail_next_settings_patch.store(true, Ordering::SeqCst);
        let done_res = outbound
            .update_live_progress(
                &target_b,
                &RunProgressView {
                    stage: RunProgressStage::Completed,
                    headline: Some("Done".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await;
        assert!(
            done_res.is_err(),
            "failed PATCH /settings should surface error"
        );

        let receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-after-failed-close",
                    thread_b,
                    OutboundLevel::DirectReply,
                    "Final reply retrying close",
                ),
                signal,
            )
            .await
            .expect("DirectReply should replace retained card and succeed closing streaming_mode");
        assert_eq!(
            receipt.external_message_id.as_deref(),
            Some("om_sent_3"),
            "DirectReply must replace retained card_2 in-place instead of sending a duplicate"
        );

        let calls_b: Vec<RecordedCall> = state
            .calls()
            .await
            .into_iter()
            .filter(|c| {
                c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_2/settings"
            })
            .collect();
        assert_eq!(
            calls_b.len(),
            2,
            "DirectReply must retry PATCH /settings when Completed's close failed"
        );
    }

    #[tokio::test]
    async fn pre_aborted_signal_on_terminal_progress_still_closes_streaming_mode() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("pre-aborted-terminal");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        let (_live_abort, live_signal) = AbortHandle::new();

        let target = LiveProgressTarget {
            thread: ThreadKey::new("feishu", "oc_abort_term"),
            external_message_id: None,
            run_id: "run-abort-term".to_owned(),
        };
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Working".to_owned()),
                    ..RunProgressView::default()
                },
                live_signal,
            )
            .await
            .unwrap();

        let (term_abort, term_signal) = AbortHandle::new();
        term_abort.abort();

        let err = outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Interrupted,
                    headline: Some("Cancelled".to_owned()),
                    ..RunProgressView::default()
                },
                term_signal,
            )
            .await
            .expect_err("pre-aborted terminal update should still return Aborted");
        assert_eq!(err, ChannelDeliveryError::Aborted);

        let settings_calls: Vec<RecordedCall> = state
            .calls()
            .await
            .into_iter()
            .filter(|c| {
                c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_1/settings"
            })
            .collect();
        assert_eq!(
            settings_calls.len(),
            1,
            "pre-aborted terminal progress MUST still close streaming_mode: false"
        );
        let settings_json: Value =
            serde_json::from_str(settings_calls[0].body["settings"].as_str().unwrap()).unwrap();
        assert_eq!(settings_json["config"]["streaming_mode"], false);
    }

    #[tokio::test]
    async fn expired_completed_slot_is_not_overwritten_by_later_direct_reply() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("completed-ttl");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        let (_abort, signal) = AbortHandle::new();

        let thread = ThreadKey::new("feishu", "oc_silent_ttl");
        let target = LiveProgressTarget {
            thread: thread.clone(),
            external_message_id: None,
            run_id: "run-silent-1".to_owned(),
        };

        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Completed,
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        // Configure a short Completed reuse TTL and wait for it to expire without subtracting from
        // `Instant::now()` (which can underflow on freshly booted VMs/containers).
        outbound.set_completed_slot_ttl_for_test(Duration::from_millis(10));
        tokio::time::sleep(Duration::from_millis(25)).await;

        let receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-later",
                    thread,
                    OutboundLevel::DirectReply,
                    "Brand new reply much later",
                ),
                signal,
            )
            .await
            .expect("deliver fresh message after completed slot TTL expired");

        assert_eq!(
            receipt.external_message_id.as_deref(),
            Some("om_sent_2"),
            "expired completed card (om_sent_1) must NOT be overwritten; expected fresh om_sent_2"
        );
    }

    #[tokio::test]
    async fn non_permission_cardkit_errors_and_strict_cardkit_mode_do_not_latch_patch_fallback() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("cardkit-no-false-fallback");
        let outbound_auto = build_outbound(base_url.clone(), tmp.path(), FeishuCardMode::Auto, 0);
        let (_abort, signal) = AbortHandle::new();

        let non_permission_errors = [
            (
                StatusCode::BAD_REQUEST,
                json!({ "code": 300301, "msg": "invalid card schema" }),
            ),
            (
                StatusCode::UNAUTHORIZED,
                json!({ "code": 99991663, "msg": "invalid token" }),
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "code": 99991400, "msg": "rate limit" }),
            ),
        ];

        for (idx, (status, payload)) in non_permission_errors.into_iter().enumerate() {
            *state.next_cardkit_create_error.lock().await = Some((status, payload));
            let target = LiveProgressTarget {
                thread: ThreadKey::new("feishu", format!("oc_no_fb_{idx}")),
                external_message_id: None,
                run_id: format!("run-no-fb-{idx}"),
            };
            let res = outbound_auto
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::Thinking,
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await;
            if status == StatusCode::UNAUTHORIZED {
                // Single-shot bearer retry succeeds on 2nd attempt because mock only failed once;
                // still must NOT latch PATCH fallback.
                assert!(res.is_ok(), "single 401 should refresh token and succeed");
            } else {
                assert!(
                    res.is_err(),
                    "non-permission error {status} must not fall back to PATCH"
                );
            }
            assert!(
                !outbound_auto.should_use_patch_mode(),
                "error {status} must NOT latch PATCH fallback"
            );
        }

        // Strict CardKit mode must return error on HTTP 403 / 99991672 without falling back to PATCH.
        let outbound_strict = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        state
            .cardkit_permission_denied
            .store(true, Ordering::SeqCst);
        let strict_target = LiveProgressTarget {
            thread: ThreadKey::new("feishu", "oc_strict_ck"),
            external_message_id: None,
            run_id: "run-strict-ck".to_owned(),
        };
        let err = outbound_strict
            .update_live_progress(
                &strict_target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    ..RunProgressView::default()
                },
                signal,
            )
            .await
            .expect_err("CardKit mode must return error on 403 instead of falling back to PATCH");
        assert!(matches!(err, ChannelDeliveryError::Permanent { .. }));
        assert!(!outbound_strict.should_use_patch_mode());
    }

    #[tokio::test]
    async fn direct_reply_preserves_slot_when_settings_close_fails_so_retry_replaces_in_place_and_closes()
     {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("direct-reply-close-retry");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        let (_abort, signal) = AbortHandle::new();

        let thread = ThreadKey::new("feishu", "oc_direct_close_retry");
        let target = LiveProgressTarget {
            thread: thread.clone(),
            external_message_id: None,
            run_id: "run-dr-close-retry".to_owned(),
        };

        // 1. Start active CardKit streaming card (creates card_1 + sends om_sent_1).
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Working".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        // 2. First DirectReply attempt: PUT /cards/card_1 succeeds, PATCH /cards/card_1/settings fails with 500.
        state.fail_next_settings_patch.store(true, Ordering::SeqCst);
        let first_err = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-dr-retry-1",
                    thread.clone(),
                    OutboundLevel::DirectReply,
                    "Final reply content",
                ),
                signal.clone(),
            )
            .await
            .expect_err("first DirectReply must surface PATCH /settings 500 error");
        assert!(matches!(first_err, ChannelDeliveryError::Retryable { .. }));

        // 3. Outbox retries DirectReply: MUST replace card_1 in-place (NO duplicate POST /im/v1/messages)
        //    and retry PATCH /cards/card_1/settings to success with strictly increasing sequence!
        let receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-dr-retry-1",
                    thread,
                    OutboundLevel::DirectReply,
                    "Final reply content",
                ),
                signal,
            )
            .await
            .expect("retried DirectReply must replace in-place and close streaming_mode");
        assert_eq!(
            receipt.external_message_id.as_deref(),
            Some("om_sent_1"),
            "retried DirectReply must reuse om_sent_1 instead of posting a duplicate message"
        );

        let calls = state.calls().await;
        let sent_messages: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
            .collect();
        assert_eq!(
            sent_messages.len(),
            1,
            "retried DirectReply must NOT post a duplicate message via POST /im/v1/messages"
        );

        let settings_calls: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| {
                c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_1/settings"
            })
            .collect();
        assert_eq!(
            settings_calls.len(),
            2,
            "retried DirectReply must retry PATCH /cards/card_1/settings"
        );
        let seq1 = settings_calls[0].body["sequence"].as_i64().unwrap();
        let seq2 = settings_calls[1].body["sequence"].as_i64().unwrap();
        assert!(
            seq2 > seq1,
            "retried close sequence must increase: {seq1} -> {seq2}"
        );
        let settings_json: Value =
            serde_json::from_str(settings_calls[1].body["settings"].as_str().unwrap()).unwrap();
        assert_eq!(settings_json["config"]["streaming_mode"], false);
    }

    #[tokio::test]
    async fn reply_in_thread_retries_once_with_reply_in_thread_false_on_230071_and_230072() {
        for (idx, api_code) in [230_071i64, 230_072i64].into_iter().enumerate() {
            let state = MockOutboundState::default();
            let base_url = spawn_mock_outbound_server(state.clone()).await;
            let tmp = TempTestDir::new(&format!("reply-fallback-{api_code}"));
            let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
            let (_abort, signal) = AbortHandle::new();

            *state.next_send_error.lock().await = Some(MockSendError {
                status: StatusCode::BAD_REQUEST,
                retry_after: None,
                payload: json!({
                    "code": api_code,
                    "msg": "reply_in_thread is not supported in this chat"
                }),
            });

            let root_msg = format!("om_root_{idx}");
            let thread = ThreadKey::thread("feishu", "oc_plain_group", root_msg.clone());
            let receipt = outbound
                .deliver(
                    OutboundDelivery::new(
                        format!("del-fallback-{api_code}"),
                        thread,
                        OutboundLevel::DirectReply,
                        "Fallback quote reply succeeds",
                    ),
                    signal,
                )
                .await
                .expect("230071/230072 should retry once with reply_in_thread: false");
            assert_eq!(receipt.external_message_id.as_deref(), Some("om_reply_1"));

            let expected_path = format!("/open-apis/im/v1/messages/{root_msg}/reply");
            let reply_calls: Vec<RecordedCall> = state
                .calls()
                .await
                .into_iter()
                .filter(|c| c.method == "POST" && c.path == expected_path)
                .collect();
            assert_eq!(
                reply_calls.len(),
                2,
                "expected primary reply_in_thread=true followed by single fallback retry for code {api_code}"
            );
            assert_eq!(reply_calls[0].body["reply_in_thread"], true);
            assert_eq!(reply_calls[1].body["reply_in_thread"], false);
            let uuid_1 = reply_calls[0].body["uuid"].as_str().unwrap();
            let uuid_2 = reply_calls[1].body["uuid"].as_str().unwrap();
            assert_ne!(
                uuid_1, uuid_2,
                "fallback retry MUST generate a fresh uuid distinct from the failed attempt"
            );
        }
    }

    #[tokio::test]
    async fn close_all_active_streaming_cards_closes_open_cardkit_and_is_noop_when_idle() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let tmp = TempTestDir::new("close-all-streaming");
        let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
        let (_abort, signal) = AbortHandle::new();

        // 1. Idle outbound -> zero HTTP calls.
        outbound.close_all_active_streaming_cards().await;
        assert!(
            state.calls().await.is_empty(),
            "close_all_active_streaming_cards must perform zero HTTP calls when idle"
        );

        // 2. Open CardKit progress card -> closed with `streaming_mode: false`, slot stays intact!
        let thread = ThreadKey::new("feishu", "oc_reload_close");
        let target = LiveProgressTarget {
            thread: thread.clone(),
            external_message_id: None,
            run_id: "run-reload-1".to_owned(),
        };
        outbound
            .update_live_progress(
                &target,
                &RunProgressView {
                    stage: RunProgressStage::Thinking,
                    headline: Some("Still working".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        outbound.close_all_active_streaming_cards().await;

        let settings_calls: Vec<RecordedCall> = state
            .calls()
            .await
            .into_iter()
            .filter(|c| {
                c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_1/settings"
            })
            .collect();
        assert_eq!(settings_calls.len(), 1);
        let settings_json: Value =
            serde_json::from_str(settings_calls[0].body["settings"].as_str().unwrap()).unwrap();
        assert_eq!(settings_json["config"]["streaming_mode"], false);

        // Calling again when already closed performs zero additional HTTP calls.
        let count_after_close = state.calls().await.len();
        outbound.close_all_active_streaming_cards().await;
        assert_eq!(state.calls().await.len(), count_after_close);

        // 3. Subsequent `DirectReply` during shutdown drain still replaces `om_sent_1` in-place
        //    without sending a duplicate message or redundant `PATCH /settings`!
        let receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-after-reload-close",
                    thread,
                    OutboundLevel::DirectReply,
                    "Drained final reply",
                ),
                signal,
            )
            .await
            .unwrap();
        assert_eq!(receipt.external_message_id.as_deref(), Some("om_sent_1"));

        let calls = state.calls().await;
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
                .count(),
            1,
            "DirectReply after close_all_active_streaming_cards must replace in-place"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| {
                    c.method == "PATCH" && c.path == "/open-apis/cardkit/v1/cards/card_1/settings"
                })
                .count(),
            1,
            "streaming_closed already latched -> must not repeat PATCH /settings"
        );
    }

    #[tokio::test]
    async fn direct_reply_restores_slot_on_retryable_replace_errors_in_cardkit_and_patch_modes() {
        // --- Part A: CardKit Order B (Completed already closed streaming_mode: false), then PUT /cards/:id gets 503 ---
        {
            let state = MockOutboundState::default();
            let base_url = spawn_mock_outbound_server(state.clone()).await;
            let tmp = TempTestDir::new("dr-retry-cardkit-503");
            let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::CardKit, 0);
            let (_abort, signal) = AbortHandle::new();

            let thread = ThreadKey::new("feishu", "oc_dr_503_ck");
            let target = LiveProgressTarget {
                thread: thread.clone(),
                external_message_id: None,
                run_id: "run-dr-503-ck".to_owned(),
            };

            outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::Thinking,
                        headline: Some("Thinking".to_owned()),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await
                .unwrap();
            outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::Completed,
                        headline: Some("Completed".to_owned()),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await
                .unwrap();

            // Inject transient 503 on PUT /cardkit/v1/cards/card_1.
            *state.next_put_card_error.lock().await = Some((
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "code": 503, "msg": "upstream unavailable" }),
            ));
            let err = outbound
                .deliver(
                    OutboundDelivery::new(
                        "del-ck-503",
                        thread.clone(),
                        OutboundLevel::DirectReply,
                        "Final CardKit answer",
                    ),
                    signal.clone(),
                )
                .await
                .expect_err("503 PUT /cards/:id must return Retryable");
            assert!(matches!(err, ChannelDeliveryError::Retryable { .. }));

            // Late non-terminal update must be ignored while `active.completed == true`.
            let calls_before_late = state.calls().await.len();
            outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::StreamingResponse,
                        assistant_preview: Some("late stale delta".to_owned()),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await
                .unwrap();
            assert_eq!(
                state.calls().await.len(),
                calls_before_late,
                "non-terminal progress must be ignored once active.completed is set"
            );

            // Retry DirectReply -> must replace om_sent_1 in-place with ZERO duplicate POST /im/v1/messages!
            let receipt = outbound
                .deliver(
                    OutboundDelivery::new(
                        "del-ck-503",
                        thread,
                        OutboundLevel::DirectReply,
                        "Final CardKit answer",
                    ),
                    signal,
                )
                .await
                .expect("retried CardKit DirectReply succeeds");
            assert_eq!(receipt.external_message_id.as_deref(), Some("om_sent_1"));

            let calls = state.calls().await;
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
                    .count(),
                1,
                "CardKit retryable PUT error must NOT cause a duplicate POST /im/v1/messages"
            );
        }

        // --- Part B: PATCH mode, PATCH /im/v1/messages/:id gets 429 -> retry replaces om_sent_1 in-place ---
        {
            let state = MockOutboundState::default();
            let base_url = spawn_mock_outbound_server(state.clone()).await;
            let tmp = TempTestDir::new("dr-retry-patch-429");
            let outbound = build_outbound(base_url, tmp.path(), FeishuCardMode::Patch, 0);
            let (_abort, signal) = AbortHandle::new();

            let thread = ThreadKey::new("feishu", "oc_dr_429_patch");
            let target = LiveProgressTarget {
                thread: thread.clone(),
                external_message_id: None,
                run_id: "run-dr-429-patch".to_owned(),
            };

            outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::Thinking,
                        headline: Some("Thinking".to_owned()),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await
                .unwrap();

            // Inject transient 429 on PATCH /im/v1/messages/om_sent_1.
            *state.next_patch_message_error.lock().await = Some((
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "code": 99991400, "msg": "rate limited" }),
            ));
            let err = outbound
                .deliver(
                    OutboundDelivery::new(
                        "del-patch-429",
                        thread.clone(),
                        OutboundLevel::DirectReply,
                        "Final PATCH answer",
                    ),
                    signal.clone(),
                )
                .await
                .expect_err("429 PATCH /im/v1/messages/:id must return Retryable");
            assert!(matches!(err, ChannelDeliveryError::Retryable { .. }));

            // Late non-terminal progress must be skipped because `active.completed` was set on restore.
            let calls_before_late = state.calls().await.len();
            outbound
                .update_live_progress(
                    &target,
                    &RunProgressView {
                        stage: RunProgressStage::StreamingResponse,
                        assistant_preview: Some("stale patch delta".to_owned()),
                        ..RunProgressView::default()
                    },
                    signal.clone(),
                )
                .await
                .unwrap();
            assert_eq!(
                state.calls().await.len(),
                calls_before_late,
                "PATCH mode non-terminal progress must be ignored once active.completed is set"
            );

            // Retry DirectReply -> replaces om_sent_1 in-place with ZERO duplicate POST /im/v1/messages!
            let receipt = outbound
                .deliver(
                    OutboundDelivery::new(
                        "del-patch-429",
                        thread,
                        OutboundLevel::DirectReply,
                        "Final PATCH answer",
                    ),
                    signal,
                )
                .await
                .expect("retried PATCH DirectReply succeeds");
            assert_eq!(receipt.external_message_id.as_deref(), Some("om_sent_1"));

            let calls = state.calls().await;
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
                    .count(),
                1,
                "PATCH retryable error must NOT cause a duplicate POST /im/v1/messages"
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(
                        |c| c.method == "PATCH" && c.path == "/open-apis/im/v1/messages/om_sent_1"
                    )
                    .count(),
                2,
                "expected failed PATCH followed by successful retry PATCH"
            );
        }
    }

    #[tokio::test]
    async fn late_non_terminal_progress_after_direct_reply_does_not_create_duplicate_card() {
        let state = MockOutboundState::default();
        let base_url = spawn_mock_outbound_server(state.clone()).await;
        let dir = TempTestDir::new("feishu-dup-card-guard");
        let outbound = build_outbound(base_url, dir.path(), FeishuCardMode::Auto, 0);
        let (_handle, signal) = AbortHandle::new();

        let thread = ThreadKey::new("feishu", "oc_dup_guard");
        let run1 = LiveProgressTarget {
            thread: thread.clone(),
            external_message_id: None,
            run_id: "run-dup-1".to_owned(),
        };

        // 1. Run 1 opens its CardKit streaming card (`om_sent_1`).
        outbound
            .update_live_progress(
                &run1,
                &RunProgressView {
                    stage: RunProgressStage::Starting,
                    headline: Some("Starting...".to_owned()),
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        // 2. DirectReply wins the race (Order A): replaces `om_sent_1` in-place and closes streaming.
        let receipt = outbound
            .deliver(
                OutboundDelivery::new(
                    "del-dup-1",
                    thread.clone(),
                    OutboundLevel::DirectReply,
                    "北京明天多云，-1℃ ~ -8℃",
                ),
                signal.clone(),
            )
            .await
            .unwrap();
        assert_eq!(receipt.external_message_id.as_deref(), Some("om_sent_1"));

        let calls_after_direct_reply = state.calls().await.len();

        // 3. A late in-flight non-terminal StreamingResponse tick followed by Completed arrives for
        // the SAME `run-dup-1` after `deliver_direct_reply` released the slot lock.
        outbound
            .update_live_progress(
                &run1,
                &RunProgressView {
                    stage: RunProgressStage::StreamingResponse,
                    assistant_preview: Some("北京明天多云，-1℃ ~ -8℃".to_owned()),
                    elapsed_ms: 84_000,
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();
        outbound
            .update_live_progress(
                &run1,
                &RunProgressView {
                    stage: RunProgressStage::Completed,
                    headline: Some("Completed".to_owned()),
                    assistant_preview: Some("北京明天多云，-1℃ ~ -8℃".to_owned()),
                    elapsed_ms: 84_200,
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .unwrap();

        let calls = state.calls().await;
        assert_eq!(
            calls.len(),
            calls_after_direct_reply,
            "late progress updates for a run already replaced by DirectReply must make ZERO HTTP calls"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
                .count(),
            1,
            "must NOT spawn a duplicate second card in the chat"
        );

        // 4. A brand-new run on the same thread MUST still create a fresh card normally.
        let run2 = LiveProgressTarget {
            thread,
            external_message_id: None,
            run_id: "run-dup-2".to_owned(),
        };
        outbound
            .update_live_progress(
                &run2,
                &RunProgressView {
                    stage: RunProgressStage::Starting,
                    headline: Some("Starting...".to_owned()),
                    ..RunProgressView::default()
                },
                signal,
            )
            .await
            .unwrap();

        let calls = state.calls().await;
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "POST" && c.path == "/open-apis/im/v1/messages")
                .count(),
            2,
            "a fresh subsequent run must still create its own progress card"
        );
    }
}
