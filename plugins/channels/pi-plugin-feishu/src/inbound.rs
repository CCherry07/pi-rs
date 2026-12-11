use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use pi_plugin::channel::{
    ApprovalAction, ChannelPrincipal, ChannelRuntimeContext, ControlAction, InboundAttachment,
    InboundEnvelope, InboundKind, ReplyPolicy, ThreadKey,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot};

use crate::FeishuOptions;
use crate::attachments::{
    DownloadBatchResult, FeishuAttachmentStore, InboundResourceKind, InboundResourceSpec,
    MAX_ATTACHMENTS_PER_MESSAGE,
};
use crate::auth::FeishuAuthClient;
use crate::cards::build_locked_approval_card_json;
use crate::ws_client::WsDataDispatchOutcome;
use crate::ws_proto::{MESSAGE_TYPE_CARD, MESSAGE_TYPE_EVENT};

/// Fast-path download budget before returning WS ACK to stay well under Feishu's 3-second ceiling.
pub(crate) const FAST_DOWNLOAD_BUDGET: Duration = Duration::from_millis(1_200);
const BOT_IDENTITY_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_BACKGROUND_DOWNLOAD_TASKS: usize = 32;
const MAX_ACTIVE_BOT_THREADS: usize = 4_096;

const NON_OWNER_TOAST: &str = "仅 Owner 可操作该按钮";
const DEDUPLICATED_TOAST: &str = "已提交处理，请稍候";
const EMPTY_REVISE_TOAST: &str = "请填写修改意见后再提交";
const INVALID_CARD_TOAST: &str = "卡片回调数据无效，请刷新重试";
const ADMIT_FAILED_TOAST: &str = "操作提交失败，请稍后重试";

#[derive(Default)]
struct ActiveThreadSet {
    set: HashSet<ThreadKey>,
    order: VecDeque<ThreadKey>,
}

impl ActiveThreadSet {
    fn insert(&mut self, thread: ThreadKey) {
        if self.set.contains(&thread) {
            return;
        }
        while self.order.len() >= MAX_ACTIVE_BOT_THREADS {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            } else {
                break;
            }
        }
        self.set.insert(thread.clone());
        self.order.push_back(thread);
    }

    fn contains(&self, thread: &ThreadKey) -> bool {
        self.set.contains(thread)
    }
}

struct PendingImageDebounce {
    generation: u64,
    envelope: InboundEnvelope,
    record_active_thread: bool,
}

#[derive(Clone)]
struct RouterShared {
    options: FeishuOptions,
    auth: FeishuAuthClient,
    attachments: FeishuAttachmentStore,
    fast_download_budget: Duration,
    bg_download_permits: Arc<Semaphore>,
    active_bot_threads: Arc<StdMutex<ActiveThreadSet>>,
    pending_image_debounces: Arc<AsyncMutex<HashMap<(ThreadKey, String), PendingImageDebounce>>>,
    debounce_gen_seq: Arc<AtomicU64>,
}

/// Maps Feishu WebSocket `event` (`im.message.receive_v1`) and `card` (`card.action.trigger`)
/// frames into channel-neutral [`InboundEnvelope`] admissions and synchronous card responses.
#[derive(Clone)]
pub(crate) struct FeishuInboundRouter {
    shared: RouterShared,
}

impl FeishuInboundRouter {
    pub(crate) fn new(
        options: FeishuOptions,
        auth: FeishuAuthClient,
        attachments: FeishuAttachmentStore,
    ) -> Self {
        Self {
            shared: RouterShared {
                options,
                auth,
                attachments,
                fast_download_budget: FAST_DOWNLOAD_BUDGET,
                bg_download_permits: Arc::new(Semaphore::new(MAX_BACKGROUND_DOWNLOAD_TASKS)),
                active_bot_threads: Arc::new(StdMutex::new(ActiveThreadSet::default())),
                pending_image_debounces: Arc::new(AsyncMutex::new(HashMap::new())),
                debounce_gen_seq: Arc::new(AtomicU64::new(1)),
            },
        }
    }

    /// Marks `thread` as a thread in which the bot has actively participated, permitting
    /// mention-less follow-ups when `FeishuOptions::follow_up_without_mention` is enabled.
    pub(crate) fn record_active_bot_thread(&self, thread: &ThreadKey) {
        record_active_thread_in_set(&self.shared.active_bot_threads, thread);
    }

    pub(crate) fn is_active_bot_thread(&self, thread: &ThreadKey) -> bool {
        self.shared
            .active_bot_threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(thread)
    }

    /// Processes a reassembled Feishu `pbbp2` data frame (`type = "event" | "card"`) within the
    /// 3-second WebSocket ACK budget.
    pub(crate) async fn handle_ws_data_frame(
        &self,
        frame_type: &str,
        payload: &[u8],
        runtime: &ChannelRuntimeContext,
    ) -> WsDataDispatchOutcome {
        let parsed: Value = match serde_json::from_slice(payload) {
            Ok(value) => value,
            Err(_) => {
                return if frame_type == MESSAGE_TYPE_CARD {
                    WsDataDispatchOutcome::ok_with_data(toast_payload(
                        "warning",
                        INVALID_CARD_TOAST,
                    ))
                } else {
                    WsDataDispatchOutcome::ok()
                };
            }
        };

        let event_type = parsed
            .get("header")
            .and_then(|header| header.get("event_type"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        if frame_type == MESSAGE_TYPE_CARD || event_type == "card.action.trigger" {
            return self.handle_card_action_trigger(&parsed, runtime).await;
        }

        if frame_type == MESSAGE_TYPE_EVENT && event_type == "im.message.receive_v1" {
            return self.handle_im_message_receive_v1(&parsed, runtime).await;
        }

        WsDataDispatchOutcome::ok()
    }

    async fn handle_im_message_receive_v1(
        &self,
        raw: &Value,
        runtime: &ChannelRuntimeContext,
    ) -> WsDataDispatchOutcome {
        let Ok(envelope) = serde_json::from_value::<ImMessageReceiveEnvelope>(raw.clone()) else {
            return WsDataDispatchOutcome::ok();
        };

        // Ignore app/bot-originated messages to prevent self-reply loops.
        if envelope
            .event
            .sender
            .sender_type
            .as_deref()
            .is_some_and(|st| st.trim().eq_ignore_ascii_case("app"))
        {
            return WsDataDispatchOutcome::ok();
        }

        let Some(sender_open_id) = envelope
            .event
            .sender
            .sender_id
            .as_ref()
            .and_then(|ids| non_empty_trimmed(ids.open_id.as_deref()))
            .map(str::to_owned)
        else {
            return WsDataDispatchOutcome::ok();
        };

        let message = envelope.event.message;
        let Some(message_id) = non_empty_trimmed(Some(&message.message_id)).map(str::to_owned)
        else {
            return WsDataDispatchOutcome::ok();
        };
        let Some(chat_id) = non_empty_trimmed(Some(&message.chat_id)).map(str::to_owned) else {
            return WsDataDispatchOutcome::ok();
        };
        let root_id = non_empty_trimmed(message.root_id.as_deref()).map(str::to_owned);
        let channel_id = self.shared.options.channel_id.clone();

        let (thread, bot_open_id, record_active_thread) =
            match message.chat_type.trim().to_ascii_lowercase().as_str() {
                "p2p" => {
                    let thread = match &root_id {
                        Some(rid) => ThreadKey::thread(channel_id, chat_id, rid.clone()),
                        None => ThreadKey::new(channel_id, chat_id),
                    };
                    let bot_id = self.shared.auth.cached_bot_open_id().await;
                    (thread, bot_id, false)
                }
                "group" => {
                    let thread_root = root_id.clone().unwrap_or_else(|| message_id.clone());
                    let thread = ThreadKey::thread(channel_id, chat_id, thread_root);
                    let bot_id = if message.mentions.is_empty() {
                        self.shared.auth.cached_bot_open_id().await
                    } else {
                        self.resolve_bot_open_id_bounded().await
                    };
                    let mentioned_bot = bot_id
                        .as_deref()
                        .is_some_and(|id| mentions_include_open_id(&message.mentions, id));
                    if mentioned_bot {
                        (thread, bot_id, true)
                    } else if self.shared.options.follow_up_without_mention
                        && root_id.is_some()
                        && self.is_active_bot_thread(&thread)
                    {
                        (thread, bot_id, false)
                    } else {
                        return WsDataDispatchOutcome::ok();
                    }
                }
                _ => return WsDataDispatchOutcome::ok(),
            };

        let parsed_content = parse_message_content(
            &message.message_type,
            message.content.as_deref().unwrap_or_default(),
            &message.mentions,
            bot_open_id.as_deref(),
        );

        let dedupe_key = envelope
            .header
            .as_ref()
            .and_then(|h| non_empty_trimmed(h.event_id.as_deref()))
            .map(str::to_owned)
            .unwrap_or_else(|| message_id.clone());

        let received_at_ms = parse_timestamp_ms(message.create_time.as_deref()).or_else(|| {
            envelope
                .header
                .as_ref()
                .and_then(|h| parse_timestamp_ms(h.create_time.as_deref()))
        });

        // Always construct untrusted principal; PairingService in pi-daemon is the sole authority.
        let sender = ChannelPrincipal::new(sender_open_id.clone());

        if parsed_content.resources.is_empty() {
            let Some(kind) =
                build_inbound_kind(parsed_content.text, Vec::new(), parsed_content.notes)
            else {
                return WsDataDispatchOutcome::ok();
            };
            let env = assemble_envelope(
                thread,
                sender,
                kind,
                Some(dedupe_key),
                Some(message_id),
                received_at_ms,
            );
            finalize_admission(&self.shared, runtime, env, false, record_active_thread).await;
            return WsDataDispatchOutcome::ok();
        }

        // Message has attachments: use 1.2s fast-path budget and bounded async background fallback
        // so we NEVER violate Feishu's 3-second WS ACK hard ceiling.
        let Ok(permit) = Arc::clone(&self.shared.bg_download_permits).try_acquire_owned() else {
            let mut notes = parsed_content.notes;
            notes.push(
                "[Attachments skipped: Feishu inbound download concurrency limit reached]"
                    .to_owned(),
            );
            if let Some(kind) = build_inbound_kind(parsed_content.text, Vec::new(), notes) {
                let env = assemble_envelope(
                    thread,
                    sender,
                    kind,
                    Some(dedupe_key),
                    Some(message_id),
                    received_at_ms,
                );
                finalize_admission(&self.shared, runtime, env, false, record_active_thread).await;
            }
            return WsDataDispatchOutcome::ok();
        };

        let is_image_only_msg = message.message_type.trim().eq_ignore_ascii_case("image")
            && parsed_content.text.is_empty()
            && parsed_content.notes.is_empty();

        let (tx, mut rx) = oneshot::channel::<DownloadBatchResult>();
        let bg_shared = self.shared.clone();
        let bg_runtime = runtime.clone();
        let bg_thread = thread.clone();
        let bg_sender = sender.clone();
        let bg_text = parsed_content.text.clone();
        let bg_notes = parsed_content.notes.clone();
        let bg_dedupe = dedupe_key.clone();
        let bg_msg_id = message_id.clone();
        let bg_resources = parsed_content.resources;

        tokio::spawn(async move {
            let _permit = permit;
            let batch = bg_shared
                .attachments
                .download_message_resources(&bg_shared.auth, &bg_msg_id, &bg_resources)
                .await;

            // Race-free handoff: if the foreground caller already timed out and called `rx.close()`,
            // `tx.send(batch)` deterministically returns `Err(batch)` and we admit asynchronously here.
            if let Err(batch) = tx.send(batch) {
                let mut all_notes = bg_notes;
                all_notes.extend(batch.notes);
                let is_image_only =
                    is_image_only_msg && all_notes.is_empty() && !batch.attachments.is_empty();
                if let Some(kind) = build_inbound_kind(bg_text, batch.attachments, all_notes) {
                    let env = assemble_envelope(
                        bg_thread,
                        bg_sender,
                        kind,
                        Some(bg_dedupe),
                        Some(bg_msg_id),
                        received_at_ms,
                    );
                    finalize_admission(
                        &bg_shared,
                        &bg_runtime,
                        env,
                        is_image_only,
                        record_active_thread,
                    )
                    .await;
                }
            }
        });

        let fast_batch = match tokio::time::timeout(self.shared.fast_download_budget, &mut rx).await
        {
            Ok(Ok(batch)) => Some(batch),
            Ok(Err(_closed)) => None,
            Err(_elapsed) => {
                // Linearize handoff: close receiver first, then drain if sender won the race.
                rx.close();
                rx.try_recv().ok()
            }
        };

        if let Some(batch) = fast_batch {
            let mut all_notes = parsed_content.notes;
            all_notes.extend(batch.notes);
            let is_image_only =
                is_image_only_msg && all_notes.is_empty() && !batch.attachments.is_empty();
            if let Some(kind) =
                build_inbound_kind(parsed_content.text, batch.attachments, all_notes)
            {
                let env = assemble_envelope(
                    thread,
                    sender,
                    kind,
                    Some(dedupe_key),
                    Some(message_id),
                    received_at_ms,
                );
                finalize_admission(
                    &self.shared,
                    runtime,
                    env,
                    is_image_only,
                    record_active_thread,
                )
                .await;
            }
        }

        WsDataDispatchOutcome::ok()
    }

    async fn handle_card_action_trigger(
        &self,
        raw: &Value,
        runtime: &ChannelRuntimeContext,
    ) -> WsDataDispatchOutcome {
        let Some(event) = raw.get("event").and_then(Value::as_object) else {
            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                "warning",
                INVALID_CARD_TOAST,
            ));
        };

        let Some(operator_open_id) = event
            .get("operator")
            .and_then(|op| op.get("open_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                "warning",
                INVALID_CARD_TOAST,
            ));
        };

