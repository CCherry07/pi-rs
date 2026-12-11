pub mod checkpoint_tool;
pub mod dreaming;
pub mod home_layout;
pub mod reported;
#[cfg(test)]
mod tests;

pub use checkpoint_tool::{
    CHECKPOINT_SAVE_TOOL_NAME, CheckpointSaveTool, MAX_CHECKPOINT_SUMMARY_CHARS,
    checkpoint_save_tool,
};
pub use dreaming::{
    DEFAULT_DREAMING_INTERVAL_MS, DEFAULT_DREAMING_MIN_IDLE_MS,
    DEFAULT_MAX_TRANSCRIPT_EXCERPT_BYTES, DEFAULT_STALE_CHECKPOINT_TTL_MS, DREAM_JOB_ID,
    DREAM_SESSION_FILENAME, DREAM_THREAD_CHANNEL, DREAM_THREAD_CONVERSATION,
    DREAMING_SCAN_THROTTLE_MS, DreamOutcomeStatus, DreamingConfig, DreamingScheduler,
    DreamingState, TranscriptDelta, collect_incremental_transcripts, dream_thread_key,
    is_dream_thread,
};
pub use home_layout::{DaemonHomeMemory, DaemonHomePathKind, MAX_INDEX_MD_PROMPT_BYTES};
pub use reported::{
    MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES, NOTIFICATION_LEDGER_WINDOW_MS, TaskCheckpoint,
    clear_task_checkpoint, load_task_checkpoint, recent_notifications_prompt, save_task_checkpoint,
};

/// Truncates `s` to at most `max_bytes` bytes without splitting a multi-byte UTF-8 character.
pub(crate) fn truncate_utf8_at_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
