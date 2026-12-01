use serde_json::value::RawValue;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::mpsc;

use crate::peer::{McpNotification, McpPeer, McpPeerError, McpRequestHandle};
use crate::protocol::{McpProtocolCodec, McpRequestId};

const SUBSCRIPTION_ID_META_KEY: &str = "io.modelcontextprotocol/subscriptionId";

/// Notification categories requested or acknowledged by a long-lived MCP listen request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct McpSubscriptionFilter {
    pub(crate) tools_list_changed: Option<bool>,
    pub(crate) prompts_list_changed: Option<bool>,
    pub(crate) resources_list_changed: Option<bool>,
    pub(crate) resource_subscriptions: Option<Vec<String>>,
}

impl McpSubscriptionFilter {
    pub(crate) fn is_subset_of(&self, requested: &Self) -> bool {
        let booleans = [
            (self.tools_list_changed, requested.tools_list_changed),
            (self.prompts_list_changed, requested.prompts_list_changed),
            (
                self.resources_list_changed,
                requested.resources_list_changed,
            ),
        ]
        .into_iter()
        .all(|(accepted, requested)| accepted != Some(true) || requested == Some(true));
        let resources = self.resource_subscriptions.as_ref().is_none_or(|accepted| {
            accepted.iter().all(|uri| {
                requested
                    .resource_subscriptions
                    .as_ref()
                    .is_some_and(|requested| requested.contains(uri))
            })
        });
        booleans && resources
    }

    fn accepts(&self, notification: &McpNotification) -> Result<bool, McpPeerError> {
        match notification.method() {
            "notifications/tools/list_changed" => Ok(self.tools_list_changed == Some(true)),
            "notifications/prompts/list_changed" => Ok(self.prompts_list_changed == Some(true)),
            "notifications/resources/list_changed" => Ok(self.resources_list_changed == Some(true)),
            "notifications/resources/updated" => {
                let uri = resource_uri(notification.params())?;
                Ok(self
                    .resource_subscriptions
                    .as_ref()
                    .is_some_and(|uris| uris.contains(&uri)))
            }
            _ => Ok(false),
        }
    }
}

/// The terminal state of one active subscription.
#[derive(Clone, Debug)]
pub(crate) enum McpSubscriptionEnd {
    Graceful(Arc<RawValue>),
    Abrupt,
    Cancelled,
    Lagged { capacity: usize },
}

impl PartialEq for McpSubscriptionEnd {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Graceful(left), Self::Graceful(right)) => {
                left.get().as_bytes() == right.get().as_bytes()
            }
            (Self::Abrupt, Self::Abrupt) | (Self::Cancelled, Self::Cancelled) => true,
            (Self::Lagged { capacity: left }, Self::Lagged { capacity: right }) => left == right,
            _ => false,
        }
    }
}

impl Eq for McpSubscriptionEnd {}

pub(crate) struct SubscriptionRoute {
    pub(crate) sender: mpsc::Sender<McpNotification>,
    pub(crate) capacity: usize,
}

/// A subscription request that has been registered and published but not acknowledged.
pub(crate) struct PendingMcpSubscription {
    id: McpRequestId,
    requested: McpSubscriptionFilter,
    notifications: Option<mpsc::Receiver<McpNotification>>,
    request: Option<McpRequestHandle>,
    peer: Weak<McpPeer>,
    armed: bool,
}

impl PendingMcpSubscription {
    pub(crate) fn new(
        id: McpRequestId,
        requested: McpSubscriptionFilter,
        notifications: mpsc::Receiver<McpNotification>,
        request: McpRequestHandle,
        peer: Weak<McpPeer>,
    ) -> Self {
        Self {
            id,
            requested,
            notifications: Some(notifications),
            request: Some(request),
            peer,
            armed: true,
        }
    }

