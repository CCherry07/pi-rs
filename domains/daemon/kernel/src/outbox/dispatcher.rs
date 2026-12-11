use pi_plugin::AbortSignal;
use pi_plugin::channel::{
    ChannelDeliveryError, ChannelPluginDriver, OutboundAttachment, OutboundLevel, ThreadKey,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::quiet_hours::quiet_hours_in_conn;
use super::tools::MAX_OUTBOUND_ATTACHMENTS;
use super::{
    DurableOutbox, OUTBOX_SELECT_COLUMNS, OutboxRecord, OutboxStatus, decode_outbox_row,
    format_merged_digest_body, insert_outbox_record_in_tx,
};
use crate::DaemonError;
use crate::memory::reported::delete_notification_log_for_delivery_in_tx;
use crate::storage::classify_sqlite_error;

const DEFAULT_OUTBOX_LEASE_TTL_MS: i64 = 60_000;

/// Exponential backoff configuration used by [`OutboxDispatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxRetryPolicy {
    pub max_attempts: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for OutboxRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_backoff_ms: 1_000,
            max_backoff_ms: 60_000,
        }
    }
}

impl OutboxRetryPolicy {
    fn next_delay_ms(self, attempt_num: u32, retry_after_ms: Option<u64>) -> u64 {
        if let Some(explicit_ms) = retry_after_ms {
            return explicit_ms;
        }
        let shift = attempt_num.saturating_sub(1).min(20);
        let factor = 1_u64 << shift;
        self.base_backoff_ms
            .saturating_mul(factor)
            .min(self.max_backoff_ms)
    }
}

/// Summary counters returned by [`OutboxDispatcher::dispatch_due`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchReport {
    pub merged_groups: usize,
    pub merged_items: usize,
    pub delivered: usize,
    pub retried: usize,
    pub local_retained: usize,
    pub dead_lettered: usize,
}

/// Asynchronous Outbox delivery worker routing due items through [`ChannelPluginDriver`].
#[derive(Debug, Clone)]
pub struct OutboxDispatcher {
    outbox: DurableOutbox,
    retry_policy: OutboxRetryPolicy,
    lease_ttl_ms: i64,
}

impl OutboxDispatcher {
    pub fn new(outbox: DurableOutbox) -> Self {
        Self {
            outbox,
            retry_policy: OutboxRetryPolicy::default(),
            lease_ttl_ms: DEFAULT_OUTBOX_LEASE_TTL_MS,
        }
    }

    pub fn with_retry_policy(mut self, retry_policy: OutboxRetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    pub fn with_lease_ttl_ms(mut self, lease_ttl_ms: i64) -> Self {
        self.lease_ttl_ms = lease_ttl_ms.max(1);
        self
    }

    pub fn outbox(&self) -> &DurableOutbox {
        &self.outbox
    }

    pub fn retry_policy(&self) -> OutboxRetryPolicy {
        self.retry_policy
    }

    pub async fn dispatch_due(
        &self,
        driver: &ChannelPluginDriver,
        now_ms: i64,
    ) -> Result<DispatchReport, DaemonError> {
        let (_abort, signal) = pi_plugin::AbortHandle::new();
        self.dispatch_due_with_signal(driver, now_ms, signal).await
    }

    pub async fn dispatch_due_with_signal(
        &self,
        driver: &ChannelPluginDriver,
        now_ms: i64,
        signal: AbortSignal,
    ) -> Result<DispatchReport, DaemonError> {
        let mut report = self.release_and_merge_quiet_hours_due(now_ms)?;
        let (claim_token, due_pending) = self.claim_due_pending(now_ms)?;

        for (idx, record) in due_pending.iter().enumerate() {
            if signal.is_aborted() {
                self.restore_aborted_claims(&claim_token, &due_pending[idx..], now_ms)?;
                break;
            }
            let Some(delivery) = record.to_outbound_delivery() else {
                self.mark_local_retained(&record.delivery_id, &claim_token, None, now_ms)?;
                report.local_retained += 1;
                continue;
            };

            match driver.deliver(delivery, signal.child()).await {
                Ok(receipt) => {
                    let delivered_at = receipt.delivered_at_ms.unwrap_or(now_ms);
                    self.mark_delivered(
                        &record.delivery_id,
                        &claim_token,
                        record.attempt_count.saturating_add(1),
                        delivered_at,
                        receipt.external_message_id.as_deref(),
                        now_ms,
                    )?;
                    report.delivered += 1;
                }
                Err(ChannelDeliveryError::UnknownChannel { channel_id }) => {
                    self.mark_local_retained(
                        &record.delivery_id,
                        &claim_token,
                        Some(&format!("no active channel registered for {channel_id}")),
                        now_ms,
                    )?;
                    report.local_retained += 1;
                }
                Err(ChannelDeliveryError::Aborted) => {
                    self.restore_aborted_claims(&claim_token, &due_pending[idx..], now_ms)?;
                    break;
                }
                Err(ChannelDeliveryError::Permanent { message }) => {
                    self.mark_dead_letter(
                        &record.delivery_id,
                        &claim_token,
                        record.attempt_count.saturating_add(1),
                        &message,
                        now_ms,
                    )?;
                    report.dead_lettered += 1;
                }
                Err(ChannelDeliveryError::Retryable {
                    message,
                    retry_after_ms,
                }) => {
                    let next_attempts = record.attempt_count.saturating_add(1);
                    let max_attempts = self.retry_policy.max_attempts.max(1);
                    if next_attempts >= max_attempts {
                        self.mark_dead_letter(
                            &record.delivery_id,
                            &claim_token,
                            next_attempts,
                            &message,
                            now_ms,
                        )?;
                        report.dead_lettered += 1;
                    } else {
                        let delay_ms = self
                            .retry_policy
                            .next_delay_ms(next_attempts, retry_after_ms);
                        let next_attempt_at_ms =
                            now_ms.saturating_add(i64::try_from(delay_ms).unwrap_or(i64::MAX));
                        self.schedule_retry(
                            &record.delivery_id,
                            &claim_token,
                            next_attempts,
                            next_attempt_at_ms,
                            &message,
                            now_ms,
                        )?;
                        report.retried += 1;
                    }
                }
            }
        }

        Ok(report)
    }

    fn release_and_merge_quiet_hours_due(
        &self,
        now_ms: i64,
    ) -> Result<DispatchReport, DaemonError> {
        self.outbox.store().with_immediate_tx(|tx| {
            let mut report = DispatchReport::default();
            let quiet = quiet_hours_in_conn(tx)?;
            if quiet.active_window_end_ms(now_ms)?.is_some() {
                return Ok(report);
            }

            let held_items = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {OUTBOX_SELECT_COLUMNS}
                         FROM outbox_items
                         WHERE status = 'held_for_quiet_hours'
                           AND next_attempt_at_ms <= ?1
                         ORDER BY seq ASC"
                    ))
                    .map_err(classify_sqlite_error)?;
                let mut rows = stmt.query(params![now_ms]).map_err(classify_sqlite_error)?;
                let mut items = Vec::new();
                while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                    items.push(decode_outbox_row(row)?);
                }
                items
            };

