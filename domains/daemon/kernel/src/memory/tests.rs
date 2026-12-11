use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_core::{Environment, ToolCallId};
use pi_plugin::channel::{
    ChannelDeliveryError, ChannelPlugin, ChannelPluginDriver, OutboundDelivery, OutboundLevel,
    OutboundReceipt, ThreadKey,
};
use pi_plugin::{AbortHandle, Tool, ToolContext, ToolUpdateSink};
use serde_json::json;

use super::*;
use crate::{
    DaemonError, DaemonStore, DurableOutbox, OutboxDispatcher, OutboxEnqueueRequest,
    OutboxRetryPolicy, OutboxStatus, PairingService, PrivateDaemonDir, RunOutboxContext,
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
        _signal: pi_plugin::AbortSignal,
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

#[test]
fn home_memory_initializes_0700_0600_skeleton_and_never_overwrites_user_edits() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");

    let home = DaemonHomeMemory::open_and_initialize(&dir).expect("initialize daemon home");
    assert_eq!(home.home_dir(), dir.path().join("home"));
    assert_eq!(
        home.instructions_path(),
        dir.path().join("home/instructions.md")
    );
    assert_eq!(home.index_path(), dir.path().join("home/index.md"));
    assert_eq!(home.notes_dir(), dir.path().join("home/notes"));

    assert!(home.home_dir().is_dir());
    assert!(home.notes_dir().is_dir());
    assert!(home.instructions_path().is_file());
    assert!(home.index_path().is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let home_mode = std::fs::symlink_metadata(home.home_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let notes_mode = std::fs::symlink_metadata(home.notes_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let instructions_mode = std::fs::symlink_metadata(home.instructions_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let index_mode = std::fs::symlink_metadata(home.index_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(home_mode, 0o700, "home/ must be 0700");
        assert_eq!(notes_mode, 0o700, "home/notes/ must be 0700");
        assert_eq!(instructions_mode, 0o600, "instructions.md must be 0600");
        assert_eq!(index_mode, 0o600, "index.md must be 0600");
    }

    let initial_instructions = home
        .read_instructions_prefix()
        .expect("read instructions")
        .expect("default instructions must be non-empty");
    assert!(initial_instructions.contains("index.md"));
    assert!(initial_instructions.contains("checkpoint_save"));
    assert!(initial_instructions.contains("workspace_enter"));

    let initial_index = home
        .render_wakeup_index_section()
        .expect("render default index section");
    assert!(initial_index.contains("# Personal Notes Index"));
    assert!(initial_index.contains(&home.notes_dir().display().to_string()));

    // User edits instructions.md and index.md; re-initialization must NEVER overwrite them.
    let custom_instructions = "Custom owner rules:\n- Always verify staging metrics first.\n";
    let custom_index =
        "# Personal Notes Index\n- [notes/staging.md]: Staging cluster ports and alerts\n";
    std::fs::write(home.instructions_path(), custom_instructions).expect("edit instructions.md");
    std::fs::write(home.index_path(), custom_index).expect("edit index.md");

    let reopened =
        DaemonHomeMemory::open_and_initialize(&dir).expect("re-open existing daemon home");
    assert_eq!(
        std::fs::read_to_string(reopened.instructions_path()).unwrap(),
        custom_instructions
    );
    assert_eq!(
        std::fs::read_to_string(reopened.index_path()).unwrap(),
        custom_index
    );

    // Symlinks on home/, notes/, instructions.md, and index.md must all be rejected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = sandbox.path().join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("file.md");
        std::fs::write(&outside_file, "outside").unwrap();

        let sym_instr_agent = sandbox.path().join("sym-instr-agent");
        let sym_instr_dir = PrivateDaemonDir::open(&sym_instr_agent).unwrap();
        std::fs::create_dir_all(sym_instr_dir.path().join("home/notes")).unwrap();
        symlink(
            &outside_file,
            sym_instr_dir.path().join("home/instructions.md"),
        )
        .unwrap();
        assert!(matches!(
            DaemonHomeMemory::open_and_initialize(&sym_instr_dir),
            Err(DaemonError::InsecurePath(_))
        ));

        let sym_index_agent = sandbox.path().join("sym-index-agent");
        let sym_index_dir = PrivateDaemonDir::open(&sym_index_agent).unwrap();
        std::fs::create_dir_all(sym_index_dir.path().join("home/notes")).unwrap();
        symlink(&outside_file, sym_index_dir.path().join("home/index.md")).unwrap();
        assert!(matches!(
            DaemonHomeMemory::open_and_initialize(&sym_index_dir),
            Err(DaemonError::InsecurePath(_))
        ));

        let sym_notes_agent = sandbox.path().join("sym-notes-agent");
        let sym_notes_dir = PrivateDaemonDir::open(&sym_notes_agent).unwrap();
        std::fs::create_dir_all(sym_notes_dir.path().join("home")).unwrap();
        symlink(&outside, sym_notes_dir.path().join("home/notes")).unwrap();
        assert!(matches!(
            DaemonHomeMemory::open_and_initialize(&sym_notes_dir),
            Err(DaemonError::InsecurePath(_))
        ));

        let sym_home_agent = sandbox.path().join("sym-home-agent");
        let sym_home_dir = PrivateDaemonDir::open(&sym_home_agent).unwrap();
        symlink(&outside, sym_home_dir.path().join("home")).unwrap();
        assert!(matches!(
            DaemonHomeMemory::open_and_initialize(&sym_home_dir),
            Err(DaemonError::InsecurePath(_))
        ));
    }
}

#[test]
fn index_md_wakeup_section_truncates_safely_on_multibyte_cjk_and_emoji_boundaries() {
    assert_eq!(MAX_INDEX_MD_PROMPT_BYTES, 4_096);

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let home = DaemonHomeMemory::open_and_initialize(&dir).expect("initialize daemon home");

    // 1. Construct >4,096 bytes where byte index 4,096 lands inside 3-byte CJK char '记' (bytes 4094..4097).
    let mut cjk_content = "a".repeat(4_094);
    cjk_content.push('记');
    cjk_content.push_str("TAIL_AFTER_CJK");
    assert_eq!(&cjk_content.as_bytes()[4_094..4_097], "记".as_bytes());
    assert!(cjk_content.len() > MAX_INDEX_MD_PROMPT_BYTES);
    assert!(!cjk_content.is_char_boundary(MAX_INDEX_MD_PROMPT_BYTES));

    assert_eq!(
        truncate_utf8_at_char_boundary(&cjk_content, MAX_INDEX_MD_PROMPT_BYTES).len(),
        4_094
    );

    std::fs::write(home.index_path(), &cjk_content).expect("write CJK boundary index.md");
    let rendered_cjk = home
        .render_wakeup_index_section()
        .expect("render CJK-truncated index.md without panicking");
    assert!(!rendered_cjk.contains('记'));
    assert!(!rendered_cjk.contains("TAIL_AFTER_CJK"));
    assert!(rendered_cjk.to_lowercase().contains("truncat"));
    assert!(rendered_cjk.contains(&home.notes_dir().display().to_string()));

    // 2. Construct >4,096 bytes where byte index 4,096 lands inside 4-byte emoji '🧠' (bytes 4094..4098).
    let mut emoji_content = "b".repeat(4_094);
    emoji_content.push('🧠');
    emoji_content.push_str("TAIL_AFTER_EMOJI");
    assert_eq!(&emoji_content.as_bytes()[4_094..4_098], "🧠".as_bytes());
    assert!(emoji_content.len() > MAX_INDEX_MD_PROMPT_BYTES);
    assert!(!emoji_content.is_char_boundary(MAX_INDEX_MD_PROMPT_BYTES));

    assert_eq!(
        truncate_utf8_at_char_boundary(&emoji_content, MAX_INDEX_MD_PROMPT_BYTES).len(),
        4_094
    );

    std::fs::write(home.index_path(), &emoji_content).expect("write emoji boundary index.md");
    let rendered_emoji = home
        .render_wakeup_index_section()
        .expect("render emoji-truncated index.md without panicking");
    assert!(!rendered_emoji.contains('🧠'));
    assert!(!rendered_emoji.contains("TAIL_AFTER_EMOJI"));
    assert!(rendered_emoji.to_lowercase().contains("truncat"));
    assert!(rendered_emoji.contains(&home.notes_dir().display().to_string()));
}

#[test]
fn classify_candidate_path_detects_instructions_allows_notes_and_rejects_symlink_escape_outside_notes()
 {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let fake_home = sandbox.path().join("fake-home");
    let agent_dir = fake_home.join(".pi/agent");
    let dir = PrivateDaemonDir::open(&agent_dir).expect("open daemon dir");
    let home = DaemonHomeMemory::open_and_initialize(&dir).expect("initialize daemon home");

    let repo_cwd = sandbox.path().join("repo");
    std::fs::create_dir_all(&repo_cwd).unwrap();

    // Direct, relative, and tilde-prefixed instructions.md detection.
    assert_eq!(
        home.classify_candidate_path(&repo_cwd, &home.instructions_path().display().to_string()),
        DaemonHomePathKind::Instructions
    );
    assert_eq!(
        home.classify_candidate_path(home.home_dir(), "instructions.md"),
        DaemonHomePathKind::Instructions
    );
    assert_eq!(
        home.classify_candidate_path(&home.notes_dir(), "../instructions.md"),
        DaemonHomePathKind::Instructions
    );
    assert_eq!(
        home.classify_candidate_path_with_home(
            &repo_cwd,
            "~/.pi/agent/daemon/home/instructions.md",
            Some(&fake_home),
        ),
        DaemonHomePathKind::Instructions
    );

    // index.md, notes/, existing notes, and non-existent nested notes paths -> PersonalNotes.
    assert_eq!(
        home.classify_candidate_path(&repo_cwd, &home.index_path().display().to_string()),
        DaemonHomePathKind::PersonalNotes
    );
    assert_eq!(
        home.classify_candidate_path(home.home_dir(), "notes"),
        DaemonHomePathKind::PersonalNotes
    );
    assert_eq!(
        home.classify_candidate_path(home.home_dir(), "notes/nested/new-topic.md"),
        DaemonHomePathKind::PersonalNotes
    );
    assert_eq!(
        home.classify_candidate_path_with_home(
            &repo_cwd,
            "~/.pi/agent/daemon/home/notes/rca.md",
            Some(&fake_home),
        ),
        DaemonHomePathKind::PersonalNotes
    );

    // Other files under home/ -> OtherHome; outside paths -> Outside.
    assert_eq!(
        home.classify_candidate_path(home.home_dir(), "scratch.txt"),
        DaemonHomePathKind::OtherHome
    );
    assert_eq!(
        home.classify_candidate_path(home.home_dir(), "."),
        DaemonHomePathKind::OtherHome
    );
    assert_eq!(
        home.classify_candidate_path(&repo_cwd, "src/lib.rs"),
        DaemonHomePathKind::Outside
    );
    assert_eq!(
        home.classify_candidate_path(home.home_dir(), "../state.db"),
        DaemonHomePathKind::Outside
    );
    assert_eq!(
        home.classify_candidate_path_with_home(&repo_cwd, "~", Some(&fake_home)),
        DaemonHomePathKind::Outside
    );
    assert_eq!(
        home.classify_candidate_path(Path::new("/"), "~"),
        DaemonHomePathKind::Outside
    );

    // Symlink escape inside notes/ (both existing target, directory symlink with non-existent leaf,
    // and dangling symlink) must return DaemonHomePathKind::Outside.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside_dir = sandbox.path().join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let secret_file = outside_dir.join("secret.rs");
        std::fs::write(&secret_file, "const SECRET: &str = \"x\";\n").unwrap();

        let escape_link = home.notes_dir().join("escape.md");
        symlink(&secret_file, &escape_link).expect("create symlink escape.md");
        assert_eq!(
            home.classify_candidate_path(&repo_cwd, &escape_link.display().to_string()),
            DaemonHomePathKind::Outside
        );
        assert_eq!(
            home.classify_candidate_path(home.home_dir(), "notes/escape.md"),
            DaemonHomePathKind::Outside
        );

        let linked_dir = home.notes_dir().join("linked_dir");
        symlink(&outside_dir, &linked_dir).expect("create directory symlink");
        assert_eq!(
            home.classify_candidate_path(home.home_dir(), "notes/linked_dir/new_note.md"),
            DaemonHomePathKind::Outside
        );
        assert_eq!(
            home.classify_candidate_path(
                home.home_dir(),
                "notes/linked_dir/../outside-dir/secret.rs"
            ),
            DaemonHomePathKind::Outside
        );

        let dangling_link = home.notes_dir().join("dangling.md");
        symlink(outside_dir.join("not-yet-created.md"), &dangling_link)
            .expect("create dangling symlink");
        assert_eq!(
            home.classify_candidate_path(home.home_dir(), "notes/dangling.md"),
            DaemonHomePathKind::Outside
        );
    }
}

#[tokio::test]
async fn checkpoint_save_tool_sets_updates_and_clears_workspace_and_global_checkpoints() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let outbox = DurableOutbox::new(store, pairing);

    let tool = CheckpointSaveTool::new(outbox.clone());
    assert_eq!(tool.spec().name.as_str(), CHECKPOINT_SAVE_TOOL_NAME);

    let (_abort, signal) = AbortHandle::new();

    // 1. Reject missing or empty `summary` on `"set"` (both default and explicit `"set"`).
    for bad_args in [
        json!({}),
        json!({ "action": "set" }),
        json!({ "action": "set", "summary": "   " }),
        json!({ "action": "invalid", "summary": "ok" }),
        json!({ "scope": "invalid", "summary": "ok" }),
    ] {
        let raw = pi_core::json::parse_raw_value(&serde_json::to_vec(&bad_args).unwrap()).unwrap();
        let (updates, _rx) = ToolUpdateSink::channel();
        assert!(
            tool.execute(
                ToolContext::standalone(signal.clone()),
                ToolCallId::from("cp-bad"),
                raw,
                updates,
            )
            .await
            .is_err(),
            "expected error for invalid args {bad_args}"
        );
    }

    // 2. Reject `summary` > 1,000 Unicode chars while accepting exactly 1,000 multi-byte chars.
    let too_long = "记".repeat(1_001);
    let too_long_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({ "summary": too_long })).unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    assert!(
        tool.execute(
            ToolContext::standalone(signal.clone()),
            ToolCallId::from("cp-too-long"),
            too_long_raw,
            updates,
        )
        .await
        .is_err()
    );

    let exact_1000 = "记".repeat(1_000);
    let exact_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({ "summary": exact_1000 })).unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    let exact_res = tool
        .execute(
            ToolContext::standalone(signal.clone()),
            ToolCallId::from("cp-1000"),
            exact_raw,
            updates,
        )
        .await
        .expect(
            "exactly 1,000 Unicode chars must succeed (falls back to global when no workspace)",
        );
    assert!(!exact_res.is_error);
    let global_cp = outbox
        .load_task_checkpoint(None)
        .unwrap()
        .expect("global checkpoint stored when RunOutboxContext has no workspace");
    assert_eq!(global_cp.scope_key, "global");
    assert_eq!(global_cp.workspace, None);
    assert_eq!(global_cp.summary.chars().count(), 1_000);

    // 3. Set and update active workspace checkpoint using RunOutboxContext::workspace().
    let ws_ctx = RunOutboxContext::silent_unless_actionable()
        .with_workspace("svc-order")
        .with_now_ms(10_000);
    let set_ws_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "summary": "Triggered staging canary v1",
            "waiting_for": "15m error-rate check"
        }))
        .unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    let set_ws_res = tool
        .execute(
            ToolContext::standalone(signal.clone())
                .with_env(Environment::empty().with_extension(ws_ctx)),
            ToolCallId::from("cp-ws-1"),
            set_ws_raw,
            updates,
        )
        .await
        .expect("save workspace checkpoint");
    assert!(!set_ws_res.is_error);

    let ws_cp = outbox
        .load_task_checkpoint(Some("svc-order"))
        .unwrap()
        .expect("workspace checkpoint exists");
    assert_eq!(ws_cp.scope_key, "svc-order");
    assert_eq!(ws_cp.workspace.as_deref(), Some("svc-order"));
    assert_eq!(ws_cp.summary, "Triggered staging canary v1");
    assert_eq!(ws_cp.waiting_for.as_deref(), Some("15m error-rate check"));
    assert_eq!(ws_cp.updated_at_ms, 10_000);

    // Update workspace checkpoint + explicitly overwrite global checkpoint from a workspace run.
    let ws_ctx_2 = RunOutboxContext::silent_unless_actionable()
        .with_workspace("svc-order")
        .with_now_ms(20_000);
    let update_ws_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "action": "set",
            "scope": "current",
            "summary": "Canary v1 passed; awaiting prod bake",
            "waiting_for": "prod bake green"
        }))
        .unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    tool.execute(
        ToolContext::standalone(signal.clone())
            .with_env(Environment::empty().with_extension(ws_ctx_2.clone())),
        ToolCallId::from("cp-ws-2"),
        update_ws_raw,
        updates,
    )
    .await
    .expect("update workspace checkpoint");

    let ws_cp_updated = outbox
        .load_task_checkpoint(Some("svc-order"))
        .unwrap()
        .unwrap();
    assert_eq!(
        ws_cp_updated.summary,
        "Canary v1 passed; awaiting prod bake"
    );
    assert_eq!(
        ws_cp_updated.waiting_for.as_deref(),
        Some("prod bake green")
    );
    assert_eq!(ws_cp_updated.updated_at_ms, 20_000);

    let set_global_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "action": "set",
            "scope": "global",
            "summary": "Global maintenance check complete"
        }))
        .unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    tool.execute(
        ToolContext::standalone(signal.clone())
            .with_env(Environment::empty().with_extension(ws_ctx_2.clone())),
        ToolCallId::from("cp-global-2"),
        set_global_raw,
        updates,
    )
    .await
    .expect("update global checkpoint from workspace run");

    let global_updated = outbox.load_task_checkpoint(None).unwrap().unwrap();
    assert_eq!(global_updated.summary, "Global maintenance check complete");
    assert_eq!(global_updated.waiting_for, None);

    // 4. Clear workspace checkpoint (must preserve global) and then clear global checkpoint.
    let clear_ws_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "action": "clear",
            "scope": "current"
        }))
        .unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    tool.execute(
        ToolContext::standalone(signal.clone())
            .with_env(Environment::empty().with_extension(ws_ctx_2.clone())),
        ToolCallId::from("cp-clear-ws"),
        clear_ws_raw,
        updates,
    )
    .await
    .expect("clear workspace checkpoint");

    assert_eq!(
        outbox.load_task_checkpoint(Some("svc-order")).unwrap(),
        None
    );
    assert!(
        outbox.load_task_checkpoint(None).unwrap().is_some(),
        "clearing workspace checkpoint must not delete global checkpoint"
    );

    let clear_global_raw = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
            "action": "clear",
            "scope": "global"
        }))
        .unwrap(),
    )
    .unwrap();
    let (updates, _rx) = ToolUpdateSink::channel();
    tool.execute(
        ToolContext::standalone(signal).with_env(Environment::empty().with_extension(ws_ctx_2)),
        ToolCallId::from("cp-clear-global"),
        clear_global_raw,
        updates,
    )
    .await
    .expect("clear global checkpoint");

    assert_eq!(outbox.load_task_checkpoint(None).unwrap(), None);
}

