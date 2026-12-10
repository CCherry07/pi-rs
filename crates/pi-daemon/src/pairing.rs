use pi_plugin::channel::ThreadKey;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::classify_sqlite_error;
use crate::{DaemonError, DaemonStore};

/// 10-minute lifetime for one-time 6-digit pairing codes.
pub const PAIRING_CODE_TTL_MS: i64 = 10 * 60 * 1_000;

/// Maximum failed 6-digit redemption guesses allowed per issued code before invalidation.
pub const MAX_PAIRING_CODE_ATTEMPTS: i64 = 5;

const DEFAULT_OWNER_ROUTE_META_KEY: &str = "default_owner_route";

/// Verified session access profile computed at Inbox admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AccessProfile {
    Owner {
        #[serde(default)]
        in_isolated_worktree: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowlisted_build_commands: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_background_wake: bool,
    },
    GuestOncall {
        workspace: String,
    },
}

impl AccessProfile {
    pub fn owner() -> Self {
        Self::Owner {
            in_isolated_worktree: false,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: false,
        }
    }

    pub fn owner_background() -> Self {
        Self::Owner {
            in_isolated_worktree: false,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: true,
        }
    }

    pub fn guest_oncall(workspace: impl Into<String>) -> Self {
        Self::GuestOncall {
            workspace: workspace.into(),
        }
    }

    pub fn is_owner(&self) -> bool {
        matches!(self, Self::Owner { .. })
    }

    pub fn is_guest_oncall(&self) -> bool {
        matches!(self, Self::GuestOncall { .. })
    }

    pub fn is_background_wake(&self) -> bool {
        match self {
            Self::Owner {
                is_background_wake, ..
            } => *is_background_wake,
            Self::GuestOncall { .. } => false,
        }
    }

    pub fn with_background_wake(self, is_background_wake: bool) -> Self {
        match self {
            Self::Owner {
                in_isolated_worktree,
                allowlisted_build_commands,
                ..
            } => Self::Owner {
                in_isolated_worktree,
                allowlisted_build_commands,
                is_background_wake,
            },
            guest @ Self::GuestOncall { .. } => guest,
        }
    }
}

/// Manages 6-digit owner pairing codes, channel owner bindings, default owner routes,
/// and allowlisted shared Oncall group conversations.
#[derive(Debug, Clone)]
pub struct PairingService {
    store: DaemonStore,
}

