mod supervisor_tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use pi_plugin::AbortHandle;

    use super::super::supervisor::*;
    use crate::DaemonError;

    #[tokio::test]
    async fn supervisor_restarts_transient_worker_exit_with_backoff_but_stops_on_fatal_storage_code()
     {
        // Verify exact default exponential backoff schedule: 1s, 2s, 4s, 8s, 16s, 30s (capped at 30s).
        let default_opts = SupervisorOptions::default();
        let default_schedule: Vec<u64> = (1..=7)
            .map(|n| default_opts.backoff_for_failure(n).as_secs())
            .collect();
        assert_eq!(default_schedule, vec![1, 2, 4, 8, 16, 30, 30]);

        // Run fast deterministic supervision (`base = 1ms`, `max = 30ms`):
        // Attempts 1..=6 exit transiently (`1, 2, 4, 8, 16, 30ms`), Attempt 7 exits with `EXIT_FATAL_STORAGE` (78)
        // and MUST stop immediately without scheduling a 7th backoff or an 8th attempt!
        let observed_backoffs_ms = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(Mutex::new(Vec::new()));

        let opts = SupervisorOptions::default()
            .with_backoff(Duration::from_millis(1), Duration::from_millis(30))
            .with_healthy_reset_window(Duration::from_secs(10))
            .with_backoff_observer({
                let sink = Arc::clone(&observed_backoffs_ms);
                move |consecutive, delay| {
                    sink.lock()
                        .unwrap()
                        .push((consecutive, delay.as_millis() as u64));
                }
            });

        let (_abort, signal) = AbortHandle::new();
        let err = run_supervisor_with_options(opts, signal, {
            let attempts = Arc::clone(&attempts);
            move |attempt| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.lock().unwrap().push(attempt);
                    if attempt <= 6 {
                        WorkerExit::from_exit_code(1, Some(format!("transient crash #{attempt}")))
                    } else {
                        WorkerExit::from_exit_code(
                            EXIT_FATAL_STORAGE,
                            Some("SQLite state.db corrupt".to_owned()),
                        )
                    }
                }
            }
        })
        .await
        .expect_err("fatal storage code must terminate supervisor with FatalStorage");

        assert!(
            err.is_fatal_storage(),
            "expected FatalStorage error, got: {err:?}"
        );
        assert_eq!(*attempts.lock().unwrap(), vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            *observed_backoffs_ms.lock().unwrap(),
            vec![(1, 1), (2, 2), (3, 4), (4, 8), (5, 16), (6, 30)],
            "supervisor must apply exponential backoff 1,2,4,8,16,30 and stop immediately on fatal storage"
        );
    }

    #[tokio::test]
    async fn supervisor_resets_backoff_after_healthy_window_and_stops_on_clean_or_already_running()
    {
        let observed_backoffs_ms = Arc::new(Mutex::new(Vec::new()));
        let opts = SupervisorOptions::default()
            .with_backoff(Duration::from_millis(2), Duration::from_millis(30))
            .with_healthy_reset_window(Duration::from_millis(15))
            .with_backoff_observer({
                let sink = Arc::clone(&observed_backoffs_ms);
                move |consecutive, delay| {
                    sink.lock()
                        .unwrap()
                        .push((consecutive, delay.as_millis() as u64));
                }
            });

        let (_abort, signal) = AbortHandle::new();
        run_supervisor_with_options(opts, signal, |attempt| async move {
            match attempt {
                1 => WorkerExit::from_result(Err(DaemonError::TransientStorage("err-1".into()))),
                2 => WorkerExit::from_result(Err(DaemonError::TransientStorage("err-2".into()))),
                3 => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    WorkerExit::from_result(Err(DaemonError::TransientStorage(
                        "err-after-healthy".into(),
                    )))
                }
                _ => WorkerExit::CleanShutdown,
            }
        })
        .await
        .expect("clean shutdown on attempt 4 must return Ok(())");

        assert_eq!(
            *observed_backoffs_ms.lock().unwrap(),
            vec![(1, 2), (2, 4), (1, 2)],
            "healthy run >= healthy_reset_window must reset consecutive backoff to base"
        );

        let already_err = run_supervisor(|_attempt| async move {
            WorkerExit::from_result(Err(DaemonError::AlreadyRunning {
                lock_path: PathBuf::from("/tmp/daemon.lock"),
            }))
        })
        .await
        .expect_err("AlreadyRunning must stop immediately without restarting");
        assert!(already_err.is_already_running());
    }

    #[tokio::test]
    async fn supervisor_stops_immediately_without_retrying_on_invalid_input() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let observed_backoffs = Arc::new(Mutex::new(Vec::new()));
        let opts = SupervisorOptions::default()
            .with_backoff(Duration::from_millis(1), Duration::from_millis(30))
            .with_max_restarts(5)
            .with_backoff_observer({
                let sink = Arc::clone(&observed_backoffs);
                move |consecutive, delay| {
                    sink.lock().unwrap().push((consecutive, delay));
                }
            });

        let (_abort, signal) = AbortHandle::new();
        let err = run_supervisor_with_options(opts, signal, {
            let attempts = Arc::clone(&attempts);
            move |attempt| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.lock().unwrap().push(attempt);
                    WorkerExit::from_result(Err(DaemonError::InvalidInput(
                        "native plugin uses ABI 44; host requires ABI 45".to_owned(),
                    )))
                }
            }
        })
        .await
        .expect_err("InvalidInput must terminate supervisor immediately");

        assert!(
            matches!(err, DaemonError::InvalidInput(ref msg) if msg.contains("ABI 45")),
            "expected InvalidInput error, got: {err:?}"
        );
        assert_eq!(
            *attempts.lock().unwrap(),
            vec![1],
            "InvalidInput must fail fast on attempt 1 without retry loop"
        );
        assert!(
            observed_backoffs.lock().unwrap().is_empty(),
            "InvalidInput must never schedule backoff retries"
        );
    }
}

