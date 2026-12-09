//! Tier 1 persistent Markdown memory store (`MEMORY.md`, `USER.md`,
//! `failures.md`, `STANDING.md`) with frozen session snapshots, exclusive locks,
//! conflict detection, and drift protection.

pub(crate) mod approval;
pub(crate) mod consolidation;
pub(crate) mod entries;
pub(crate) mod file_io;
pub(crate) mod soul;
pub(crate) mod standing;

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use fs2::FileExt;
use pi_utils::time::unix_timestamp_ms as now_ms;

use crate::config::{
    ENTRY_DELIMITER, FAILURE_FILE, HermesMemoryConfig, MEMORY_FILE, MemoryOverflowStrategy,
    SOUL_FILE, STANDING_FILE, USER_FILE, char_len,
};
use crate::model::{MemoryIndexRecord, MemoryTarget, StoreError, canonical_storage_path};
use crate::security::scan_content;
use entries::{
    MutationOutcome, consolidation_failure_for, decode_entry, dedupe, encode_entry, failure_result,
    fence_block, fifo_add, format_failure, index_records, joined_len, joined_len_with,
    matching_indices, memory_full_result, normalize_lookup, parse_entries, recent_failures,
    render_block, sanitize_snapshot_entries, success_for, validate_matches, visible_entries,
};
use file_io::{
    MAX_EXTERNAL_WRITE_RETRIES, PublishError, absolutize, external_drift_result, fingerprint,
    hash_bytes, migrate_extension_root, prune_recovery_files, read_entries, read_memory_snapshot,
    scan_project_root, unreadable_file_result, write_entries,
};
use soul::SoulSnapshot;
use standing::StandingInstructions;

pub(crate) use approval::{ApprovalQueue, PendingMemoryRequest, should_stage};
pub(crate) use entries::{FailureOptions, MemoryMutationOperation, MemoryResult, MutationAction};

#[derive(Debug, Clone, Default)]
struct Entries {
    memory: Vec<String>,
    user: Vec<String>,
    failure: Vec<String>,
}

#[derive(Debug)]
struct LiveState {
    global: Entries,
    frozen_global: Entries,
    frozen_soul: Option<SoulSnapshot>,
    fingerprints: HashMap<PathBuf, String>,
}

/// Pure snapshot of Markdown entries collected for mirroring into the derived
/// SQLite search index without coupling `SearchIndex` back to `CoreMemoryStore`.
pub(crate) struct IndexSnapshotData {
    pub(crate) records: Vec<MemoryIndexRecord>,
    pub(crate) files_scanned: usize,
    pub(crate) project_names: HashSet<String>,
}

/// Human-readable Markdown source of truth for Tier 1 durable memory.
pub(crate) struct CoreMemoryStore {
    agent_dir: PathBuf,
    global_dir: PathBuf,
    projects_root: PathBuf,
    config: HermesMemoryConfig,
    standing: Option<StandingInstructions>,
    approval: ApprovalQueue,
    live: RwLock<LiveState>,
    overflow_since: Mutex<HashMap<MemoryTarget, i64>>,
}

impl CoreMemoryStore {
    pub(crate) fn load(
        agent_dir: impl AsRef<Path>,
        config: HermesMemoryConfig,
    ) -> Result<Self, StoreError> {
        let agent_dir = agent_dir.as_ref().to_path_buf();
        let global_dir = absolutize(&agent_dir, config.global_dir(&agent_dir));
        let projects_root = config.projects_root(&agent_dir);
        if config.should_migrate_extension_root(&agent_dir) {
            migrate_extension_root(&agent_dir, &global_dir)?;
        }
        let _ = crate::skills::project::migrate_legacy_project_memory_dirs(
            &agent_dir,
            &config.projects_memory_dir,
        );
        fs::create_dir_all(&global_dir)?;
        let memory_path = canonical_storage_path(&global_dir.join(MEMORY_FILE))?;
        let user_path = canonical_storage_path(&global_dir.join(USER_FILE))?;
        let failure_path = canonical_storage_path(&global_dir.join(FAILURE_FILE))?;
        let global = Entries {
            memory: dedupe(read_entries(&memory_path)?),
            user: dedupe(read_entries(&user_path)?),
            failure: dedupe(read_entries(&failure_path)?),
        };
        let frozen_global = sanitize_snapshot(&global);
        let frozen_soul = SoulSnapshot::load(&agent_dir, &global_dir, &config)?;
        let standing = config
            .standing_instructions_enabled
            .then(|| StandingInstructions::load(global_dir.join(STANDING_FILE)))
            .transpose()?;
        let approval = ApprovalQueue::new(&global_dir);
        let store = Self {
            agent_dir,
            global_dir,
            projects_root,
            config,
            standing,
            approval,
            live: RwLock::new(LiveState {
                frozen_global,
                global,
                frozen_soul,
                fingerprints: HashMap::new(),
            }),
            overflow_since: Mutex::new(HashMap::new()),
        };
        store.refresh_fingerprints()?;
        store.maintain_recovery_files()?;
        Ok(store)
    }

