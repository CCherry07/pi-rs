//! Logical operations over frozen callable views and exact connection owners.

use pi_core::{ContentBlock, TextContent, ToolSpec, ToolUpdate};
use pi_plugin::{ToolContext, ToolUpdateSink};
use serde_json::value::RawValue;
use std::sync::Arc;

use super::*;
use crate::peer::{McpHttpFailure, McpPeerError, McpRequestHandle};
use crate::supervisor::{
    ConnectionAdmission, OwnedConnectionSlot, WeakConnectionSlot, WeakMcpGenerationReadiness,
};
use crate::wire::{RawRequest, RemoteTool};
use operation::{LogicalOperation, OperationError, OperationGuard, RequestControl};

pub(super) struct CallableGrant {
    remote: RemoteTool,
    spec: ToolSpec,
    policy: McpServerPolicy,
}

pub(super) struct ConnectionBinding {
    ownership: ConnectionOwnership,
    grants: BTreeMap<String, CallableGrant>,
}

enum ConnectionOwnership {
    Supervised {
        authority: WeakMcpGenerationReadiness,
        slot: WeakConnectionSlot,
    },
    Explicit(OwnedConnectionSlot),
}

impl ConnectionBinding {
    fn authority(&self) -> Option<WeakMcpGenerationReadiness> {
        match &self.ownership {
            ConnectionOwnership::Supervised { authority, .. } => Some(authority.clone()),
            ConnectionOwnership::Explicit(_) => None,
        }
    }

    async fn acquire(&self) -> Result<ConnectionAdmission, McpRequestError> {
        match &self.ownership {
            ConnectionOwnership::Supervised { slot, .. } => {
                slot.acquire().await.map_err(McpRequestError::Control)
            }
            ConnectionOwnership::Explicit(owner) => match owner.acquire().await {
                Ok(admission) => Ok(admission),
                Err(crate::supervisor::AdmissionError::Control(error)) => {
                    Err(McpRequestError::Control(error))
                }
                Err(crate::supervisor::AdmissionError::Closed(connection)) => {
                    connection.handler.stderr.finish().await;
                    Err(McpRequestError::Disconnected(
                        connection.handler.stderr.message("Connection closed"),
                    ))
                }
            },
        }
    }

    fn supervised_slot(&self) -> Option<&WeakConnectionSlot> {
        match &self.ownership {
            ConnectionOwnership::Supervised { slot, .. } => Some(slot),
            ConnectionOwnership::Explicit(_) => None,
        }
    }

    fn slot(&self) -> WeakConnectionSlot {
        match &self.ownership {
            ConnectionOwnership::Supervised { slot, .. } => slot.clone(),
            ConnectionOwnership::Explicit(owner) => owner.downgrade(),
        }
    }

    pub(super) fn owned(&self) -> Option<&OwnedConnectionSlot> {
        match &self.ownership {
            ConnectionOwnership::Explicit(owner) => Some(owner),
            _ => None,
        }
    }

    pub(super) fn diagnostic(&self) -> Option<String> {
        use crate::supervisor::ConnectionReadiness;
        match self.slot().readiness() {
            ConnectionReadiness::Ready(_) | ConnectionReadiness::Connecting => None,
            ConnectionReadiness::Disconnected(inventory) => Some(
                inventory
                    .connection
                    .handler
                    .stderr
                    .message("Connection closed"),
            ),
            ConnectionReadiness::Failed(error) => Some(error.to_string()),
            ConnectionReadiness::Retired => Some("Connection closed".into()),
        }
    }
}

impl McpToolSet {
    pub(crate) fn with_supervision(
        &self,
        authority: WeakMcpGenerationReadiness,
    ) -> Result<Self, OperationError> {
        self.bind_connections(|old| {
            Ok(ConnectionOwnership::Supervised {
                slot: authority
                    .connection_slot(&old.name)
                    .ok_or(OperationError::AuthorityRetired)?,
                authority: authority.clone(),
            })
        })
    }

    pub(super) fn with_explicit_connections(
        &self,
        mut owners: BTreeMap<String, OwnedConnectionSlot>,
    ) -> Result<Self, McpError> {
        self.bind_connections(|old| {
            owners
                .remove(&old.name)
                .map(ConnectionOwnership::Explicit)
                .ok_or_else(|| McpError::Initialize {
                    server: old.name.clone(),
                    message: "connection owner is unavailable".into(),
                })
        })
    }