mod webhook_channel_tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use pi_plugin::channel::{
        ChannelPluginDriver, ChannelPrincipal, ChannelRuntimeContext, InboundKind, InboxReceipt,
        OutboundLevel, ThreadContextMessage, ThreadKey,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::super::webhook_channel::*;
    use crate::{
        DaemonError, DaemonStore, DurableInbox, DurableOutbox, OutboxDispatcher,
        OutboxEnqueueRequest, PairingService, PrivateDaemonDir, RunOutboxContext,
    };

    async fn send_http_post(
        addr: SocketAddr,
        path: &str,
        bearer: Option<&str>,
        body: &serde_json::Value,
    ) -> (u16, String) {
        let payload = serde_json::to_vec(body).expect("serialize request body");
        let auth_header = match bearer {
            Some(token) => format!("Authorization: Bearer {token}\r\n"),
            None => String::new(),
        };
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{auth_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );

        let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write headers");
        stream.write_all(&payload).await.expect("write body");
        stream.flush().await.expect("flush request");

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .expect("read http response");
        let text = String::from_utf8_lossy(&raw);
        let (head, resp_body) = text
            .split_once("\r\n\r\n")
            .expect("HTTP response header/body separator");
        let status_line = head.lines().next().expect("HTTP status line");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("parse u16 status code");
        (code, resp_body.to_owned())
    }