    pub(crate) async fn establish(
        mut self,
        timeout: Duration,
    ) -> Result<McpSubscription, McpPeerError> {
        let mut notifications = self
            .notifications
            .take()
            .ok_or(McpPeerError::TransportClosed)?;
        let request = self.request.as_mut().ok_or(McpPeerError::TransportClosed)?;
        let outcome = tokio::select! {
            biased;
            notification = notifications.recv() => Establishment::Notification(notification),
            response = request.receive() => Establishment::Response(response),
            () = tokio::time::sleep(timeout) => Establishment::Timeout,
        };
        match outcome {
            Establishment::Notification(Some(notification)) => {
                let acknowledged =
                    match decode_acknowledgment(&notification, &self.id, &self.requested) {
                        Ok(acknowledged) => acknowledged,
                        Err(error) => {
                            self.cancel("invalid subscription acknowledgment").await;
                            return Err(error);
                        }
                    };
                let Some(request) = self.request.take() else {
                    return Err(McpPeerError::TransportClosed);
                };
                self.armed = false;
                Ok(McpSubscription {
                    id: self.id.clone(),
                    acknowledged,
                    notifications,
                    request: Some(request),
                    peer: self.peer.clone(),
                    end: None,
                })
            }
            Establishment::Notification(None) => {
                self.cancel("subscription stream closed before acknowledgment")
                    .await;
                Err(McpPeerError::TransportClosed)
            }
            Establishment::Response(result) => {
                self.unregister_and_disarm();
                match result {
                    Ok(_) => Err(McpPeerError::Protocol(
                        "subscription completed before acknowledgment".to_owned(),
                    )),
                    Err(error) => Err(error),
                }
            }
            Establishment::Timeout => {
                self.timeout();
                Err(McpPeerError::Timeout)
            }
        }
    }

    async fn cancel(&mut self, reason: &'static str) {
        if let Some(peer) = self.peer.upgrade() {
            peer.cancel_subscription(&self.id, Some(reason.to_owned()))
                .await;
        }
        if let Some(request) = self.request.as_mut() {
            request.disarm();
        }
        self.request.take();
        self.armed = false;
    }

    fn timeout(&mut self) {
        if let Some(peer) = self.peer.upgrade() {
            peer.timeout_subscription_nowait(&self.id);
        }
        if let Some(request) = self.request.as_mut() {
            request.disarm();
        }
        self.request.take();
        self.armed = false;
    }

    fn unregister_and_disarm(&mut self) {
        if let Some(peer) = self.peer.upgrade() {
            peer.unregister_subscription(&self.id);
        }
        if let Some(request) = self.request.as_mut() {
            request.disarm();
        }
        self.armed = false;
    }
}

impl Drop for PendingMcpSubscription {
    fn drop(&mut self) {
        if self.armed {
            if let Some(peer) = self.peer.upgrade() {
                peer.cancel_subscription_nowait(&self.id, "subscription establishment cancelled");
            }
            if let Some(request) = self.request.as_mut() {
                request.disarm();
            }
        }
    }
}

enum Establishment {
    Notification(Option<McpNotification>),
    Response(Result<Arc<RawValue>, McpPeerError>),
    Timeout,
}

/// One acknowledged long-lived MCP notification stream.
pub(crate) struct McpSubscription {
    id: McpRequestId,
    acknowledged: McpSubscriptionFilter,
    notifications: mpsc::Receiver<McpNotification>,
    request: Option<McpRequestHandle>,
    peer: Weak<McpPeer>,
    end: Option<McpSubscriptionEnd>,
}

impl McpSubscription {
    pub(crate) fn acknowledged(&self) -> &McpSubscriptionFilter {
        &self.acknowledged
    }

    #[cfg(test)]
    pub(crate) fn end(&self) -> Option<&McpSubscriptionEnd> {
        self.end.as_ref()
    }