        let Some(action) = event.get("action").and_then(Value::as_object) else {
            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                "warning",
                INVALID_CARD_TOAST,
            ));
        };

        let Some(action_value) = extract_action_value_object(action.get("value")) else {
            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                "warning",
                INVALID_CARD_TOAST,
            ));
        };

        let form_value = action.get("form_value").and_then(Value::as_object);
        let context = event.get("context").and_then(Value::as_object);
        let open_chat_id = context
            .and_then(|ctx| ctx.get("open_chat_id"))
            .and_then(Value::as_str)
            .and_then(|s| non_empty_trimmed(Some(s)));
        let open_message_id = context
            .and_then(|ctx| ctx.get("open_message_id"))
            .and_then(Value::as_str)
            .and_then(|s| non_empty_trimmed(Some(s)))
            .map(str::to_owned);

        let dedupe_key = raw
            .get("header")
            .and_then(|h| h.get("event_id"))
            .and_then(Value::as_str)
            .and_then(|s| non_empty_trimmed(Some(s)))
            .or_else(|| {
                event
                    .get("token")
                    .and_then(Value::as_str)
                    .and_then(|s| non_empty_trimmed(Some(s)))
            })
            .map(str::to_owned);

        let received_at_ms = raw
            .get("header")
            .and_then(|h| h.get("create_time"))
            .and_then(Value::as_str)
            .and_then(|s| parse_timestamp_ms(Some(s)));

        let Some(kind) = action_value
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                "warning",
                INVALID_CARD_TOAST,
            ));
        };

        let Some(thread) =
            resolve_card_thread_key(&action_value, open_chat_id, &self.shared.options.channel_id)
        else {
            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                "warning",
                INVALID_CARD_TOAST,
            ));
        };

        // Untrusted principal: PairingService in pi-daemon verifies Owner status authoritatively.
        let sender = ChannelPrincipal::new(operator_open_id.clone());

        match kind {
            "approval" => {
                let Some(approval_id) = action_value
                    .get("approval_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return WsDataDispatchOutcome::ok_with_data(toast_payload(
                        "warning",
                        INVALID_CARD_TOAST,
                    ));
                };

                let Some(decision_str) = action_value
                    .get("decision")
                    .and_then(Value::as_str)
                    .map(str::trim)
                else {
                    return WsDataDispatchOutcome::ok_with_data(toast_payload(
                        "warning",
                        INVALID_CARD_TOAST,
                    ));
                };

                let decision = match decision_str.to_ascii_lowercase().as_str() {
                    "approve" => ApprovalAction::Approve,
                    "approve_session" | "approve_for_session" => ApprovalAction::ApproveForSession,
                    "reject" => {
                        let reason = action_value
                            .get("reason")
                            .and_then(Value::as_str)
                            .and_then(|s| non_empty_trimmed(Some(s)))
                            .or_else(|| {
                                form_value
                                    .and_then(|fv| fv.get("reject_reason"))
                                    .and_then(Value::as_str)
                                    .and_then(|s| non_empty_trimmed(Some(s)))
                            })
                            .map(str::to_owned);
                        ApprovalAction::Reject { reason }
                    }
                    "revise" => {
                        let Some(instruction) = form_value
                            .and_then(|fv| fv.get("revise_instruction"))
                            .and_then(Value::as_str)
                            .and_then(|s| non_empty_trimmed(Some(s)))
                            .map(str::to_owned)
                        else {
                            return WsDataDispatchOutcome::ok_with_data(toast_payload(
                                "warning",
                                EMPTY_REVISE_TOAST,
                            ));
                        };
                        ApprovalAction::Revise { instruction }
                    }
                    _ => {
                        return WsDataDispatchOutcome::ok_with_data(toast_payload(
                            "warning",
                            INVALID_CARD_TOAST,
                        ));
                    }
                };

                let summary = action_value
                    .get("summary")
                    .or_else(|| action_value.get("title"))
                    .and_then(Value::as_str)
                    .and_then(|s| non_empty_trimmed(Some(s)));

                let envelope = assemble_envelope(
                    thread,
                    sender,
                    InboundKind::ApprovalDecision {
                        approval_id: approval_id.clone(),
                        decision: decision.clone(),
                        actor_id: operator_open_id.clone(),
                    },
                    dedupe_key,
                    open_message_id,
                    received_at_ms,
                );

                match runtime.admit(envelope).await {
                    Err(_) => WsDataDispatchOutcome::ok_with_data(toast_payload(
                        "warning",
                        ADMIT_FAILED_TOAST,
                    )),
                    Ok(receipt) if receipt.ignored => {
                        // Review Focus #2: non-owner click MUST return warning toast with NO `card` field.
                        WsDataDispatchOutcome::ok_with_data(toast_payload(
                            "warning",
                            NON_OWNER_TOAST,
                        ))
                    }
                    Ok(receipt) if receipt.deduplicated => WsDataDispatchOutcome::ok_with_data(
                        toast_payload("info", DEDUPLICATED_TOAST),
                    ),
                    Ok(_) => {
                        let toast_msg = match &decision {
                            ApprovalAction::Approve => "已批准执行",
                            ApprovalAction::ApproveForSession => {
                                "已批准（本会话内同类工具免重复审批）"
                            }
                            ApprovalAction::Reject { .. } => "已拒绝执行",
                            ApprovalAction::Revise { .. } => "已提交修改意见",
                        };
                        let locked_card = build_locked_approval_card_json(
                            &approval_id,
                            &decision,
                            &operator_open_id,
                            summary,
                        );
                        WsDataDispatchOutcome::ok_with_data(json!({
                            "toast": {
                                "type": "success",
                                "content": toast_msg,
                            },
                            "card": {
                                "type": "raw",
                                "data": locked_card,
                            }
                        }))
                    }
                }
            }
            "interrupt" => {
                let envelope = assemble_envelope(
                    thread,
                    sender,
                    InboundKind::Control {
                        action: ControlAction::Interrupt,
                    },
                    dedupe_key,
                    open_message_id,
                    received_at_ms,
                );

                match runtime.admit(envelope).await {
                    Err(_) => WsDataDispatchOutcome::ok_with_data(toast_payload(
                        "warning",
                        ADMIT_FAILED_TOAST,
                    )),
                    Ok(receipt) if receipt.ignored => WsDataDispatchOutcome::ok_with_data(
                        toast_payload("warning", NON_OWNER_TOAST),
                    ),
                    Ok(receipt) if receipt.deduplicated => WsDataDispatchOutcome::ok_with_data(
                        toast_payload("info", DEDUPLICATED_TOAST),
                    ),
                    Ok(_) => WsDataDispatchOutcome::ok_with_data(toast_payload(
                        "success",
                        "已发送中断指令",
                    )),
                }
            }
            _ => WsDataDispatchOutcome::ok_with_data(toast_payload("warning", INVALID_CARD_TOAST)),
        }
    }

    async fn resolve_bot_open_id_bounded(&self) -> Option<String> {
        if let Some(cached) = self.shared.auth.cached_bot_open_id().await {
            return Some(cached);
        }
        tokio::time::timeout(BOT_IDENTITY_PROBE_TIMEOUT, self.shared.auth.bot_open_id())
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    }
}