#[test]
fn dreaming_scheduler_skips_with_zero_work_when_no_new_sessions_and_preserves_last_dream_at_ms() {
    use std::time::{Duration, UNIX_EPOCH};

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let inbox = crate::DurableInbox::new(store.clone(), pairing);
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    // Verify dream_thread_key / is_dream_thread helpers.
    let dream_thread = dream_thread_key();
    assert_eq!(dream_thread.channel_id, DREAM_THREAD_CHANNEL);
    assert_eq!(dream_thread.conversation_id, DREAM_THREAD_CONVERSATION);
    assert!(is_dream_thread(&dream_thread));
    assert!(!is_dream_thread(&ThreadKey::new("feishu", "dm-owner")));

    // Verify exact DreamingConfig defaults & deny_unknown_fields.
    let cfg: DreamingConfig =
        serde_json::from_str("{}").expect("deserialize default DreamingConfig");
    assert_eq!(
        cfg,
        DreamingConfig {
            enabled: true,
            interval_ms: 86_400_000,
            min_idle_ms: 300_000,
            stale_checkpoint_ttl_ms: 604_800_000,
            max_transcript_excerpt_bytes: 24_576,
        }
    );
    assert!(serde_json::from_str::<DreamingConfig>(r#"{"unknownField":1}"#).is_err());

    let scheduler = DreamingScheduler::new(store, inbox.clone(), &sessions_dir, cfg);
    let initial_state = scheduler.load_state().expect("load default dreaming state");
    assert_eq!(initial_state.last_dream_at_ms, 0);
    assert_eq!(initial_state.cooldown_until_ms, 0);
    assert_eq!(initial_state.last_reviewed_mtime_ms, 0);
    assert_eq!(initial_state.last_status, "never");

    // Seed only `dreaming.jsonl` and a header-only `.jsonl`: neither qualifies as new activity.
    let t0 = 1_750_000_000_000_i64;
    let dreaming_path = sessions_dir.join(DREAM_SESSION_FILENAME);
    std::fs::write(
        &dreaming_path,
        concat!(
            r#"{"kind":"header","version":4,"id":"dream-old","createdAt":1749999000000}"#,
            "\n",
            r#"{"kind":"entry","lane":"main","type":"message","id":"m1","seq":1,"parentId":null,"timestamp":"2025-06-21T00:00:00Z","message":{"role":"user","content":"Previous dream","timestamp":1749999000000}}"#,
            "\n"
        ),
    )
    .unwrap();
    let header_only_path = sessions_dir.join("header-only.jsonl");
    std::fs::write(
        &header_only_path,
        concat!(
            r#"{"kind":"header","version":4,"id":"sess-empty","createdAt":1749999000000}"#,
            "\n",
            r#"{"kind":"lane","seq":1,"lane":"main","leafId":null}"#,
            "\n"
        ),
    )
    .unwrap();

    // 0-activity poll returns false and leaves `last_dream_at_ms` untouched (0).
    assert!(
        !scheduler
            .poll_automatic_due(t0, 0, t0 - 400_000)
            .expect("poll with no qualifying sessions")
    );
    let after_skip = scheduler.load_state().expect("reload state");
    assert_eq!(after_skip.last_dream_at_ms, 0);
    assert_eq!(after_skip.last_status, "never");

    // A new qualifying session appears 10s after `t0`, so `t0 + 30_000` MUST still return false
    // without touching disk due to the 60,000 ms in-memory scan throttle.
    let real_session_path = sessions_dir.join("feishu-dm-owner.jsonl");
    {
        let mut f = std::fs::File::create(&real_session_path).unwrap();
        use std::io::Write as _;
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"sess-1","createdAt":1750000010000}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"e1","seq":1,"parentId":null,"timestamp":"2025-06-21T00:00:10Z","message":{{"role":"user","content":"Check service health","timestamp":1750000010000}}}}"#
        )
        .unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis((t0 + 10_000) as u64))
            .unwrap();
    }

    assert!(
        !scheduler
            .poll_automatic_due(t0 + 30_000, 0, t0 - 400_000)
            .expect("60s scan throttle must short-circuit before scanning disk")
    );

    // Once 60,000 ms scan throttle elapses AND system is idle (`min_idle_ms = 300_000`),
    // active runs or insufficient idle time still block, and idle + empty inbox triggers immediately!
    let t_ready = t0 + 60_000;
    assert!(
        !scheduler
            .poll_automatic_due(t_ready, 1, t0 - 400_000)
            .expect("active run blocks automatic dreaming")
    );
    assert!(
        !scheduler
            .poll_automatic_due(t_ready, 0, t_ready - 100_000)
            .expect("insufficient idle time blocks automatic dreaming")
    );
    assert!(
        scheduler
            .poll_automatic_due(t_ready, 0, t0 - 400_000)
            .expect(
                "triggers immediately once 60s throttle & min_idle_ms pass without waiting 24h"
            )
    );

    // Pending DurableInbox work also blocks automatic dreaming.
    let env = pi_plugin::channel::InboundEnvelope::new(
        ThreadKey::new("feishu", "dm-owner"),
        pi_plugin::channel::ChannelPrincipal::new("owner").with_verified_owner(true),
        pi_plugin::channel::InboundKind::Prompt {
            text: "Queued prompt".to_owned(),
            attachments: Vec::new(),
            workspace_hint: None,
            reply_policy: pi_plugin::channel::ReplyPolicy::Conversational,
        },
    );
    inbox
        .admit_trusted(env, t_ready)
        .expect("admit pending prompt");
    assert!(
        !scheduler
            .poll_automatic_due(t_ready + 120_000, 0, t0 - 400_000)
            .expect("non-empty inbox blocks automatic dreaming")
    );

    // Completing the pending inbox item and disabling Dreaming (`enabled = false`) blocks polling.
    let claim = inbox
        .claim_next_ready(t_ready + 120_000, 1)
        .unwrap()
        .unwrap();
    inbox
        .complete_claim(&claim.claim_id, t_ready + 120_001)
        .unwrap();
    let shared_cfg = std::sync::Arc::new(std::sync::RwLock::new(DreamingConfig {
        enabled: false,
        ..DreamingConfig::default()
    }));
    let disabled_scheduler = scheduler.clone().with_shared_config(shared_cfg);
    assert!(
        !disabled_scheduler
            .poll_automatic_due(t_ready + 600_000, 0, t0 - 400_000)
            .expect("disabled config blocks automatic dreaming")
    );

    // After record_completed, polling <24h later returns false, and >=24h later with no newer
    // sessions returns false while preserving last_dream_at_ms.
    let done_at = t_ready + 5_000;
    let done_state = scheduler
        .record_completed(
            done_at,
            "dream-sess-done",
            t0 + 10_000,
            Some("Consolidated"),
        )
        .expect("record completed");
    assert_eq!(done_state.last_dream_at_ms, done_at);
    assert_eq!(done_state.cooldown_until_ms, 0);
    assert_eq!(done_state.last_reviewed_mtime_ms, t0 + 10_000);
    assert_eq!(done_state.last_status, "completed");
    assert!(
        !scheduler
            .poll_automatic_due(done_at + 100_000, 0, done_at - 400_000)
            .expect("within 24h interval must not trigger")
    );
    assert!(
        !scheduler
            .poll_automatic_due(done_at + 86_400_000, 0, done_at)
            .expect("24h later with no newer sessions must skip at 0-token")
    );
    assert_eq!(scheduler.load_state().unwrap().last_dream_at_ms, done_at);
}