impl PairingService {
    pub fn new(store: DaemonStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    /// Issues a fresh 6-digit pairing code for `channel_id` valid for 10 minutes (`PAIRING_CODE_TTL_MS`),
    /// invalidating any prior unredeemed codes for that channel.
    pub fn issue_code(&self, channel_id: &str, now_ms: i64) -> Result<String, DaemonError> {
        let channel_id = require_non_empty(channel_id, "channel_id")?;
        let expires_at_ms = now_ms.saturating_add(PAIRING_CODE_TTL_MS);

        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "DELETE FROM pairing_codes
                 WHERE redeemed_at_ms IS NULL AND (channel_id = ?1 OR expires_at_ms <= ?2)",
                params![channel_id, now_ms],
            )
            .map_err(classify_sqlite_error)?;

            let code = draw_unique_six_digit_code(tx, channel_id)?;
            tx.execute(
                "INSERT OR REPLACE INTO pairing_codes (
                    channel_id, code, issued_at_ms, expires_at_ms, failed_attempts, redeemed_at_ms, redeemed_by
                 ) VALUES (?1, ?2, ?3, ?4, 0, NULL, NULL)",
                params![channel_id, code, now_ms, expires_at_ms],
            )
            .map_err(classify_sqlite_error)?;
            Ok(code)
        })
    }

    /// Explicitly binds an already-authenticated local channel principal (such as loopback
    /// Bearer-verified webhook ingress) as owner of `channel_id`, optionally updating
    /// `default_owner_route`.
    pub fn bind_owner(
        &self,
        channel_id: &str,
        owner_user_id: &str,
        thread: &ThreadKey,
        update_default_route: bool,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        let channel_id = require_non_empty(channel_id, "channel_id")?;
        let owner_user_id = require_non_empty(owner_user_id, "owner_user_id")?;
        require_non_empty(&thread.conversation_id, "thread.conversation_id")?;
        if thread.channel_id.trim() != channel_id {
            return Err(DaemonError::InvalidInput(format!(
                "thread.channel_id ({}) does not match channel_id ({channel_id})",
                thread.channel_id
            )));
        }

        self.store.with_immediate_tx(|tx| {
            bind_owner_in_tx(
                tx,
                channel_id,
                owner_user_id,
                thread,
                update_default_route,
                now_ms,
            )
        })
    }

    /// Redeems an active 6-digit pairing code, binding `(channel_id, sender_id)` as the
    /// authoritative owner and recording `thread` as `default_owner_route`.
    pub fn redeem_code(
        &self,
        channel_id: &str,
        sender_id: &str,
        thread: &ThreadKey,
        code: &str,
        now_ms: i64,
    ) -> Result<bool, DaemonError> {
        let channel_id = require_non_empty(channel_id, "channel_id")?;
        let sender_id = require_non_empty(sender_id, "sender_id")?;
        require_non_empty(&thread.conversation_id, "thread.conversation_id")?;
        if thread.channel_id.trim() != channel_id {
            return Err(DaemonError::InvalidInput(format!(
                "thread.channel_id ({}) does not match pairing channel_id ({channel_id})",
                thread.channel_id
            )));
        }

        let trimmed_code = code.trim();
        if !is_six_digit_code(trimmed_code) {
            return Ok(false);
        }

        self.store.with_immediate_tx(|tx| {
            redeem_code_in_tx(tx, channel_id, sender_id, thread, trimmed_code, now_ms)
        })
    }

    /// Allowlists a group conversation on `channel_id` for shared Guest Oncall access bound to `workspace`.
    pub fn allow_oncall_group(
        &self,
        channel_id: &str,
        conversation_id: &str,
        workspace: &str,
    ) -> Result<(), DaemonError> {
        let channel_id = require_non_empty(channel_id, "channel_id")?;
        let conversation_id = require_non_empty(conversation_id, "conversation_id")?;
        let workspace = require_non_empty(workspace, "workspace")?;
        let now_ms = pi_utils::time::unix_timestamp_ms();

        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO oncall_groups (channel_id, conversation_id, workspace, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(channel_id, conversation_id) DO UPDATE SET
                     workspace = excluded.workspace,
                     updated_at_ms = excluded.updated_at_ms",
                params![channel_id, conversation_id, workspace, now_ms],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    pub fn is_owner(&self, channel_id: &str, sender_id: &str) -> Result<bool, DaemonError> {
        let channel_id = channel_id.trim();
        let sender_id = sender_id.trim();
        if channel_id.is_empty() || sender_id.is_empty() {
            return Ok(false);
        }
        self.store
            .with_conn(|conn| is_owner_in_conn(conn, channel_id, sender_id))
    }

    pub fn owner_for_channel(&self, channel_id: &str) -> Result<Option<String>, DaemonError> {
        let channel_id = channel_id.trim();
        if channel_id.is_empty() {
            return Ok(None);
        }
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT owner_user_id FROM owner_pairings WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(classify_sqlite_error)
        })
    }

    pub fn default_owner_route(&self) -> Result<Option<ThreadKey>, DaemonError> {
        self.store.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT value_json FROM daemon_meta WHERE key = ?1",
                    params![DEFAULT_OWNER_ROUTE_META_KEY],
                    |row| row.get(0),
                )
                .optional()
                .map_err(classify_sqlite_error)?;
            match raw {
                Some(json) => serde_json::from_str(&json).map(Some).map_err(|error| {
                    DaemonError::FatalStorage(format!(
                        "corrupt default_owner_route JSON in daemon_meta: {error}"
                    ))
                }),
                None => Ok(None),
            }
        })
    }

    pub fn oncall_workspace(
        &self,
        channel_id: &str,
        conversation_id: &str,
    ) -> Result<Option<String>, DaemonError> {
        let channel_id = channel_id.trim();
        let conversation_id = conversation_id.trim();
        if channel_id.is_empty() || conversation_id.is_empty() {
            return Ok(None);
        }
        self.store
            .with_conn(|conn| oncall_workspace_in_conn(conn, channel_id, conversation_id))
    }

    pub fn list_owner_pairings(&self) -> Result<Vec<crate::OwnerPairingEntry>, DaemonError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT channel_id, owner_user_id, paired_thread_json, paired_at_ms
                     FROM owner_pairings
                     ORDER BY channel_id ASC",
                )
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt.query([]).map_err(classify_sqlite_error)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                let channel_id: String = row.get(0).map_err(classify_sqlite_error)?;
                let owner_user_id: String = row.get(1).map_err(classify_sqlite_error)?;
                let thread_json: String = row.get(2).map_err(classify_sqlite_error)?;
                let paired_at_ms: i64 = row.get(3).map_err(classify_sqlite_error)?;
                let paired_thread: ThreadKey =
                    serde_json::from_str(&thread_json).map_err(|error| {
                        DaemonError::FatalStorage(format!(
                            "corrupt owner_pairings.paired_thread_json for {channel_id}: {error}"
                        ))
                    })?;
                out.push(crate::OwnerPairingEntry {
                    channel_id,
                    owner_user_id,
                    paired_thread,
                    paired_at_ms,
                });
            }
            Ok(out)
        })
    }

    pub fn list_oncall_groups(&self) -> Result<Vec<crate::OncallGroupEntry>, DaemonError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT channel_id, conversation_id, workspace, updated_at_ms
                     FROM oncall_groups
                     ORDER BY channel_id ASC, conversation_id ASC",
                )
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt.query([]).map_err(classify_sqlite_error)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                out.push(crate::OncallGroupEntry {
                    channel_id: row.get(0).map_err(classify_sqlite_error)?,
                    conversation_id: row.get(1).map_err(classify_sqlite_error)?,
                    workspace: row.get(2).map_err(classify_sqlite_error)?,
                    updated_at_ms: row.get(3).map_err(classify_sqlite_error)?,
                });
            }
            Ok(out)
        })
    }
}

