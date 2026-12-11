use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::TimeZone;
use chrono_tz::Asia::Shanghai;
use pi_plugin::channel::{
    ChannelDeliveryError, ChannelPlugin, ChannelPluginDriver, ChannelPrincipal, InboundEnvelope,
    InboundKind, OutboundDelivery, OutboundLevel, OutboundReceipt, ReplyPolicy,
    ThreadContextMessage, ThreadKey,
};
use pi_plugin::{
    AbortHandle, AbortSignal, Environment, Tool, ToolCallId, ToolContext, ToolUpdateSink,
};
use serde_json::json;

use super::*;
use crate::{
    DaemonStore, LocalWebhookChannelPlugin, LocalWebhookOptions, PairingService, PrivateDaemonDir,
};

struct ScriptedChannel {
    channel_id: &'static str,
    delivered: Mutex<Vec<OutboundDelivery>>,
    outcomes: Mutex<VecDeque<Result<OutboundReceipt, ChannelDeliveryError>>>,
}

impl ScriptedChannel {
    fn new(channel_id: &'static str) -> Self {
        Self {
            channel_id,
            delivered: Mutex::new(Vec::new()),
            outcomes: Mutex::new(VecDeque::new()),
        }
    }

    fn push_outcome(&self, outcome: Result<OutboundReceipt, ChannelDeliveryError>) {
        self.outcomes.lock().unwrap().push_back(outcome);
    }

    fn deliveries(&self) -> Vec<OutboundDelivery> {
        self.delivered.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChannelPlugin for ScriptedChannel {
    type Options = ();

    fn channel_id(&self) -> &str {
        self.channel_id
    }

    async fn deliver(
        &self,
        item: OutboundDelivery,
        _signal: AbortSignal,
    ) -> Result<OutboundReceipt, ChannelDeliveryError> {
        if let Some(outcome) = self.outcomes.lock().unwrap().pop_front() {
            if outcome.is_ok() {
                self.delivered.lock().unwrap().push(item);
            }
            return outcome;
        }
        let seq = {
            let mut guard = self.delivered.lock().unwrap();
            guard.push(item);
            guard.len()
        };
        Ok(OutboundReceipt::with_message_id(format!(
            "{}:msg-{seq}",
            self.channel_id
        )))
    }
}

fn shanghai_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> i64 {
    Shanghai
        .with_ymd_and_hms(year, month, day, hour, min, 0)
        .single()
        .expect("unambiguous Shanghai timestamp")
        .timestamp_millis()
}

#[tokio::test]
async fn alert_run_without_outbox_send_is_silent_while_conversational_prompt_auto_replies() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing.clone());
    let dispatcher = OutboxDispatcher::new(outbox.clone());

    let owner_dm = ThreadKey::new("feishu", "dm-alice");
    pairing
        .bind_owner("feishu", "user-alice", &owner_dm, true, 1_000)
        .expect("bind owner route");

    let channel = Arc::new(ScriptedChannel::new("feishu"));
    let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

    // 1. Machine Alert run without `outbox_send` -> SilentRun (0 outbox items, 0 deliveries).
    let alert_env = InboundEnvelope::new(
        ThreadKey::new("local-webhook", "ci"),
        ChannelPrincipal::new("user-alice").with_verified_owner(true),
        InboundKind::Alert {
            title: "CPU check".to_owned(),
            body: "CPU 24%".to_owned(),
            coalesce_key: Some("cpu:prod".to_owned()),
            workspace_hint: Some("svc-order".to_owned()),
        },
    );
    let alert_ctx = RunOutboxContext::for_inbound(&alert_env);
    let alert_outcome = outbox
        .finalize_run_output(
            &alert_ctx,
            Some("Checked metrics; everything is healthy and normal."),
            2_000,
        )
        .expect("finalize silent alert");
    assert_eq!(alert_outcome, FinalizeRunOutcome::SilentRun);
    assert!(outbox.list_records().expect("list records").is_empty());

    // 2. TimerWake run without `outbox_send` -> SilentRun.
    let timer_env = InboundEnvelope::new(
        ThreadKey::new("timer", "job-nightly"),
        ChannelPrincipal::new("daemon-timer").with_verified_owner(true),
        InboundKind::TimerWake {
            job_id: "job-1".to_owned(),
            job_name: "nightly-health".to_owned(),
            prompt: "check pipeline".to_owned(),
            workspace_hint: Some("svc-order".to_owned()),
            chain_depth: 0,
        },
    );
    let timer_ctx = RunOutboxContext::for_inbound(&timer_env);
    let timer_outcome = outbox
        .finalize_run_output(&timer_ctx, Some("Pipeline green, staying silent."), 2_500)
        .expect("finalize silent timer");
    assert_eq!(timer_outcome, FinalizeRunOutcome::SilentRun);
    let silent_report = dispatcher
        .dispatch_due(&driver, 2_500)
        .await
        .expect("dispatch empty outbox");
    assert_eq!(silent_report.delivered, 0);
    assert!(channel.deliveries().is_empty());