    fn bind_connections<E>(
        &self,
        mut ownership: impl FnMut(&ConnectedServer) -> Result<ConnectionOwnership, E>,
    ) -> Result<Self, E> {
        let mut servers = Vec::new();
        let mut tools = Vec::new();
        for old in &self.inner.servers {
            let grants = self
                .inner
                .tools
                .iter()
                .filter(|tool| Arc::ptr_eq(&tool.server, old))
                .map(|tool| {
                    (
                        tool.remote_name.clone(),
                        CallableGrant {
                            remote: tool.frozen_remote.clone(),
                            spec: tool.spec(),
                            policy: old.policy.clone(),
                        },
                    )
                })
                .collect();
            let server = Arc::new(ConnectedServer {
                name: old.name.clone(),
                policy: old.policy.clone(),
                connection: old.connection.clone(),
                binding: Some(ConnectionBinding {
                    ownership: ownership(old)?,
                    grants,
                }),
            });
            tools.extend(
                self.inner
                    .tools
                    .iter()
                    .filter(|tool| Arc::ptr_eq(&tool.server, old))
                    .map(|tool| {
                        Arc::new(McpTool::new(
                            server.clone(),
                            tool.frozen_remote.clone(),
                            tool.descriptor.name.clone(),
                        ))
                    }),
            );
            servers.push(server);
        }
        let resource_tools = create_resource_tools(
            servers
                .iter()
                .filter(|server| server.resources_visible())
                .cloned()
                .collect(),
        );
        Ok(Self {
            inner: Arc::new(McpPool {
                inventory: self.inner.inventory.clone(),
                authorization_required: self.inner.authorization_required.clone(),
                servers,
                tools,
                resource_tools,
            }),
        })
    }
}

pub(crate) struct RequestOperation<'a> {
    server: &'a ConnectedServer,
    context: &'a ToolContext,
    guard: OperationGuard,
    admission: Option<ConnectionAdmission>,
    deadline: tokio::time::Instant,
}

impl ConnectedServer {
    pub(crate) fn operation<'a>(&'a self, context: &'a ToolContext) -> RequestOperation<'a> {
        RequestOperation {
            server: self,
            context,
            guard: OperationGuard::new(
                context.signal().clone(),
                self.binding.as_ref().and_then(ConnectionBinding::authority),
            ),
            admission: None,
            deadline: tokio::time::Instant::now() + self.policy.timeout,
        }
    }

    pub(crate) async fn request(
        &self,
        context: &ToolContext,
        request: RawRequest,
        tool: &str,
        updates: &ToolUpdateSink,
    ) -> Result<Arc<RawValue>, McpRequestError> {
        let resource = request.is_resource();
        let mut operation = self.operation(context);
        loop {
            match operation.request(request.clone(), tool, updates).await {
                Ok(result) => return Ok(result),
                Err(error) => {
                    if !operation.recover(&error, resource).await? {
                        return Err(error);
                    }
                }
            }
        }
    }
}