pub(crate) fn is_six_digit_code(candidate: &str) -> bool {
    candidate.len() == 6 && candidate.bytes().all(|byte| byte.is_ascii_digit())
}

pub(crate) fn require_non_empty<'a>(
    value: &'a str,
    field_name: &str,
) -> Result<&'a str, DaemonError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(DaemonError::InvalidInput(format!(
            "{field_name} must not be empty"
        )));
    }
    Ok(trimmed)
}

pub(crate) fn is_owner_in_conn(
    conn: &rusqlite::Connection,
    channel_id: &str,
    sender_id: &str,
) -> Result<bool, DaemonError> {
    let paired_owner: Option<String> = conn
        .query_row(
            "SELECT owner_user_id FROM owner_pairings WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(classify_sqlite_error)?;
    Ok(paired_owner.as_deref() == Some(sender_id))
}

pub(crate) fn oncall_workspace_in_conn(
    conn: &rusqlite::Connection,
    channel_id: &str,
    conversation_id: &str,
) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT workspace FROM oncall_groups WHERE channel_id = ?1 AND conversation_id = ?2",
        params![channel_id, conversation_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(classify_sqlite_error)
}

pub(crate) fn redeem_code_in_tx(
    tx: &Transaction<'_>,
    channel_id: &str,
    sender_id: &str,
    thread: &ThreadKey,
    code: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let updated = tx
        .execute(
            "UPDATE pairing_codes
             SET redeemed_at_ms = ?1,
                 redeemed_by = ?2
             WHERE channel_id = ?3
               AND code = ?4
               AND redeemed_at_ms IS NULL
               AND expires_at_ms > ?1
               AND failed_attempts < ?5",
            params![
                now_ms,
                sender_id,
                channel_id,
                code,
                MAX_PAIRING_CODE_ATTEMPTS
            ],
        )
        .map_err(classify_sqlite_error)?;
    if updated == 0 {
        if !is_owner_in_conn(tx, channel_id, sender_id)? {
            tx.execute(
                "UPDATE pairing_codes
                 SET failed_attempts = failed_attempts + 1
                 WHERE channel_id = ?1
                   AND redeemed_at_ms IS NULL
                   AND expires_at_ms > ?2",
                params![channel_id, now_ms],
            )
            .map_err(classify_sqlite_error)?;
            tx.execute(
                "DELETE FROM pairing_codes
                 WHERE channel_id = ?1
                   AND redeemed_at_ms IS NULL
                   AND failed_attempts >= ?2",
                params![channel_id, MAX_PAIRING_CODE_ATTEMPTS],
            )
            .map_err(classify_sqlite_error)?;
        }
        return Ok(false);
    }

    bind_owner_in_tx(tx, channel_id, sender_id, thread, true, now_ms)?;
    Ok(true)
}

pub(crate) fn bind_owner_in_tx(
    tx: &Transaction<'_>,
    channel_id: &str,
    sender_id: &str,
    thread: &ThreadKey,
    update_default_route: bool,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let thread_json = serde_json::to_string(thread).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize pairing ThreadKey: {error}"))
    })?;

    tx.execute(
        "INSERT INTO owner_pairings (channel_id, owner_user_id, paired_thread_json, paired_at_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(channel_id) DO UPDATE SET
             owner_user_id = excluded.owner_user_id,
             paired_thread_json = excluded.paired_thread_json,
             paired_at_ms = excluded.paired_at_ms",
        params![channel_id, sender_id, thread_json, now_ms],
    )
    .map_err(classify_sqlite_error)?;

    if update_default_route {
        tx.execute(
            "INSERT INTO daemon_meta (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at_ms = excluded.updated_at_ms",
            params![DEFAULT_OWNER_ROUTE_META_KEY, thread_json, now_ms],
        )
        .map_err(classify_sqlite_error)?;
    }

    Ok(())
}

