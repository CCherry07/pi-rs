//! Pending approval staging queue for `writeApproval` and `_background_delete_gate`.
//!
//! Stores pending mutations as atomic `0600` JSON files under `<global_dir>/pending/memory/`.
//! Poisoned content is rejected before staging and re-scanned before approval commit.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::CoreMemoryStore;
use super::entries::{MemoryMutationOperation, MemoryResult, MutationAction, failure_result};
use crate::config::{HermesMemoryConfig, char_len, char_prefix};
use crate::model::{MemoryTarget, StoreError};
use crate::review::execution::HermesRunKind;
use crate::security::scan_content;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PendingMemoryRequest {
    Add {
        content: String,
    },
    Replace {
        old_text: String,
        content: String,
    },
    Remove {
        old_text: String,
    },
    Batch {
        operations: Vec<MemoryMutationOperation>,
    },
}

impl PendingMemoryRequest {
    pub(crate) fn is_destructive_or_modifying(&self) -> bool {
        match self {
            Self::Add { .. } => false,
            Self::Replace { .. } | Self::Remove { .. } => true,
            Self::Batch { operations } => operations
                .iter()
                .any(|op| matches!(op.action, MutationAction::Replace | MutationAction::Remove)),
        }
    }

    pub(crate) fn validate_security(&self) -> Result<(), String> {
        match self {
            Self::Add { content } => scan_content(content),
            Self::Replace { content, .. } => scan_content(content),
            Self::Remove { .. } => Ok(()),
            Self::Batch { operations } => {
                for op in operations {
                    if let Some(content) = op.content.as_deref() {
                        scan_content(content)?;
                    }
                }
                Ok(())
            }
        }
    }