    #[tokio::test]
    async fn local_webhook_channel_authenticates_bearer_and_roundtrips_through_channel_driver() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store.clone(), pairing.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());
        let dispatcher = OutboxDispatcher::new(outbox.clone());

        // Non-loopback bind address is rejected upfront.
        let public_bind_err = LocalWebhookChannelPlugin::new(
            LocalWebhookOptions::loopback("secret").with_bind_addr("0.0.0.0:9988".parse().unwrap()),
        );
        assert!(
            matches!(public_bind_err, Err(DaemonError::InvalidInput(_))),
            "non-loopback bind_addr must be rejected"
        );

        let t0 = pi_utils::time::unix_timestamp_ms();
        let webhook_thread = ThreadKey::new(LOCAL_WEBHOOK_CHANNEL_ID, "ci-pipeline");
        pairing
            .bind_owner(
                LOCAL_WEBHOOK_CHANNEL_ID,
                "local-owner",
                &webhook_thread,
                true,
                t0,
            )
            .expect("bind local-webhook owner");

        let callback_captured = Arc::new(Mutex::new(Vec::new()));
        let plugin = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback(
                "super-secret-bearer-token",
            ))
            .expect("construct local-webhook")
            .with_delivery_callback({
                let sink = Arc::clone(&callback_captured);
                move |delivery| {
                    sink.lock().unwrap().push(delivery.clone());
                }
            }),
        );

        let driver = ChannelPluginDriver::new(vec![plugin.clone()]).expect("build channel driver");
        driver
            .start_all(ChannelRuntimeContext::new(Arc::new(inbox.clone())))
            .await;

        let addr = tokio::time::timeout(Duration::from_secs(2), plugin.wait_until_listening())
            .await
            .expect("local-webhook must start listening");

        // 1. Missing and wrong Bearer tokens are rejected with 401 Unauthorized.
        let (no_auth_status, _) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            None,
            &json!({ "title": "Unauthorized", "body": "should be rejected" }),
        )
        .await;
        assert_eq!(no_auth_status, 401);

        let (wrong_auth_status, _) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            Some("wrong-token"),
            &json!({ "title": "Wrong token", "body": "should be rejected" }),
        )
        .await;
        assert_eq!(wrong_auth_status, 401);
        assert_eq!(
            inbox
                .claim_next_ready(pi_utils::time::unix_timestamp_ms(), 4)
                .expect("claim after unauthorized"),
            None
        );

        // 2. Valid Bearer token admits inbound event into DurableInbox and returns receipt.
        let (ok_status, resp_json) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            Some("super-secret-bearer-token"),
            &json!({
                "text": "Investigate failed deploy #812",
                "dedupeKey": "deploy-812",
                "externalMessageId": "wh-msg-812"
            }),
        )
        .await;
        assert!(
            ok_status == 200 || ok_status == 202,
            "expected 200/202, got {ok_status}: {resp_json}"
        );
        let receipt: InboxReceipt = serde_json::from_str(&resp_json).expect("decode InboxReceipt");
        assert!(!receipt.receipt_id.is_empty());
        assert!(!receipt.ignored);

        let now_ms = pi_utils::time::unix_timestamp_ms();
        let claim = inbox
            .claim_next_ready(now_ms, 4)
            .expect("claim admitted webhook event")
            .expect("claim must exist");
        assert_eq!(claim.thread, webhook_thread);
        assert!(matches!(
            claim.envelopes[0].kind,
            InboundKind::Prompt { ref text, .. } if text == "Investigate failed deploy #812"
        ));

        // 3. Round-trip outbound delivery through Outbox -> OutboxDispatcher -> ChannelPluginDriver -> LocalWebhookChannelPlugin.
        let run_ctx = RunOutboxContext::from_claim(&claim);
        outbox
            .finalize_run_output(
                &run_ctx,
                Some("Root cause: missing DB migration 042 on staging."),
                now_ms + 10,
            )
            .expect("finalize conversational webhook reply");
        outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "Rollback recommended for deploy #812.",
                )
                .with_title("Deploy #812 Triage"),
                now_ms + 20,
            )
            .expect("enqueue urgent follow-up");

        let report = dispatcher
            .dispatch_due(&driver, now_ms + 20)
            .await
            .expect("dispatch webhook outbox");
        assert_eq!(report.delivered, 2);

        let captured = plugin.deliveries();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].target, webhook_thread);
        assert_eq!(captured[0].level, OutboundLevel::DirectReply);
        assert_eq!(
            captured[0].body,
            "Root cause: missing DB migration 042 on staging."
        );
        assert_eq!(captured[1].level, OutboundLevel::Urgent);
        assert_eq!(captured[1].body, "Rollback recommended for deploy #812.");
        assert_eq!(callback_captured.lock().unwrap().len(), 2);

        inbox
            .complete_claim(&claim.claim_id, now_ms + 30)
            .expect("complete claim");
        driver.shutdown(Duration::from_secs(2)).await;
        assert_eq!(
            plugin.local_addr(),
            None,
            "bound_addr must reset after graceful shutdown"
        );
    }

    #[tokio::test]
    async fn webhook_excludes_dropped_and_deduplicated_prompts_from_thread_history_and_bounds_buffers()
     {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing.clone());

        let webhook_thread = ThreadKey::new(LOCAL_WEBHOOK_CHANNEL_ID, "ci-pipeline");
        pairing
            .bind_owner(
                LOCAL_WEBHOOK_CHANNEL_ID,
                "local-owner",
                &webhook_thread,
                true,
                pi_utils::time::unix_timestamp_ms(),
            )
            .expect("bind owner");

        let plugin = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("secret-xyz"))
                .expect("construct plugin"),
        );
        let driver = ChannelPluginDriver::new(vec![plugin.clone()]).expect("build driver");
        driver
            .start_all(ChannelRuntimeContext::new(Arc::new(inbox)))
            .await;
        let addr = tokio::time::timeout(Duration::from_secs(2), plugin.wait_until_listening())
            .await
            .expect("listening");

        // 1. Unallowlisted non-owner prompt is dropped by `DurableInbox` (`ignored: true`)
        //    and MUST NOT pollute `thread_history`.
        let (drop_status, drop_body) = send_http_post(
            addr,
            "/v1/inbox/ci-pipeline",
            Some("secret-xyz"),
            &json!({
                "senderId": "unpaired-mallory",
                "text": "spoofed non-owner message"
            }),
        )
        .await;
        assert_eq!(drop_status, 202);
        let drop_receipt: InboxReceipt = serde_json::from_str(&drop_body).unwrap();
        assert!(drop_receipt.ignored);

        let (_abort, signal) = pi_plugin::AbortHandle::new();
        let history_after_drop = driver
            .read_thread_context(&webhook_thread, 50, signal.clone())
            .await
            .expect("read thread history after dropped prompt");
        assert!(
            history_after_drop.is_empty(),
            "dropped prompts must not be recorded in thread_history, got: {history_after_drop:?}"
        );

        // 2. Duplicate prompt with same `dedupeKey` (`deduplicated: true`) MUST NOT be recorded twice.
        for _ in 0..2 {
            let (status, _) = send_http_post(
                addr,
                "/v1/inbox/ci-pipeline",
                Some("secret-xyz"),
                &json!({
                    "text": "once-only prompt",
                    "dedupeKey": "dedupe-key-1"
                }),
            )
            .await;
            assert_eq!(status, 202);
        }
        let history_after_dup = driver
            .read_thread_context(&webhook_thread, 50, signal)
            .await
            .expect("read thread history after duplicate prompt");
        assert_eq!(
            history_after_dup.len(),
            1,
            "deduplicated prompt replay must not duplicate thread_history entries"
        );

        // 3. Thread history ring buffer caps at `MAX_WEBHOOK_THREAD_HISTORY`, evicting oldest first.
        let mut overflow = Vec::with_capacity(MAX_WEBHOOK_THREAD_HISTORY + 10);
        for idx in 0..(MAX_WEBHOOK_THREAD_HISTORY + 10) {
            overflow.push(ThreadContextMessage {
                external_message_id: format!("seed-{idx}"),
                sender: ChannelPrincipal::new("local-owner"),
                text: format!("msg-{idx}"),
                timestamp_ms: Some(idx as i64),
            });
        }
        plugin.seed_thread_context(webhook_thread.clone(), overflow);
        let (_abort2, signal2) = pi_plugin::AbortHandle::new();
        let bounded = driver
            .read_thread_context(&webhook_thread, MAX_WEBHOOK_THREAD_HISTORY + 50, signal2)
            .await
            .expect("read bounded thread context");
        assert_eq!(bounded.len(), MAX_WEBHOOK_THREAD_HISTORY);
        assert_eq!(bounded[0].external_message_id, "seed-10");

        driver.shutdown(Duration::from_secs(2)).await;
    }
}