impl RequestOperation<'_> {
    fn control(&self) -> LogicalOperation {
        self.guard.operation()
    }

    fn host_tools(&self) -> Result<Option<Vec<ToolSpec>>, McpRequestError> {
        if self.context.run_id().is_none() {
            return Ok(None);
        }
        match self.context.session.tools() {
            Ok(specs) => Ok(Some(specs)),
            Err(pi_plugin::PluginContextError::Unbound) => Ok(None),
            Err(_) => Err(McpRequestError::Control(OperationError::AuthorityRetired)),
        }
    }

    async fn connection(
        &mut self,
        request: &RawRequest,
    ) -> Result<Arc<McpConnection>, McpRequestError> {
        let control = self.control();
        control.check().map_err(McpRequestError::Control)?;
        let Some(view) = &self.server.binding else {
            return Ok(self.server.connection.clone());
        };
        drop(self.host_tools()?);
        if self.admission.is_none() {
            self.admission = Some(tokio::select! {
                biased;
                () = self.context.signal().wait() => return Err(McpRequestError::Aborted),
                () = control.wait_retired() => return Err(McpRequestError::Control(OperationError::AuthorityRetired)),
                () = tokio::time::sleep_until(self.deadline) => return Err(McpRequestError::Timeout(self.server.policy.timeout)),
                result = view.acquire() => result?,
            });
        }
        control.check().map_err(McpRequestError::Control)?;
        let specs = self.host_tools()?;
        let admission = self.admission.as_ref().expect("admitted connection");
        if request.is_tool_call() {
            let remote_name = request
                .remote_name
                .as_deref()
                .ok_or(McpRequestError::Control(OperationError::InventoryChanged))?;
            let grant = view
                .grants
                .get(remote_name)
                .ok_or(McpRequestError::Control(OperationError::InventoryChanged))?;
            if grant.policy != self.server.policy
                || grant.policy.exposure_for(remote_name) == McpExposure::Hidden
                || specs.is_some_and(|specs| !specs.contains(&grant.spec))
                || !Arc::ptr_eq(&self.server.connection, &admission.inventory.connection)
                    && !admission
                        .inventory
                        .tools
                        .iter()
                        .any(|remote| remote == &grant.remote)
            {
                return Err(McpRequestError::Control(OperationError::InventoryChanged));
            }
        } else if self.server.policy.exposure == McpExposure::Hidden
            || !admission
                .inventory
                .connection
                .metadata()
                .capabilities()
                .resources()
        {
            return Err(McpRequestError::Control(OperationError::InventoryChanged));
        }
        Ok(admission.inventory.connection.clone())
    }

    pub(crate) async fn request(
        &mut self,
        request: RawRequest,
        tool: &str,
        updates: &ToolUpdateSink,
    ) -> Result<Arc<RawValue>, McpRequestError> {
        let error = match self.request_once(request, tool, updates).await {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let Some((challenge, requires_sign_in)) = error.auth_challenge() else {
            return Err(error);
        };
        self.control().check().map_err(McpRequestError::Control)?;
        drop(self.host_tools()?);
        let connection = self
            .admission
            .as_ref()
            .map_or(&self.server.connection, |admission| {
                &admission.inventory.connection
            });
        let required = McpAuthorizationRequired {
            server: self.server.name.clone(),
            provider: connection.provider_auth.clone(),
            static_authorization: !requires_sign_in,
            challenge,
        };
        if !required.static_authorization
            && let Some(slot) = self
                .server
                .binding
                .as_ref()
                .and_then(ConnectionBinding::supervised_slot)
        {
            slot.require_authorization(connection, required.clone())
                .map_err(McpRequestError::Control)?;
        }
        Err(McpRequestError::AuthorizationRequired {
            required,
            source: Box::new(error),
        })
    }

    async fn request_once(
        &mut self,
        request: RawRequest,
        tool: &str,
        updates: &ToolUpdateSink,
    ) -> Result<Arc<RawValue>, McpRequestError> {
        let connection = self.connection(&request).await?;
        let logical = self.control();
        let control = RequestControl::new(logical.clone(), &connection.dispatch);
        control.check_dispatch().map_err(McpRequestError::Control)?;
        let usage = match connection.admit() {
            Ok(usage) => usage,
            Err(_) if self.server.binding.is_none() => {
                connection.handler.stderr.finish().await;
                return Err(McpRequestError::Disconnected(
                    connection.handler.stderr.message("Connection closed"),
                ));
            }
            Err(error) => return Err(McpRequestError::Control(error)),
        };
        let mut progress = connection.handler.progress.subscribe();
        let handle = tokio::select! {
            biased;
            () = self.context.signal().wait() => return Err(McpRequestError::Aborted),
            () = logical.wait_retired() => return Err(McpRequestError::Control(OperationError::AuthorityRetired)),
            () = tokio::time::sleep_until(self.deadline) => return Err(McpRequestError::Timeout(self.server.policy.timeout)),
            result = connection.peer.request_with_recovery(
                request.method,
                Some(request.params),
                control.recovery_budget(),
            ) => result.map_err(McpRequestError::Peer)?,
        };
        let progress_token = handle.id().as_bytes().to_vec();
        let mut active = ActiveRequest {
            handle: Some(handle),
            usage: Some(usage),
        };
        loop {
            tokio::select! {
                biased;
                () = self.context.signal().wait() => {
                    active.cancel().await;
                    return Err(McpRequestError::Aborted);
                }
                () = logical.wait_retired() => {
                    active.cancel().await;
                    return Err(McpRequestError::Control(OperationError::AuthorityRetired));
                }
                () = tokio::time::sleep_until(self.deadline) => {
                    active.cancel().await;
                    return Err(McpRequestError::Timeout(self.server.policy.timeout));
                }
                result = active.handle.as_mut().expect("active request").receive() => {
                    active.handle.take();
                    control.check_completion().map_err(McpRequestError::Control)?;
                    return result.map_err(|error| connection.request_error(error));
                }
                notification = progress.recv() => {
                    if let Ok(notification) = notification
                        && notification.progress_token == progress_token
                    {
                        self.deadline = tokio::time::Instant::now() + self.server.policy.timeout;
                        let text = notification.message.unwrap_or_else(|| match notification.total {
                            Some(total) => format!("Progress {}/{total}", notification.progress),
                            None => format!("Progress {}", notification.progress),
                        });
                        let _ = updates.send(ToolUpdate {
                            content: vec![ContentBlock::Text(TextContent::new(text))],
                            details: Some(progress_details(&self.server.name, tool)),
                        });
                    }
                }
            }
        }
    }

    pub(crate) async fn recover(
        &mut self,
        error: &McpRequestError,
        resource: bool,
    ) -> Result<bool, McpRequestError> {
        let Some(view) = &self.server.binding else {
            return Ok(false);
        };
        let expired = matches!(error.http(), Some(McpHttpFailure::SessionExpired));
        let transient = resource
            && view.supervised_slot().is_some()
            && matches!(
                error.http(),
                Some(McpHttpFailure::Status {
                    transient: true,
                    ..
                })
            );
        if !expired && !transient {
            return Ok(false);
        }
        let control = self.control();
        control.check().map_err(McpRequestError::Control)?;
        if expired && let Some(admission) = &self.admission {
            view.slot()
                .expire(&admission.inventory.connection)
                .map_err(McpRequestError::Control)?;
        }
        if !control.try_recover().map_err(McpRequestError::Control)? {
            return Ok(false);
        }
        self.admission.take();
        if transient {
            tokio::select! {
                biased;
                () = self.context.signal().wait() => return Err(McpRequestError::Aborted),
                () = control.wait_retired() => return Err(McpRequestError::Control(OperationError::AuthorityRetired)),
                () = tokio::time::sleep_until(self.deadline) => return Err(McpRequestError::Timeout(self.server.policy.timeout)),
                () = tokio::time::sleep(Duration::from_millis(250)) => {},
            }
        }
        Ok(true)
    }
}