    // 3. Conversational human Prompt without `outbox_send` -> auto-replies with final assistant text.
    let prompt_thread = ThreadKey::thread("feishu", "group-dev", "root-42");
    let prompt_env = InboundEnvelope::new(
        prompt_thread.clone(),
        ChannelPrincipal::new("user-alice").with_verified_owner(true),
        InboundKind::Prompt {
            text: "What caused the spike?".to_owned(),
            attachments: Vec::new(),
            workspace_hint: Some("svc-order".to_owned()),
            reply_policy: ReplyPolicy::Conversational,
        },
    )
    .with_external_message_id("om_prompt_42");
    let prompt_ctx = RunOutboxContext::for_inbound(&prompt_env);
    let prompt_outcome = outbox
        .finalize_run_output(
            &prompt_ctx,
            Some("Cache warm-up after deploy v2.4 caused a brief 20s spike."),
            3_000,
        )
        .expect("finalize conversational prompt");
    assert!(matches!(
        prompt_outcome,
        FinalizeRunOutcome::AutoReplied { ref record }
            if record.target.as_ref() == Some(&prompt_thread)
                && record.level == OutboundLevel::DirectReply
                && record.reply_to_message_id.as_deref() == Some("om_prompt_42")
    ));
    let reply_report = dispatcher
        .dispatch_due(&driver, 3_000)
        .await
        .expect("dispatch auto reply");
    assert_eq!(reply_report.delivered, 1);
    assert_eq!(channel.deliveries().len(), 1);
    assert_eq!(channel.deliveries()[0].target, prompt_thread);
    assert_eq!(
        channel.deliveries()[0].body,
        "Cache warm-up after deploy v2.4 caused a brief 20s spike."
    );

    // 4. Conversational Prompt where `OutboxSendTool` WAS called -> no duplicate auto-reply.
    let explicit_ctx = RunOutboxContext::for_inbound(&prompt_env).with_now_ms(3_800);
    let send_tool = OutboxSendTool::new(outbox.clone());
    let (_abort, signal) = AbortHandle::new();
    let tool_ctx = ToolContext::standalone(signal)
        .with_env(Environment::empty().with_extension(explicit_ctx.clone()));
    let (updates, _rx) = ToolUpdateSink::channel();
    let raw_args = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "level": "urgent",
            "title": "Actionable finding",
            "body": "Sent explicitly via outbox_send.",
            "topic_key": "spike:v2.4"
        }))
        .unwrap(),
    )
    .unwrap();
    let tool_res = send_tool
        .execute(tool_ctx, ToolCallId::from("call-1"), raw_args, updates)
        .await
        .expect("execute outbox_send tool");
    assert!(!tool_res.is_error);

    let after_tool = outbox
        .finalize_run_output(
            &explicit_ctx,
            Some("I already notified you via outbox_send."),
            4_000,
        )
        .expect("finalize after explicit outbox_send");
    assert_eq!(
        after_tool,
        FinalizeRunOutcome::AlreadySent { explicit_count: 1 }
    );
    let explicit_report = dispatcher
        .dispatch_due(&driver, 4_000)
        .await
        .expect("dispatch explicit send");
    assert_eq!(explicit_report.delivered, 1);
    assert_eq!(channel.deliveries().len(), 2);
    assert_eq!(
        channel.deliveries()[1].body,
        "Sent explicitly via outbox_send."
    );
}