async fn finalize_admission(
    shared: &RouterShared,
    runtime: &ChannelRuntimeContext,
    mut envelope: InboundEnvelope,
    is_image_only: bool,
    record_active_thread: bool,
) {
    let debounce_ms = shared.options.image_only_debounce_ms;

    if debounce_ms > 0 && matches!(envelope.kind, InboundKind::Prompt { .. }) {
        let key = (
            envelope.thread.clone(),
            envelope.sender.external_user_id.clone(),
        );

        if is_image_only {
            let generation = shared.debounce_gen_seq.fetch_add(1, Ordering::SeqCst);
            {
                let mut guard = shared.pending_image_debounces.lock().await;
                if let Some(existing) = guard.get_mut(&key) {
                    existing.generation = generation;
                    existing.record_active_thread |= record_active_thread;
                    if let (
                        InboundKind::Prompt {
                            attachments: existing_atts,
                            ..
                        },
                        InboundKind::Prompt {
                            attachments: new_atts,
                            ..
                        },
                    ) = (&mut existing.envelope.kind, &envelope.kind)
                    {
                        for att in new_atts {
                            if existing_atts.len() < MAX_ATTACHMENTS_PER_MESSAGE {
                                existing_atts.push(att.clone());
                            }
                        }
                    }
                    if envelope.external_message_id.is_some() {
                        existing.envelope.external_message_id = envelope.external_message_id;
                    }
                    if envelope.dedupe_key.is_some() {
                        existing.envelope.dedupe_key = envelope.dedupe_key;
                    }
                } else {
                    guard.insert(
                        key.clone(),
                        PendingImageDebounce {
                            generation,
                            envelope,
                            record_active_thread,
                        },
                    );
                }
            }

            let pending_map = Arc::clone(&shared.pending_image_debounces);
            let active_threads = Arc::clone(&shared.active_bot_threads);
            let runtime = runtime.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(debounce_ms)).await;
                let flushed = {
                    let mut guard = pending_map.lock().await;
                    if guard
                        .get(&key)
                        .is_some_and(|entry| entry.generation == generation)
                    {
                        guard.remove(&key)
                    } else {
                        None
                    }
                };
                if let Some(entry) = flushed {
                    admit_and_record_active(
                        &runtime,
                        &active_threads,
                        entry.envelope,
                        entry.record_active_thread,
                    )
                    .await;
                }
            });
            return;
        }

        // Do not merge buffered images into a 6-digit pairing code prompt.
        let is_pairing_code_prompt = matches!(
            &envelope.kind,
            InboundKind::Prompt { text, attachments, .. }
                if attachments.is_empty() && is_six_digit_code(text.trim())
        );

        // Non-image-only prompt: merge any buffered image-only attachments from the same user/thread.
        let buffered = if is_pairing_code_prompt {
            None
        } else {
            let mut guard = shared.pending_image_debounces.lock().await;
            guard.remove(&key)
        };
        if let Some(prev) = buffered {
            let merged_record = record_active_thread || prev.record_active_thread;
            if let (
                InboundKind::Prompt {
                    attachments: prev_atts,
                    ..
                },
                InboundKind::Prompt {
                    attachments: cur_atts,
                    ..
                },
            ) = (prev.envelope.kind, &mut envelope.kind)
            {
                let mut combined = prev_atts;
                for att in cur_atts.drain(..) {
                    if combined.len() < MAX_ATTACHMENTS_PER_MESSAGE {
                        combined.push(att);
                    }
                }
                *cur_atts = combined;
            }
            admit_and_record_active(runtime, &shared.active_bot_threads, envelope, merged_record)
                .await;
            return;
        }
    }

    admit_and_record_active(
        runtime,
        &shared.active_bot_threads,
        envelope,
        record_active_thread,
    )
    .await;
}

async fn admit_and_record_active(
    runtime: &ChannelRuntimeContext,
    active_threads: &Arc<StdMutex<ActiveThreadSet>>,
    envelope: InboundEnvelope,
    record_active_thread: bool,
) {
    let thread_for_record = record_active_thread.then(|| envelope.thread.clone());
    if let Ok(receipt) = runtime.admit(envelope).await
        && !receipt.ignored
        && let Some(thread) = thread_for_record
    {
        record_active_thread_in_set(active_threads, &thread);
    }
}

fn record_active_thread_in_set(
    active_threads: &Arc<StdMutex<ActiveThreadSet>>,
    thread: &ThreadKey,
) {
    active_threads
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(thread.clone());
}

fn assemble_envelope(
    thread: ThreadKey,
    sender: ChannelPrincipal,
    kind: InboundKind,
    dedupe_key: Option<String>,
    external_message_id: Option<String>,
    received_at_ms: Option<i64>,
) -> InboundEnvelope {
    let mut env = InboundEnvelope::new(thread, sender, kind);
    if let Some(key) = dedupe_key {
        env = env.with_dedupe_key(key);
    }
    if let Some(msg_id) = external_message_id {
        env = env.with_external_message_id(msg_id);
    }
    if let Some(ts) = received_at_ms {
        env = env.with_received_at_ms(ts);
    }
    env
}

fn build_inbound_kind(
    text: String,
    attachments: Vec<InboundAttachment>,
    notes: Vec<String>,
) -> Option<InboundKind> {
    let trimmed = text.trim();

    if attachments.is_empty() && notes.is_empty() {
        if let Some(action) = parse_control_shortcut(trimmed) {
            return Some(InboundKind::Control { action });
        }
        if trimmed.is_empty() {
            return None;
        }
        return Some(InboundKind::Prompt {
            text: trimmed.to_owned(),
            attachments,
            workspace_hint: None,
            reply_policy: ReplyPolicy::Conversational,
        });
    }

    let mut final_text = trimmed.to_owned();
    if !notes.is_empty() {
        if !final_text.is_empty() {
            final_text.push_str("\n\n");
        }
        final_text.push_str(&notes.join("\n"));
    }

    Some(InboundKind::Prompt {
        text: final_text,
        attachments,
        workspace_hint: None,
        reply_policy: ReplyPolicy::Conversational,
    })
}

fn parse_control_shortcut(trimmed: &str) -> Option<ControlAction> {
    if trimmed == "/stop" {
        return Some(ControlAction::Interrupt);
    }
    let mut parts = trimmed.split_whitespace();
    if parts.next() == Some("/adopt")
        && let Some(session_id) = parts.next()
        && parts.next().is_none()
        && !session_id.is_empty()
    {
        return Some(ControlAction::AdoptSession {
            session_id: session_id.to_owned(),
        });
    }
    None
}

