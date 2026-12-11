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