#[tokio::test]
async fn quiet_hours_hold_and_merge_digests_but_deliver_urgent_and_approvals_immediately() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing.clone());
    let dispatcher = OutboxDispatcher::new(outbox.clone());

    let owner_dm = ThreadKey::new("feishu", "dm-owner");
    let t_config = shanghai_ms(2026, 12, 10, 22, 0);
    pairing
        .bind_owner("feishu", "owner", &owner_dm, true, t_config)
        .expect("bind owner");
    outbox
        .set_quiet_hours(
            QuietHoursConfig::new("23:00", "08:30", "Asia/Shanghai").expect("valid quiet hours"),
            t_config,
        )
        .expect("save quiet hours");

    let channel = Arc::new(ScriptedChannel::new("feishu"));
    let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

    let t_23_30 = shanghai_ms(2026, 12, 10, 23, 30);
    let t_02_00 = shanghai_ms(2026, 12, 11, 2, 0);
    let t_08_30 = shanghai_ms(2026, 12, 11, 8, 30);

    // Two Digest items during 23:00–08:30 Asia/Shanghai are held as HeldForQuietHours.
    let digest_1 = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::Digest,
                "2 flaky tests in order-checkout",
            )
            .with_title("Nightly CI")
            .with_workspace("svc-order")
            .with_topic_key("ci:nightly:flaky"),
            t_23_30,
        )
        .expect("enqueue digest 1");
    assert_eq!(digest_1.status, OutboxStatus::HeldForQuietHours);
    assert_eq!(digest_1.next_attempt_at_ms, t_08_30);

    let digest_2 = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::Digest,
                "Disk usage at 72% on staging-db",
            )
            .with_title("Staging Storage")
            .with_workspace("svc-order")
            .with_topic_key("disk:staging-db"),
            t_02_00,
        )
        .expect("enqueue digest 2");
    assert_eq!(digest_2.status, OutboxStatus::HeldForQuietHours);
    assert_eq!(digest_2.next_attempt_at_ms, t_08_30);

    // Urgent and ApprovalRequest at 02:00 bypass Quiet Hours and deliver immediately.
    let urgent = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::Urgent,
                "5xx error rate > 15% on prod",
            )
            .with_title("Prod Alert")
            .with_workspace("svc-order"),
            t_02_00,
        )
        .expect("enqueue urgent");
    assert_eq!(urgent.status, OutboxStatus::Pending);

    let approval = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::ApprovalRequest,
                "Approve rollback to v2.3?",
            )
            .with_approval_id("appr-1")
            .with_workspace("svc-order"),
            t_02_00,
        )
        .expect("enqueue approval");
    assert_eq!(approval.status, OutboxStatus::Pending);

    let night_report = dispatcher
        .dispatch_due(&driver, t_02_00)
        .await
        .expect("dispatch at 02:00");
    assert_eq!(night_report.delivered, 2);
    assert_eq!(night_report.merged_groups, 0);
    assert_eq!(channel.deliveries().len(), 2);
    assert_eq!(channel.deliveries()[0].level, OutboundLevel::Urgent);
    assert_eq!(
        channel.deliveries()[1].level,
        OutboundLevel::ApprovalRequest
    );
    assert_eq!(
        outbox
            .get_record(&digest_1.delivery_id)
            .unwrap()
            .unwrap()
            .status,
        OutboxStatus::HeldForQuietHours
    );
    assert_eq!(
        outbox
            .get_record(&digest_2.delivery_id)
            .unwrap()
            .unwrap()
            .status,
        OutboxStatus::HeldForQuietHours
    );

    // At 08:30 Asia/Shanghai, Quiet Hours end: the two Digests merge into 1 briefing delivery.
    let morning_report = dispatcher
        .dispatch_due(&driver, t_08_30)
        .await
        .expect("dispatch at 08:30");
    assert_eq!(morning_report.merged_groups, 1);
    assert_eq!(morning_report.merged_items, 2);
    assert_eq!(morning_report.delivered, 1);
    assert_eq!(channel.deliveries().len(), 3);

    let merged_delivery = &channel.deliveries()[2];
    assert_eq!(merged_delivery.level, OutboundLevel::Digest);
    assert_eq!(merged_delivery.workspace.as_deref(), Some("svc-order"));
    assert!(merged_delivery.body.contains("Nightly CI"));
    assert!(
        merged_delivery
            .body
            .contains("2 flaky tests in order-checkout")
    );
    assert!(merged_delivery.body.contains("Staging Storage"));
    assert!(
        merged_delivery
            .body
            .contains("Disk usage at 72% on staging-db")
    );

    let d1_after = outbox.get_record(&digest_1.delivery_id).unwrap().unwrap();
    let d2_after = outbox.get_record(&digest_2.delivery_id).unwrap().unwrap();
    assert_eq!(d1_after.status, OutboxStatus::Merged);
    assert_eq!(d2_after.status, OutboxStatus::Merged);
    assert_eq!(
        d1_after.merged_into_delivery_id.as_deref(),
        Some(merged_delivery.delivery_id.as_str())
    );
    assert_eq!(
        d2_after.merged_into_delivery_id.as_deref(),
        Some(merged_delivery.delivery_id.as_str())
    );
}