            if held_items.is_empty() {
                return Ok(report);
            }

            type QuietMergeGroupKey = (Option<ThreadKey>, Option<String>);
            let mut groups: Vec<(QuietMergeGroupKey, Vec<OutboxRecord>)> = Vec::new();
            for item in held_items {
                let key = (item.target.clone(), item.workspace.clone());
                if let Some((_, bucket)) = groups.iter_mut().find(|(existing, _)| existing == &key)
                {
                    bucket.push(item);
                } else {
                    groups.push((key, vec![item]));
                }
            }

            for ((target, workspace), group) in groups {
                if group.len() == 1 {
                    let single = &group[0];
                    if target.is_none() {
                        tx.execute(
                            "UPDATE outbox_items
                             SET status = 'local_retained',
                                 updated_at_ms = ?1
                             WHERE delivery_id = ?2",
                            params![now_ms, single.delivery_id],
                        )
                        .map_err(classify_sqlite_error)?;
                        report.local_retained += 1;
                    } else {
                        tx.execute(
                            "UPDATE outbox_items
                             SET status = 'pending',
                                 next_attempt_at_ms = ?1,
                                 updated_at_ms = ?1
                             WHERE delivery_id = ?2",
                            params![now_ms, single.delivery_id],
                        )
                        .map_err(classify_sqlite_error)?;
                    }
                    continue;
                }

                report.merged_groups += 1;
                report.merged_items += group.len();

                let merged_id = Uuid::now_v7().to_string();
                let merged_title = match workspace.as_deref() {
                    Some(ws) => format!("Quiet Hours Digest ({ws} — {} items)", group.len()),
                    None => format!("Quiet Hours Digest ({} items)", group.len()),
                };
                let merged_body = format_merged_digest_body(&group);
                let merged_status = if target.is_some() {
                    OutboxStatus::Pending
                } else {
                    report.local_retained += 1;
                    OutboxStatus::LocalRetained
                };

                let merged_attachments: Vec<OutboundAttachment> = group
                    .iter()
                    .flat_map(|item| item.attachments.iter().cloned())
                    .take(MAX_OUTBOUND_ATTACHMENTS)
                    .collect();

                let merged_record = OutboxRecord {
                    delivery_id: merged_id.clone(),
                    target,
                    level: OutboundLevel::Digest,
                    title: Some(merged_title),
                    body: merged_body,
                    reply_to_message_id: None,
                    approval_id: None,
                    actions: Vec::new(),
                    attachments: merged_attachments,
                    topic_key: None,
                    workspace,
                    status: merged_status,
                    attempt_count: 0,
                    next_attempt_at_ms: now_ms,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    delivered_at_ms: None,
                    external_message_id: None,
                    last_error: None,
                    merged_into_delivery_id: None,
                };
                insert_outbox_record_in_tx(tx, &merged_record)?;

                for constituent in &group {
                    tx.execute(
                        "UPDATE outbox_items
                         SET status = 'merged',
                             merged_into_delivery_id = ?1,
                             updated_at_ms = ?2
                         WHERE delivery_id = ?3",
                        params![merged_id, now_ms, constituent.delivery_id],
                    )
                    .map_err(classify_sqlite_error)?;
                }
            }