fn draw_unique_six_digit_code(
    tx: &Transaction<'_>,
    channel_id: &str,
) -> Result<String, DaemonError> {
    for _ in 0..16 {
        let code = generate_six_digit_code();
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM pairing_codes WHERE channel_id = ?1 AND code = ?2",
                params![channel_id, code],
                |row| row.get(0),
            )
            .optional()
            .map_err(classify_sqlite_error)?;
        if exists.is_none() {
            return Ok(code);
        }
    }
    Ok(generate_six_digit_code())
}

fn generate_six_digit_code() -> String {
    // Rejection-sample 32-bit OS CSPRNG words from UUIDv4 to avoid modulo bias:
    // floor(2^32 / 1_000_000) * 1_000_000 = 4_294_000_000.
    const UNBIASED_CEILING: u32 = 4_294_000_000;
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        for &chunk in bytes.as_chunks::<4>().0 {
            let word = u32::from_le_bytes(chunk);
            if word < UNBIASED_CEILING {
                return format!("{:06}", word % 1_000_000);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PrivateDaemonDir;

    #[test]
    fn pairing_code_expires_after_ten_minute_ttl() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store);

        let issued_at = 50_000;
        let code = pairing
            .issue_code("feishu", issued_at)
            .expect("issue 6-digit code");
        let dm = ThreadKey::new("feishu", "dm-user");

        assert!(
            !pairing
                .redeem_code(
                    "feishu",
                    "user-1",
                    &dm,
                    &code,
                    issued_at + PAIRING_CODE_TTL_MS
                )
                .expect("expired redeem"),
            "code must expire right at 10-minute TTL boundary"
        );
        assert!(!pairing.is_owner("feishu", "user-1").expect("not owner"));
        assert_eq!(
            pairing.default_owner_route().expect("no default route"),
            None
        );
    }

    #[test]
    fn pairing_code_invalidates_after_repeated_failed_guesses() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store);

        let code = pairing.issue_code("feishu", 1_000).expect("issue code");
        let wrong_code = if code == "000000" { "999999" } else { "000000" };
        let attacker_dm = ThreadKey::new("feishu", "dm-attacker");

        for attempt in 0..MAX_PAIRING_CODE_ATTEMPTS {
            assert!(
                !pairing
                    .redeem_code(
                        "feishu",
                        "attacker",
                        &attacker_dm,
                        wrong_code,
                        1_100 + attempt
                    )
                    .expect("wrong guess")
            );
        }

        let owner_dm = ThreadKey::new("feishu", "dm-owner");
        assert!(
            !pairing
                .redeem_code("feishu", "owner", &owner_dm, &code, 2_000)
                .expect("redeem after lockout"),
            "active pairing code must be invalidated once failed guesses reach MAX_PAIRING_CODE_ATTEMPTS"
        );
    }
}