#[tokio::test]
async fn outbox_honors_retry_after_and_settles_local_retained_when_unpaired() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing.clone());
    let dispatcher = OutboxDispatcher::new(outbox.clone()).with_retry_policy(OutboxRetryPolicy {
        max_attempts: 3,
        base_backoff_ms: 1_000,
        max_backoff_ms: 30_000,
    });

    // 1. Unpaired default_owner_route settles directly to `OutboxStatus::LocalRetained` (never DeadLetter).
    assert_eq!(pairing.default_owner_route().expect("no route"), None);
    let unpaired_record = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::Urgent,
                "Local disk check needs review",
            ),
            10_000,
        )
        .expect("enqueue while unpaired");
    assert_eq!(unpaired_record.status, OutboxStatus::LocalRetained);
    assert_eq!(unpaired_record.target, None);

    let unpaired_conversational_ctx =
        RunOutboxContext::conversational(ThreadKey::new("unregistered-channel", "conv-1"))
            .with_target(OutboxTarget::DefaultOwner);
    let unpaired_auto = outbox
        .finalize_run_output(&unpaired_conversational_ctx, Some("Local summary"), 10_100)
        .expect("finalize while unpaired");
    assert!(matches!(
        unpaired_auto,
        FinalizeRunOutcome::AutoReplied { ref record }
            if record.status == OutboxStatus::LocalRetained
    ));

    // Explicit route whose channel plugin is not loaded in driver also settles to LocalRetained.
    let missing_channel_rec = outbox
        .enqueue(
            OutboxEnqueueRequest::to_thread(
                ThreadKey::new("unloaded-im", "dm-1"),
                OutboundLevel::Urgent,
                "No channel loaded",
            ),
            10_200,
        )
        .expect("enqueue for unloaded channel");
    assert_eq!(missing_channel_rec.status, OutboxStatus::Pending);

    let channel = Arc::new(ScriptedChannel::new("feishu"));
    let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

    let missing_report = dispatcher
        .dispatch_due(&driver, 10_200)
        .await
        .expect("dispatch missing channel");
    assert_eq!(missing_report.local_retained, 1);
    assert_eq!(missing_report.dead_lettered, 0);
    assert_eq!(
        outbox
            .get_record(&missing_channel_rec.delivery_id)
            .unwrap()
            .unwrap()
            .status,
        OutboxStatus::LocalRetained
    );

    // 2. Pair owner on `feishu` and verify `Retryable { retry_after_ms: Some(5000) }` schedules `now + 5000`.
    let owner_dm = ThreadKey::new("feishu", "dm-owner");
    pairing
        .bind_owner("feishu", "owner", &owner_dm, true, 20_000)
        .expect("bind owner");

    channel.push_outcome(Err(ChannelDeliveryError::Retryable {
        message: "429 Too Many Requests".to_owned(),
        retry_after_ms: Some(5_000),
    }));

    let retry_item = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::Urgent,
                "Deploy verification failed",
            ),
            20_000,
        )
        .expect("enqueue retry item");
    assert_eq!(retry_item.status, OutboxStatus::Pending);

    let first_attempt = dispatcher
        .dispatch_due(&driver, 20_000)
        .await
        .expect("first dispatch hits 429");
    assert_eq!(first_attempt.retried, 1);
    assert_eq!(first_attempt.delivered, 0);

    let after_429 = outbox.get_record(&retry_item.delivery_id).unwrap().unwrap();
    assert_eq!(after_429.status, OutboxStatus::Pending);
    assert_eq!(after_429.attempt_count, 1);
    assert_eq!(after_429.next_attempt_at_ms, 25_000);

    // Before `now + 5000`, item is not yet due.
    let early_dispatch = dispatcher
        .dispatch_due(&driver, 24_999)
        .await
        .expect("early dispatch");
    assert_eq!(early_dispatch.delivered, 0);
    assert_eq!(early_dispatch.retried, 0);

    // At `now + 5000`, item retries and delivers cleanly.
    let due_dispatch = dispatcher
        .dispatch_due(&driver, 25_000)
        .await
        .expect("due dispatch");
    assert_eq!(due_dispatch.delivered, 1);
    let delivered = outbox.get_record(&retry_item.delivery_id).unwrap().unwrap();
    assert_eq!(delivered.status, OutboxStatus::Delivered);
    assert_eq!(delivered.attempt_count, 2);
    assert_eq!(
        delivered.external_message_id.as_deref(),
        Some("feishu:msg-1")
    );

    // 3. Retryable without `retry_after_ms` uses exponential backoff (1s, 2s) and settles to DeadLetter at max_attempts (3).
    channel.push_outcome(Err(ChannelDeliveryError::retryable("net timeout 1", None)));
    channel.push_outcome(Err(ChannelDeliveryError::retryable("net timeout 2", None)));
    channel.push_outcome(Err(ChannelDeliveryError::retryable("net timeout 3", None)));

    let doomed = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Doomed delivery"),
            30_000,
        )
        .expect("enqueue doomed");
    dispatcher.dispatch_due(&driver, 30_000).await.unwrap();
    let attempt_1 = outbox.get_record(&doomed.delivery_id).unwrap().unwrap();
    assert_eq!(attempt_1.status, OutboxStatus::Pending);
    assert_eq!(attempt_1.next_attempt_at_ms, 31_000);

    dispatcher.dispatch_due(&driver, 31_000).await.unwrap();
    let attempt_2 = outbox.get_record(&doomed.delivery_id).unwrap().unwrap();
    assert_eq!(attempt_2.status, OutboxStatus::Pending);
    assert_eq!(attempt_2.next_attempt_at_ms, 33_000);

    let exhausted_report = dispatcher.dispatch_due(&driver, 33_000).await.unwrap();
    assert_eq!(exhausted_report.dead_lettered, 1);
    let dead = outbox.get_record(&doomed.delivery_id).unwrap().unwrap();
    assert_eq!(dead.status, OutboxStatus::DeadLetter);
    assert_eq!(dead.attempt_count, 3);
}

struct SlowBarrierChannel {
    channel_id: &'static str,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    invocations: AtomicUsize,
    abort_first: std::sync::atomic::AtomicBool,
}

impl SlowBarrierChannel {
    fn new(channel_id: &'static str, abort_first: bool) -> Self {
        Self {
            channel_id,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            invocations: AtomicUsize::new(0),
            abort_first: std::sync::atomic::AtomicBool::new(abort_first),
        }
    }
}

#[async_trait]
impl ChannelPlugin for SlowBarrierChannel {
    type Options = ();

    fn channel_id(&self) -> &str {
        self.channel_id
    }

    async fn deliver(
        &self,
        _item: OutboundDelivery,
        _signal: AbortSignal,
    ) -> Result<OutboundReceipt, ChannelDeliveryError> {
        let call_num = self.invocations.fetch_add(1, Ordering::SeqCst) + 1;
        if self.abort_first.swap(false, Ordering::SeqCst) {
            return Err(ChannelDeliveryError::Aborted);
        }
        let release_wait = self.release.notified();
        tokio::pin!(release_wait);
        release_wait.as_mut().enable();
        self.entered.notify_waiters();
        release_wait.await;
        Ok(OutboundReceipt::with_message_id(format!(
            "{}:slow-{call_num}",
            self.channel_id
        )))
    }
}