    pub(crate) fn config(&self) -> &HermesMemoryConfig {
        &self.config
    }

    pub(crate) fn global_dir(&self) -> &Path {
        &self.global_dir
    }

    pub(crate) fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    pub(crate) fn standing(&self) -> Option<&StandingInstructions> {
        self.standing.as_ref()
    }

    pub(crate) fn approval(&self) -> &ApprovalQueue {
        &self.approval
    }

    pub(crate) fn soul_status(&self) -> String {
        let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match live.frozen_soul.as_ref() {
            Some(soul) => format!(
                "loaded ({}, {} chars)",
                soul.source_path.display(),
                soul.char_count
            ),
            None => "not found".to_string(),
        }
    }

    pub(crate) fn start_session(&self) -> Result<(), StoreError> {
        let global = Entries {
            memory: dedupe(read_entries(&self.global_dir.join(MEMORY_FILE))?),
            user: dedupe(read_entries(&self.global_dir.join(USER_FILE))?),
            failure: dedupe(read_entries(&self.global_dir.join(FAILURE_FILE))?),
        };
        let frozen_global = sanitize_snapshot(&global);
        let frozen_soul = SoulSnapshot::load(&self.agent_dir, &self.global_dir, &self.config)?;
        let mut live = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.global = global;
        live.frozen_global = frozen_global;
        live.frozen_soul = frozen_soul;
        drop(live);
        if let Some(standing) = self.standing.as_ref() {
            standing.reload()?;
        }
        self.refresh_fingerprints()?;
        self.maintain_recovery_files()?;
        Ok(())
    }