pub(crate) struct ParsedMessageContent {
    pub(crate) text: String,
    pub(crate) resources: Vec<InboundResourceSpec>,
    pub(crate) notes: Vec<String>,
}

pub(crate) fn parse_message_content(
    message_type: &str,
    raw_content: &str,
    mentions: &[FeishuMention],
    bot_open_id: Option<&str>,
) -> ParsedMessageContent {
    let msg_type = message_type.trim().to_ascii_lowercase();
    let parsed_json: Option<Value> = serde_json::from_str(raw_content).ok();

    match msg_type.as_str() {
        "text" => {
            let raw_text = parsed_json
                .as_ref()
                .and_then(|v| v.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cleaned = strip_mention_placeholders(raw_text, mentions, bot_open_id);
            ParsedMessageContent {
                text: cleaned,
                resources: Vec::new(),
                notes: Vec::new(),
            }
        }
        "post" => {
            if let Some(ref value) = parsed_json {
                parse_post_content(value, mentions, bot_open_id)
            } else {
                ParsedMessageContent {
                    text: String::new(),
                    resources: Vec::new(),
                    notes: vec!["[Feishu post message could not be parsed]".to_owned()],
                }
            }
        }
        "image" => {
            let image_key = parsed_json
                .as_ref()
                .and_then(|v| v.get("image_key"))
                .and_then(Value::as_str)
                .and_then(|s| non_empty_trimmed(Some(s)))
                .map(str::to_owned);
            if let Some(key) = image_key {
                ParsedMessageContent {
                    text: String::new(),
                    resources: vec![InboundResourceSpec {
                        kind: InboundResourceKind::Image,
                        file_key: key,
                        file_name: None,
                    }],
                    notes: Vec::new(),
                }
            } else {
                ParsedMessageContent {
                    text: String::new(),
                    resources: Vec::new(),
                    notes: vec!["[Feishu image message missing image_key]".to_owned()],
                }
            }
        }
        "file" => {
            let file_key = parsed_json
                .as_ref()
                .and_then(|v| v.get("file_key"))
                .and_then(Value::as_str)
                .and_then(|s| non_empty_trimmed(Some(s)))
                .map(str::to_owned);
            let file_name = parsed_json
                .as_ref()
                .and_then(|v| v.get("file_name"))
                .and_then(Value::as_str)
                .and_then(|s| non_empty_trimmed(Some(s)))
                .map(str::to_owned);
            if let Some(key) = file_key {
                ParsedMessageContent {
                    text: String::new(),
                    resources: vec![InboundResourceSpec {
                        kind: InboundResourceKind::File,
                        file_key: key,
                        file_name,
                    }],
                    notes: Vec::new(),
                }
            } else {
                ParsedMessageContent {
                    text: String::new(),
                    resources: Vec::new(),
                    notes: vec!["[Feishu file message missing file_key]".to_owned()],
                }
            }
        }
        "merge_forward" => ParsedMessageContent {
            text: String::new(),
            resources: Vec::new(),
            notes: vec![
                "[Feishu merge_forward message skipped: merged forward download is not supported]"
                    .to_owned(),
            ],
        },
        "emoticon" | "sticker" => ParsedMessageContent {
            text: String::new(),
            resources: Vec::new(),
            notes: vec![
                "[Feishu emoticon message skipped: sticker/emoticon download is not supported]"
                    .to_owned(),
            ],
        },
        other => ParsedMessageContent {
            text: String::new(),
            resources: Vec::new(),
            notes: vec![format!(
                "[Feishu `{other}` message skipped: unsupported message type]"
            )],
        },
    }
}

fn parse_post_content(
    value: &Value,
    mentions: &[FeishuMention],
    bot_open_id: Option<&str>,
) -> ParsedMessageContent {
    let post_body = select_post_body(value);
    let mut paragraphs = Vec::new();
    let mut resources = Vec::new();

    if let Some(title) = post_body
        .get("title")
        .and_then(Value::as_str)
        .and_then(|s| non_empty_trimmed(Some(s)))
    {
        let cleaned_title = strip_mention_placeholders(title, mentions, bot_open_id);
        if !cleaned_title.is_empty() {
            paragraphs.push(cleaned_title);
        }
    }

    if let Some(content_rows) = post_body.get("content").and_then(Value::as_array) {
        for row in content_rows {
            let mut row_text = String::new();
            extract_post_node(row, mentions, bot_open_id, &mut row_text, &mut resources);
            let trimmed_row = row_text.trim();
            if !trimmed_row.is_empty() {
                paragraphs.push(trimmed_row.to_owned());
            }
        }
    }

    ParsedMessageContent {
        text: paragraphs.join("\n"),
        resources,
        notes: Vec::new(),
    }
}

fn select_post_body(value: &Value) -> &Value {
    if value.get("content").and_then(Value::as_array).is_some() {
        return value;
    }
    if let Some(obj) = value.as_object() {
        for locale in ["zh_cn", "en_us", "ja_jp"] {
            if let Some(localized) = obj.get(locale)
                && localized.get("content").and_then(Value::as_array).is_some()
            {
                return localized;
            }
        }
        for candidate in obj.values() {
            if candidate.get("content").and_then(Value::as_array).is_some() {
                return candidate;
            }
        }
    }
    value
}

fn extract_post_node(
    node: &Value,
    mentions: &[FeishuMention],
    bot_open_id: Option<&str>,
    out_text: &mut String,
    out_resources: &mut Vec<InboundResourceSpec>,
) {
    match node {
        Value::Array(items) => {
            for item in items {
                extract_post_node(item, mentions, bot_open_id, out_text, out_resources);
            }
        }
        Value::Object(map) => {
            let tag = map
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            match tag.as_str() {
                "text" | "md" => {
                    if let Some(raw) = map.get("text").and_then(Value::as_str) {
                        let cleaned = strip_mention_placeholders_inline(raw, mentions, bot_open_id);
                        out_text.push_str(&cleaned);
                    }
                }
                "a" => {
                    let link_text = map
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default();
                    let href = map
                        .get("href")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default();
                    if !link_text.is_empty() && !href.is_empty() && link_text != href {
                        out_text.push_str(&format!("{link_text} ({href})"));
                    } else if !link_text.is_empty() {
                        out_text.push_str(link_text);
                    } else if !href.is_empty() {
                        out_text.push_str(href);
                    }
                }
                "at" => {
                    let at_id = map
                        .get("user_id")
                        .or_else(|| map.get("open_id"))
                        .and_then(Value::as_str)
                        .and_then(|s| non_empty_trimmed(Some(s)));
                    let matched_mention = at_id.and_then(|id| {
                        mentions
                            .iter()
                            .find(|mention| non_empty_trimmed(mention.key.as_deref()) == Some(id))
                    });
                    let resolved_open_id = matched_mention
                        .and_then(|mention| mention.id.as_ref())
                        .and_then(|ids| non_empty_trimmed(ids.open_id.as_deref()))
                        .or(at_id);
                    let is_bot = bot_open_id.is_some() && resolved_open_id == bot_open_id;
                    if !is_bot
                        && let Some(name) = map
                            .get("user_name")
                            .and_then(Value::as_str)
                            .and_then(|s| non_empty_trimmed(Some(s)))
                            .or_else(|| {
                                matched_mention
                                    .and_then(|mention| non_empty_trimmed(mention.name.as_deref()))
                            })
                    {
                        out_text.push('@');
                        out_text.push_str(name);
                    }
                }
                "img" => {
                    if let Some(key) = map
                        .get("image_key")
                        .and_then(Value::as_str)
                        .and_then(|s| non_empty_trimmed(Some(s)))
                    {
                        out_resources.push(InboundResourceSpec {
                            kind: InboundResourceKind::Image,
                            file_key: key.to_owned(),
                            file_name: None,
                        });
                    }
                }
                "media" => {
                    if let Some(key) = map
                        .get("file_key")
                        .and_then(Value::as_str)
                        .and_then(|s| non_empty_trimmed(Some(s)))
                    {
                        out_resources.push(InboundResourceSpec {
                            kind: InboundResourceKind::File,
                            file_key: key.to_owned(),
                            file_name: None,
                        });
                    }
                }
                "code_block" => {
                    if let Some(code) = map.get("text").and_then(Value::as_str) {
                        let lang = map
                            .get("language")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default();
                        if !out_text.is_empty() && !out_text.ends_with('\n') {
                            out_text.push('\n');
                        }
                        out_text.push_str(&format!("```{lang}\n{code}\n```"));
                    }
                }
                "hr" => {
                    if !out_text.is_empty() && !out_text.ends_with('\n') {
                        out_text.push('\n');
                    }
                    out_text.push_str("---");
                }
                _ => {
                    if let Some(nested) = map.get("content").or_else(|| map.get("elements")) {
                        extract_post_node(nested, mentions, bot_open_id, out_text, out_resources);
                    }
                }
            }
        }
        _ => {}
    }
}

fn strip_mention_placeholders(
    raw: &str,
    mentions: &[FeishuMention],
    bot_open_id: Option<&str>,
) -> String {
    strip_mention_placeholders_inline(raw, mentions, bot_open_id)
        .trim()
        .to_owned()
}

fn strip_mention_placeholders_inline(
    raw: &str,
    mentions: &[FeishuMention],
    bot_open_id: Option<&str>,
) -> String {
    // Sort by key length descending so `@_user_10` is replaced before `@_user_1`.
    let mut ordered: Vec<&FeishuMention> = mentions.iter().collect();
    ordered.sort_by(|a, b| {
        let len_a = a.key.as_deref().map(str::trim).map_or(0, str::len);
        let len_b = b.key.as_deref().map(str::trim).map_or(0, str::len);
        len_b.cmp(&len_a)
    });

    let mut text = raw.to_owned();
    for mention in ordered {
        let Some(key) = non_empty_trimmed(mention.key.as_deref()) else {
            continue;
        };
        let mention_open_id = mention
            .id
            .as_ref()
            .and_then(|ids| non_empty_trimmed(ids.open_id.as_deref()));
        let is_bot = bot_open_id.is_some() && mention_open_id == bot_open_id;
        if is_bot {
            text = text.replace(key, "");
        } else if let Some(name) = non_empty_trimmed(mention.name.as_deref()) {
            text = text.replace(key, &format!("@{name}"));
        } else {
            text = text.replace(key, "");
        }
    }
    text
}

fn mentions_include_open_id(mentions: &[FeishuMention], bot_open_id: &str) -> bool {
    mentions.iter().any(|mention| {
        mention
            .id
            .as_ref()
            .and_then(|ids| non_empty_trimmed(ids.open_id.as_deref()))
            .is_some_and(|open_id| open_id == bot_open_id)
    })
}

fn extract_action_value_object(raw: Option<&Value>) -> Option<Map<String, Value>> {
    match raw? {
        Value::Object(map) => Some(map.clone()),
        Value::String(encoded) => {
            let parsed: Value = serde_json::from_str(encoded.trim()).ok()?;
            match parsed {
                Value::Object(map) => Some(map),
                _ => None,
            }
        }
        _ => None,
    }
}

fn resolve_card_thread_key(
    action_value: &Map<String, Value>,
    open_chat_id: Option<&str>,
    default_channel_id: &str,
) -> Option<ThreadKey> {
    let canonical_channel_id = default_channel_id.trim();
    if let Some(provided_channel_id) = action_value
        .get("channel_id")
        .and_then(Value::as_str)
        .and_then(|s| non_empty_trimmed(Some(s)))
        && provided_channel_id != canonical_channel_id
    {
        return None;
    }
    let conversation_id = action_value
        .get("conversation_id")
        .and_then(Value::as_str)
        .and_then(|s| non_empty_trimmed(Some(s)))
        .or(open_chat_id)?;
    let thread_id = action_value
        .get("thread_id")
        .and_then(Value::as_str)
        .and_then(|s| non_empty_trimmed(Some(s)));

    Some(match thread_id {
        Some(tid) => ThreadKey::thread(canonical_channel_id, conversation_id, tid),
        None => ThreadKey::new(canonical_channel_id, conversation_id),
    })
}

fn toast_payload(toast_type: &str, content: &str) -> Value {
    json!({
        "toast": {
            "type": toast_type,
            "content": content,
        }
    })
}

pub(crate) fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

pub(crate) fn parse_timestamp_ms(raw: Option<&str>) -> Option<i64> {
    non_empty_trimmed(raw)?.parse::<i64>().ok()
}

fn is_six_digit_code(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Debug, Deserialize)]
struct ImMessageReceiveEnvelope {
    #[serde(default)]
    header: Option<FeishuEventHeader>,
    event: ImMessageReceiveEvent,
}