#[tokio::test]
async fn concurrent_dispatch_due_never_double_delivers_slow_pending_item_and_restores_aborted() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing.clone());

    let owner_dm = ThreadKey::new("feishu", "dm-owner");
    pairing
        .bind_owner("feishu", "owner", &owner_dm, true, 1_000)
        .expect("bind owner");

    let slow_channel = Arc::new(SlowBarrierChannel::new("feishu", true));
    let driver =
        Arc::new(ChannelPluginDriver::new(vec![slow_channel.clone()]).expect("build slow driver"));

    let item = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Single delivery only"),
            10_000,
        )
        .expect("enqueue item");

    // 1. `ChannelDeliveryError::Aborted` restores item to `Pending` at `now_ms` with `attempt_count == 0`.
    let aborted_report = outbox
        .dispatch_due(&driver, 10_500)
        .await
        .expect("aborted dispatch");
    assert_eq!(aborted_report.delivered, 0);
    let after_abort = outbox.get_record(&item.delivery_id).unwrap().unwrap();
    assert_eq!(after_abort.status, OutboxStatus::Pending);
    assert_eq!(after_abort.attempt_count, 0);
    assert_eq!(after_abort.next_attempt_at_ms, 10_500);

    // 2. Two concurrent `dispatch_due` calls while `deliver` is suspended across `.await`
    //    must claim and deliver the item strictly ONCE.
    let entered_wait = slow_channel.entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    let dispatcher_a = OutboxDispatcher::new(outbox.clone());
    let driver_a = Arc::clone(&driver);
    let handle_a = tokio::spawn(async move { dispatcher_a.dispatch_due(&driver_a, 11_000).await });

    entered_wait.await;

    let dispatcher_b = OutboxDispatcher::new(outbox.clone());
    let report_b = dispatcher_b
        .dispatch_due(&driver, 11_000)
        .await
        .expect("concurrent second dispatch_due");
    assert_eq!(
        report_b.delivered, 0,
        "concurrent dispatch_due must not double-deliver leased in-flight item"
    );

    slow_channel.release.notify_waiters();
    let report_a = handle_a
        .await
        .expect("join first dispatch_due")
        .expect("first dispatch_due result");
    assert_eq!(report_a.delivered, 1);

    // Total invocations: 1 aborted + 1 delivered = 2 (never 3).
    assert_eq!(slow_channel.invocations.load(Ordering::SeqCst), 2);
    let settled = outbox.get_record(&item.delivery_id).unwrap().unwrap();
    assert_eq!(settled.status, OutboxStatus::Delivered);
    assert_eq!(settled.attempt_count, 1);
}

#[test]
fn outbox_persists_and_roundtrips_outbound_attachments() {
    use pi_plugin::channel::{OutboundAttachment, OutboundAttachmentKind};

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing.clone());

    let owner_dm = ThreadKey::new("local-webhook", "owner-dm");
    pairing
        .bind_owner("local-webhook", "owner", &owner_dm, true, 1_000)
        .expect("bind owner");

    let attachments = vec![
        OutboundAttachment {
            name: "diagram.png".to_owned(),
            path: "/tmp/diagram.png".to_owned(),
            mime_type: Some("image/png".to_owned()),
            kind: OutboundAttachmentKind::Image,
        },
        OutboundAttachment {
            name: "trace.log".to_owned(),
            path: "/tmp/trace.log".to_owned(),
            mime_type: Some("text/plain".to_owned()),
            kind: OutboundAttachmentKind::File,
        },
    ];

    let delivery = OutboundDelivery::new(
        "del-attach-1",
        owner_dm.clone(),
        OutboundLevel::DirectReply,
        "See attached diagram and trace.",
    )
    .with_reply_to_message_id("msg-origin-1")
    .with_attachments(attachments.clone());

    let req = OutboxEnqueueRequest::from(delivery.clone());
    assert_eq!(req.attachments, attachments);

    let enqueued = outbox
        .enqueue(
            OutboxEnqueueRequest::to_thread(
                owner_dm,
                OutboundLevel::DirectReply,
                "See attached diagram and trace.",
            )
            .with_delivery_id("del-attach-1")
            .with_reply_to_message_id("msg-origin-1")
            .with_attachments(attachments.clone()),
            2_000,
        )
        .expect("enqueue with attachments");
    assert_eq!(enqueued.attachments, attachments);

    let reloaded = outbox
        .get_record("del-attach-1")
        .expect("get_record")
        .expect("record exists");
    assert_eq!(reloaded.attachments, attachments);
    assert_eq!(reloaded.to_outbound_delivery(), Some(delivery));
}