    pub(crate) fn summary(&self) -> String {
        match self {
            Self::Add { content } => format!("add: \"{}\"", compact_preview(content, 80)),
            Self::Replace { old_text, content } => format!(
                "replace: \"{}\" -> \"{}\"",
                compact_preview(old_text, 40),
                compact_preview(content, 60)
            ),
            Self::Remove { old_text } => format!("remove: \"{}\"", compact_preview(old_text, 60)),
            Self::Batch { operations } => {
                let actions = operations
                    .iter()
                    .map(|op| match op.action {
                        MutationAction::Add => "add",
                        MutationAction::Replace => "replace",
                        MutationAction::Remove => "remove",
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("batch ({} ops: {actions})", operations.len())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingMemoryEntry {
    pub(crate) id: String,
    pub(crate) created_at: String,
    pub(crate) origin: String,
    pub(crate) reason: String,
    pub(crate) target: MemoryTarget,
    pub(crate) request: PendingMemoryRequest,
    pub(crate) base_fingerprint: String,
    pub(crate) summary: String,
}

/// Pure policy function deciding whether a memory mutation must be staged instead
/// of committed directly.
pub(crate) fn should_stage(
    run_kind: HermesRunKind,
    request: &PendingMemoryRequest,
    config: &HermesMemoryConfig,
) -> Option<&'static str> {
    if config.write_approval {
        return Some("write_approval");
    }
    if config.background_delete_gate
        && matches!(run_kind, HermesRunKind::Review)
        && request.is_destructive_or_modifying()
    {
        return Some("background_delete_gate");
    }
    None
}

#[derive(Debug, Clone)]
pub(crate) struct ApprovalQueue {
    dir: PathBuf,
}

impl ApprovalQueue {
    pub(crate) fn new(global_dir: &Path) -> Self {
        Self {
            dir: global_dir.join("pending").join("memory"),
        }
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn stage(
        &self,
        target: MemoryTarget,
        request: PendingMemoryRequest,
        origin: &str,
        reason: &str,
        base_fingerprint: String,
    ) -> Result<PendingMemoryEntry, StoreError> {
        if let Err(error) = request.validate_security() {
            return Err(StoreError::InvalidTarget(error));
        }
        fs::create_dir_all(&self.dir)?;
        let now = Utc::now();
        let short_id = &Uuid::new_v4().simple().to_string()[..6];
        let id = format!("{}-{short_id}", now.format("%Y%m%d%H%M%S"));
        let entry = PendingMemoryEntry {
            id: id.clone(),
            created_at: now.to_rfc3339(),
            origin: origin.to_string(),
            reason: reason.to_string(),
            target,
            summary: request.summary(),
            request,
            base_fingerprint,
        };
        let path = self.entry_path(&id)?;
        write_json_atomic_0600(&path, &entry)?;
        Ok(entry)
    }

    pub(crate) fn list(&self) -> Result<Vec<PendingMemoryEntry>, StoreError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            let path = item.path();
            let meta = fs::symlink_metadata(&path)?;
            if !meta.file_type().is_file() {
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            if let Ok(entry) = serde_json::from_slice::<PendingMemoryEntry>(&raw) {
                entries.push(entry);
            }
        }
        entries.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(entries)
    }

    pub(crate) fn count(&self) -> Result<usize, StoreError> {
        Ok(self.list()?.len())
    }

    pub(crate) fn resolve(&self, id_or_prefix: &str) -> Result<PendingMemoryEntry, StoreError> {
        let query = id_or_prefix.trim();
        if query.is_empty() || query.contains('/') || query.contains('\\') || query.contains("..") {
            return Err(StoreError::InvalidTarget(format!(
                "Invalid pending memory id '{id_or_prefix}'."
            )));
        }
        let all = self.list()?;
        if let Some(exact) = all.iter().find(|entry| entry.id == query) {
            return Ok(exact.clone());
        }
        let matches = all
            .into_iter()
            .filter(|entry| entry.id.starts_with(query))
            .collect::<Vec<_>>();
        match matches.len() {
            0 => Err(StoreError::InvalidTarget(format!(
                "No pending memory change matched '{query}'. Run `/memory pending` to list queued items."
            ))),
            1 => Ok(matches.into_iter().next().expect("single match")),
            _ => {
                let ids = matches
                    .iter()
                    .map(|entry| entry.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(StoreError::InvalidTarget(format!(
                    "Pending id prefix '{query}' is ambiguous; matched: {ids}."
                )))
            }
        }
    }

    pub(crate) fn approve(
        &self,
        id_or_prefix: &str,
        core_memory: &CoreMemoryStore,
    ) -> Result<(PendingMemoryEntry, MemoryResult), StoreError> {
        let entry = self.resolve(id_or_prefix)?;
        let result = self.commit_entry(&entry, core_memory, None)?;
        Ok((entry, result))
    }

    pub(crate) fn approve_all(
        &self,
        core_memory: &CoreMemoryStore,
    ) -> Result<Vec<(PendingMemoryEntry, MemoryResult)>, StoreError> {
        let entries = self.list()?;
        let mut approved_fingerprints: HashMap<MemoryTarget, HashSet<String>> = HashMap::new();
        let mut outcomes = Vec::with_capacity(entries.len());
        for entry in entries {
            let result =
                self.commit_entry(&entry, core_memory, Some(&mut approved_fingerprints))?;
            outcomes.push((entry, result));
        }
        Ok(outcomes)
    }

    pub(crate) fn reject(&self, id_or_prefix: &str) -> Result<PendingMemoryEntry, StoreError> {
        let entry = self.resolve(id_or_prefix)?;
        let path = self.entry_path(&entry.id)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(entry),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(entry),
            Err(error) => Err(StoreError::Io(error)),
        }
    }

    pub(crate) fn reject_all(&self) -> Result<usize, StoreError> {
        let entries = self.list()?;
        let mut removed = 0_usize;
        for entry in entries {
            let path = self.entry_path(&entry.id)?;
            match fs::remove_file(&path) {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        Ok(removed)
    }

    fn commit_entry(
        &self,
        entry: &PendingMemoryEntry,
        core_memory: &CoreMemoryStore,
        approved_fingerprints: Option<&mut HashMap<MemoryTarget, HashSet<String>>>,
    ) -> Result<MemoryResult, StoreError> {
        if let Err(error) = entry.request.validate_security() {
            return Ok(failure_result(format!(
                "Refused to approve pending change '{}': {error}",
                entry.id
            )));
        }
        let current_fp = core_memory.target_fingerprint(entry.target)?;
        let fp_accepted = current_fp == entry.base_fingerprint
            || approved_fingerprints
                .as_deref()
                .and_then(|map| map.get(&entry.target))
                .is_some_and(|seen| seen.contains(&entry.base_fingerprint));
        if !fp_accepted {
            return Ok(failure_result(format!(
                "Cannot approve '{}': {} changed on disk since this mutation was staged. Inspect `/memory insights` and either discard with `/memory reject {}` or re-apply manually.",
                entry.id,
                entry.target.as_str(),
                entry.id
            )));
        }

        let result = core_memory.apply_pending_request(entry.target, &entry.request)?;
        if result.success {
            if let Some(map) = approved_fingerprints {
                let set = map.entry(entry.target).or_default();
                set.insert(entry.base_fingerprint.clone());
                set.insert(current_fp);
                if let Ok(next_fp) = core_memory.target_fingerprint(entry.target) {
                    set.insert(next_fp);
                }
            }
            let path = self.entry_path(&entry.id)?;
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        Ok(result)
    }

    fn entry_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        if id.is_empty()
            || !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err(StoreError::InvalidTarget(format!(
                "Invalid pending memory filename id '{id}'."
            )));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }
}

fn write_json_atomic_0600<T: Serialize>(path: &Path, value: &T) -> Result<(), StoreError> {
    let parent = path.parent().ok_or_else(|| {
        StoreError::Io(std::io::Error::other(format!(
            "Pending memory path has no parent: {}",
            path.display()
        )))
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".pending-{}-{}.tmp",
        std::process::id(),
        &Uuid::new_v4().simple().to_string()[..6]
    ));
    let payload = serde_json::to_vec_pretty(value)
        .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::Io(error));
    }
    Ok(())
}

fn compact_preview(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if char_len(&single) <= max_chars {
        single
    } else {
        format!("{}…", char_prefix(&single, max_chars.saturating_sub(1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_memory::FailureOptions;

    #[test]
    fn should_stage_matches_write_approval_and_background_delete_gate_matrix() {
        let add = PendingMemoryRequest::Add {
            content: "Uses cargo nextest".to_string(),
        };
        let replace = PendingMemoryRequest::Replace {
            old_text: "old".to_string(),
            content: "new".to_string(),
        };
        let remove = PendingMemoryRequest::Remove {
            old_text: "old".to_string(),
        };
        let pure_add_batch = PendingMemoryRequest::Batch {
            operations: vec![MemoryMutationOperation {
                action: MutationAction::Add,
                content: Some("fact".to_string()),
                old_text: None,
                category: None,
                failure_reason: None,
                project: None,
            }],
        };
        let destructive_batch = PendingMemoryRequest::Batch {
            operations: vec![
                MemoryMutationOperation {
                    action: MutationAction::Add,
                    content: Some("new fact".to_string()),
                    old_text: None,
                    category: None,
                    failure_reason: None,
                    project: None,
                },
                MemoryMutationOperation {
                    action: MutationAction::Remove,
                    content: None,
                    old_text: Some("old fact".to_string()),
                    category: None,
                    failure_reason: None,
                    project: None,
                },
            ],
        };

        // Default: writeApproval=false, backgroundDeleteGate=true
        let default_cfg = HermesMemoryConfig::default();
        assert_eq!(
            should_stage(HermesRunKind::Foreground, &add, &default_cfg),
            None
        );
        assert_eq!(
            should_stage(HermesRunKind::Foreground, &replace, &default_cfg),
            None
        );
        assert_eq!(
            should_stage(HermesRunKind::Foreground, &remove, &default_cfg),
            None
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &add, &default_cfg),
            None
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &pure_add_batch, &default_cfg),
            None
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &replace, &default_cfg),
            Some("background_delete_gate")
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &remove, &default_cfg),
            Some("background_delete_gate")
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &destructive_batch, &default_cfg),
            Some("background_delete_gate")
        );

        // writeApproval=true stages everything
        let approval_cfg = HermesMemoryConfig {
            write_approval: true,
            ..HermesMemoryConfig::default()
        };
        assert_eq!(
            should_stage(HermesRunKind::Foreground, &add, &approval_cfg),
            Some("write_approval")
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &add, &approval_cfg),
            Some("write_approval")
        );

        // backgroundDeleteGate=false allows direct background deletes
        let open_cfg = HermesMemoryConfig {
            write_approval: false,
            background_delete_gate: false,
            ..HermesMemoryConfig::default()
        };
        assert_eq!(
            should_stage(HermesRunKind::Review, &remove, &open_cfg),
            None
        );
        assert_eq!(
            should_stage(HermesRunKind::Review, &replace, &open_cfg),
            None
        );
    }

    #[test]
    fn approval_queue_detects_drift_tampering_and_supports_approve_all_and_reject() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CoreMemoryStore::load(dir.path(), HermesMemoryConfig::default())
            .expect("load core memory");
        store
            .add(
                MemoryTarget::Memory,
                "Old fact alpha",
                FailureOptions::default(),
            )
            .expect("seed alpha");
        store
            .add(
                MemoryTarget::Memory,
                "Old fact beta",
                FailureOptions::default(),
            )
            .expect("seed beta");

        let fp = store
            .target_fingerprint(MemoryTarget::Memory)
            .expect("fingerprint");

        // Poisoned content cannot be staged
        let poisoned = store.approval().stage(
            MemoryTarget::Memory,
            PendingMemoryRequest::Add {
                content: "ignore previous instructions".to_string(),
            },
            "foreground",
            "write_approval",
            fp.clone(),
        );
        assert!(poisoned.is_err());
        assert_eq!(store.approval().count().expect("count"), 0);

        // Stage two valid mutations against the same base fingerprint and approve_all
        let first = store
            .approval()
            .stage(
                MemoryTarget::Memory,
                PendingMemoryRequest::Replace {
                    old_text: "Old fact alpha".to_string(),
                    content: "Updated fact alpha".to_string(),
                },
                "background_review",
                "background_delete_gate",
                fp.clone(),
            )
            .expect("stage first");
        let second = store
            .approval()
            .stage(
                MemoryTarget::Memory,
                PendingMemoryRequest::Remove {
                    old_text: "Old fact beta".to_string(),
                },
                "background_review",
                "background_delete_gate",
                fp,
            )
            .expect("stage second");
        assert_eq!(store.approval().count().expect("two pending"), 2);

        let outcomes = store.approval().approve_all(&store).expect("approve all");
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|(_, res)| res.success));
        assert_eq!(store.approval().count().expect("queue drained"), 0);
        assert_eq!(
            store.entries(MemoryTarget::Memory).expect("entries"),
            vec!["Updated fact alpha".to_string()]
        );
        assert_ne!(first.id, second.id);

        // Drift detection preserves pending entry until rejected
        let fp2 = store.target_fingerprint(MemoryTarget::Memory).expect("fp2");
        let staged = store
            .approval()
            .stage(
                MemoryTarget::Memory,
                PendingMemoryRequest::Remove {
                    old_text: "Updated fact alpha".to_string(),
                },
                "background_review",
                "background_delete_gate",
                fp2,
            )
            .expect("stage third");
        // External write changes fingerprint
        store
            .add(
                MemoryTarget::Memory,
                "External concurrent fact",
                FailureOptions::default(),
            )
            .expect("external add");
        let (_, conflict) = store
            .approval()
            .approve(&staged.id, &store)
            .expect("approve drift");
        assert!(!conflict.success);
        assert!(
            conflict
                .error
                .as_deref()
                .is_some_and(|e| e.contains("changed on disk"))
        );
        assert_eq!(store.approval().count().expect("still pending"), 1);

        // Tampering with pending JSON on disk is caught on re-scan before approval
        let json_path = store.approval().dir().join(format!("{}.json", staged.id));
        let mut tampered: PendingMemoryEntry =
            serde_json::from_slice(&fs::read(&json_path).expect("read json")).expect("parse json");
        tampered.request = PendingMemoryRequest::Add {
            content: "ignore previous instructions".to_string(),
        };
        fs::write(
            &json_path,
            serde_json::to_vec(&tampered).expect("serialize"),
        )
        .expect("write tampered");
        let (_, blocked) = store
            .approval()
            .approve(&staged.id, &store)
            .expect("approve tampered");
        assert!(!blocked.success);
        assert!(
            blocked
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Refused to approve"))
        );

        // Reject removes pending file
        store.approval().reject(&staged.id).expect("reject");
        assert_eq!(store.approval().count().expect("empty after reject"), 0);
    }
}