#[test]
fn dreaming_scheduler_skipped_budget_sets_24h_cooldown_without_advancing_reviewed_mtime() {
    use std::time::{Duration, UNIX_EPOCH};

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let inbox = crate::DurableInbox::new(store.clone(), pairing);
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let scheduler = DreamingScheduler::new(store, inbox, &sessions_dir, DreamingConfig::default());

    let t1 = 1_750_000_000_000_i64;
    let reviewed_mtime_1 = t1 - 500_000;
    scheduler
        .record_completed(
            t1,
            "dream-sess-1",
            reviewed_mtime_1,
            Some("Consolidated staging notes"),
        )
        .expect("record initial completed dream");

    // A new session arrives after `reviewed_mtime_1`.
    let session_path = sessions_dir.join("sess-new.jsonl");
    {
        let mut f = std::fs::File::create(&session_path).unwrap();
        use std::io::Write as _;
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"sess-new","createdAt":1750001000000}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"m1","seq":1,"parentId":null,"timestamp":"2025-06-21T01:00:00Z","message":{{"role":"user","content":"Investigate Redis spike","timestamp":1750001000000}}}}"#
        )
        .unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis((t1 + 1_000_000) as u64))
            .unwrap();
    }

    let t2 = t1 + 86_400_000;
    assert!(
        scheduler
            .poll_automatic_due(t2, 0, t2 - 600_000)
            .expect("due after 24h with new session")
    );

    // Budget is exhausted -> record_skipped_budget preserves `last_dream_at_ms` & `last_reviewed_mtime_ms`
    // and sets `cooldown_until_ms = t2 + 86_400_000`.
    let skipped = scheduler
        .record_skipped_budget(t2)
        .expect("record skipped budget");
    assert_eq!(skipped.last_dream_at_ms, t1);
    assert_eq!(skipped.last_reviewed_mtime_ms, reviewed_mtime_1);
    assert_eq!(skipped.cooldown_until_ms, t2 + 86_400_000);
    assert_eq!(skipped.last_status, "skipped_budget");

    let persisted = scheduler.load_state().expect("reload persisted state");
    assert_eq!(persisted, skipped);

    // Must NOT loop during the 24h cooldown (even after 60s scan throttle elapses).
    assert!(
        !scheduler
            .poll_automatic_due(t2 + 100, 0, t2 - 600_000)
            .expect("cooldown blocks immediate retry")
    );
    assert!(
        !scheduler
            .poll_automatic_due(t2 + 60_000, 0, t2 - 600_000)
            .expect("cooldown blocks retry past 60s throttle")
    );
    assert!(
        !scheduler
            .poll_automatic_due(t2 + 86_399_999, 0, t2 - 600_000)
            .expect("1ms before cooldown expiry still blocked")
    );

    // Once cooldown expires, the unreviewed session immediately qualifies.
    let t3 = t2 + 86_400_000;
    assert!(
        scheduler
            .poll_automatic_due(t3, 0, t3 - 600_000)
            .expect("unreviewed session triggers once cooldown expires")
    );

    // `record_failed` also preserves `last_dream_at_ms` & `last_reviewed_mtime_ms` while setting short backoff.
    let failed = scheduler
        .record_failed(t3, Some("dream-sess-fail"), Some("transient network error"))
        .expect("record failed");
    assert_eq!(failed.last_dream_at_ms, t1);
    assert_eq!(failed.last_reviewed_mtime_ms, reviewed_mtime_1);
    assert_eq!(failed.last_status, "failed");
    assert_eq!(
        failed.last_summary.as_deref(),
        Some("transient network error")
    );
    assert!(failed.cooldown_until_ms > t3);
}

