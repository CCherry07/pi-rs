//! Raw-peer notification subscription and cancellable paginated tool discovery.
use super::*;
use crate::subscription::McpSubscriptionFilter;
use crate::wire::{RawRequest, decode_tool_page};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::task::JoinHandle;

const SUBSCRIPTION_CAPACITY: usize = 64;
const MAX_LIST_PAGES: usize = 1_000;

#[derive(Default)]
pub(super) struct DiscoveryControl {
    task: std::sync::Mutex<Option<JoinHandle<()>>>,
    error: Arc<std::sync::Mutex<Option<&'static str>>>,
    refreshing: Arc<AtomicBool>,
}

impl DiscoveryControl {
    pub(super) fn cancel(&self) {
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

impl Drop for DiscoveryControl {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl McpConnection {
    pub(super) async fn subscribe_tools(&self) {
        if self.metadata().selected_version() != crate::discovery::MCP_PROTOCOL_VERSION
            || !self.metadata().capabilities().tools_list_changed()
        {
            return;
        }
        let pending = self
            .peer
            .begin_subscription(
                McpSubscriptionFilter {
                    tools_list_changed: Some(true),
                    ..McpSubscriptionFilter::default()
                },
                NonZeroUsize::new(SUBSCRIPTION_CAPACITY).expect("non-zero capacity"),
            )
            .await;
        let notifications = self.handler.tools_changed.clone();
        let error = self.discovery.error.clone();
        let mut subscription = match pending {
            Ok(pending) => match pending.establish(CONNECT_TIMEOUT).await {
                Ok(subscription)
                    if subscription.acknowledged().tools_list_changed == Some(true) =>
                {
                    subscription
                }
                Ok(_) => {
                    record_subscription_error(&error, &notifications);
                    return;
                }
                Err(_) => {
                    record_subscription_error(&error, &notifications);
                    return;
                }
            },
            Err(_) => {
                record_subscription_error(&error, &notifications);
                return;
            }
        };
        let task = tokio::spawn(async move {
            while let Ok(Some(notification)) = subscription.next().await {
                if notification.method() == "notifications/tools/list_changed" {
                    notifications.send_modify(|revision| *revision = revision.wrapping_add(1));
                }
            }
            *error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                "tool change subscription ended; last discovered tools retained; reconnect to retry",
            );
            notifications.send_modify(|revision| *revision = revision.wrapping_add(1));
        });
        *self
            .discovery
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
    }

    fn refresh_error(&self, message: impl Into<String>) -> McpError {
        McpError::ListTools {
            server: self.name.clone(),
            message: message.into(),
        }
    }

    pub(super) async fn list_tools(
        &self,
        budget: Duration,
    ) -> Result<Vec<McpToolSpec>, McpPeerError> {
        let deadline = tokio::time::Instant::now() + budget;
        let mut tools = Vec::new();
        let mut cursor = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let request = RawRequest::tools_list(cursor.as_deref())
                .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let result = self
                .peer
                .request(request.method, Some(request.params))
                .await?
                .wait_with_timeout(remaining)
                .await?;
            let page = decode_tool_page(&result)
                .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
            tools.extend(page.tools);
            let Some(next) = page.next_cursor else {
                return Ok(tools);
            };
            if !seen.insert(next.clone()) {
                return Err(McpPeerError::Protocol(
                    "tool inventory repeated a pagination cursor".into(),
                ));
            }
            cursor = Some(next);
        }
        Err(McpPeerError::Protocol(
            "tool inventory exceeded pagination limit".into(),
        ))
    }

    pub(crate) async fn refresh_tools(
        &self,
        budget: Duration,
    ) -> Result<Vec<McpToolSpec>, McpError> {
        if let Some(message) = *self
            .discovery
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(self.refresh_error(message));
        }
        if self.discovery.refreshing.swap(true, Ordering::AcqRel) {
            return Err(self.refresh_error(
                "tool refresh already in progress; last discovered tools retained",
            ));
        }
        let _refresh = RefreshGuard(self.discovery.refreshing.clone());
        let result = self.list_tools(budget).await;
        result
            .map_err(|error| self.refresh_error(format!("{error}; last discovered tools retained")))
    }
}

struct RefreshGuard(Arc<AtomicBool>);

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn record_subscription_error(
    error: &std::sync::Mutex<Option<&'static str>>,
    notifications: &tokio::sync::watch::Sender<u64>,
) {
    *error
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
        "tool change subscription unavailable; last discovered tools retained; reconnect to retry",
    );
    notifications.send_modify(|revision| *revision = revision.wrapping_add(1));
}