            Ok(report)
        })
    }

    fn claim_due_pending(&self, now_ms: i64) -> Result<(String, Vec<OutboxRecord>), DaemonError> {
        let claim_token = Uuid::now_v7().to_string();
        let lease_until_ms = now_ms.saturating_add(self.lease_ttl_ms);

        self.outbox.store().with_immediate_tx(|tx| {
            let items = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {OUTBOX_SELECT_COLUMNS}
                         FROM outbox_items
                         WHERE status = 'pending'
                           AND next_attempt_at_ms <= ?1
                           AND (claim_token IS NULL OR lease_until_ms IS NULL OR lease_until_ms <= ?1)
                         ORDER BY next_attempt_at_ms ASC, seq ASC"
                    ))
                    .map_err(classify_sqlite_error)?;
                let mut rows = stmt.query(params![now_ms]).map_err(classify_sqlite_error)?;
                let mut claimed = Vec::new();
                while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                    claimed.push(decode_outbox_row(row)?);
                }
                claimed
            };

            for item in &items {
                tx.execute(
                    "UPDATE outbox_items
                     SET claim_token = ?1,
                         lease_until_ms = ?2,
                         updated_at_ms = ?3
                     WHERE delivery_id = ?4
                       AND status = 'pending'",
                    params![claim_token, lease_until_ms, now_ms, item.delivery_id],
                )
                .map_err(classify_sqlite_error)?;
            }

            Ok((claim_token, items))
        })
    }

    fn restore_aborted_claims(
        &self,
        claim_token: &str,
        remaining: &[OutboxRecord],
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        if remaining.is_empty() {
            return Ok(());
        }
        self.outbox.store().with_immediate_tx(|tx| {
            for item in remaining {
                tx.execute(
                    "UPDATE outbox_items
                     SET status = 'pending',
                         next_attempt_at_ms = ?1,
                         claim_token = NULL,
                         lease_until_ms = NULL,
                         updated_at_ms = ?1
                     WHERE delivery_id = ?2
                       AND claim_token = ?3",
                    params![now_ms, item.delivery_id, claim_token],
                )
                .map_err(classify_sqlite_error)?;
            }
            Ok(())
        })
    }

    fn mark_delivered(
        &self,
        delivery_id: &str,
        claim_token: &str,
        attempt_count: u32,
        delivered_at_ms: i64,
        external_message_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store().with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'delivered',
                     attempt_count = ?1,
                     delivered_at_ms = ?2,
                     external_message_id = ?3,
                     last_error = NULL,
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?4
                 WHERE delivery_id = ?5
                   AND claim_token = ?6",
                params![
                    i64::from(attempt_count),
                    delivered_at_ms,
                    external_message_id,
                    now_ms,
                    delivery_id,
                    claim_token
                ],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    fn schedule_retry(
        &self,
        delivery_id: &str,
        claim_token: &str,
        attempt_count: u32,
        next_attempt_at_ms: i64,
        error_message: &str,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store().with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'pending',
                     attempt_count = ?1,
                     next_attempt_at_ms = ?2,
                     last_error = ?3,
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?4
                 WHERE delivery_id = ?5
                   AND claim_token = ?6",
                params![
                    i64::from(attempt_count),
                    next_attempt_at_ms,
                    error_message,
                    now_ms,
                    delivery_id,
                    claim_token
                ],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    fn mark_local_retained(
        &self,
        delivery_id: &str,
        claim_token: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store().with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'local_retained',
                     last_error = COALESCE(?1, last_error),
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?2
                 WHERE delivery_id = ?3
                   AND claim_token = ?4",
                params![reason, now_ms, delivery_id, claim_token],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    fn mark_dead_letter(
        &self,
        delivery_id: &str,
        claim_token: &str,
        attempt_count: u32,
        error_message: &str,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store().with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'dead_letter',
                     attempt_count = ?1,
                     last_error = ?2,
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?3
                 WHERE delivery_id = ?4
                   AND claim_token = ?5",
                params![
                    i64::from(attempt_count),
                    error_message,
                    now_ms,
                    delivery_id,
                    claim_token
                ],
            )
            .map_err(classify_sqlite_error)?;
            delete_notification_log_for_delivery_in_tx(tx, delivery_id)?;
            Ok(())
        })
    }
}