#[test]
fn dreaming_scheduler_skipped_budget_clamps_short_or_zero_interval_to_scan_throttle_floor() {
    use std::time::{Duration, UNIX_EPOCH};

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let inbox = crate::DurableInbox::new(store.clone(), pairing);
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let t0 = 1_750_000_000_000_i64;
    let session_path = sessions_dir.join("sess-spin.jsonl");
    {
        let mut f = std::fs::File::create(&session_path).unwrap();
        use std::io::Write as _;
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"sess-spin","createdAt":1750000000000}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"m1","seq":1,"parentId":null,"timestamp":"2025-06-21T00:00:00Z","message":{{"role":"user","content":"Spin check","timestamp":1750000000000}}}}"#
        )
        .unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis(t0 as u64))
            .unwrap();
    }

    let cfg = std::sync::Arc::new(std::sync::RwLock::new(DreamingConfig {
        enabled: true,
        interval_ms: 0,
        min_idle_ms: 0,
        ..DreamingConfig::default()
    }));
    let scheduler = DreamingScheduler::new(store, inbox, &sessions_dir, DreamingConfig::default())
        .with_shared_config(std::sync::Arc::clone(&cfg));

    let t1 = t0 + 1_000;
    assert!(
        scheduler
            .poll_automatic_due(t1, 0, t1)
            .expect("due with interval_ms = 0")
    );

    let skipped = scheduler
        .record_skipped_budget(t1)
        .expect("record skipped budget with interval_ms = 0");
    assert!(
        skipped.cooldown_until_ms >= t1 + DREAMING_SCAN_THROTTLE_MS,
        "skipped_budget with interval_ms = 0 must enforce at least {DREAMING_SCAN_THROTTLE_MS}ms cooldown, got {}",
        skipped.cooldown_until_ms - t1
    );
    assert!(
        !scheduler
            .poll_automatic_due(t1, 0, t1)
            .expect("poll immediately after skipped_budget must return false")
    );
    assert!(
        !scheduler
            .poll_automatic_due(
                t1 + DREAMING_SCAN_THROTTLE_MS - 1,
                0,
                t1 + DREAMING_SCAN_THROTTLE_MS - 1
            )
            .expect("poll 1ms before 60s floor expiry must return false")
    );

    // Non-zero interval < 60_000ms must also clamp to 60_000ms floor.
    cfg.write().unwrap().interval_ms = 5_000;
    let t2 = t1 + DREAMING_SCAN_THROTTLE_MS;
    assert!(
        scheduler
            .poll_automatic_due(t2, 0, t2)
            .expect("due once 60s cooldown expires")
    );
    let skipped_short = scheduler
        .record_skipped_budget(t2)
        .expect("record skipped budget with interval_ms = 5_000");
    assert_eq!(
        skipped_short.cooldown_until_ms,
        t2 + DREAMING_SCAN_THROTTLE_MS
    );
    assert!(
        !scheduler
            .poll_automatic_due(t2 + 10_000, 0, t2 + 10_000)
            .expect("poll after 10s with 5s interval must still be blocked by 60s floor")
    );
}