#[derive(Debug, Deserialize)]
struct FeishuEventHeader {
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    create_time: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImMessageReceiveEvent {
    sender: FeishuSender,
    message: FeishuMessage,
}

#[derive(Debug, Deserialize)]
struct FeishuSender {
    #[serde(default)]
    sender_id: Option<FeishuUserIds>,
    #[serde(default)]
    sender_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FeishuUserIds {
    #[serde(default)]
    pub(crate) open_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FeishuMessage {
    message_id: String,
    #[serde(default)]
    root_id: Option<String>,
    #[serde(default)]
    create_time: Option<String>,
    chat_id: String,
    chat_type: String,
    message_type: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    mentions: Vec<FeishuMention>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FeishuMention {
    #[serde(default)]
    pub(crate) key: Option<String>,
    #[serde(default)]
    pub(crate) id: Option<FeishuUserIds>,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use pi_plugin::channel::{
        ApprovalAction, ChannelRuntimeContext, ControlAction, InboundEnvelope, InboundKind,
        InboxAdmitError, InboxReceipt, InboxSink, ThreadKey,
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, Notify};
    use uuid::Uuid;

    use super::*;
    use crate::FeishuOptions;
    use crate::attachments::FeishuAttachmentStore;
    use crate::auth::FeishuAuthClient;
    use crate::ws_proto::{MESSAGE_TYPE_CARD, MESSAGE_TYPE_EVENT};

    const BOT_OPEN_ID: &str = "ou_bot_feishu_001";
    const PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("pi-feishu-{label}-{}", Uuid::now_v7()));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Clone)]
    enum MockReceiptMode {
        Accept,
        Ignored,
        Deduplicated,
    }

    struct ConfigurableInbox {
        mode: Mutex<MockReceiptMode>,
        envelopes: Mutex<Vec<InboundEnvelope>>,
        notify: Notify,
    }

    impl Default for ConfigurableInbox {
        fn default() -> Self {
            Self {
                mode: Mutex::new(MockReceiptMode::Accept),
                envelopes: Mutex::new(Vec::new()),
                notify: Notify::new(),
            }
        }
    }

    impl ConfigurableInbox {
        async fn set_mode(&self, mode: MockReceiptMode) {
            *self.mode.lock().await = mode;
        }

        async fn take_all(&self) -> Vec<InboundEnvelope> {
            std::mem::take(&mut *self.envelopes.lock().await)
        }

        async fn len(&self) -> usize {
            self.envelopes.lock().await.len()
        }

        async fn wait_for_len(&self, expected: usize, timeout: Duration) -> Vec<InboundEnvelope> {
            let deadline = Instant::now() + timeout;
            loop {
                let snapshot = self.envelopes.lock().await.clone();
                if snapshot.len() >= expected {
                    return snapshot;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for {expected} envelopes, got {}",
                    snapshot.len()
                );
                let _ = tokio::time::timeout(remaining, self.notify.notified()).await;
            }
        }
    }