    pub(crate) fn rendered_context(&self) -> String {
        self.prompt_contributions()
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub(crate) fn prompt_contributions(&self) -> Vec<pi_core::PromptContribution> {
        let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut parts = Vec::new();
        if let Some(soul) = live.frozen_soul.as_ref() {
            parts.push(pi_core::PromptContribution {
                category: pi_core::ContextCategory::SystemPrompt,
                name: SOUL_FILE.into(),
                text: soul.rendered_block.clone(),
            });
        }
        let mut add = |name: &str, text: String| {
            parts.push(pi_core::PromptContribution {
                category: pi_core::ContextCategory::MemoryFiles,
                name: name.into(),
                text,
            })
        };
        if let Some(standing) = self.standing.as_ref() {
            let rendered = standing.render_for_prompt();
            if !rendered.block.is_empty() {
                add(STANDING_FILE, rendered.block);
            }
        }
        let memory = visible_entries(&live.frozen_global.memory);
        let user = visible_entries(&live.frozen_global.user);
        if !memory.is_empty() {
            add(
                MEMORY_FILE,
                fence_block(&render_block(
                    "MEMORY (your personal notes)",
                    &memory,
                    self.config.memory_char_limit,
                )),
            );
        }
        if !user.is_empty() {
            add(
                USER_FILE,
                fence_block(&render_block(
                    "USER PROFILE (who the user is)",
                    &user,
                    self.config.user_char_limit,
                )),
            );
        }
        if self.config.failure_injection_enabled {
            let failures = recent_failures(
                &live.frozen_global.failure,
                self.config.failure_injection_max_age_days,
                self.config.failure_injection_max_entries,
            );
            if !failures.is_empty() {
                add(
                    FAILURE_FILE,
                    fence_block(&format!(
                        "RECENT FAILURES & LESSONS (learn from these):\n{}",
                        failures
                            .iter()
                            .map(|entry| format!("• {entry}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )),
                );
            }
        }
        parts
    }

    pub(crate) fn entries(&self, target: MemoryTarget) -> Result<Vec<String>, StoreError> {
        Ok(visible_entries(&read_entries(&self.path_for(target)?)?))
    }

    pub(crate) fn raw_entries(&self, target: MemoryTarget) -> Result<Vec<String>, StoreError> {
        Ok(read_entries(&self.path_for(target)?)?)
    }

    pub(crate) fn target_fingerprint(&self, target: MemoryTarget) -> Result<String, StoreError> {
        Ok(fingerprint(&self.path_for(target)?)?)
    }

    /// Dry-run validation for a pending mutation without modifying disk or live state.
    /// Returns `(result, would_change)` so invalid, poisoned, overflowing, or duplicate
    /// mutations are caught immediately before staging into the approval queue.
    pub(crate) fn validate_request(
        &self,
        target: MemoryTarget,
        request: &PendingMemoryRequest,
    ) -> Result<(MemoryResult, bool), StoreError> {
        let path = self.path_for(target)?;
        let snapshot = match read_memory_snapshot(&path) {
            Ok(snapshot) => snapshot,
            Err(error) => return Ok((unreadable_file_result(&path, &error), false)),
        };
        let mut entries = dedupe(parse_entries(&snapshot.raw));
        let limit = self.limit_for(target);
        match request {
            PendingMemoryRequest::Add { content } => {
                let content = content.trim();
                if content.is_empty() {
                    return Ok((failure_result("Content cannot be empty."), false));
                }
                if let Err(error) = scan_content(content) {
                    return Ok((failure_result(error), false));
                }
                if entries
                    .iter()
                    .any(|entry| decode_entry(entry).text == content)
                {
                    return Ok((
                        success_for(
                            target,
                            &entries,
                            limit,
                            "Entry already exists (no duplicate added).",
                        ),
                        false,
                    ));
                }
                let encoded = encode_entry(content, None, None, None);
                if joined_len_with(&entries, Some(&encoded)) > limit
                    && self.config.memory_overflow_strategy != MemoryOverflowStrategy::FifoEvict
                {
                    return Ok((
                        memory_full_result(target, &entries, char_len(content), limit),
                        false,
                    ));
                }
                Ok((success_for(target, &entries, limit, "Validated."), true))
            }
            PendingMemoryRequest::Replace { old_text, content } => {
                if let Some(drift) = external_drift_result(target, &path, &snapshot, limit) {
                    return Ok((drift, false));
                }
                let old_text = normalize_lookup(old_text);
                let content = content.trim();
                if old_text.is_empty() {
                    return Ok((failure_result("old_text cannot be empty."), false));
                }
                if content.is_empty() {
                    return Ok((
                        failure_result(
                            "new_content cannot be empty. Use 'remove' to delete entries.",
                        ),
                        false,
                    ));
                }
                if let Err(error) = scan_content(content) {
                    return Ok((failure_result(error), false));
                }
                let matches = matching_indices(&entries, &old_text);
                if let Some(result) = validate_matches(target, &entries, &matches, &old_text, limit)
                {
                    return Ok((result, false));
                }
                for index in matches {
                    let decoded = decode_entry(&entries[index]);
                    entries[index] = encode_entry(
                        content,
                        Some(&decoded.created),
                        None,
                        decoded.project.as_deref(),
                    );
                }
                let total = joined_len(&entries);
                if total > limit {
                    return Ok((
                        consolidation_failure_for(
                            target,
                            &entries,
                            limit,
                            format!(
                                "Replacement would put memory at {total}/{limit} chars. Shorten the new content, or remove other stale or less important entries to make room (see current_entries below), then retry — all in this turn."
                            ),
                        ),
                        false,
                    ));
                }
                Ok((success_for(target, &entries, limit, "Validated."), true))
            }
            PendingMemoryRequest::Remove { old_text } => {
                if let Some(drift) = external_drift_result(target, &path, &snapshot, limit) {
                    return Ok((drift, false));
                }
                let old_text = normalize_lookup(old_text);
                if old_text.is_empty() {
                    return Ok((failure_result("old_text cannot be empty."), false));
                }
                let matches = matching_indices(&entries, &old_text);
                if let Some(result) = validate_matches(target, &entries, &matches, &old_text, limit)
                {
                    return Ok((result, false));
                }
                Ok((success_for(target, &entries, limit, "Validated."), true))
            }
            PendingMemoryRequest::Batch { operations } => {
                if let Some(drift) = external_drift_result(target, &path, &snapshot, limit) {
                    return Ok((drift, false));
                }
                let outcome =
                    evaluate_mutation_plan(target, &mut entries, limit, operations, false);
                Ok((outcome.result, outcome.changed))
            }
        }
    }

    pub(crate) fn apply_pending_request(
        &self,
        target: MemoryTarget,
        request: &PendingMemoryRequest,
    ) -> Result<MemoryResult, StoreError> {
        match request {
            PendingMemoryRequest::Add { content } => {
                self.add(target, content, FailureOptions::default())
            }
            PendingMemoryRequest::Replace { old_text, content } => {
                self.replace(target, old_text, content)
            }
            PendingMemoryRequest::Remove { old_text } => self.remove(target, old_text),
            PendingMemoryRequest::Batch { operations } => {
                self.apply_mutation_plan(target, operations, false)
            }
        }
    }

    pub(crate) fn add(
        &self,
        target: MemoryTarget,
        content: &str,
        failure: FailureOptions,
    ) -> Result<MemoryResult, StoreError> {
        let mut content = content.trim().to_string();
        if content.is_empty() {
            return Ok(failure_result("Content cannot be empty."));
        }
        if target == MemoryTarget::Failure {
            content = format_failure(&content, &failure);
        }
        if let Err(error) = scan_content(&content) {
            return Ok(failure_result(error));
        }
        let project = (target == MemoryTarget::Failure)
            .then_some(failure.project.as_deref())
            .flatten();
        self.mutate(target, true, |entries, limit| {
            if entries.iter().any(|entry| {
                let decoded = decode_entry(entry);
                decoded.text == content
                    && (target != MemoryTarget::Failure
                        || decoded.project.as_deref() == project.map(str::trim))
            }) {
                return MutationOutcome::unchanged(success_for(
                    target,
                    entries,
                    limit,
                    "Entry already exists (no duplicate added).",
                ));
            }
            let encoded = encode_entry(&content, None, None, project);
            if joined_len_with(entries, Some(&encoded)) > limit {
                self.mark_overflow(target);
                if self.config.memory_overflow_strategy == MemoryOverflowStrategy::FifoEvict {
                    return fifo_add(target, entries, encoded, char_len(&content), limit);
                }
                return MutationOutcome::unchanged(memory_full_result(
                    target,
                    entries,
                    char_len(&content),
                    limit,
                ));
            }
            entries.push(encoded);
            let message = if target == MemoryTarget::Failure {
                format!(
                    "Failure memory saved: {}",
                    failure
                        .category
                        .unwrap_or(crate::model::MemoryCategory::Failure)
                        .as_str()
                )
            } else {
                "Entry added.".to_string()
            };
            MutationOutcome::changed(success_for(target, entries, limit, &message))
        })
    }

    pub(crate) fn replace(
        &self,
        target: MemoryTarget,
        old_text: &str,
        content: &str,
    ) -> Result<MemoryResult, StoreError> {
        let old_text = normalize_lookup(old_text);
        let content = content.trim();
        if old_text.is_empty() {
            return Ok(failure_result("old_text cannot be empty."));
        }
        if content.is_empty() {
            return Ok(failure_result(
                "new_content cannot be empty. Use 'remove' to delete entries.",
            ));
        }
        if let Err(error) = scan_content(content) {
            return Ok(failure_result(error));
        }
        self.mutate(target, false, |entries, limit| {
            let matches = matching_indices(entries, &old_text);
            if let Some(result) = validate_matches(target, entries, &matches, &old_text, limit) {
                return MutationOutcome::unchanged(result);
            }
            let mut planned = entries.clone();
            for index in matches {
                let decoded = decode_entry(&planned[index]);
                planned[index] = encode_entry(
                    content,
                    Some(&decoded.created),
                    None,
                    decoded.project.as_deref(),
                );
            }
            let total = joined_len(&planned);
            if total > limit {
                return MutationOutcome::unchanged(consolidation_failure_for(
                    target,
                    entries,
                    limit,
                    format!(
                        "Replacement would put memory at {total}/{limit} chars. Shorten the new content, or remove other stale or less important entries to make room (see current_entries below), then retry — all in this turn."
                    ),
                ));
            }
            *entries = planned;
            MutationOutcome::changed(success_for(target, entries, limit, "Entry replaced."))
        })
    }

    pub(crate) fn remove(
        &self,
        target: MemoryTarget,
        old_text: &str,
    ) -> Result<MemoryResult, StoreError> {
        let old_text = normalize_lookup(old_text);
        if old_text.is_empty() {
            return Ok(failure_result("old_text cannot be empty."));
        }
        self.mutate(target, false, |entries, limit| {
            let matches = matching_indices(entries, &old_text);
            if let Some(result) = validate_matches(target, entries, &matches, &old_text, limit) {
                return MutationOutcome::unchanged(result);
            }
            let matches = matches.into_iter().collect::<HashSet<_>>();
            *entries = entries
                .iter()
                .enumerate()
                .filter(|(index, _)| !matches.contains(index))
                .map(|(_, entry)| entry.clone())
                .collect();
            MutationOutcome::changed(success_for(target, entries, limit, "Entry removed."))
        })
    }

    pub(crate) fn matching_targets(&self, needle: &str) -> Vec<MemoryTarget> {
        let needle = normalize_lookup(needle);
        if needle.is_empty() {
            return Vec::new();
        }
        MemoryTarget::ALL
            .into_iter()
            .filter(|target| {
                self.raw_entries(*target)
                    .is_ok_and(|entries| !matching_indices(&entries, &needle).is_empty())
            })
            .collect()
    }

    pub(crate) fn apply_mutation_plan(
        &self,
        target: MemoryTarget,
        operations: &[MemoryMutationOperation],
        require_shrink: bool,
    ) -> Result<MemoryResult, StoreError> {
        self.mutate(target, false, |entries, limit| {
            evaluate_mutation_plan(target, entries, limit, operations, require_shrink)
        })
    }

    pub(crate) fn collect_index_snapshot(&self) -> Result<IndexSnapshotData, StoreError> {
        let project_files = self.project_memory_files()?;
        let mut records = Vec::new();
        for (target, path) in [
            (MemoryTarget::Memory, self.global_dir.join(MEMORY_FILE)),
            (MemoryTarget::User, self.global_dir.join(USER_FILE)),
            (MemoryTarget::Failure, self.global_dir.join(FAILURE_FILE)),
        ] {
            records.extend(index_records(target, None, read_entries(&path)?));
        }
        for (project, memory_file) in &project_files {
            records.extend(index_records(
                MemoryTarget::Project,
                Some(project.clone()),
                read_entries(memory_file)?,
            ));
        }
        let files_scanned = [MEMORY_FILE, USER_FILE, FAILURE_FILE]
            .into_iter()
            .filter(|name| self.global_dir.join(name).is_file())
            .count()
            + project_files.len();
        let project_names = records
            .iter()
            .filter_map(|record| record.project.clone())
            .chain(project_files.iter().map(|(project, _)| project.clone()))
            .collect::<HashSet<_>>();
        Ok(IndexSnapshotData {
            records,
            files_scanned,
            project_names,
        })
    }

    fn clear_overflow(&self, target: MemoryTarget) {
        self.overflow_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&target);
    }

    fn mark_overflow(&self, target: MemoryTarget) {
        self.overflow_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(target)
            .or_insert_with(now_ms);
    }

    fn maintain_recovery_files(&self) -> Result<(), StoreError> {
        let mut directories = vec![self.global_dir.clone()];
        if let Ok(entries) = fs::read_dir(&self.projects_root) {
            for entry in entries.filter_map(Result::ok) {
                let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if metadata.file_type().is_symlink()
                    || !metadata.is_dir()
                    || name.starts_with('.')
                    || name == "skills"
                {
                    continue;
                }
                directories.push(entry.path());
            }
        }
        for directory in directories {
            for file_name in [MEMORY_FILE, USER_FILE, FAILURE_FILE] {
                prune_recovery_files(&directory.join(file_name), 0);
            }
        }
        Ok(())
    }

    fn path_for(&self, target: MemoryTarget) -> Result<PathBuf, StoreError> {
        let path = match target {
            MemoryTarget::Memory => Ok(self.global_dir.join(MEMORY_FILE)),
            MemoryTarget::User => Ok(self.global_dir.join(USER_FILE)),
            MemoryTarget::Failure => Ok(self.global_dir.join(FAILURE_FILE)),
            MemoryTarget::Project => Err(StoreError::ProjectUnavailable),
        }?;
        canonical_storage_path(&path).map_err(StoreError::Io)
    }

    fn limit_for(&self, target: MemoryTarget) -> usize {
        match target {
            MemoryTarget::Memory => self.config.memory_char_limit,
            MemoryTarget::User => self.config.user_char_limit,
            MemoryTarget::Project => self.config.project_char_limit,
            MemoryTarget::Failure => self.config.memory_char_limit.saturating_mul(2),
        }
    }

    fn mutate(
        &self,
        target: MemoryTarget,
        skip_drift_guard: bool,
        action: impl Fn(&mut Vec<String>, usize) -> MutationOutcome,
    ) -> Result<MemoryResult, StoreError> {
        let path = self.path_for(target)?;
        let parent = path.parent().expect("memory path has parent");
        fs::create_dir_all(parent)?;
        let lock_path = path.with_file_name(format!(
            ".{}.lock",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("memory")
        ));
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        lock.lock_exclusive()?;
        let result = (|| {
            for attempt in 0..=MAX_EXTERNAL_WRITE_RETRIES {
                let snapshot = match read_memory_snapshot(&path) {
                    Ok(snapshot) => snapshot,
                    Err(error) => return Ok(unreadable_file_result(&path, &error)),
                };
                let before_fingerprint = snapshot.fingerprint.clone();
                let mut entries = dedupe(parse_entries(&snapshot.raw));
                if !skip_drift_guard
                    && let Some(result) =
                        external_drift_result(target, &path, &snapshot, self.limit_for(target))
                {
                    self.update_live(target, entries, before_fingerprint);
                    return Ok(result);
                }
                let outcome = action(&mut entries, self.limit_for(target));
                if !outcome.changed {
                    self.update_live(target, entries, before_fingerprint);
                    return Ok(outcome.result);
                }
                if fingerprint(&path)? != before_fingerprint {
                    if attempt == MAX_EXTERNAL_WRITE_RETRIES {
                        return self.external_write_failure(target, &path);
                    }
                    continue;
                }
                let expected_after = hash_bytes(entries.join(ENTRY_DELIMITER).as_bytes());
                let after_fingerprint = match write_entries(&path, &entries, &before_fingerprint) {
                    Ok(fingerprint) => fingerprint,
                    Err(PublishError::Conflict) if attempt < MAX_EXTERNAL_WRITE_RETRIES => {
                        continue;
                    }
                    Err(PublishError::Conflict) => {
                        return self.external_write_failure(target, &path);
                    }
                    Err(PublishError::Io(error)) => return Err(error.into()),
                };
                if after_fingerprint != expected_after {
                    if attempt < MAX_EXTERNAL_WRITE_RETRIES {
                        continue;
                    }
                    return self.external_write_failure(target, &path);
                }
                self.update_live(target, entries, after_fingerprint);
                self.clear_overflow(target);
                if fingerprint(&path)? != expected_after {
                    if attempt < MAX_EXTERNAL_WRITE_RETRIES {
                        continue;
                    }
                    return self.external_write_failure(target, &path);
                }
                return Ok(outcome.result);
            }
            unreachable!("bounded mutation retry returns from every branch")
        })();
        FileExt::unlock(&lock)?;
        result
    }

    fn external_write_failure(
        &self,
        target: MemoryTarget,
        path: &Path,
    ) -> Result<MemoryResult, StoreError> {
        let entries = dedupe(read_entries(path)?);
        let digest = fingerprint(path)?;
        self.update_live(target, entries, digest);
        Ok(failure_result(
            "Memory file changed repeatedly during this update. No external changes were overwritten. If you edited the file manually, re-run the memory tool or /memory-sync-markdown after the file is stable.",
        ))
    }

    fn update_live(&self, target: MemoryTarget, entries: Vec<String>, fingerprint: String) {
        let path = self.path_for(target).ok();
        let mut live = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match target {
            MemoryTarget::Memory => live.global.memory = entries,
            MemoryTarget::User => live.global.user = entries,
            MemoryTarget::Failure => live.global.failure = entries,
            MemoryTarget::Project => {}
        }
        if let Some(path) = path {
            live.fingerprints.insert(path, fingerprint);
        }
    }

    fn refresh_fingerprints(&self) -> Result<(), StoreError> {
        let mut live = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for path in [
            self.global_dir.join(MEMORY_FILE),
            self.global_dir.join(USER_FILE),
            self.global_dir.join(FAILURE_FILE),
        ] {
            live.fingerprints.insert(path.clone(), fingerprint(&path)?);
        }
        Ok(())
    }

    fn project_memory_files(&self) -> Result<Vec<(String, PathBuf)>, StoreError> {
        let mut projects = HashMap::<String, PathBuf>::new();
        scan_project_root(&self.projects_root, &HashSet::new(), &mut projects)?;

        let mut excluded = HashSet::from([
            "skills".to_string(),
            self.projects_root
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| self.config.projects_memory_dir.clone()),
        ]);
        if self.global_dir.parent() == Some(self.agent_dir.as_path())
            && let Some(name) = self.global_dir.file_name()
        {
            excluded.insert(name.to_string_lossy().to_string());
        }
        scan_project_root(&self.agent_dir, &excluded, &mut projects)?;

        let mut projects = projects.into_iter().collect::<Vec<_>>();
        projects.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(projects)
    }
}

fn evaluate_mutation_plan(
    target: MemoryTarget,
    entries: &mut Vec<String>,
    limit: usize,
    operations: &[MemoryMutationOperation],
    require_shrink: bool,
) -> MutationOutcome {
    if operations.is_empty() {
        return MutationOutcome::unchanged(failure_result(
            "Memory mutation plan requires at least one operation.",
        ));
    }
    let original = entries.clone();
    let mut planned = entries.clone();
    for operation in operations {
        match operation.action {
            MutationAction::Add => {
                let Some(raw) = operation
                    .content
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    return MutationOutcome::unchanged(consolidation_failure_for(
                        target,
                        entries,
                        limit,
                        "Memory mutation add requires content.",
                    ));
                };
                let content = if target == MemoryTarget::Failure && operation.category.is_some() {
                    format_failure(
                        raw,
                        &FailureOptions {
                            category: operation.category,
                            failure_reason: operation.failure_reason.clone(),
                            project: operation.project.clone(),
                            ..FailureOptions::default()
                        },
                    )
                } else {
                    raw.to_string()
                };
                if let Err(error) = scan_content(&content) {
                    return MutationOutcome::unchanged(failure_result(error));
                }
                let project = operation
                    .project
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                if planned.iter().any(|entry| {
                    let decoded = decode_entry(entry);
                    decoded.text == content
                        && (target != MemoryTarget::Failure
                            || decoded.project.as_deref() == project)
                }) {
                    continue;
                }
                planned.push(encode_entry(&content, None, None, project));
            }
            MutationAction::Remove | MutationAction::Replace => {
                let old_text = normalize_lookup(operation.old_text.as_deref().unwrap_or_default());
                if old_text.is_empty() {
                    return MutationOutcome::unchanged(consolidation_failure_for(
                        target,
                        entries,
                        limit,
                        format!(
                            "Memory mutation {} requires old_text.",
                            if operation.action == MutationAction::Remove {
                                "remove"
                            } else {
                                "replace"
                            }
                        ),
                    ));
                }
                let matches = matching_indices(&planned, &old_text);
                if let Some(mut result) =
                    validate_matches(target, &planned, &matches, &old_text, limit)
                {
                    result.consolidation_failure = true;
                    return MutationOutcome::unchanged(result);
                }
                if operation.action == MutationAction::Remove {
                    let matches = matches.into_iter().collect::<HashSet<_>>();
                    planned = planned
                        .into_iter()
                        .enumerate()
                        .filter(|(index, _)| !matches.contains(index))
                        .map(|(_, entry)| entry)
                        .collect();
                } else {
                    let Some(content) = operation
                        .content
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        return MutationOutcome::unchanged(consolidation_failure_for(
                            target,
                            entries,
                            limit,
                            "Memory mutation replace requires content.",
                        ));
                    };
                    if let Err(error) = scan_content(content) {
                        return MutationOutcome::unchanged(failure_result(error));
                    }
                    for index in matches {
                        let decoded = decode_entry(&planned[index]);
                        planned[index] = encode_entry(
                            content,
                            Some(&decoded.created),
                            None,
                            decoded.project.as_deref(),
                        );
                    }
                }
            }
        }
    }
    let original_total = joined_len(&original);
    let planned_total = joined_len(&planned);
    if planned_total > limit {
        return MutationOutcome::unchanged(consolidation_failure_for(
            target,
            entries,
            limit,
            format!(
                "Memory mutation plan would put memory at {planned_total}/{limit} chars. Consolidate or remove stale entries, then retry — all in this turn."
            ),
        ));
    }
    if require_shrink && planned_total >= original_total {
        return MutationOutcome::unchanged(failure_result(format!(
            "Memory mutation plan did not shrink the target ({original_total} -> {planned_total} chars)."
        )));
    }
    *entries = planned;
    MutationOutcome::changed(success_for(
        target,
        entries,
        limit,
        &format!("Applied {} memory operations atomically.", operations.len()),
    ))
}

fn sanitize_snapshot(entries: &Entries) -> Entries {
    Entries {
        memory: sanitize_snapshot_entries(&entries.memory, MEMORY_FILE),
        user: sanitize_snapshot_entries(&entries.user, USER_FILE),
        failure: sanitize_snapshot_entries(&entries.failure, FAILURE_FILE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn test_store(root: &Path, memory_dir: PathBuf) -> Result<CoreMemoryStore, StoreError> {
        let agent_dir = root.join("agent");
        fs::create_dir_all(&agent_dir)?;
        let config = HermesMemoryConfig {
            memory_dir: Some(memory_dir),
            ..HermesMemoryConfig::default()
        };
        CoreMemoryStore::load(&agent_dir, config)
    }

    #[cfg(unix)]
    #[test]
    fn file_symlink_is_preserved_and_aliases_share_the_backing_file() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let real_dir = root.path().join("real");
        let alias_dir = root.path().join("alias");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&alias_dir).unwrap();
        let real_path = real_dir.join(MEMORY_FILE);
        let alias_path = alias_dir.join(MEMORY_FILE);
        fs::write(&real_path, "original").unwrap();
        symlink(&real_path, &alias_path).unwrap();

        let alias = test_store(root.path(), alias_dir).unwrap();
        assert!(
            alias
                .add(
                    MemoryTarget::Memory,
                    "alias write",
                    FailureOptions::default()
                )
                .unwrap()
                .success
        );
        let direct = test_store(root.path(), real_dir).unwrap();
        assert!(
            direct
                .add(
                    MemoryTarget::Memory,
                    "direct write",
                    FailureOptions::default()
                )
                .unwrap()
                .success
        );

        let raw = fs::read_to_string(real_path).unwrap();
        assert!(raw.contains("original"));
        assert!(raw.contains("alias write"));
        assert!(raw.contains("direct write"));
        assert!(
            fs::symlink_metadata(alias_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_relative_file_symlink_is_created_without_replacing_the_link() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let real_dir = root.path().join("real");
        let alias_dir = root.path().join("alias");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&alias_dir).unwrap();
        let real_path = real_dir.join(MEMORY_FILE);
        let alias_path = alias_dir.join(MEMORY_FILE);
        symlink(Path::new("..").join("real").join(MEMORY_FILE), &alias_path).unwrap();

        let alias = test_store(root.path(), alias_dir).unwrap();
        assert!(
            alias
                .add(
                    MemoryTarget::Memory,
                    "alias write",
                    FailureOptions::default()
                )
                .unwrap()
                .success
        );
        let direct = test_store(root.path(), real_dir).unwrap();
        assert!(
            direct
                .add(
                    MemoryTarget::Memory,
                    "direct write",
                    FailureOptions::default()
                )
                .unwrap()
                .success
        );

        let raw = fs::read_to_string(real_path).unwrap();
        assert!(raw.contains("alias write"));
        assert!(raw.contains("direct write"));
        assert!(
            fs::symlink_metadata(alias_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_link_loop_is_rejected_before_loading() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let memory_dir = root.path().join("memory");
        fs::create_dir_all(&memory_dir).unwrap();
        symlink(USER_FILE, memory_dir.join(MEMORY_FILE)).unwrap();
        symlink(MEMORY_FILE, memory_dir.join(USER_FILE)).unwrap();

        let error = match test_store(root.path(), memory_dir) {
            Ok(_) => panic!("symlink loop unexpectedly loaded"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("Symbolic link loop"));
    }

    #[test]
    fn displaced_open_descriptor_writes_remain_in_a_recovery_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let memory_dir = root.path().join("memory");
        fs::create_dir_all(&memory_dir).unwrap();
        let memory_path = memory_dir.join(MEMORY_FILE);
        fs::write(&memory_path, "original").unwrap();
        let mut editor = OpenOptions::new().append(true).open(&memory_path).unwrap();
        let store = test_store(root.path(), memory_dir.clone()).unwrap();

        assert!(
            store
                .add(
                    MemoryTarget::Memory,
                    "agent write",
                    FailureOptions::default()
                )
                .unwrap()
                .success
        );
        editor.write_all(b"\nlate editor write").unwrap();
        editor.sync_all().unwrap();

        let recovery = fs::read_dir(&memory_dir)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".MEMORY.md.recovery-")
            })
            .expect("the displaced inode should stay recoverable")
            .path();
        assert!(
            fs::read_to_string(recovery)
                .unwrap()
                .contains("late editor write")
        );
        assert!(
            fs::read_to_string(memory_path)
                .unwrap()
                .contains("agent write")
        );
    }
}