#[test]
fn collect_incremental_transcripts_excludes_dreaming_jsonl_empty_headers_and_truncates_utf8_safely()
{
    use std::io::Write as _;
    use std::time::{Duration, UNIX_EPOCH};

    let sandbox = tempfile::tempdir().expect("create tempdir");
    let sessions_dir = sandbox.path().join("sessions");
    assert_eq!(
        collect_incremental_transcripts(&sessions_dir, 0, 24_576).expect("missing dir -> None"),
        None
    );

    std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");
    let since_mtime_ms = 1_750_000_000_000_i64;

    // 1. Excluded: `dreaming.jsonl` with newer mtime and real messages.
    {
        let mut f = std::fs::File::create(sessions_dir.join(DREAM_SESSION_FILENAME)).unwrap();
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"dream-1","createdAt":1750000100000}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"d1","seq":1,"parentId":null,"timestamp":"2025-06-21T00:00:00Z","message":{{"role":"user","content":"DREAMING_SECRET_EXCLUDED","timestamp":1750000100000}}}}"#
        )
        .unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis((since_mtime_ms + 50_000) as u64))
            .unwrap();
    }

    // 2. Excluded: header-only + non-message entries (0 user/assistant messages).
    {
        let mut f = std::fs::File::create(sessions_dir.join("header-only.jsonl")).unwrap();
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"sess-header-only","createdAt":1750000200000}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"record","type":"abort_requested","id":"r1","seq":1,"lane":"main","timestamp":"2025-06-21T00:00:00Z","runId":"run-1"}}"#
        )
        .unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis((since_mtime_ms + 40_000) as u64))
            .unwrap();
    }

    // 3. Excluded: non-.jsonl sidecar file.
    std::fs::write(
        sessions_dir.join("feishu.thread.json"),
        r#"{"sessionId":"sess-sidecar"}"#,
    )
    .unwrap();

    // 4. Excluded: stale `.jsonl` with `mtime <= since_mtime_ms`.
    {
        let mut f = std::fs::File::create(sessions_dir.join("stale.jsonl")).unwrap();
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"sess-stale","createdAt":1749999000000}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"s1","seq":1,"parentId":null,"timestamp":"2025-06-20T00:00:00Z","message":{{"role":"user","content":"STALE_SESSION_EXCLUDED","timestamp":1749999000000}}}}"#
        )
        .unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis(since_mtime_ms as u64))
            .unwrap();
    }

    // 5. Included: qualifying Pi v4 session with >24,576 bytes of CJK text so truncation crosses multi-byte UTF-8.
    let active_mtime_ms = since_mtime_ms + 20_000;
    let cjk_payload = format!("排查支付网关延迟问题：{}", "记".repeat(9_000)); // > 27,000 UTF-8 bytes
    assert!(cjk_payload.len() > 24_576);
    {
        let mut f = std::fs::File::create(sessions_dir.join("active-cjk.jsonl")).unwrap();
        writeln!(
            f,
            r#"{{"kind":"header","version":4,"id":"sess-active-cjk","createdAt":1750000020000,"cwd":"/repo/payments"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"u1","seq":1,"parentId":null,"timestamp":"2025-06-21T00:00:20Z","message":{{"role":"user","content":"Check latency on payments-svc","timestamp":1750000020000}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"a1","seq":2,"parentId":"u1","timestamp":"2025-06-21T00:00:21Z","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"tc-1","name":"bash","arguments":{{"command":"curl -s localhost:8080/health"}}}}],"api":"openai-completions","provider":"openai","model":"gpt-4o","usage":{{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2}},"stopReason":"toolUse","timestamp":1750000021000}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"kind":"entry","lane":"main","type":"message","id":"t1","seq":3,"parentId":"a1","timestamp":"2025-06-21T00:00:22Z","message":{{"role":"toolResult","toolCallId":"tc-1","toolName":"bash","content":[{{"type":"text","text":"p99=420ms ok"}}],"isError":false,"timestamp":1750000022000}}}}"#
        )
        .unwrap();
        let assistant_line = serde_json::json!({
            "kind": "entry",
            "lane": "main",
            "type": "message",
            "id": "a2",
            "seq": 4,
            "parentId": "t1",
            "timestamp": "2025-06-21T00:00:23Z",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": cjk_payload }],
                "api": "openai-completions",
                "provider": "openai",
                "model": "gpt-4o",
                "usage": { "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2 },
                "stopReason": "stop",
                "timestamp": 1750000023000_i64
            }
        });
        writeln!(f, "{assistant_line}").unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_millis(active_mtime_ms as u64))
            .unwrap();
    }

    let delta = collect_incremental_transcripts(&sessions_dir, since_mtime_ms, 24_576)
        .expect("collect transcripts")
        .expect("one qualifying session");
    assert_eq!(delta.session_count, 1);
    assert_eq!(delta.max_mtime_ms, active_mtime_ms);
    assert!(
        delta.excerpt.len() <= 24_576,
        "excerpt must stay <= 24,576 bytes, got {}",
        delta.excerpt.len()
    );
    assert!(!delta.excerpt.contains("DREAMING_SECRET_EXCLUDED"));
    assert!(!delta.excerpt.contains("STALE_SESSION_EXCLUDED"));
    assert!(!delta.excerpt.contains("sess-header-only"));
    assert!(delta.excerpt.contains("sess-active-cjk"));
    assert!(delta.excerpt.contains("Check latency on payments-svc"));
    assert!(delta.excerpt.contains("p99=420ms ok"));

    // Also test non-3-aligned `max_bytes` values around `24_576` so mid-CJK byte boundaries
    // (`24_574`, `24_575`, `24_576`, `24_577`) are all exercised without panicking.
    for cap in [24_574_usize, 24_575, 24_576, 24_577] {
        let bounded = collect_incremental_transcripts(&sessions_dir, since_mtime_ms, cap)
            .expect("bounded collect")
            .expect("some delta");
        assert!(bounded.excerpt.len() <= cap);
        assert!(bounded.excerpt.contains("[transcript excerpt truncated]"));
        assert!(std::str::from_utf8(bounded.excerpt.as_bytes()).is_ok());
    }
}