    impl InboxSink for ConfigurableInbox {
        fn admit<'life0, 'async_trait>(
            &'life0 self,
            envelope: InboundEnvelope,
        ) -> Pin<
            Box<dyn Future<Output = Result<InboxReceipt, InboxAdmitError>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.envelopes.lock().await.push(envelope);
                self.notify.notify_waiters();
                let mode = self.mode.lock().await.clone();
                match mode {
                    MockReceiptMode::Accept => {
                        Ok(InboxReceipt::accepted(Uuid::now_v7().to_string()))
                    }
                    MockReceiptMode::Ignored => Ok(InboxReceipt::ignored()),
                    MockReceiptMode::Deduplicated => Ok(InboxReceipt {
                        receipt_id: Uuid::now_v7().to_string(),
                        deduplicated: true,
                        coalesced: false,
                        ignored: false,
                    }),
                }
            })
        }
    }

    #[derive(Clone, Default)]
    struct MockInboundServerState {
        resource_hits: Arc<AtomicUsize>,
        bot_info_hits: Arc<AtomicUsize>,
    }

    async fn spawn_mock_inbound_server(state: MockInboundServerState) -> String {
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({
                        "code": 0,
                        "msg": "ok",
                        "tenant_access_token": "t-inbound-tok",
                        "expire": 7200
                    }))
                }),
            )
            .route(
                "/open-apis/bot/v3/info",
                get(|State(state): State<MockInboundServerState>| async move {
                    state.bot_info_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "code": 0,
                        "msg": "ok",
                        "bot": {
                            "open_id": BOT_OPEN_ID,
                            "app_name": "Pi Bot"
                        }
                    }))
                }),
            )
            .route(
                "/open-apis/im/v1/messages/{message_id}/resources/{file_key}",
                get(
                    |State(state): State<MockInboundServerState>,
                     AxumPath((_message_id, file_key)): AxumPath<(String, String)>| async move {
                        state.resource_hits.fetch_add(1, Ordering::SeqCst);
                        let mut bytes = PNG_BYTES.to_vec();
                        bytes.extend_from_slice(file_key.as_bytes());
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                            Bytes::from(bytes),
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock inbound server");
        let addr = listener.local_addr().expect("mock server addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[allow(clippy::too_many_arguments)]
    fn make_message_event(
        event_id: &str,
        sender_type: &str,
        sender_open_id: &str,
        chat_id: &str,
        chat_type: &str,
        message_id: &str,
        root_id: Option<&str>,
        message_type: &str,
        content: Value,
        mentions: Value,
    ) -> Vec<u8> {
        let mut msg = json!({
            "message_id": message_id,
            "chat_id": chat_id,
            "chat_type": chat_type,
            "message_type": message_type,
            "content": serde_json::to_string(&content).unwrap(),
            "create_time": "1730000001000"
        });
        if let Some(root) = root_id {
            msg["root_id"] = json!(root);
        }
        if !mentions.is_null() {
            msg["mentions"] = mentions;
        }
        serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": {
                "event_id": event_id,
                "event_type": "im.message.receive_v1",
                "create_time": "1730000001000"
            },
            "event": {
                "sender": {
                    "sender_id": { "open_id": sender_open_id },
                    "sender_type": sender_type
                },
                "message": msg
            }
        }))
        .unwrap()
    }

    fn contains_interactive_tag(value: &Value) -> bool {
        match value {
            Value::Object(map) => {
                if let Some(tag) = map.get("tag").and_then(Value::as_str)
                    && matches!(tag, "button" | "form" | "input" | "action")
                {
                    return true;
                }
                map.values().any(contains_interactive_tag)
            }
            Value::Array(items) => items.iter().any(contains_interactive_tag),
            _ => false,
        }
    }

    #[tokio::test]
    async fn p2p_routing_uses_main_session_and_forks_on_root_id_while_group_enforces_bot_open_id_mention()
     {
        let server_state = MockInboundServerState::default();
        let base_url = spawn_mock_inbound_server(server_state.clone()).await;
        let tmp = TempTestDir::new("inbound-routing");

        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_inbound_test".to_owned(),
            app_secret: Some("sec_inbound_test".to_owned()),
            attachment_dir: Some(tmp.path().join("attachments")),
            follow_up_without_mention: false,
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        assert_eq!(
            auth.bot_open_id().await.unwrap().as_deref(),
            Some(BOT_OPEN_ID)
        );
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options.clone(), auth.clone(), store.clone());
        let inbox = Arc::new(ConfigurableInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        // 1. sender_type == "app" ignored (0 admit calls).
        let app_ev = make_message_event(
            "ev_app_1",
            "app",
            BOT_OPEN_ID,
            "oc_p2p",
            "p2p",
            "om_app_1",
            None,
            "text",
            json!({ "text": "echo from bot" }),
            Value::Null,
        );
        assert_eq!(
            router
                .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &app_ev, &runtime)
                .await
                .code,
            200
        );
        assert_eq!(inbox.len().await, 0);

        // 2. P2P without root_id -> ThreadKey::new("feishu", "oc_p2p"); is_verified_owner MUST be false.
        let p2p_main = make_message_event(
            "ev_p2p_1",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_p2p_1",
            None,
            "text",
            json!({ "text": "check build status" }),
            Value::Null,
        );
        assert_eq!(
            router
                .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &p2p_main, &runtime)
                .await
                .code,
            200
        );
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].thread, ThreadKey::new("feishu", "oc_p2p"));
        assert_eq!(batch[0].sender.external_user_id, "ou_alice");
        assert!(!batch[0].sender.is_verified_owner);
        assert_eq!(batch[0].dedupe_key.as_deref(), Some("ev_p2p_1"));
        assert_eq!(batch[0].external_message_id.as_deref(), Some("om_p2p_1"));
        assert!(matches!(
            &batch[0].kind,
            InboundKind::Prompt { text, attachments, .. } if text == "check build status" && attachments.is_empty()
        ));

        // 3. P2P with root_id -> ThreadKey::thread("feishu", "oc_p2p", "om_alert_1").
        let p2p_fork = make_message_event(
            "ev_p2p_2",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_p2p_2",
            Some("om_alert_1"),
            "text",
            json!({ "text": "investigate this alert" }),
            Value::Null,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &p2p_fork, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].thread,
            ThreadKey::thread("feishu", "oc_p2p", "om_alert_1")
        );

        // 4. Group mentioning only a human (`ou_other`) -> ignored (0 admit calls).
        let grp_human_only = make_message_event(
            "ev_grp_ignore",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_grp_1",
            None,
            "text",
            json!({ "text": "@_user_1 please review" }),
            json!([{ "key": "@_user_1", "id": { "open_id": "ou_other" }, "name": "Other" }]),
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &grp_human_only, &runtime)
            .await;
        assert_eq!(inbox.len().await, 0);

        // 5. Group mentioning bot_open_id (top-level) -> ThreadKey::thread("feishu", "oc_grp", message_id) with @_user_1 stripped.
        let grp_mention_top = make_message_event(
            "ev_grp_bot_1",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_grp_2",
            None,
            "text",
            json!({ "text": "@_user_1   summarize recent errors" }),
            json!([{ "key": "@_user_1", "id": { "open_id": BOT_OPEN_ID }, "name": "Pi Bot" }]),
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &grp_mention_top, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].thread,
            ThreadKey::thread("feishu", "oc_grp", "om_grp_2")
        );
        assert!(matches!(
            &batch[0].kind,
            InboundKind::Prompt { text, .. } if text == "summarize recent errors"
        ));

        // 6. Group mentioning bot_open_id with root_id -> ThreadKey::thread("feishu", "oc_grp", root_id).
        let grp_mention_reply = make_message_event(
            "ev_grp_bot_2",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_grp_3",
            Some("om_grp_root_9"),
            "text",
            json!({ "text": "@_user_1 check line 42" }),
            json!([{ "key": "@_user_1", "id": { "open_id": BOT_OPEN_ID }, "name": "Pi Bot" }]),
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &grp_mention_reply, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].thread,
            ThreadKey::thread("feishu", "oc_grp", "om_grp_root_9")
        );
        assert!(matches!(
            &batch[0].kind,
            InboundKind::Prompt { text, .. } if text == "check line 42"
        ));

        // 6b. Group mentioning @_user_1 (bot) and @_user_10 (colleague) does not corrupt @_user_10.
        let grp_multi_mention = make_message_event(
            "ev_grp_bot_multi",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_grp_3b",
            Some("om_grp_root_9"),
            "text",
            json!({ "text": "@_user_1 ping @_user_10 about staging" }),
            json!([
                { "key": "@_user_1", "id": { "open_id": BOT_OPEN_ID }, "name": "Pi Bot" },
                { "key": "@_user_10", "id": { "open_id": "ou_carol" }, "name": "Carol" }
            ]),
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &grp_multi_mention, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert!(matches!(
            &batch[0].kind,
            InboundKind::Prompt { text, .. } if text == "ping @Carol about staging"
        ));

        // 6c. 6-digit pairing code stays an unmodified Prompt for DurableInbox redemption.
        let pair_ev = make_message_event(
            "ev_p2p_pair",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_p2p_pair",
            None,
            "text",
            json!({ "text": "  482910  " }),
            Value::Null,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &pair_ev, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert!(matches!(
            &batch[0].kind,
            InboundKind::Prompt { text, attachments, .. } if text == "482910" && attachments.is_empty()
        ));

        // 7. followUpWithoutMention: true permits follow-ups ONLY in recorded active bot threads.
        let followup_options = FeishuOptions {
            follow_up_without_mention: true,
            ..options.clone()
        };
        let followup_router =
            FeishuInboundRouter::new(followup_options, auth.clone(), store.clone());
        let active_thread = ThreadKey::thread("feishu", "oc_grp", "om_active_thread");
        followup_router.record_active_bot_thread(&active_thread);

        let unmentioned_inactive = make_message_event(
            "ev_grp_inactive",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_grp_4",
            Some("om_unknown_thread"),
            "text",
            json!({ "text": "random group chatter" }),
            Value::Null,
        );
        followup_router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &unmentioned_inactive, &runtime)
            .await;
        assert_eq!(inbox.len().await, 0);

        let unmentioned_active = make_message_event(
            "ev_grp_active",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_grp_5",
            Some("om_active_thread"),
            "text",
            json!({ "text": "follow up without at-mention" }),
            Value::Null,
        );
        followup_router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &unmentioned_active, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].thread, active_thread);
        assert!(matches!(
            &batch[0].kind,
            InboundKind::Prompt { text, .. } if text == "follow up without at-mention"
        ));

        // 8. `post` rich text extracts paragraphs + multiple `img` keys in order.
        let post_ev = make_message_event(
            "ev_post_1",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_post_1",
            None,
            "post",
            json!({
                "title": "Crash Report",
                "content": [
                    [
                        { "tag": "text", "text": "First paragraph " },
                        { "tag": "a", "text": "docs", "href": "https://example.com" }
                    ],
                    [
                        { "tag": "img", "image_key": "img_order_1" },
                        { "tag": "img", "image_key": "img_order_2" }
                    ],
                    [
                        { "tag": "text", "text": "Second paragraph" },
                        { "tag": "img", "image_key": "img_order_3" }
                    ]
                ]
            }),
            Value::Null,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &post_ev, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        let InboundKind::Prompt {
            text, attachments, ..
        } = &batch[0].kind
        else {
            panic!("expected Prompt for post");
        };
        assert!(text.contains("Crash Report"), "missing post title: {text}");
        assert!(
            text.contains("First paragraph"),
            "missing paragraph 1: {text}"
        );
        assert!(
            text.contains("Second paragraph"),
            "missing paragraph 2: {text}"
        );
        assert_eq!(attachments.len(), 3);
        let ordered_suffixes: Vec<Vec<u8>> = attachments
            .iter()
            .map(|a| fs::read(&a.uri_or_data).unwrap()[PNG_BYTES.len()..].to_vec())
            .collect();
        assert_eq!(
            ordered_suffixes,
            vec![
                b"img_order_1".to_vec(),
                b"img_order_2".to_vec(),
                b"img_order_3".to_vec(),
            ]
        );

        // 9. `/stop` and `/adopt sess-42` control commands.
        let stop_ev = make_message_event(
            "ev_ctrl_stop",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_ctrl_1",
            None,
            "text",
            json!({ "text": "  /stop  " }),
            Value::Null,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &stop_ev, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].kind,
            InboundKind::Control {
                action: ControlAction::Interrupt
            }
        );

        let adopt_ev = make_message_event(
            "ev_ctrl_adopt",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_ctrl_2",
            None,
            "text",
            json!({ "text": "/adopt sess-42" }),
            Value::Null,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &adopt_ev, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].kind,
            InboundKind::Control {
                action: ControlAction::AdoptSession {
                    session_id: "sess-42".to_owned()
                }
            }
        );

        // 10. `merge_forward` and `emoticon` emit readable skip notes without hitting resource download endpoint.
        let hits_before_skips = server_state.resource_hits.load(Ordering::SeqCst);
        let merge_ev = make_message_event(
            "ev_merge_1",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_merge_1",
            None,
            "merge_forward",
            json!({}),
            Value::Null,
        );
        let emoticon_ev = make_message_event(
            "ev_emo_1",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_emo_1",
            None,
            "emoticon",
            json!({ "file_key": "emo_1" }),
            Value::Null,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &merge_ev, &runtime)
            .await;
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &emoticon_ev, &runtime)
            .await;
        assert_eq!(
            server_state.resource_hits.load(Ordering::SeqCst),
            hits_before_skips,
            "merge_forward and emoticon must not issue resource download requests"
        );
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 2);
        for env in &batch {
            let InboundKind::Prompt {
                text, attachments, ..
            } = &env.kind
            else {
                panic!("expected Prompt skip note, got {:?}", env.kind);
            };
            assert!(attachments.is_empty());
            assert!(
                !text.trim().is_empty(),
                "skip note must be readable non-empty text"
            );
        }
    }

    #[tokio::test]
    async fn card_action_trigger_handles_owner_approval_revise_non_owner_ignored_and_malformed_payloads()
     {
        let server_state = MockInboundServerState::default();
        let base_url = spawn_mock_inbound_server(server_state).await;
        let tmp = TempTestDir::new("inbound-cards");

        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_card_test".to_owned(),
            app_secret: Some("sec_card_test".to_owned()),
            attachment_dir: Some(tmp.path().join("attachments")),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options, auth, store);
        let inbox = Arc::new(ConfigurableInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        let make_card_event = |event_id: &str,
                               operator_open_id: &str,
                               action_value: Value,
                               form_value: Value|
         -> Vec<u8> {
            let mut action = json!({
                "value": action_value,
                "tag": "button"
            });
            if !form_value.is_null() {
                action["form_value"] = form_value;
            }
            serde_json::to_vec(&json!({
                "schema": "2.0",
                "header": {
                    "event_id": event_id,
                    "event_type": "card.action.trigger",
                    "create_time": "1730000002000"
                },
                "event": {
                    "operator": { "open_id": operator_open_id },
                    "token": format!("tok-{event_id}"),
                    "action": action,
                    "context": {
                        "open_message_id": "om_card_1",
                        "open_chat_id": "oc_p2p"
                    }
                }
            }))
            .unwrap()
        };

        // 1. Non-owner click (receipt.ignored == true) -> warning toast with NO `card` field.
        inbox.set_mode(MockReceiptMode::Ignored).await;
        let non_owner_payload = make_card_event(
            "ev_card_non_owner",
            "ou_mallory",
            json!({
                "kind": "approval",
                "approval_id": "appr-1",
                "decision": "approve",
                "channel_id": "feishu",
                "conversation_id": "oc_p2p"
            }),
            Value::Null,
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &non_owner_payload, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out
            .data_json
            .expect("card response must include toast JSON");
        assert_eq!(data["toast"]["type"], "warning");
        assert_eq!(data["toast"]["content"], "仅 Owner 可操作该按钮");
        assert!(
            data.get("card").is_none(),
            "non-owner ignored response MUST NOT include `card` field: {data}"
        );
        let admitted = inbox.take_all().await;
        assert_eq!(admitted.len(), 1);
        assert!(!admitted[0].sender.is_verified_owner);

        // 2. Deduplicated click -> info toast.
        inbox.set_mode(MockReceiptMode::Deduplicated).await;
        let dup_payload = make_card_event(
            "ev_card_dup",
            "ou_owner",
            json!({
                "kind": "approval",
                "approval_id": "appr-1",
                "decision": "approve"
            }),
            Value::Null,
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &dup_payload, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out.data_json.unwrap();
        assert_eq!(data["toast"]["type"], "info");
        assert_eq!(data["toast"]["content"], "已提交处理，请稍候");
        assert!(data.get("card").is_none());
        let _ = inbox.take_all().await;

        // 3. Owner approve -> success toast + locked Schema 2.0 card with zero interactive buttons.
        inbox.set_mode(MockReceiptMode::Accept).await;
        let approve_payload = make_card_event(
            "ev_card_approve",
            "ou_owner",
            json!({
                "kind": "approval",
                "approval_id": "appr-approve-1",
                "decision": "approve",
                "channel_id": "feishu",
                "conversation_id": "oc_p2p",
                "thread_id": "om_root_1"
            }),
            Value::Null,
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &approve_payload, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out.data_json.unwrap();
        assert_eq!(data["toast"]["type"], "success");
        assert_eq!(data["card"]["type"], "raw");
        let card_data = &data["card"]["data"];
        assert_eq!(card_data["schema"], "2.0");
        assert!(
            !contains_interactive_tag(card_data),
            "locked approve card must contain zero interactive buttons/forms: {card_data}"
        );
        let admitted = inbox.take_all().await;
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].thread,
            ThreadKey::thread("feishu", "oc_p2p", "om_root_1")
        );
        assert_eq!(
            admitted[0].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-approve-1".to_owned(),
                decision: ApprovalAction::Approve,
                actor_id: "ou_owner".to_owned(),
            }
        );

        // 4. Owner reject -> success toast + locked Schema 2.0 card with zero interactive buttons.
        let reject_payload = make_card_event(
            "ev_card_reject",
            "ou_owner",
            json!({
                "kind": "approval",
                "approval_id": "appr-reject-1",
                "decision": "reject",
                "reason": "too risky"
            }),
            Value::Null,
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &reject_payload, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out.data_json.unwrap();
        assert_eq!(data["toast"]["type"], "success");
        assert_eq!(data["card"]["type"], "raw");
        assert_eq!(data["card"]["data"]["schema"], "2.0");
        assert!(!contains_interactive_tag(&data["card"]["data"]));
        let admitted = inbox.take_all().await;
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-reject-1".to_owned(),
                decision: ApprovalAction::Reject {
                    reason: Some("too risky".to_owned())
                },
                actor_id: "ou_owner".to_owned(),
            }
        );

        // 5. Owner revise with empty `form_value["revise_instruction"]` -> warning toast WITHOUT calling admit.
        let empty_revise = make_card_event(
            "ev_card_revise_empty",
            "ou_owner",
            json!({
                "kind": "approval",
                "approval_id": "appr-revise-1",
                "decision": "revise"
            }),
            json!({ "revise_instruction": "   " }),
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &empty_revise, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out.data_json.unwrap();
        assert_eq!(data["toast"]["type"], "warning");
        assert!(data.get("card").is_none());
        assert_eq!(inbox.len().await, 0, "empty revise must NOT call admit");

        // 6. Owner revise with non-empty instruction -> calls admit with ApprovalAction::Revise & returns locked card.
        let valid_revise = make_card_event(
            "ev_card_revise_ok",
            "ou_owner",
            json!({
                "kind": "approval",
                "approval_id": "appr-revise-1",
                "decision": "revise"
            }),
            json!({ "revise_instruction": "Run cargo test first" }),
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &valid_revise, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out.data_json.unwrap();
        assert_eq!(data["toast"]["type"], "success");
        assert_eq!(data["card"]["type"], "raw");
        assert_eq!(data["card"]["data"]["schema"], "2.0");
        assert!(!contains_interactive_tag(&data["card"]["data"]));
        let admitted = inbox.take_all().await;
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-revise-1".to_owned(),
                decision: ApprovalAction::Revise {
                    instruction: "Run cargo test first".to_owned()
                },
                actor_id: "ou_owner".to_owned(),
            }
        );

        // 7. Interrupt button maps to ControlAction::Interrupt.
        let interrupt_payload = make_card_event(
            "ev_card_interrupt",
            "ou_owner",
            json!({
                "kind": "interrupt",
                "channel_id": "feishu",
                "conversation_id": "oc_grp",
                "thread_id": "om_grp_root"
            }),
            Value::Null,
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &interrupt_payload, &runtime)
            .await;
        assert_eq!(out.code, 200);
        assert_eq!(out.data_json.unwrap()["toast"]["type"], "success");
        let admitted = inbox.take_all().await;
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].thread,
            ThreadKey::thread("feishu", "oc_grp", "om_grp_root")
        );
        assert_eq!(
            admitted[0].kind,
            InboundKind::Control {
                action: ControlAction::Interrupt
            }
        );

        // 7b. Cross-channel spoofed `channel_id` (e.g. "local-webhook") -> warning toast without card & 0 admit calls.
        let spoofed_channel_payload = make_card_event(
            "ev_card_spoofed_channel",
            "ou_owner",
            json!({
                "kind": "approval",
                "approval_id": "appr-spoof-1",
                "decision": "approve",
                "channel_id": "local-webhook",
                "conversation_id": "oc_p2p"
            }),
            Value::Null,
        );
        let out = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &spoofed_channel_payload, &runtime)
            .await;
        assert_eq!(out.code, 200);
        let data = out.data_json.expect("spoofed channel_id must return toast");
        assert_eq!(data["toast"]["type"], "warning");
        assert!(
            data.get("card").is_none(),
            "cross-channel spoofed card action must NOT return a card update: {data}"
        );
        assert_eq!(
            inbox.len().await,
            0,
            "cross-channel spoofed card action must NOT call runtime.admit"
        );

        // 8. Non-JSON / unknown / malformed action.value and corrupt payload -> synchronous warning toast, 0 admit calls, no panic.
        let bad_cases = vec![
            make_card_event("ev_bad_1", "ou_owner", json!("not-valid-json"), Value::Null),
            make_card_event(
                "ev_bad_2",
                "ou_owner",
                json!({ "kind": "unknown_op" }),
                Value::Null,
            ),
            make_card_event("ev_bad_3", "ou_owner", json!(42), Value::Null),
            make_card_event(
                "ev_bad_4",
                "ou_owner",
                json!({ "kind": "approval", "approval_id": "", "decision": "approve" }),
                Value::Null,
            ),
            b"{invalid json".to_vec(),
        ];
        for raw in bad_cases {
            let out = router
                .handle_ws_data_frame(MESSAGE_TYPE_CARD, &raw, &runtime)
                .await;
            assert_eq!(out.code, 200);
            let data = out
                .data_json
                .expect("malformed card callback must return warning toast");
            assert_eq!(data["toast"]["type"], "warning");
            assert!(data.get("card").is_none());
        }
        assert_eq!(
            inbox.len().await,
            0,
            "malformed card payloads must never call admit"
        );
    }

    #[tokio::test]
    async fn image_only_debounce_merges_followup_caption_and_flushes_standalone_images() {
        let server_state = MockInboundServerState::default();
        let base_url = spawn_mock_inbound_server(server_state).await;
        let tmp = TempTestDir::new("inbound-debounce");

        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_debounce_test".to_owned(),
            app_secret: Some("sec_debounce_test".to_owned()),
            attachment_dir: Some(tmp.path().join("attachments")),
            image_only_debounce_ms: 150,
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options, auth, store);
        let inbox = Arc::new(ConfigurableInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        // 1. Image-only followed within 150ms by a text caption merges into one envelope.
        let img_ev = make_message_event(
            "ev_deb_img_1",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_deb_img_1",
            None,
            "image",
            json!({ "image_key": "img_deb_1" }),
            Value::Null,
        );
        assert_eq!(
            router
                .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &img_ev, &runtime)
                .await
                .code,
            200
        );
        assert_eq!(
            inbox.len().await,
            0,
            "image-only should buffer during debounce window"
        );

        let caption_ev = make_message_event(
            "ev_deb_txt_1",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_deb_txt_1",
            None,
            "text",
            json!({ "text": "what error is in this screenshot?" }),
            Value::Null,
        );
        assert_eq!(
            router
                .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &caption_ev, &runtime)
                .await
                .code,
            200
        );
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        let InboundKind::Prompt {
            text, attachments, ..
        } = &batch[0].kind
        else {
            panic!("expected merged Prompt");
        };
        assert_eq!(text, "what error is in this screenshot?");
        assert_eq!(attachments.len(), 1);

        // 2. Standalone image-only with no follow-up flushes after debounce window.
        let img_ev_2 = make_message_event(
            "ev_deb_img_2",
            "user",
            "ou_alice",
            "oc_p2p",
            "p2p",
            "om_deb_img_2",
            None,
            "image",
            json!({ "image_key": "img_deb_2" }),
            Value::Null,
        );
        assert_eq!(
            router
                .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &img_ev_2, &runtime)
                .await
                .code,
            200
        );
        let flushed = inbox.wait_for_len(1, Duration::from_secs(2)).await;
        assert_eq!(flushed.len(), 1);
        let InboundKind::Prompt { attachments, .. } = &flushed[0].kind else {
            panic!("expected standalone flushed image Prompt");
        };
        assert_eq!(attachments.len(), 1);
    }

    #[tokio::test]
    async fn group_post_at_element_resolves_masked_placeholder_mentions_and_supports_stop_command()
    {
        let server_state = MockInboundServerState::default();
        let base_url = spawn_mock_inbound_server(server_state).await;
        let tmp = TempTestDir::new("inbound-post-at");

        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_post_at_test".to_owned(),
            app_secret: Some("sec_post_at_test".to_owned()),
            attachment_dir: Some(tmp.path().join("attachments")),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        assert_eq!(
            auth.bot_open_id().await.unwrap().as_deref(),
            Some(BOT_OPEN_ID)
        );
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options, auth, store);
        let inbox = Arc::new(ConfigurableInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        let mentions = json!([
            { "key": "@_user_1", "id": { "open_id": BOT_OPEN_ID }, "name": "Pi Bot" },
            { "key": "@_user_2", "id": { "open_id": "ou_carol" }, "name": "Carol" }
        ]);

        // 1. Group post with masked `@_user_1` for bot and `@_user_2` (omitted user_name) for Carol.
        let post_prompt = make_message_event(
            "ev_post_at_1",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_post_at_1",
            None,
            "post",
            json!({
                "title": "",
                "content": [[
                    { "tag": "at", "user_id": "@_user_1", "user_name": "Pi Bot" },
                    { "tag": "text", "text": " ask " },
                    { "tag": "at", "user_id": "@_user_2" },
                    { "tag": "text", "text": " to check logs" }
                ]]
            }),
            mentions.clone(),
        );
        assert_eq!(
            router
                .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &post_prompt, &runtime)
                .await
                .code,
            200
        );
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert!(
            matches!(
                &batch[0].kind,
                InboundKind::Prompt { text, .. } if text == "ask @Carol to check logs"
            ),
            "expected bot at-mention stripped and non-bot name resolved from mentions, got {:?}",
            batch[0].kind
        );

        // 2. Group post `@Bot /stop` maps to ControlAction::Interrupt.
        let post_stop = make_message_event(
            "ev_post_at_stop",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_post_at_2",
            Some("om_post_at_1"),
            "post",
            json!({
                "content": [[
                    { "tag": "at", "user_id": "@_user_1", "user_name": "Pi Bot" },
                    { "tag": "text", "text": " /stop" }
                ]]
            }),
            mentions.clone(),
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &post_stop, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].kind,
            InboundKind::Control {
                action: ControlAction::Interrupt
            }
        );

        // 3. Group post `@Bot /adopt sess-99` maps to ControlAction::AdoptSession.
        let post_adopt = make_message_event(
            "ev_post_at_adopt",
            "user",
            "ou_bob",
            "oc_grp",
            "group",
            "om_post_at_3",
            Some("om_post_at_1"),
            "post",
            json!({
                "content": [[
                    { "tag": "at", "user_id": "@_user_1", "user_name": "Pi Bot" },
                    { "tag": "text", "text": " /adopt sess-99" }
                ]]
            }),
            mentions,
        );
        router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &post_adopt, &runtime)
            .await;
        let batch = inbox.take_all().await;
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].kind,
            InboundKind::Control {
                action: ControlAction::AdoptSession {
                    session_id: "sess-99".to_owned()
                }
            }
        );
    }

    #[tokio::test]
    async fn unmentioned_group_message_skips_bot_info_http_probe() {
        let server_state = MockInboundServerState::default();
        let base_url = spawn_mock_inbound_server(server_state.clone()).await;
        let tmp = TempTestDir::new("inbound-skip-bot-probe");

        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_skip_probe".to_owned(),
            app_secret: Some("sec_skip_probe".to_owned()),
            attachment_dir: Some(tmp.path().join("attachments")),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options, auth, store);
        let inbox = Arc::new(ConfigurableInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        // Cold bot_open_id cache + group message with empty mentions must NOT call `/open-apis/bot/v3/info`.
        let unmentioned = make_message_event(
            "ev_grp_unmentioned_cold",
            "user",
            "ou_chatter",
            "oc_grp_busy",
            "group",
            "om_grp_chatter_1",
            None,
            "text",
            json!({ "text": "anyone up for lunch?" }),
            json!([]),
        );
        let outcome = router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &unmentioned, &runtime)
            .await;
        assert_eq!(outcome.code, 200);
        assert_eq!(inbox.len().await, 0);
        assert_eq!(
            server_state.bot_info_hits.load(Ordering::SeqCst),
            0,
            "unmentioned group message must skip /open-apis/bot/v3/info HTTP probe"
        );
    }
}