impl McpConnection {
    fn request_error(&self, error: McpPeerError) -> McpRequestError {
        if matches!(error, McpPeerError::Closed | McpPeerError::TransportClosed)
            || self.is_closed() && !matches!(error, McpPeerError::Http(_))
        {
            return McpRequestError::Disconnected(self.handler.stderr.message("Connection closed"));
        }
        McpRequestError::Peer(error)
    }
}

impl McpRequestError {
    fn http(&self) -> Option<&McpHttpFailure> {
        match self {
            Self::AuthorizationRequired { source, .. } => source.http(),
            Self::Peer(McpPeerError::Http(error)) => Some(error),
            _ => None,
        }
    }

    fn auth_challenge(&self) -> Option<(Option<String>, bool)> {
        let McpHttpFailure::Authentication {
            challenge,
            requires_sign_in,
        } = self.http()?
        else {
            return None;
        };
        Some((challenge.clone(), *requires_sign_in))
    }
}

struct ActiveRequest {
    handle: Option<McpRequestHandle>,
    usage: Option<ConnectionUse>,
}

impl ActiveRequest {
    fn cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let handle = self.handle.take()?;
        let usage = self.usage.take();
        Some(tokio::spawn(async move {
            let _usage = usage;
            let _ = tokio::time::timeout(
                SHUTDOWN_TIMEOUT,
                handle.cancel(Some("MCP application request cancelled".into())),
            )
            .await;
        }))
    }

    async fn cancel(&mut self) {
        if let Some(task) = self.cleanup() {
            let _ = task.await;
        }
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        if self.handle.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            self.cleanup();
        }
    }
}

fn progress_details(server: &str, tool: &str) -> Arc<RawValue> {
    let bytes = serde_json::to_vec(&serde_json::json!({"server": server, "tool": tool})).unwrap();
    pi_core::json::parse_raw_value(&bytes).unwrap()
}