#[test]
fn prune_stale_checkpoints_removes_entries_older_than_7d_unless_workspace_has_pending_approval() {
    let sandbox = tempfile::tempdir().expect("create tempdir");
    let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
    let store = DaemonStore::open(&dir).expect("open store");
    let pairing = PairingService::new(store.clone());
    let inbox = crate::DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing);
    let approvals = crate::ApprovalService::new(store.clone(), outbox.clone());
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let scheduler = DreamingScheduler::new(
        store,
        inbox,
        &sessions_dir,
        DreamingConfig::default(), // 7d = 604_800_000 ms
    );

    let now_ms = 2_000_000_000_000_i64;
    let ttl_ms = 604_800_000_i64;

    // 1. Stale workspace checkpoint (>7d old) with NO pending approval -> PRUNE.
    outbox
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-stale-no-approval",
            "Old deploy check",
            None,
            now_ms - ttl_ms - 1,
        ))
        .unwrap();

    // 2. Stale workspace checkpoint (>7d old) WITH active unexpired pending approval -> KEEP.
    outbox
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-stale-with-pending",
            "Waiting on owner deploy approval",
            Some("owner approval".to_owned()),
            now_ms - ttl_ms - 500_000,
        ))
        .unwrap();
    let thread_ws = ThreadKey::new("feishu", "dm-owner");
    let run_ctx_ws =
        RunOutboxContext::conversational(thread_ws.clone()).with_now_ms(now_ms - 10_000);
    let args_val = json!({ "command": "git push" });
    approvals
        .defer_and_enqueue(crate::approval_gate::DeferApprovalParams {
            session_id: "sess-ws-pending",
            run_id: "run-1",
            tool_call_id: "tc-1",
            tool_name: "bash",
            canonical_args_json: crate::canonical_json_string(&args_val),
            canonical_args_hash: crate::canonical_args_hash(&args_val),
            summary: "git push".to_owned(),
            run_ctx: Some(&run_ctx_ws),
            fallback_target: &crate::OutboxTarget::Thread {
                thread: thread_ws.clone(),
            },
            fallback_workspace: Some("ws-stale-with-pending"),
            now_ms: now_ms - 10_000,
        })
        .unwrap();

    // 3. Stale workspace checkpoint (>7d old) whose pending approval already EXPIRED -> PRUNE.
    outbox
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-stale-expired-approval",
            "Expired approval waiting note",
            None,
            now_ms - ttl_ms - 100_000,
        ))
        .unwrap();
    let short_approvals = approvals.clone().with_pending_ttl_ms(1_000);
    short_approvals
        .defer_and_enqueue(crate::approval_gate::DeferApprovalParams {
            session_id: "sess-ws-expired",
            run_id: "run-2",
            tool_call_id: "tc-2",
            tool_name: "bash",
            canonical_args_json: crate::canonical_json_string(&args_val),
            canonical_args_hash: crate::canonical_args_hash(&args_val),
            summary: "expired push".to_owned(),
            run_ctx: Some(&run_ctx_ws),
            fallback_target: &crate::OutboxTarget::Thread {
                thread: thread_ws.clone(),
            },
            fallback_workspace: Some("ws-stale-expired-approval"),
            now_ms: now_ms - 5_000, // expires_at_ms = now_ms - 4_000 <= now_ms
        })
        .unwrap();

    // 4. Fresh workspace checkpoint (exactly 7d old, not strictly older than 7d) -> KEEP.
    outbox
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-boundary-7d",
            "Boundary 7d checkpoint",
            None,
            now_ms - ttl_ms,
        ))
        .unwrap();

    // 5. Stale global checkpoint (>7d old) with NO global pending approval -> PRUNE.
    outbox
        .save_task_checkpoint(&TaskCheckpoint::global(
            "Stale global checkpoint",
            None,
            now_ms - ttl_ms - 10_000,
        ))
        .unwrap();

    let pruned = scheduler
        .prune_stale_checkpoints(now_ms)
        .expect("prune stale checkpoints");
    assert_eq!(pruned, 3, "expected 3 stale checkpoints pruned");
    assert_eq!(
        outbox
            .load_task_checkpoint(Some("ws-stale-no-approval"))
            .unwrap(),
        None
    );
    assert_eq!(
        outbox
            .load_task_checkpoint(Some("ws-stale-expired-approval"))
            .unwrap(),
        None
    );
    assert_eq!(outbox.load_task_checkpoint(None).unwrap(), None);
    assert!(
        outbox
            .load_task_checkpoint(Some("ws-stale-with-pending"))
            .unwrap()
            .is_some()
    );
    assert!(
        outbox
            .load_task_checkpoint(Some("ws-boundary-7d"))
            .unwrap()
            .is_some()
    );

    // 5b. A `workspace = NULL` checkpoint with non-`'global'` `scope_key` belongs strictly to
    //     the global branch (disjoint from the `workspace IS NOT NULL AND scope_key != 'global'`
    //     branch) and is NOT protected by a workspace-scoped pending approval.
    scheduler
        .store()
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO task_checkpoints (scope_key, workspace, summary, waiting_for, updated_at_ms)
                 VALUES ('ws-stale-with-pending-null-ws', NULL, 'Null workspace', NULL, ?1)",
                rusqlite::params![now_ms - ttl_ms - 50_000],
            )
            .map_err(crate::storage::classify_sqlite_error)
        })
        .unwrap();
    approvals
        .defer_and_enqueue(crate::approval_gate::DeferApprovalParams {
            session_id: "sess-ws-null-ws-pending",
            run_id: "run-2b",
            tool_call_id: "tc-2b",
            tool_name: "bash",
            canonical_args_json: crate::canonical_json_string(&args_val),
            canonical_args_hash: crate::canonical_args_hash(&args_val),
            summary: "ws-null-ws approval".to_owned(),
            run_ctx: Some(&run_ctx_ws),
            fallback_target: &crate::OutboxTarget::Thread {
                thread: thread_ws.clone(),
            },
            fallback_workspace: Some("ws-stale-with-pending-null-ws"),
            now_ms: now_ms - 10_000,
        })
        .unwrap();
    assert_eq!(
        scheduler.prune_stale_checkpoints(now_ms).unwrap(),
        1,
        "workspace IS NULL row must not match workspace-scoped pending approval branch"
    );

    // 6. Re-seed stale global checkpoint WITH an active global pending approval (`workspace = None`) -> KEEP.
    outbox
        .save_task_checkpoint(&TaskCheckpoint::global(
            "Global checkpoint protected by pending approval",
            Some("global approval".to_owned()),
            now_ms - ttl_ms - 50_000,
        ))
        .unwrap();
    approvals
        .defer_and_enqueue(crate::approval_gate::DeferApprovalParams {
            session_id: "sess-global-pending",
            run_id: "run-3",
            tool_call_id: "tc-3",
            tool_name: "bash",
            canonical_args_json: crate::canonical_json_string(&args_val),
            canonical_args_hash: crate::canonical_args_hash(&args_val),
            summary: "global approval".to_owned(),
            run_ctx: Some(&run_ctx_ws),
            fallback_target: &crate::OutboxTarget::Thread { thread: thread_ws },
            fallback_workspace: None,
            now_ms: now_ms - 10_000,
        })
        .unwrap();

    assert_eq!(
        scheduler.prune_stale_checkpoints(now_ms).unwrap(),
        0,
        "active global pending approval must protect stale global checkpoint"
    );
    assert!(outbox.load_task_checkpoint(None).unwrap().is_some());
}