    pub(crate) async fn next(&mut self) -> Result<Option<McpNotification>, McpPeerError> {
        if self.end.is_some() {
            return Ok(None);
        }
        let Some(request) = self.request.as_mut() else {
            self.end = Some(McpSubscriptionEnd::Abrupt);
            return Ok(None);
        };
        let outcome = tokio::select! {
            biased;
            notification = self.notifications.recv() => ActiveEvent::Notification(notification),
            response = request.receive() => ActiveEvent::Response(response),
        };
        match outcome {
            ActiveEvent::Notification(Some(notification)) => {
                if notification.method() == "notifications/cancelled" {
                    let (id, _) = match crate::peer::decode_cancellation(notification.params()) {
                        Ok(cancellation) => cancellation,
                        Err(error) => {
                            self.cancel_as_abrupt("malformed subscription cancellation")
                                .await;
                            return Err(error);
                        }
                    };
                    if !id.as_ref().is_some_and(|id| self.id.matches_response(id)) {
                        self.cancel_as_abrupt("subscription cancellation ID mismatch")
                            .await;
                        return Err(McpPeerError::Protocol(
                            "subscription cancellation ID mismatch".to_owned(),
                        ));
                    }
                    self.finish(McpSubscriptionEnd::Cancelled);
                    return Ok(None);
                }
                let id = match decode_subscription_id(notification.params()) {
                    Ok(Some(id)) => id,
                    Ok(None) => {
                        self.cancel_as_abrupt("subscription notification missing ID")
                            .await;
                        return Err(McpPeerError::Protocol(
                            "subscription notification missing ID".to_owned(),
                        ));
                    }
                    Err(error) => {
                        self.cancel_as_abrupt("malformed subscription notification ID")
                            .await;
                        return Err(error);
                    }
                };
                if !self.id.matches_response(&id) {
                    self.cancel_as_abrupt("subscription notification ID mismatch")
                        .await;
                    return Err(McpPeerError::Protocol(
                        "subscription notification ID mismatch".to_owned(),
                    ));
                }
                let accepted = match self.acknowledged.accepts(&notification) {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        self.cancel_as_abrupt("malformed subscription notification")
                            .await;
                        return Err(error);
                    }
                };
                if notification.method() == "notifications/subscriptions/acknowledged" || !accepted
                {
                    self.cancel_as_abrupt("subscription notification outside acknowledged filter")
                        .await;
                    return Err(McpPeerError::Protocol(
                        "subscription notification outside acknowledged filter".to_owned(),
                    ));
                }
                Ok(Some(notification))
            }
            ActiveEvent::Notification(None) => {
                let response = match self.request.as_mut() {
                    Some(request) => request.receive().await,
                    None => Err(McpPeerError::TransportClosed),
                };
                match response {
                    Ok(result) => {
                        if let Err(error) = validate_final_result(&result, &self.id) {
                            self.finish(McpSubscriptionEnd::Abrupt);
                            return Err(error);
                        }
                        self.finish(McpSubscriptionEnd::Graceful(result));
                        Ok(None)
                    }
                    Err(McpPeerError::SubscriptionLagged { capacity }) => {
                        self.finish(McpSubscriptionEnd::Lagged { capacity });
                        Ok(None)
                    }
                    Err(McpPeerError::Cancelled(_)) => {
                        self.finish(McpSubscriptionEnd::Cancelled);
                        Ok(None)
                    }
                    Err(McpPeerError::TransportClosed) => {
                        self.finish(McpSubscriptionEnd::Abrupt);
                        Ok(None)
                    }
                    Err(error) => {
                        self.finish(McpSubscriptionEnd::Abrupt);
                        Err(error)
                    }
                }
            }
            ActiveEvent::Response(Ok(result)) => {
                if let Err(error) = validate_final_result(&result, &self.id) {
                    self.finish(McpSubscriptionEnd::Abrupt);
                    return Err(error);
                }
                self.finish(McpSubscriptionEnd::Graceful(result));
                Ok(None)
            }
            ActiveEvent::Response(Err(McpPeerError::TransportClosed)) => {
                self.finish(McpSubscriptionEnd::Abrupt);
                Ok(None)
            }
            ActiveEvent::Response(Err(McpPeerError::SubscriptionLagged { capacity })) => {
                self.finish(McpSubscriptionEnd::Lagged { capacity });
                Ok(None)
            }
            ActiveEvent::Response(Err(McpPeerError::Cancelled(_))) => {
                self.finish(McpSubscriptionEnd::Cancelled);
                Ok(None)
            }
            ActiveEvent::Response(Err(error)) => {
                self.finish(McpSubscriptionEnd::Abrupt);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn cancel(&mut self, reason: Option<String>) -> Result<(), McpPeerError> {
        let Some(mut request) = self.request.take() else {
            return Ok(());
        };
        if let Some(peer) = self.peer.upgrade() {
            peer.unregister_subscription(&self.id);
            peer.cancel_subscription(&self.id, reason).await;
        }
        request.disarm();
        self.end = Some(McpSubscriptionEnd::Cancelled);
        Ok(())
    }

    fn finish(&mut self, end: McpSubscriptionEnd) {
        if let Some(peer) = self.peer.upgrade() {
            peer.unregister_subscription_request(&self.id);
        }
        if let Some(request) = self.request.as_mut() {
            request.disarm();
        }
        self.request.take();
        self.end = Some(end);
    }

    async fn cancel_as_abrupt(&mut self, reason: &'static str) {
        if let Some(peer) = self.peer.upgrade() {
            peer.cancel_subscription(&self.id, Some(reason.to_owned()))
                .await;
        }
        if let Some(request) = self.request.as_mut() {
            request.disarm();
        }
        self.request.take();
        self.end = Some(McpSubscriptionEnd::Abrupt);
    }
}

impl Drop for McpSubscription {
    fn drop(&mut self) {
        if self.end.is_none() {
            if let Some(peer) = self.peer.upgrade() {
                peer.cancel_subscription_nowait(&self.id, "subscription handle dropped");
            }
            if let Some(request) = self.request.as_mut() {
                request.disarm();
            }
        }
    }
}

enum ActiveEvent {
    Notification(Option<McpNotification>),
    Response(Result<Arc<RawValue>, McpPeerError>),
}

pub(crate) fn listen_params(filter: &McpSubscriptionFilter) -> Result<Arc<RawValue>, McpPeerError> {
    #[derive(serde::Serialize)]
    struct Params<'a> {
        #[serde(rename = "_meta")]
        meta: &'a RawValue,
        notifications: FilterRef<'a>,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct FilterRef<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        tools_list_changed: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompts_list_changed: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        resources_list_changed: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        resource_subscriptions: Option<&'a [String]>,
    }
    let request = crate::discovery::DiscoveryRequest::new();
    let bytes = serde_json::to_vec(&Params {
        meta: request.meta(),
        notifications: FilterRef {
            tools_list_changed: filter.tools_list_changed,
            prompts_list_changed: filter.prompts_list_changed,
            resources_list_changed: filter.resources_list_changed,
            resource_subscriptions: filter.resource_subscriptions.as_deref(),
        },
    })
    .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    pi_core::json::parse_raw_value(&bytes).map_err(protocol_error)
}

pub(crate) fn decode_subscription_id(
    params: Option<&Arc<RawValue>>,
) -> Result<Option<McpRequestId>, McpPeerError> {
    let Some(params) = params else {
        return Ok(None);
    };
    if !params.get().starts_with('{') {
        return Ok(None);
    }
    let Some(meta) = object_member(params, "_meta")? else {
        return Ok(None);
    };
    object_member(&meta, SUBSCRIPTION_ID_META_KEY)?
        .as_ref()
        .map(|id| {
            McpProtocolCodec::standard()
                .decode_request_id(id)
                .map_err(|error| McpPeerError::Protocol(error.to_string()))
        })
        .transpose()
}

fn decode_acknowledgment(
    notification: &McpNotification,
    expected_id: &McpRequestId,
    requested: &McpSubscriptionFilter,
) -> Result<McpSubscriptionFilter, McpPeerError> {
    if notification.method() != "notifications/subscriptions/acknowledged" {
        return Err(McpPeerError::Protocol(
            "notification received before subscription acknowledgment".into(),
        ));
    }
    let id = decode_subscription_id(notification.params())?
        .ok_or_else(|| McpPeerError::Protocol("subscription acknowledgment missing ID".into()))?;
    if !expected_id.matches_response(&id) {
        return Err(McpPeerError::Protocol(
            "subscription acknowledgment ID mismatch".into(),
        ));
    }
    let params = notification.params().ok_or_else(|| {
        McpPeerError::Protocol("subscription acknowledgment missing params".into())
    })?;
    let raw = object_member(params, "notifications")?.ok_or_else(|| {
        McpPeerError::Protocol("subscription acknowledgment missing filter".into())
    })?;
    let accepted = decode_filter(&raw)?;
    if !accepted.is_subset_of(requested) {
        return Err(McpPeerError::Protocol(
            "subscription acknowledged an unrequested filter".into(),
        ));
    }
    Ok(accepted)
}

fn decode_filter(document: &Arc<RawValue>) -> Result<McpSubscriptionFilter, McpPeerError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Filter {
        tools_list_changed: Option<bool>,
        prompts_list_changed: Option<bool>,
        resources_list_changed: Option<bool>,
        resource_subscriptions: Option<Vec<String>>,
    }
    if !document.get().starts_with('{') {
        return Err(McpPeerError::Protocol(
            "subscription filter must be an object".into(),
        ));
    }
    let mut de = serde_json::Deserializer::from_str(document.get());
    de.disable_recursion_limit();
    let filter =
        Filter::deserialize(&mut de).map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    de.end()
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    Ok(McpSubscriptionFilter {
        tools_list_changed: filter.tools_list_changed,
        prompts_list_changed: filter.prompts_list_changed,
        resources_list_changed: filter.resources_list_changed,
        resource_subscriptions: filter.resource_subscriptions,
    })
}