#[tokio::test]
async fn outbox_send_and_channel_thread_context_tools_roundtrip_and_respect_thread_lock() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing);

    let webhook = Arc::new(
        LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("test-secret-123"))
            .expect("build webhook plugin"),
    );
    let oncall_thread = ThreadKey::thread("local-webhook", "group-oncall", "topic-7");
    webhook.seed_thread_context(
        oncall_thread.clone(),
        vec![ThreadContextMessage {
            external_message_id: "m-1".to_owned(),
            sender: ChannelPrincipal::new("bob").with_display_name("Bob"),
            text: "Checkout service is throwing 502s since 10:12".to_owned(),
            timestamp_ms: Some(1_700_000_000_000),
        }],
    );
    let driver = Arc::new(ChannelPluginDriver::new(vec![webhook]).expect("build driver"));

    let locked_ctx = RunOutboxContext::conversational(oncall_thread.clone());
    let ctx_tool =
        ChannelThreadContextTool::new(Arc::clone(&driver)).with_locked_thread(oncall_thread);

    let (_abort, signal) = AbortHandle::new();
    let tool_ctx = ToolContext::standalone(signal.clone())
        .with_env(Environment::empty().with_extension(locked_ctx.clone()));
    let (updates, _rx) = ToolUpdateSink::channel();
    let ok_args =
        pi_core::json::parse_raw_value(&serde_json::to_vec(&json!({ "limit": 5 })).unwrap())
            .unwrap();
    let history_res = ctx_tool
        .execute(tool_ctx, ToolCallId::from("ctx-1"), ok_args, updates)
        .await
        .expect("read own thread context");
    assert!(!history_res.is_error);
    let rendered = format!("{:?}", history_res.content);
    assert!(rendered.contains("Checkout service is throwing 502s since 10:12"));

    // When locked to bound thread, attempting to read a different conversation's history must be denied.
    let tool_ctx_cross = ToolContext::standalone(signal.clone())
        .with_env(Environment::empty().with_extension(locked_ctx));
    let (updates2, _rx2) = ToolUpdateSink::channel();
    let cross_args = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "channel_id": "local-webhook",
            "conversation_id": "private-owner-dm"
        }))
        .unwrap(),
    )
    .unwrap();
    let denied = ctx_tool
        .execute(
            tool_ctx_cross,
            ToolCallId::from("ctx-2"),
            cross_args,
            updates2,
        )
        .await;
    assert!(
        denied.is_err(),
        "locked channel_thread_context must not read thread context outside its bound thread"
    );

    // Pair owner's private DM as `default_owner_route`.
    let owner_dm = ThreadKey::new("local-webhook", "private-owner-dm");
    outbox
        .pairing()
        .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
        .expect("bind owner route");

    let send_tool = OutboxSendTool::new(outbox.clone());

    // Owner background run calling `OutboxSendTool` routes to `default_owner_route` with attachments.
    let owner_ctx = RunOutboxContext::silent_unless_actionable()
        .with_workspace("svc-checkout")
        .with_now_ms(2_000);
    let (owner_updates, _owner_rx) = ToolUpdateSink::channel();
    let owner_send_args = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "level": "urgent",
            "title": "Checkout 502 spike",
            "body": "Upstream pool exhausted.",
            "topic_key": "checkout:502",
            "attachments": [{
                "name": "diff-summary",
                "summary": "2 files changed",
                "reference": "pi/fix-pool"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let owner_res = send_tool
        .execute(
            ToolContext::standalone(signal)
                .with_env(Environment::empty().with_extension(owner_ctx.clone())),
            ToolCallId::from("send-owner-1"),
            owner_send_args,
            owner_updates,
        )
        .await
        .expect("owner outbox_send");
    assert!(!owner_res.is_error);
    assert_eq!(owner_ctx.explicit_send_count(), 1);

    let records = outbox.list_records().expect("list records");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].target.as_ref(), Some(&owner_dm));
    assert!(records[0].body.contains("diff-summary"));
}

