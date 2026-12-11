use std::sync::Arc;

use pi_plugin::channel::{
    ApprovalAction, ChannelPrincipal, InboundEnvelope, InboundKind, ReplyPolicy, ThreadKey,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;

use super::protocol::{
    DaemonLiveEvent, DaemonPairReport, DaemonReloadReport, DaemonStatusReport, DaemonSteerReport,
    IpcRequest, IpcResponse, read_ndjson_frame, write_ndjson_frame,
};
use crate::memory::dreaming::load_dreaming_state;
use crate::runtime::EngineSharedState;
use crate::{DaemonError, DreamingState, PAIRING_CODE_TTL_MS};

fn daemon_error_to_ipc(err: DaemonError) -> IpcResponse {
    let code = match &err {
        DaemonError::AlreadyRunning { .. } => "already_running",
        DaemonError::InsecurePath(_) => "insecure_path",
        DaemonError::FatalStorage(_) => "fatal_storage",
        DaemonError::TransientStorage(_) => "transient_storage",
        DaemonError::InvalidInput(_) => "invalid_input",
        DaemonError::Io(_) => "io_error",
    };
    IpcResponse::Error {
        code: code.to_owned(),
        message: err.to_string(),
    }
}

pub(in crate::runtime) async fn handle_ipc_connection(
    stream: UnixStream,
    state: Arc<EngineSharedState>,
) -> Result<(), DaemonError> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        let maybe_request = tokio::select! {
            () = state.stop_signal.wait() => return Ok(()),
            read_res = read_ndjson_frame::<_, IpcRequest>(&mut reader) => read_res?,
        };
        let Some(request) = maybe_request else {
            break;
        };
        if let IpcRequest::SubscribeSession { target } = request {
            let mut live_rx = state.live_events_tx.subscribe();
            let now_ms = pi_utils::time::unix_timestamp_ms();
            match state.host.session_snapshot(&target, now_ms).await {
                Ok(snapshot) => {
                    let subscribed_id = snapshot.session_id.clone();
                    write_ndjson_frame(
                        &mut write_half,
                        &IpcResponse::Snapshot {
                            snapshot: Box::new(snapshot),
                        },
                    )
                    .await?;

                    loop {
                        tokio::select! {
                            () = state.stop_signal.wait() => break,
                            buf = reader.fill_buf() => {
                                match buf {
                                    Ok([]) | Err(_) => break,
                                    Ok(bytes) => {
                                        let len = bytes.len();
                                        reader.consume(len);
                                    }
                                }
                            }
                            recv = live_rx.recv() => {
                                match recv {
                                    Ok(event) if event.session_id() == subscribed_id => {
                                        if write_ndjson_frame(
                                            &mut write_half,
                                            &IpcResponse::LiveEvent {
                                                event: Box::new(event),
                                            },
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    write_ndjson_frame(&mut write_half, &daemon_error_to_ipc(err)).await?;
                }
            }
            return Ok(());
        }

        let is_stop = matches!(request, IpcRequest::Stop);
        let response = match dispatch_ipc_request(request, &state).await {
            Ok(resp) => resp,
            Err(err) => daemon_error_to_ipc(err),
        };
        write_ndjson_frame(&mut write_half, &response).await?;
        if is_stop {
            state.stop_handle.abort();
            state.wake_notify.notify_waiters();
            return Ok(());
        }
    }

    Ok(())
}

async fn dispatch_ipc_request(
    request: IpcRequest,
    state: &Arc<EngineSharedState>,
) -> Result<IpcResponse, DaemonError> {
    let now_ms = pi_utils::time::unix_timestamp_ms();

    match request {
        IpcRequest::Status => {
            let _ = state.host.evict_idle_sessions().await;
            let uptime_ms = u64::try_from(now_ms.saturating_sub(state.started_at_ms)).unwrap_or(0);
            let pending_list = state.approvals.list_pending_approvals(None, now_ms)?;
            let pending_approval_ids: Vec<String> = pending_list
                .iter()
                .map(|item| item.approval_id.clone())
                .collect();
            let webhook_listen_addr = state
                .options
                .webhook_addr_probe
                .as_ref()
                .and_then(|probe| probe());

            let status = DaemonStatusReport {
                pid: std::process::id(),
                started_at_ms: state.started_at_ms,
                uptime_ms,
                socket_path: state.socket_path.clone(),
                webhook_listen_addr,
                channel_generation: state.channel_driver.generation(),
                active_channels: state.channel_driver.channel_ids(),
                channel_diagnostics: state.channel_driver.diagnostics(),
                inbox: state.inbox.queue_counts()?,
                pending_approvals: pending_list.len(),
                pending_approval_ids,
                active_in_memory_sessions: state.host.active_in_memory_session_count(),
                outbox: state.outbox.status_counts()?,
                default_owner_route: state.pairing.default_owner_route()?,
                permission_mode: state
                    .options
                    .permission_mode_probe
                    .as_ref()
                    .map(|probe| probe()),
                permission_rules: state
                    .options
                    .permission_rules_probe
                    .as_ref()
                    .map(|probe| probe()),
                dreaming: match state.host.dreaming_state()? {
                    Some(ds) => Some(ds),
                    None => Some(load_dreaming_state(state.inbox.store())?),
                },
            };
            Ok(IpcResponse::Status {
                status: Box::new(status),
            })
        }
        IpcRequest::Reload => {
            let mut diagnostics = Vec::new();
            let channel_generation = if let Some(ref reload_fn) = state.options.channel_reload_fn {
                let factories =
                    reload_fn(&state.options.prepare_context).map_err(DaemonError::InvalidInput)?;
                state
                    .channel_driver
                    .swap_generation(
                        &state.options.prepare_context,
                        factories,
                        state.channel_runtime_context(),
                        state.options.channel_drain_timeout,
                    )
                    .await
                    .map_err(|err| DaemonError::InvalidInput(err.to_string()))?
            } else {
                state.channel_driver.generation()
            };
            diagnostics.extend(state.host.reload_host().await?);
            diagnostics.extend(
                state
                    .channel_driver
                    .diagnostics()
                    .into_iter()
                    .filter(|d| d.generation == channel_generation)
                    .map(|d| format!("[{}] {}", d.channel_id, d.message)),
            );
            Ok(IpcResponse::Reloaded {
                report: DaemonReloadReport {
                    channel_generation,
                    active_channels: state.channel_driver.channel_ids(),
                    diagnostics,
                },
            })
        }
        IpcRequest::Stop => Ok(IpcResponse::Stopping),
        IpcRequest::Pair { channel_id, list } => {
            let mut issued_code = None;
            let mut expires_at_ms = None;
            let target_channel = channel_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            if !list {
                let ch = target_channel.as_deref().ok_or_else(|| {
                    DaemonError::InvalidInput(
                        "channel_id is required to issue a 6-digit pairing code (or pass --list)"
                            .to_owned(),
                    )
                })?;
                let code = state.pairing.issue_code(ch, now_ms)?;
                issued_code = Some(code);
                expires_at_ms = Some(now_ms.saturating_add(PAIRING_CODE_TTL_MS));
            }

            let report = DaemonPairReport {
                channel_id: target_channel,
                issued_code,
                expires_at_ms,
                default_owner_route: state.pairing.default_owner_route()?,
                owner_pairings: state.pairing.list_owner_pairings()?,
            };
            Ok(IpcResponse::Paired {
                report: Box::new(report),
            })
        }
        IpcRequest::Approve {
            approval_id,
            actor_id,
            session_wide,
        } => resolve_and_wake_approval(
            state,
            &approval_id,
            if session_wide {
                ApprovalAction::ApproveForSession
            } else {
                ApprovalAction::Approve
            },
            actor_id,
            now_ms,
        ),
        IpcRequest::Reject {
            approval_id,
            reason,
            actor_id,
            wake,
        } => {
            if wake {
                resolve_and_wake_approval(
                    state,
                    &approval_id,
                    ApprovalAction::Reject { reason },
                    actor_id,
                    now_ms,
                )
            } else {
                resolve_approval_silently(
                    state,
                    &approval_id,
                    ApprovalAction::Reject { reason },
                    actor_id,
                    now_ms,
                )
            }
        }
        IpcRequest::Revise {
            approval_id,
            instruction,
            actor_id,
        } => resolve_and_wake_approval(
            state,
            &approval_id,
            ApprovalAction::Revise { instruction },
            actor_id,
            now_ms,
        ),
        IpcRequest::Handoff {
            session_id_or_path,
            thread,
        } => {
            let report = state
                .host
                .handoff_session(&thread, &session_id_or_path)
                .await?;
            Ok(IpcResponse::HandedOff { report })
        }
        IpcRequest::WorktreeList => {
            let worktrees = state.host.list_worktrees()?;
            Ok(IpcResponse::Worktrees { worktrees })
        }
        IpcRequest::WorktreePrune { max_idle_ms } => {
            let pruned = state.host.prune_worktrees(max_idle_ms)?;
            Ok(IpcResponse::WorktreesPruned { pruned })
        }
        IpcRequest::ListSessions => {
            let sessions = state.host.list_sessions(now_ms).await?;
            Ok(IpcResponse::Sessions { sessions })
        }
        IpcRequest::SubscribeSession { .. } => Err(DaemonError::InvalidInput(
            "SubscribeSession is handled by the streaming connection loop".to_owned(),
        )),
        IpcRequest::SteerSession { target, text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(DaemonError::InvalidInput(
                    "steer text must not be empty".to_owned(),
                ));
            }
            let (session_id, thread, steered_live) = state
                .host
                .steer_or_resolve_idle_session(&target, trimmed)
                .await?;
            let queued_inbox_receipt_id = if steered_live {
                None
            } else {
                let envelope = InboundEnvelope::new(
                    thread.clone(),
                    ChannelPrincipal::new("cli:owner").with_verified_owner(true),
                    InboundKind::Prompt {
                        text: trimmed.to_owned(),
                        attachments: Vec::new(),
                        workspace_hint: None,
                        reply_policy: ReplyPolicy::Conversational,
                    },
                );
                let outcome = state.inbox.admit_trusted(envelope, now_ms)?;
                state.wake_notify.notify_one();
                outcome.receipt_id().map(str::to_owned)
            };
            Ok(IpcResponse::SessionSteered {
                report: DaemonSteerReport {
                    session_id,
                    thread,
                    steered_live_run: steered_live,
                    queued_inbox_receipt_id,
                },
            })
        }
        IpcRequest::InterruptSession { target } => {
            let (session_id, was_running) = state.host.interrupt_session(&target).await?;
            Ok(IpcResponse::SessionInterrupted {
                session_id,
                was_running,
            })
        }
        IpcRequest::ReleaseSessionLease { target } => {
            let release = state.host.release_session_lease(&target).await?;
            Ok(IpcResponse::LeaseReleased { release })
        }
        IpcRequest::TriggerDream { force } => {
            let mut report = state.host.run_dream(force, now_ms).await?;
            if state.host.dreaming_state()?.is_none() && report.state == DreamingState::default() {
                report.state = load_dreaming_state(state.inbox.store())?;
            }
            Ok(IpcResponse::DreamReport(report))
        }
    }
}

fn resolve_and_wake_approval(
    state: &Arc<EngineSharedState>,
    approval_id: &str,
    action: ApprovalAction,
    actor_id: Option<String>,
    now_ms: i64,
) -> Result<IpcResponse, DaemonError> {
    let actor = actor_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cli:owner".to_owned());

    let (resolution, wake_receipt_id) = state.approvals.resolve_and_enqueue_ipc_wake(
        approval_id,
        action,
        &actor,
        |resolved_approval| {
            state
                .host
                .thread_for_session(&resolved_approval.session_id)
                .or_else(|| resolved_approval.thread.clone())
                .unwrap_or_else(|| {
                    ThreadKey::new("ipc", format!("session:{}", resolved_approval.session_id))
                })
        },
        now_ms,
    )?;

    let _ = state
        .live_events_tx
        .send(DaemonLiveEvent::ApprovalResolved {
            session_id: resolution.approval.session_id.clone(),
            approval: Box::new(resolution.approval.clone()),
        });
    state.wake_notify.notify_one();

    Ok(IpcResponse::ApprovalResolved {
        resolution: Box::new(resolution),
        wake_receipt_id,
    })
}

fn resolve_approval_silently(
    state: &Arc<EngineSharedState>,
    approval_id: &str,
    action: ApprovalAction,
    actor_id: Option<String>,
    now_ms: i64,
) -> Result<IpcResponse, DaemonError> {
    let actor = actor_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cli:owner".to_owned());

    let resolution = state
        .approvals
        .resolve_approval(approval_id, action, &actor, now_ms)?;

    let _ = state
        .live_events_tx
        .send(DaemonLiveEvent::ApprovalResolved {
            session_id: resolution.approval.session_id.clone(),
            approval: Box::new(resolution.approval.clone()),
        });

    Ok(IpcResponse::ApprovalResolved {
        resolution: Box::new(resolution),
        wake_receipt_id: None,
    })
}