fn validate_final_result(
    result: &Arc<RawValue>,
    expected_id: &McpRequestId,
) -> Result<(), McpPeerError> {
    let result_type = object_member(result, "resultType")?.ok_or_else(|| {
        McpPeerError::Protocol("subscription final result missing resultType".into())
    })?;
    if serde_json::from_str::<String>(result_type.get())
        .ok()
        .as_deref()
        != Some("complete")
    {
        return Err(McpPeerError::Protocol(
            "subscription final result is not complete".into(),
        ));
    }
    let meta = object_member(result, "_meta")?.ok_or_else(|| {
        McpPeerError::Protocol("subscription final result missing metadata".into())
    })?;
    let id = object_member(&meta, SUBSCRIPTION_ID_META_KEY)?
        .ok_or_else(|| McpPeerError::Protocol("subscription final result missing ID".into()))?;
    let id = McpProtocolCodec::standard()
        .decode_request_id(&id)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    if !expected_id.matches_response(&id) {
        return Err(McpPeerError::Protocol(
            "subscription final result ID mismatch".into(),
        ));
    }
    Ok(())
}

fn resource_uri(params: Option<&Arc<RawValue>>) -> Result<String, McpPeerError> {
    let params =
        params.ok_or_else(|| McpPeerError::Protocol("resource update missing params".into()))?;
    let uri = object_member(params, "uri")?
        .ok_or_else(|| McpPeerError::Protocol("resource update missing uri".into()))?;
    serde_json::from_str(uri.get()).map_err(|error| McpPeerError::Protocol(error.to_string()))
}