#[tokio::test]
async fn outbox_send_validates_outbound_attachment_fence_and_blocks_symlinks() {
    use pi_plugin::channel::{OutboundAttachment, OutboundAttachmentKind};
    use std::io::Write;

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let agent_dir = sandbox.path().join("agent");
    let dir = PrivateDaemonDir::open(&agent_dir).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing);

    let owner_dm = ThreadKey::new("local-webhook", "owner-dm");
    outbox
        .pairing()
        .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
        .expect("bind owner route");

    let ws_root = sandbox.path().join("workspace");
    std::fs::create_dir_all(&ws_root).expect("create workspace dir");

    // Create a valid PNG inside the allowed workspace root.
    let valid_png = ws_root.join("chart.png");
    let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    std::fs::write(&valid_png, png_bytes).expect("write valid png");

    // Create a valid regular file inside the allowed workspace root.
    let valid_log = ws_root.join("report.txt");
    std::fs::write(&valid_log, b"all checks green\n").expect("write valid txt");

    let send_tool = OutboxSendTool::new(outbox.clone());
    let (_abort, signal) = AbortHandle::new();

    // 1. Owner passing symlink escapes, sensitive files, empty file, oversized image/file,
    //    or 9 attachments must all fail closed with 0 outbox_items rows inserted.
    let owner_ctx = RunOutboxContext::conversational(owner_dm.clone())
        .with_allowed_attachment_roots(vec![ws_root.clone()])
        .with_agent_dir(agent_dir.clone())
        .with_now_ms(2_100);

    let outside_dir = sandbox.path().join("outside");
    let fake_ssh = outside_dir.join(".ssh");
    std::fs::create_dir_all(&fake_ssh).expect("create fake .ssh");
    let ssh_key = fake_ssh.join("id_rsa");
    std::fs::write(&ssh_key, b"PRIVATE KEY MATERIAL").expect("write fake id_rsa");

    let fake_aws = outside_dir.join(".aws");
    std::fs::create_dir_all(&fake_aws).expect("create fake .aws");
    let aws_creds = fake_aws.join("credentials");
    std::fs::write(&aws_creds, b"[default]\naws_secret_access_key=xxx").expect("write aws");

    let channels_json = agent_dir.join("channels.json");
    std::fs::write(&channels_json, b"{\"secret\":\"x\"}").expect("write channels.json");
    let auth_json = agent_dir.join("auth.json");
    std::fs::write(&auth_json, b"{\"token\":\"y\"}").expect("write auth.json");
    let mcp_auth_json = agent_dir.join("mcp-auth.json");
    std::fs::write(&mcp_auth_json, b"{\"token\":\"z\"}").expect("write mcp-auth.json");
    let state_db = dir.state_db_path();

    let ws_dotenv = ws_root.join(".env");
    std::fs::write(&ws_dotenv, b"API_KEY=secret").expect("write .env");
    let ws_dotenv_prod = ws_root.join(".env.production");
    std::fs::write(&ws_dotenv_prod, b"API_KEY=prod-secret").expect("write .env.production");

    let outside_plain = outside_dir.join("notes.txt");
    std::fs::write(&outside_plain, b"outside root file").expect("write outside file");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&ssh_key, ws_root.join("link_ssh.txt")).expect("symlink ssh");
        symlink(&aws_creds, ws_root.join("link_aws.txt")).expect("symlink aws");
        symlink(&channels_json, ws_root.join("link_channels.txt")).expect("symlink channels");
        symlink(&auth_json, ws_root.join("link_auth.txt")).expect("symlink auth");
        symlink(&mcp_auth_json, ws_root.join("link_mcp_auth.txt")).expect("symlink mcp-auth");
        symlink(&state_db, ws_root.join("link_state_db.txt")).expect("symlink state.db");
        symlink(&outside_plain, ws_root.join("link_outside.txt")).expect("symlink outside");
    }

    let empty_file = ws_root.join("empty.png");
    std::fs::write(&empty_file, b"").expect("write empty file");

    let huge_image = ws_root.join("huge.png");
    {
        let mut f = std::fs::File::create(&huge_image).expect("create huge png");
        f.write_all(png_bytes).expect("write png header");
        f.set_len(MAX_OUTBOUND_IMAGE_BYTES + 1)
            .expect("extend huge png past 10 MiB");
    }

    let huge_file = ws_root.join("huge.bin");
    {
        let mut f = std::fs::File::create(&huge_file).expect("create huge bin");
        f.write_all(b"DATA").expect("write bin header");
        f.set_len(MAX_OUTBOUND_FILE_BYTES + 1)
            .expect("extend huge file past 30 MiB");
    }

    let mut blocked_paths = vec![
        ws_root.clone(),
        ws_dotenv.clone(),
        ws_dotenv_prod.clone(),
        empty_file.clone(),
        huge_image.clone(),
        huge_file.clone(),
        outside_plain.clone(),
        channels_json.clone(),
        auth_json.clone(),
        mcp_auth_json.clone(),
        state_db.clone(),
    ];
    #[cfg(unix)]
    blocked_paths.extend([
        ws_root.join("link_ssh.txt"),
        ws_root.join("link_aws.txt"),
        ws_root.join("link_channels.txt"),
        ws_root.join("link_auth.txt"),
        ws_root.join("link_mcp_auth.txt"),
        ws_root.join("link_state_db.txt"),
        ws_root.join("link_outside.txt"),
    ]);

    for (idx, blocked_path) in blocked_paths.iter().enumerate() {
        let (u, _rx) = ToolUpdateSink::channel();
        let args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "urgent",
                "body": "Attempting blocked attachment",
                "attachments": [{
                    "name": format!("blocked-{idx}"),
                    "path": blocked_path.to_string_lossy()
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let res = send_tool
            .execute(
                ToolContext::standalone(signal.clone())
                    .with_env(Environment::empty().with_extension(owner_ctx.clone())),
                ToolCallId::from(format!("owner-blocked-{idx}")),
                args,
                u,
            )
            .await;
        assert!(
            res.is_err(),
            "expected blocked attachment {} to fail closed",
            blocked_path.display()
        );
    }

    // 9 attachments (> MAX_OUTBOUND_ATTACHMENTS = 8) must fail closed.
    let nine_attachments: Vec<serde_json::Value> = (0..9)
        .map(|i| {
            json!({
                "name": format!("chart-{i}.png"),
                "path": valid_png.to_string_lossy()
            })
        })
        .collect();
    let (u9, _rx9) = ToolUpdateSink::channel();
    let nine_args = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "level": "digest",
            "body": "Too many attachments",
            "attachments": nine_attachments
        }))
        .unwrap(),
    )
    .unwrap();
    let nine_res = send_tool
        .execute(
            ToolContext::standalone(signal.clone())
                .with_env(Environment::empty().with_extension(owner_ctx.clone())),
            ToolCallId::from("owner-nine"),
            nine_args,
            u9,
        )
        .await;
    assert!(
        nine_res.is_err(),
        "9 attachments must be rejected (max {MAX_OUTBOUND_ATTACHMENTS})"
    );

    assert_eq!(
        outbox.list_records().expect("list records").len(),
        0,
        "all rejected owner sends must leave 0 outbox_items rows"
    );

    // Also verify explicit sensitive denylist works even when agent_dir is None and
    // sensitive filenames appear inside an allowed root.
    let ws_auth = ws_root.join("auth.json");
    std::fs::write(&ws_auth, b"{}").expect("write ws auth.json");
    let ws_mcp_auth = ws_root.join("mcp-auth.json");
    std::fs::write(&ws_mcp_auth, b"{}").expect("write ws mcp-auth.json");
    let ws_channels = ws_root.join("channels.json");
    std::fs::write(&ws_channels, b"{}").expect("write ws channels.json");
    let ws_daemon_dir = ws_root.join("daemon");
    std::fs::create_dir_all(&ws_daemon_dir).expect("create ws daemon dir");
    let ws_state_db = ws_daemon_dir.join("state.db");
    std::fs::write(&ws_state_db, b"sqlite").expect("write ws daemon/state.db");
    for sensitive in [&ws_auth, &ws_mcp_auth, &ws_channels, &ws_state_db] {
        assert!(
            validate_outbound_attachment_path(
                sensitive.to_str().unwrap(),
                "secret",
                std::slice::from_ref(&ws_root),
                None,
            )
            .is_err(),
            "sensitive path {} must be denied even with agent_dir = None",
            sensitive.display()
        );
    }

    // Verify 15 MiB non-image file succeeds (<= 30 MiB) while 11 MiB PNG renamed to `.bin`
    // still fails the 10 MiB image cap via magic-header sniffing, and `<agent_dir>/daemon/attachments`
    // is allowed when explicitly rooted.
    let medium_file = ws_root.join("archive.bin");
    {
        let mut f = std::fs::File::create(&medium_file).expect("create medium bin");
        f.write_all(b"ARCHIVE").expect("write header");
        f.set_len(15 * 1024 * 1024).expect("set 15 MiB length");
    }
    let validated_medium = validate_outbound_attachment_path(
        medium_file.to_str().unwrap(),
        "archive.bin",
        std::slice::from_ref(&ws_root),
        Some(&agent_dir),
    )
    .expect("15 MiB regular file must pass 30 MiB file cap");
    assert_eq!(validated_medium.kind, OutboundAttachmentKind::File);

    let disguised_png = ws_root.join("disguised.bin");
    {
        let mut f = std::fs::File::create(&disguised_png).expect("create disguised png");
        f.write_all(png_bytes).expect("write png magic");
        f.set_len(MAX_OUTBOUND_IMAGE_BYTES + 1)
            .expect("extend past 10 MiB");
    }
    assert!(
        validate_outbound_attachment_path(
            disguised_png.to_str().unwrap(),
            "disguised.bin",
            std::slice::from_ref(&ws_root),
            Some(&agent_dir),
        )
        .is_err(),
        "PNG magic bytes must enforce the 10 MiB image cap regardless of extension"
    );

    let staged_dir = agent_dir.join("daemon").join("attachments").join("ch1");
    std::fs::create_dir_all(&staged_dir).expect("create staged attachments dir");
    let staged_png = staged_dir.join("in.png");
    std::fs::write(&staged_png, png_bytes).expect("write staged png");
    let validated_staged = validate_outbound_attachment_path(
        staged_png.to_str().unwrap(),
        "in.png",
        &[agent_dir.join("daemon").join("attachments")],
        Some(&agent_dir),
    )
    .expect("staged file under <agent_dir>/daemon/attachments must be permitted");
    assert_eq!(validated_staged.kind, OutboundAttachmentKind::Image);

    // Verify Owner with no configured allowed_attachment_roots fails closed.
    let no_roots_ctx = RunOutboxContext::conversational(owner_dm.clone()).with_now_ms(2_150);
    assert!(
        outbox
            .enqueue_for_run(
                &no_roots_ctx,
                OutboxEnqueueRequest::to_thread(
                    owner_dm.clone(),
                    OutboundLevel::Urgent,
                    "no roots",
                )
                .with_attachments(vec![OutboundAttachment {
                    name: "chart.png".to_owned(),
                    path: valid_png.to_string_lossy().into_owned(),
                    mime_type: Some("image/png".to_owned()),
                    kind: OutboundAttachmentKind::Image,
                }]),
                2_150,
            )
            .is_err(),
        "Owner with empty allowed_attachment_roots must fail closed"
    );

    // 3. Owner sending a valid PNG + valid text file inside allowed roots succeeds,
    //    persists canonical OutboundAttachment entries, and OutboxRecord::to_outbound_delivery carries them.
    let (ok_u, _ok_rx) = ToolUpdateSink::channel();
    let ok_args = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "level": "urgent",
            "title": "Latency chart",
            "body": "Attached chart and diagnostic log.",
            "attachments": [
                { "name": "chart.png", "path": valid_png.to_string_lossy() },
                { "name": "report.txt", "path": valid_log.to_string_lossy() }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let ok_res = send_tool
        .execute(
            ToolContext::standalone(signal)
                .with_env(Environment::empty().with_extension(owner_ctx)),
            ToolCallId::from("owner-valid-attach"),
            ok_args,
            ok_u,
        )
        .await
        .expect("valid owner attachment send must succeed");
    assert!(!ok_res.is_error);

    let records = outbox.list_records().expect("list persisted records");
    assert_eq!(records.len(), 1);
    let canonical_png = std::fs::canonicalize(&valid_png)
        .expect("canonical png")
        .to_string_lossy()
        .into_owned();
    let canonical_log = std::fs::canonicalize(&valid_log)
        .expect("canonical txt")
        .to_string_lossy()
        .into_owned();
    let expected_attachments = vec![
        OutboundAttachment {
            name: "chart.png".to_owned(),
            path: canonical_png,
            mime_type: Some("image/png".to_owned()),
            kind: OutboundAttachmentKind::Image,
        },
        OutboundAttachment {
            name: "report.txt".to_owned(),
            path: canonical_log,
            mime_type: Some("text/plain".to_owned()),
            kind: OutboundAttachmentKind::File,
        },
    ];
    assert_eq!(records[0].attachments, expected_attachments);
    let delivery = records[0]
        .to_outbound_delivery()
        .expect("to_outbound_delivery");
    assert_eq!(delivery.attachments, expected_attachments);
}
