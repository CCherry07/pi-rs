use std::sync::Weak;
use std::time::Duration;

use pi_core::json::{JsonBudget, JsonDocument, JsonKind, JsonPolicy, JsonWriter};
use tokio::sync::mpsc;

use crate::peer::{McpNotification, McpPeer, McpPeerError, McpRequestHandle};
use crate::protocol::{McpProtocolCodec, McpRequestId};

const MIB: u64 = 1024 * 1024;
const SUBSCRIPTION_ID_META_KEY: &str = "io.modelcontextprotocol/subscriptionId";

static MCP_SUBSCRIPTION_JSON: JsonPolicy = JsonPolicy::new(
    "mcp.subscription.control",
    16 * MIB,
    16 * MIB,
    Duration::from_secs(30),
);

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
    Graceful(JsonDocument),
    Abrupt,
    Cancelled,
    Lagged { capacity: usize },
}

impl PartialEq for McpSubscriptionEnd {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Graceful(left), Self::Graceful(right)) => {
                left.as_value_bytes() == right.as_value_bytes()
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

    pub(crate) fn id(&self) -> &McpRequestId {
        &self.id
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
    Response(Result<JsonDocument, McpPeerError>),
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
    pub(crate) fn id(&self) -> &McpRequestId {
        &self.id
    }

    pub(crate) fn acknowledged(&self) -> &McpSubscriptionFilter {
        &self.acknowledged
    }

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
    Response(Result<JsonDocument, McpPeerError>),
}

pub(crate) fn listen_params(filter: &McpSubscriptionFilter) -> Result<JsonDocument, McpPeerError> {
    let budget = JsonBudget::start(&MCP_SUBSCRIPTION_JSON, None).map_err(protocol_error)?;
    let mut writer = JsonWriter::new(budget);
    writer.begin_object().map_err(protocol_error)?;
    writer
        .member_name("notifications")
        .map_err(protocol_error)?;
    write_filter(&mut writer, filter)?;
    writer.end_object().map_err(protocol_error)?;
    writer.finish().map_err(protocol_error)
}

fn write_filter(
    writer: &mut JsonWriter,
    filter: &McpSubscriptionFilter,
) -> Result<(), McpPeerError> {
    writer.begin_object().map_err(protocol_error)?;
    for (name, value) in [
        ("toolsListChanged", filter.tools_list_changed),
        ("promptsListChanged", filter.prompts_list_changed),
        ("resourcesListChanged", filter.resources_list_changed),
    ] {
        if let Some(value) = value {
            writer.member_name(name).map_err(protocol_error)?;
            writer.bool(value).map_err(protocol_error)?;
        }
    }
    if let Some(uris) = &filter.resource_subscriptions {
        writer
            .member_name("resourceSubscriptions")
            .map_err(protocol_error)?;
        writer.begin_array().map_err(protocol_error)?;
        for uri in uris {
            writer.string(uri).map_err(protocol_error)?;
        }
        writer.end_array().map_err(protocol_error)?;
    }
    writer.end_object().map_err(protocol_error)
}

pub(crate) fn decode_subscription_id(
    params: Option<&JsonDocument>,
) -> Result<Option<McpRequestId>, McpPeerError> {
    let Some(params) = params else {
        return Ok(None);
    };
    if params.root_kind() != JsonKind::Object {
        return Ok(None);
    }
    let mut budget = JsonBudget::start(&MCP_SUBSCRIPTION_JSON, None).map_err(protocol_error)?;
    let meta = object_member(params, "_meta", &mut budget)?;
    let Some(meta) = meta else {
        return Ok(None);
    };
    let id = object_member(&meta, SUBSCRIPTION_ID_META_KEY, &mut budget)?;
    let id = id
        .as_ref()
        .map(|id| {
            McpProtocolCodec::standard()
                .decode_request_id(id)
                .map_err(|error| McpPeerError::Protocol(error.to_string()))
        })
        .transpose()?;
    budget.checkpoint().map_err(protocol_error)?;
    Ok(id)
}

fn decode_acknowledgment(
    notification: &McpNotification,
    expected_id: &McpRequestId,
    requested: &McpSubscriptionFilter,
) -> Result<McpSubscriptionFilter, McpPeerError> {
    if notification.method() != "notifications/subscriptions/acknowledged" {
        return Err(McpPeerError::Protocol(
            "notification received before subscription acknowledgment".to_owned(),
        ));
    }
    let id = decode_subscription_id(notification.params())?.ok_or_else(|| {
        McpPeerError::Protocol("subscription acknowledgment missing ID".to_owned())
    })?;
    if !expected_id.matches_response(&id) {
        return Err(McpPeerError::Protocol(
            "subscription acknowledgment ID mismatch".to_owned(),
        ));
    }
    let params = notification.params().ok_or_else(|| {
        McpPeerError::Protocol("subscription acknowledgment missing params".to_owned())
    })?;
    let mut budget = JsonBudget::start(&MCP_SUBSCRIPTION_JSON, None).map_err(protocol_error)?;
    let raw = object_member(params, "notifications", &mut budget)?.ok_or_else(|| {
        McpPeerError::Protocol("subscription acknowledgment missing filter".to_owned())
    })?;
    let accepted = decode_filter(&raw, &mut budget)?;
    if !accepted.is_subset_of(requested) {
        return Err(McpPeerError::Protocol(
            "subscription acknowledged an unrequested filter".to_owned(),
        ));
    }
    budget.checkpoint().map_err(protocol_error)?;
    Ok(accepted)
}

fn decode_filter(
    document: &JsonDocument,
    budget: &mut JsonBudget,
) -> Result<McpSubscriptionFilter, McpPeerError> {
    if document.root_kind() != JsonKind::Object {
        return Err(McpPeerError::Protocol(
            "subscription filter must be an object".to_owned(),
        ));
    }
    let mut tools = None;
    let mut prompts = None;
    let mut resources = None;
    let mut subscriptions = None;
    let mut cursor = document.object(budget).map_err(protocol_error)?;
    while let Some((name, value)) = cursor.next_decoded_member().map_err(protocol_error)? {
        let target = match name.as_str() {
            "toolsListChanged" => &mut tools,
            "promptsListChanged" => &mut prompts,
            "resourcesListChanged" => &mut resources,
            "resourceSubscriptions" => &mut subscriptions,
            _ => continue,
        };
        if target.replace(value.share()).is_some() {
            return Err(McpPeerError::Protocol(
                "duplicate subscription filter field".to_owned(),
            ));
        }
    }
    drop(cursor);

    let mut filter = McpSubscriptionFilter {
        tools_list_changed: tools
            .as_ref()
            .map(|value| value.root().as_bool().map_err(protocol_error))
            .transpose()?,
        prompts_list_changed: prompts
            .as_ref()
            .map(|value| value.root().as_bool().map_err(protocol_error))
            .transpose()?,
        resources_list_changed: resources
            .as_ref()
            .map(|value| value.root().as_bool().map_err(protocol_error))
            .transpose()?,
        resource_subscriptions: None,
    };
    if let Some(raw) = subscriptions {
        if raw.root_kind() != JsonKind::Array {
            return Err(McpPeerError::Protocol(
                "resourceSubscriptions must be an array".to_owned(),
            ));
        }
        let mut values = Vec::new();
        let mut array = raw.array(budget).map_err(protocol_error)?;
        while let Some(value) = array.next_element().map_err(protocol_error)? {
            values.push(value.share());
        }
        drop(array);
        let mut uris = Vec::with_capacity(values.len());
        for value in values {
            uris.push(
                value
                    .root()
                    .as_str(budget)
                    .map_err(protocol_error)?
                    .into_owned(),
            );
        }
        filter.resource_subscriptions = Some(uris);
    }
    Ok(filter)
}

fn validate_final_result(
    result: &JsonDocument,
    expected_id: &McpRequestId,
) -> Result<(), McpPeerError> {
    let mut budget = JsonBudget::start(&MCP_SUBSCRIPTION_JSON, None).map_err(protocol_error)?;
    let result_type = object_member(result, "resultType", &mut budget)?.ok_or_else(|| {
        McpPeerError::Protocol("subscription final result missing resultType".to_owned())
    })?;
    if result_type
        .root()
        .as_str(&mut budget)
        .map_err(protocol_error)?
        != "complete"
    {
        return Err(McpPeerError::Protocol(
            "subscription final result is not complete".to_owned(),
        ));
    }
    let meta = object_member(result, "_meta", &mut budget)?.ok_or_else(|| {
        McpPeerError::Protocol("subscription final result missing metadata".to_owned())
    })?;
    let id = object_member(&meta, SUBSCRIPTION_ID_META_KEY, &mut budget)?
        .ok_or_else(|| McpPeerError::Protocol("subscription final result missing ID".to_owned()))?;
    let id = McpProtocolCodec::standard()
        .decode_request_id(&id)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    if !expected_id.matches_response(&id) {
        return Err(McpPeerError::Protocol(
            "subscription final result ID mismatch".to_owned(),
        ));
    }
    budget.checkpoint().map_err(protocol_error)
}

fn resource_uri(params: Option<&JsonDocument>) -> Result<String, McpPeerError> {
    let params = params
        .ok_or_else(|| McpPeerError::Protocol("resource update missing params".to_owned()))?;
    let mut budget = JsonBudget::start(&MCP_SUBSCRIPTION_JSON, None).map_err(protocol_error)?;
    let uri = object_member(params, "uri", &mut budget)?
        .ok_or_else(|| McpPeerError::Protocol("resource update missing uri".to_owned()))?;
    let uri = uri
        .root()
        .as_str(&mut budget)
        .map_err(protocol_error)?
        .into_owned();
    budget.checkpoint().map_err(protocol_error)?;
    Ok(uri)
}

fn object_member(
    document: &JsonDocument,
    expected: &str,
    budget: &mut JsonBudget,
) -> Result<Option<JsonDocument>, McpPeerError> {
    if document.root_kind() != JsonKind::Object {
        return Err(McpPeerError::Protocol(format!(
            "expected object while reading {expected}"
        )));
    }
    let mut found = None;
    let mut cursor = document.object(budget).map_err(protocol_error)?;
    while let Some((name, value)) = cursor.next_decoded_member().map_err(protocol_error)? {
        if name == expected {
            if found.is_some() {
                return Err(McpPeerError::Protocol(format!(
                    "duplicate {expected} field"
                )));
            }
            found = Some(value.share());
        }
    }
    Ok(found)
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
    use pi_core::json::JsonDocument;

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
        ) -> Result<JsonDocument, McpHandlerError> {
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
            std::str::from_utf8(params.unwrap().as_value_bytes())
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
        for forbidden in ["rmcp::", "serde_json::Value", "RawValue"] {
            assert!(
                !source.contains(forbidden),
                "forbidden dependency: {forbidden}"
            );
        }
    }
}