fn object_member(
    document: &Arc<RawValue>,
    expected: &str,
) -> Result<Option<Arc<RawValue>>, McpPeerError> {
    crate::wire::member(document, expected)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))
}

fn protocol_error(error: pi_core::json::JsonError) -> McpPeerError {
    McpPeerError::Protocol(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::value::RawValue;

    use super::*;
    use crate::peer::{
        McpHandlerError, McpNotification, McpOutbound, McpPeer, McpPeerError, McpPeerHandler,
        McpServerRequest,
    };
    use crate::protocol::{McpIncoming, McpProtocolCodec, McpRequestId};

    #[derive(Default)]
    struct Handler {
        ordinary: AtomicUsize,
    }

    #[async_trait]
    impl McpPeerHandler for Handler {
        async fn handle_request(
            &self,
            _request: McpServerRequest,
        ) -> Result<Arc<RawValue>, McpHandlerError> {
            panic!("unexpected server request")
        }

        async fn handle_progress(&self, _notification: McpNotification) {
            self.ordinary.fetch_add(1, Ordering::SeqCst);
        }

        async fn handle_notification(&self, _notification: McpNotification) {
            self.ordinary.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn incoming(raw: String) -> McpIncoming {
        McpProtocolCodec::standard()
            .decode(raw.into_bytes())
            .unwrap()
    }

    fn id_json(id: &McpRequestId) -> &str {
        std::str::from_utf8(id.as_bytes()).unwrap()
    }

    fn tagged_notification(id: &McpRequestId, method: &str, extra: &str) -> McpIncoming {
        let comma = if extra.is_empty() { "" } else { "," };
        incoming(format!(
            r#"{{"jsonrpc":"2.0","method":"{method}","params":{{"_meta":{{"io.modelcontextprotocol/subscriptionId":{}}}{comma}{extra}}}}}"#,
            id_json(id)
        ))
    }

    fn acknowledgment(id: &McpRequestId, notifications: &str) -> McpIncoming {
        incoming(format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{{"_meta":{{"io.modelcontextprotocol/subscriptionId":{}}},"notifications":{notifications}}}}}"#,
            id_json(id)
        ))
    }

    async fn begin(
        peer: &Arc<McpPeer>,
        channels: &mut crate::peer::McpPeerChannels,
        filter: McpSubscriptionFilter,
        capacity: usize,
    ) -> (PendingMcpSubscription, McpRequestId) {
        let pending = peer
            .begin_subscription(filter, NonZeroUsize::new(capacity).unwrap())
            .await
            .unwrap();
        let McpOutbound::Request { id, method, .. } = channels.data_rx.recv().await.unwrap() else {
            panic!("expected subscription request");
        };
        assert_eq!(method, "subscriptions/listen");
        (pending, id)
    }

    #[tokio::test]
    async fn acknowledged_subset_routes_exclusively_and_matches_resource_uris_exactly() {
        let handler = Arc::new(Handler::default());
        let (peer, mut channels) = McpPeer::with_capacities(handler.clone(), 16, 16);
        let requested = McpSubscriptionFilter {
            tools_list_changed: Some(true),
            prompts_list_changed: None,
            resources_list_changed: None,
            resource_subscriptions: Some(vec!["file:///a".to_owned(), "file:///ab".to_owned()]),
        };
        let (pending, id) = begin(&peer, &mut channels, requested, 4).await;
        peer.route(acknowledgment(
            &id,
            r#"{"toolsListChanged":true,"resourceSubscriptions":["file:///a"]}"#,
        ))
        .await
        .unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        assert_eq!(
            subscription
                .acknowledged()
                .resource_subscriptions
                .as_deref(),
            Some(["file:///a".to_owned()].as_slice())
        );

        peer.route(tagged_notification(
            &id,
            "notifications/tools/list_changed",
            "",
        ))
        .await
        .unwrap();
        assert_eq!(
            subscription.next().await.unwrap().unwrap().method(),
            "notifications/tools/list_changed"
        );
        assert_eq!(handler.ordinary.load(Ordering::SeqCst), 0);

        peer.route(tagged_notification(
            &id,
            "notifications/resources/updated",
            r#""uri":"file:///a""#,
        ))
        .await
        .unwrap();
        assert!(subscription.next().await.unwrap().is_some());

        peer.route(tagged_notification(
            &id,
            "notifications/resources/updated",
            r#""uri":"file:///ab""#,
        ))
        .await
        .unwrap();
        assert!(matches!(
            subscription.next().await,
            Err(McpPeerError::Protocol(_))
        ));
        assert_eq!(subscription.end(), Some(&McpSubscriptionEnd::Abrupt));
        assert_cancel(&mut channels, &id).await;
        assert_eq!(handler.ordinary.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_acknowledgment_id_filter_and_pre_ack_message_cancel_establishment() {
        for case in 0..3 {
            let (peer, mut channels) =
                McpPeer::with_capacities(Arc::new(Handler::default()), 16, 16);
            let requested = McpSubscriptionFilter {
                tools_list_changed: Some(true),
                ..McpSubscriptionFilter::default()
            };
            let (pending, id) = begin(&peer, &mut channels, requested, 2).await;
            let message = match case {
                0 => incoming(
                    r#"{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":"wrong"},"notifications":{"toolsListChanged":true}}}"#.to_owned(),
                ),
                1 => acknowledgment(&id, r#"{"promptsListChanged":true}"#),
                _ => tagged_notification(&id, "notifications/tools/list_changed", ""),
            };
            let route_result = if case == 0 {
                peer.route_associated(message, Some(id.clone())).await
            } else {
                peer.route(message).await
            };
            route_result.unwrap();
            assert!(matches!(
                pending.establish(Duration::from_millis(20)).await,
                Err(McpPeerError::Protocol(_))
            ));
            assert_cancel(&mut channels, &id).await;
        }
    }

    #[tokio::test]
    async fn graceful_remote_cancel_transport_close_and_post_completion_are_terminal() {
        // Graceful completion.
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(Handler::default()), 16, 16);
        let (pending, id) = begin(&peer, &mut channels, McpSubscriptionFilter::default(), 2).await;
        peer.route(acknowledgment(&id, "{}")).await.unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        peer.route(incoming(format!(
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"resultType":"complete","_meta":{{"io.modelcontextprotocol/subscriptionId":{}}}}}}}"#,
            id_json(&id),
            id_json(&id)
        )))
        .await
        .unwrap();
        assert!(subscription.next().await.unwrap().is_none());
        assert!(matches!(
            subscription.end(),
            Some(McpSubscriptionEnd::Graceful(_))
        ));
        assert!(matches!(
            peer.route(tagged_notification(
                &id,
                "notifications/tools/list_changed",
                ""
            ))
            .await,
            Err(McpPeerError::Protocol(_))
        ));

        // Remote cancellation.
        let (pending, cancelled_id) =
            begin(&peer, &mut channels, McpSubscriptionFilter::default(), 2).await;
        peer.route(acknowledgment(&cancelled_id, "{}"))
            .await
            .unwrap();
        let mut cancelled = pending.establish(Duration::from_secs(1)).await.unwrap();
        peer.route(incoming(format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{},"reason":"done"}}}}"#,
            id_json(&cancelled_id)
        )))
        .await
        .unwrap();
        assert!(cancelled.next().await.unwrap().is_none());
        assert_eq!(cancelled.end(), Some(&McpSubscriptionEnd::Cancelled));

        // Transport closure.
        let (pending, closing_id) =
            begin(&peer, &mut channels, McpSubscriptionFilter::default(), 2).await;
        peer.route(acknowledgment(&closing_id, "{}")).await.unwrap();
        let mut closing = pending.establish(Duration::from_secs(1)).await.unwrap();
        peer.fail(McpPeerError::TransportClosed).await;
        assert!(closing.next().await.unwrap().is_none());
        assert_eq!(closing.end(), Some(&McpSubscriptionEnd::Abrupt));
    }

    #[tokio::test]
    async fn final_response_retires_route_and_preserves_prior_notifications() {
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(Handler::default()), 8, 8);
        let requested = McpSubscriptionFilter {
            tools_list_changed: Some(true),
            ..McpSubscriptionFilter::default()
        };
        let (pending, id) = begin(&peer, &mut channels, requested, 2).await;
        peer.route(acknowledgment(&id, r#"{"toolsListChanged":true}"#))
            .await
            .unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        peer.route(tagged_notification(
            &id,
            "notifications/tools/list_changed",
            "",
        ))
        .await
        .unwrap();
        peer.route(incoming(format!(
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"resultType":"complete","_meta":{{"io.modelcontextprotocol/subscriptionId":{}}}}}}}"#,
            id_json(&id),
            id_json(&id)
        )))
        .await
        .unwrap();

        assert!(matches!(
            peer.route(tagged_notification(
                &id,
                "notifications/tools/list_changed",
                ""
            ))
            .await,
            Err(McpPeerError::Protocol(_))
        ));
        assert_eq!(
            subscription.next().await.unwrap().unwrap().method(),
            "notifications/tools/list_changed"
        );
        assert!(subscription.next().await.unwrap().is_none());
        assert!(matches!(
            subscription.end(),
            Some(McpSubscriptionEnd::Graceful(_))
        ));
    }

    #[tokio::test]
    async fn remote_cancellation_accepts_numeric_string_compatible_subscription_ids() {
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(Handler::default()), 8, 8);
        let (pending, id) = begin(&peer, &mut channels, McpSubscriptionFilter::default(), 2).await;
        let number = id.number_value().unwrap();
        peer.route(acknowledgment(&id, "{}")).await.unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();

        peer.route(incoming(format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":"+{number:03}","reason":"done"}}}}"#
        )))
        .await
        .unwrap();

        assert!(subscription.next().await.unwrap().is_none());
        assert_eq!(subscription.end(), Some(&McpSubscriptionEnd::Cancelled));
    }

    #[tokio::test]
    async fn malformed_active_notification_unregisters_and_cancels_once() {
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(Handler::default()), 8, 8);
        let requested = McpSubscriptionFilter {
            resource_subscriptions: Some(vec!["file:///a".to_owned()]),
            ..McpSubscriptionFilter::default()
        };
        let (pending, id) = begin(&peer, &mut channels, requested, 2).await;
        peer.route(acknowledgment(
            &id,
            r#"{"resourceSubscriptions":["file:///a"]}"#,
        ))
        .await
        .unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        peer.route(tagged_notification(
            &id,
            "notifications/resources/updated",
            "",
        ))
        .await
        .unwrap();
        assert!(matches!(
            subscription.next().await,
            Err(McpPeerError::Protocol(message)) if message == "resource update missing uri"
        ));
        assert_eq!(subscription.end(), Some(&McpSubscriptionEnd::Abrupt));
        assert_eq!(peer.pending_len(), 0);
        assert_cancel(&mut channels, &id).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), channels.control_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn explicit_active_cancel_unregisters_and_publishes_once() {
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(Handler::default()), 8, 8);
        let (pending, id) = begin(&peer, &mut channels, McpSubscriptionFilter::default(), 2).await;
        peer.route(acknowledgment(&id, "{}")).await.unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        subscription
            .cancel(Some("operator stop".to_owned()))
            .await
            .unwrap();
        assert_eq!(subscription.end(), Some(&McpSubscriptionEnd::Cancelled));
        assert!(subscription.next().await.unwrap().is_none());
        assert_eq!(peer.pending_len(), 0);
        assert_cancel(&mut channels, &id).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), channels.control_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn lag_timeout_and_dropped_handles_unregister_and_cancel_once() {
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(Handler::default()), 32, 32);
        let requested = McpSubscriptionFilter {
            tools_list_changed: Some(true),
            ..McpSubscriptionFilter::default()
        };
        let (pending, id) = begin(&peer, &mut channels, requested.clone(), 1).await;
        peer.route(acknowledgment(&id, r#"{"toolsListChanged":true}"#))
            .await
            .unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        peer.route(tagged_notification(
            &id,
            "notifications/tools/list_changed",
            "",
        ))
        .await
        .unwrap();
        peer.route(tagged_notification(
            &id,
            "notifications/tools/list_changed",
            "",
        ))
        .await
        .unwrap();
        assert!(subscription.next().await.unwrap().is_some());
        assert!(subscription.next().await.unwrap().is_none());
        assert_eq!(
            subscription.end(),
            Some(&McpSubscriptionEnd::Lagged { capacity: 1 })
        );
        assert_cancel(&mut channels, &id).await;

        let (pending, timeout_id) = begin(&peer, &mut channels, requested.clone(), 1).await;
        assert!(matches!(
            pending.establish(Duration::from_millis(1)).await,
            Err(McpPeerError::Timeout)
        ));
        assert_cancel(&mut channels, &timeout_id).await;

        let (pending, pending_drop_id) = begin(&peer, &mut channels, requested.clone(), 1).await;
        drop(pending);
        assert_cancel(&mut channels, &pending_drop_id).await;

        let (pending, active_drop_id) = begin(&peer, &mut channels, requested, 1).await;
        peer.route(acknowledgment(
            &active_drop_id,
            r#"{"toolsListChanged":true}"#,
        ))
        .await
        .unwrap();
        let subscription = pending.establish(Duration::from_secs(1)).await.unwrap();
        drop(subscription);
        assert_cancel(&mut channels, &active_drop_id).await;
    }

    async fn assert_cancel(channels: &mut crate::peer::McpPeerChannels, id: &McpRequestId) {
        let McpOutbound::Notification { method, params } =
            tokio::time::timeout(Duration::from_secs(1), channels.control_rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected cancellation notification");
        };
        assert_eq!(method, "notifications/cancelled");
        assert!(
            std::str::from_utf8(params.unwrap().get().as_bytes())
                .unwrap()
                .contains(id_json(id))
        );
    }

    #[test]
    fn subscription_foundation_has_no_recursive_protocol_owner() {
        let source = include_str!("subscription.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for forbidden in ["rmcp::", "serde_json::Value"] {
            assert!(
                !source.contains(forbidden),
                "forbidden dependency: {forbidden}"
            );
        }
    }
}