mod engine_tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use pi_plugin::channel::{
        ChannelPrincipal, ControlAction, InboundEnvelope, InboundKind, InboxSink, ThreadKey,
    };
    use tokio::sync::Notify;

    use super::super::*;

    #[derive(Default)]
    struct InterruptSpyHost {
        interrupted_targets: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DaemonSessionHost for InterruptSpyHost {
        async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
            Ok(HostClaimOutcome {
                claim_id: claim.claim_id,
                thread: claim.thread,
                session_id: "sess-spy".to_owned(),
                session_jsonl_path: None,
                active_cwd: PathBuf::from("/tmp"),
                active_workspace: None,
                deferred_for_approval: false,
                diagnostics: Vec::new(),
            })
        }

        async fn evict_idle_sessions(&self) -> usize {
            0
        }

        fn active_in_memory_session_count(&self) -> usize {
            0
        }

        fn thread_for_session(&self, _session_id: &str) -> Option<ThreadKey> {
            None
        }

        async fn list_sessions(
            &self,
            _now_ms: i64,
        ) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
            Ok(Vec::new())
        }

        async fn session_snapshot(
            &self,
            target: &str,
            _now_ms: i64,
        ) -> Result<DaemonSessionSnapshot, DaemonError> {
            Err(DaemonError::InvalidInput(format!("unknown {target}")))
        }

        async fn steer_or_resolve_idle_session(
            &self,
            target: &str,
            _text: &str,
        ) -> Result<(String, ThreadKey, bool), DaemonError> {
            Err(DaemonError::InvalidInput(format!("unknown {target}")))
        }

        async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError> {
            self.interrupted_targets
                .lock()
                .unwrap()
                .push(target.to_owned());
            Ok(("sess-spy".to_owned(), true))
        }

        async fn release_session_lease(
            &self,
            target: &str,
        ) -> Result<SessionLeaseRelease, DaemonError> {
            Err(DaemonError::InvalidInput(format!("unknown {target}")))
        }

        async fn handoff_session(
            &self,
            thread: &ThreadKey,
            session_id_or_path: &str,
        ) -> Result<DaemonHandoffReport, DaemonError> {
            Ok(DaemonHandoffReport {
                session_id: session_id_or_path.to_owned(),
                thread: thread.clone(),
                session_jsonl_path: PathBuf::from("/tmp/spy.jsonl"),
            })
        }

        fn list_worktrees(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        fn prune_worktrees(
            &self,
            _max_idle_ms: i64,
        ) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
            Ok(Vec::new())
        }

        async fn shutdown(&self) -> Result<(), DaemonError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn notifying_inbox_sink_guards_interrupt_behind_auth_and_dedupe_and_trims_target() {
        let sandbox = tempfile::tempdir().expect("tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        pairing
            .bind_owner(
                "feishu",
                "ou_owner",
                &ThreadKey::new("feishu", "oc_dm"),
                true,
                1_000,
            )
            .expect("bind owner");

        let host = Arc::new(InterruptSpyHost::default());
        let sink = NotifyingInboxSink {
            inbox: DurableInbox::new(store.clone(), pairing.clone()),
            outbox: DurableOutbox::new(store, pairing),
            host: host.clone(),
            wake_notify: Arc::new(Notify::new()),
        };

        // 1. Non-owner ControlAction::Interrupt MUST be dropped and NEVER invoke `host.interrupt_session`.
        let non_owner_interrupt = InboundEnvelope::new(
            ThreadKey::thread("feishu", "oc_grp", "om_root_1"),
            ChannelPrincipal::new("ou_mallory").with_verified_owner(true),
            InboundKind::Control {
                action: ControlAction::Interrupt,
            },
        )
        .with_dedupe_key("ev-non-owner-stop");
        let receipt = sink
            .admit(non_owner_interrupt)
            .await
            .expect("admit non-owner");
        assert!(receipt.ignored, "non-owner interrupt must be ignored");
        assert!(
            host.interrupted_targets.lock().unwrap().is_empty(),
            "non-owner interrupt must NEVER call host.interrupt_session"
        );

        // 2. Owner-authorized queued ControlAction::Interrupt with surrounding whitespace trims
        //    channel_id, conversation_id, and thread_id before calling `host.interrupt_session`.
        let owner_interrupt = InboundEnvelope::new(
            ThreadKey::thread("  feishu  ", "  oc_grp  ", "  om_root_1  "),
            ChannelPrincipal::new("ou_owner"),
            InboundKind::Control {
                action: ControlAction::Interrupt,
            },
        )
        .with_dedupe_key("ev-owner-stop-1");
        let receipt = sink
            .admit(owner_interrupt.clone())
            .await
            .expect("admit owner");
        assert!(!receipt.ignored && !receipt.deduplicated);
        assert_eq!(
            *host.interrupted_targets.lock().unwrap(),
            vec!["feishu:oc_grp:om_root_1".to_owned()]
        );

        // 3. Deduplicated retry of the same owner interrupt MUST NOT invoke `host.interrupt_session` again.
        let dup_receipt = sink.admit(owner_interrupt).await.expect("admit duplicate");
        assert!(dup_receipt.deduplicated);
        assert_eq!(
            host.interrupted_targets.lock().unwrap().len(),
            1,
            "deduplicated interrupt must NEVER invoke host.interrupt_session again"
        );

        // 4. Owner-authorized interrupt with whitespace-only thread_id omits empty thread suffix.
        let dm_interrupt = InboundEnvelope::new(
            ThreadKey {
                channel_id: " feishu ".to_owned(),
                conversation_id: " oc_dm ".to_owned(),
                thread_id: Some("   ".to_owned()),
            },
            ChannelPrincipal::new("ou_owner"),
            InboundKind::Control {
                action: ControlAction::Interrupt,
            },
        )
        .with_dedupe_key("ev-owner-stop-2");
        let dm_receipt = sink.admit(dm_interrupt).await.expect("admit dm interrupt");
        assert!(!dm_receipt.ignored && !dm_receipt.deduplicated);
        assert_eq!(
            *host.interrupted_targets.lock().unwrap(),
            vec![
                "feishu:oc_grp:om_root_1".to_owned(),
                "feishu:oc_dm".to_owned()
            ]
        );
    }
}
