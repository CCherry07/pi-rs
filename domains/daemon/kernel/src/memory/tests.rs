use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_plugin::AbortSignal;
use pi_plugin::channel::{
    ChannelDeliveryError, ChannelPlugin, ChannelPluginDriver, OutboundDelivery, OutboundLevel,
    OutboundReceipt, ThreadKey,
};

use super::*;
use crate::{
    DaemonStore, DurableOutbox, OutboxDispatcher, OutboxEnqueueRequest, OutboxRetryPolicy,
    OutboxStatus, PairingService, PrivateDaemonDir,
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

#[test]
fn recent_notifications_prompt_includes_checkpoint_and_caps_under_3500_bytes_truncating_oldest_first()
 {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing);

    let now_ms = 1_750_000_000_000_i64;
    let since_ms = now_ms - NOTIFICATION_LEDGER_WINDOW_MS;

    assert_eq!(
        outbox.recent_notifications_prompt(Some("svc-order"), since_ms),
        None
    );

    outbox
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "svc-order",
            "Triggered canary rollout v2.4.1 on staging.",
            Some("canary error rate < 0.1% after 15m soak".to_owned()),
            now_ms - 60_000,
        ))
        .expect("save task checkpoint");

    // Expired (>48h old) notification must be excluded.
    outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(
                OutboundLevel::Urgent,
                "Ancient incident from 3 days ago",
            )
            .with_workspace("svc-order")
            .with_topic_key("ancient-incident"),
            since_ms - 1_000,
        )
        .expect("enqueue expired notification");

    // Enqueue 40 verbose notifications across the last 48h to exceed 3,500 bytes.
    for idx in 0..40_i64 {
        outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    if idx % 2 == 0 {
                        OutboundLevel::Digest
                    } else {
                        OutboundLevel::Urgent
                    },
                    format!(
                        "Detailed diagnostic finding #{idx:02} 🚨 支付网关延迟异常: upstream payment latency p99 remained elevated across shard-{} during soak check.",
                        idx % 4
                    ),
                )
                .with_title(format!("Finding #{idx:02}"))
                .with_workspace("svc-order")
                .with_topic_key(format!("topic-entry-{idx:02}")),
                since_ms + (idx + 1) * 60_000,
            )
            .expect("enqueue recent notification");
    }

    let prompt = outbox
        .recent_notifications_prompt(Some("svc-order"), since_ms)
        .expect("non-empty anti-nag prompt");
    assert!(
        prompt.len() < MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES,
        "recent_notifications_prompt must stay strictly < 3500 bytes, got {}",
        prompt.len()
    );
    assert!(prompt.contains("Triggered canary rollout v2.4.1 on staging."));
    assert!(prompt.contains("canary error rate < 0.1% after 15m soak"));
    assert!(!prompt.contains("ancient-incident"));
    // Newest entries preserved while oldest entries truncated first.
    assert!(
        prompt.contains("topic-entry-39"),
        "newest notification must be retained: {prompt}"
    );
    assert!(
        !prompt.contains("topic-entry-00"),
        "oldest notification must be truncated first when over 3,500-byte cap: {prompt}"
    );
}

#[tokio::test]
async fn dead_lettered_items_are_evicted_from_notification_log_so_re_alerts_are_not_suppressed() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing.clone());
    let dispatcher = OutboxDispatcher::new(outbox.clone()).with_retry_policy(OutboxRetryPolicy {
        max_attempts: 2,
        base_backoff_ms: 1_000,
        max_backoff_ms: 10_000,
    });

    let owner_dm = ThreadKey::new("feishu", "dm-owner");
    pairing
        .bind_owner("feishu", "owner", &owner_dm, true, 1_000)
        .expect("bind owner");

    let channel = Arc::new(ScriptedChannel::new("feishu"));
    let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

    let perm_item = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Primary DB down")
                .with_workspace("svc-order")
                .with_topic_key("db:primary-down"),
            5_000,
        )
        .expect("enqueue permanent-fail item");
    let retry_item = outbox
        .enqueue(
            OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Redis cluster down")
                .with_workspace("svc-order")
                .with_topic_key("redis:cluster-down"),
            5_100,
        )
        .expect("enqueue retry-exhaust item");

    // While queued/pending, anti-nag ledger sees both topics.
    let initial_prompt = outbox
        .recent_notifications_prompt(Some("svc-order"), 0)
        .expect("queued items initially visible");
    assert!(initial_prompt.contains("db:primary-down"));
    assert!(initial_prompt.contains("redis:cluster-down"));

    // Item 1 fails permanently; Item 2 fails retryably twice and hits `max_attempts = 2` -> DeadLetter.
    channel.push_outcome(Err(ChannelDeliveryError::permanent("bot kicked from chat")));
    channel.push_outcome(Err(ChannelDeliveryError::retryable(
        "503 gateway",
        Some(500),
    )));
    channel.push_outcome(Err(ChannelDeliveryError::retryable(
        "503 gateway",
        Some(500),
    )));

    let r1 = dispatcher.dispatch_due(&driver, 5_100).await.unwrap();
    assert_eq!(r1.dead_lettered, 1);
    assert_eq!(r1.retried, 1);

    let r2 = dispatcher.dispatch_due(&driver, 5_600).await.unwrap();
    assert_eq!(r2.dead_lettered, 1);

    assert_eq!(
        outbox
            .get_record(&perm_item.delivery_id)
            .unwrap()
            .unwrap()
            .status,
        OutboxStatus::DeadLetter
    );
    assert_eq!(
        outbox
            .get_record(&retry_item.delivery_id)
            .unwrap()
            .unwrap()
            .status,
        OutboxStatus::DeadLetter
    );

    // Once dead-lettered (never delivered to owner), neither topic may remain in the 48h anti-nag prompt.
    assert_eq!(
        outbox.recent_notifications_prompt(Some("svc-order"), 0),
        None,
        "dead-lettered notifications must be evicted from notification_log"
    );
}
