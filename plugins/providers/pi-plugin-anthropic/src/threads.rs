//! Session-scoped Anthropic Message Threads (`message-threads-2026-08-12`) state and prefix hashing,
//! matching `legacy/pi/packages/ai/src/api/anthropic-messages.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_THREAD_STATE_ENTRIES: usize = 10_000;

const NEW_THREAD_ERRORS: [&str; 4] = [
    "thread_not_found",
    "thread_already_continued",
    "thread_continue_in_flight",
    "thread_fingerprint_mismatch",
];

#[derive(Debug, Clone)]
pub(crate) struct ThreadEntry {
    pub prefix_count: usize,
    pub prefix_hash: String,
    pub reply_id: String,
}

#[derive(Debug, Clone)]
enum SessionThreadState {
    Entry(ThreadEntry),
    Off,
}

#[derive(Default)]
struct ThreadStore {
    entries: HashMap<String, SessionThreadState>,
    order: VecDeque<String>,
}

impl ThreadStore {
    fn get(&self, session_id: &str) -> Option<&SessionThreadState> {
        self.entries.get(session_id)
    }

    fn remove(&mut self, session_id: &str) {
        self.entries.remove(session_id);
        self.order.retain(|id| id != session_id);
    }

    fn set(&mut self, session_id: String, state: SessionThreadState) {
        self.order.retain(|id| id != &session_id);
        self.order.push_back(session_id.clone());
        self.entries.insert(session_id, state);
        while self.entries.len() > MAX_THREAD_STATE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

fn store() -> &'static Mutex<ThreadStore> {
    static STORE: OnceLock<Mutex<ThreadStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(ThreadStore::default()))
}

/// Clears cached Anthropic message-thread state for one session or all sessions.
pub fn clear_message_thread_state(session_id: Option<&str>) {
    let mut guard = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match session_id {
        Some(id) => guard.remove(id),
        None => guard.clear(),
    }
}

pub(crate) fn mark_threads_off(session_id: &str) {
    let mut guard = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.set(session_id.to_string(), SessionThreadState::Off);
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedThreadRequest {
    pub session_id: String,
    pub body: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct ThreadContext {
    pub session_id: String,
    pub provider: String,
    pub base_url: String,
    pub betas: Vec<String>,
    pub full_params: Value,
}

impl ThreadContext {
    pub(crate) fn record_reply(&self, reply_id: &str, assistant_wire_message: Option<Value>) {
        let mut prefix = self
            .full_params
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(reply) = assistant_wire_message {
            prefix.push(reply);
        }
        let prefix_hash = hash_thread_prefix(
            &self.provider,
            &self.base_url,
            &self.betas,
            &self.full_params,
            &prefix,
        );
        let mut guard = store()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.set(
            self.session_id.clone(),
            SessionThreadState::Entry(ThreadEntry {
                prefix_count: prefix.len(),
                prefix_hash,
                reply_id: reply_id.to_string(),
            }),
        );
    }
}

pub(crate) fn create_thread_request(
    session_id: &str,
    full_params: &Value,
) -> PreparedThreadRequest {
    let mut body = full_params.clone();
    if let Value::Object(obj) = &mut body {
        obj.insert("thread".to_string(), json!({"type": "create"}));
    }
    PreparedThreadRequest {
        session_id: session_id.to_string(),
        body,
    }
}

pub(crate) fn prepare_thread_request(
    session_id: &str,
    provider: &str,
    base_url: &str,
    betas: &[String],
    full_params: &Value,
) -> Option<PreparedThreadRequest> {
    let mut guard = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.get(session_id).cloned() {
        Some(SessionThreadState::Off) => None,
        Some(SessionThreadState::Entry(entry)) => {
            let messages = full_params.get("messages").and_then(Value::as_array)?;
            if messages.len() > entry.prefix_count
                && hash_thread_prefix(
                    provider,
                    base_url,
                    betas,
                    full_params,
                    &messages[..entry.prefix_count],
                ) == entry.prefix_hash
            {
                // Each reply can be continued once; deleting prevents concurrent continue races.
                guard.remove(session_id);
                let mut body = full_params.clone();
                if let Value::Object(obj) = &mut body {
                    obj.remove("system");
                    obj.remove("tools");
                    obj.insert(
                        "messages".to_string(),
                        Value::Array(messages[entry.prefix_count..].to_vec()),
                    );
                    obj.insert(
                        "thread".to_string(),
                        json!({"type": "continue", "previous_message_id": entry.reply_id}),
                    );
                }
                return Some(PreparedThreadRequest {
                    session_id: session_id.to_string(),
                    body,
                });
            }
            Some(create_thread_request(session_id, full_params))
        }
        None => Some(create_thread_request(session_id, full_params)),
    }
}

pub(crate) enum ThreadErrorAction {
    StartNewThread { reason: String },
    DisableThreads { reason: String },
}

pub(crate) fn classify_thread_error(status: u16, error_message: &str) -> Option<ThreadErrorAction> {
    let parsed_body = error_message
        .split_once('\n')
        .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
        .or_else(|| serde_json::from_str::<Value>(error_message).ok());
    let error_code = parsed_body
        .as_ref()
        .and_then(|body| body.pointer("/error/details/error_code"))
        .and_then(Value::as_str);

    if let Some(code) = error_code {
        if NEW_THREAD_ERRORS.contains(&code) {
            return Some(ThreadErrorAction::StartNewThread {
                reason: code.to_string(),
            });
        }
        if code == "thread_unsupported_request" {
            return Some(ThreadErrorAction::DisableThreads {
                reason: code.to_string(),
            });
        }
        return None;
    }

    if status == 400 && error_message.contains("thread") {
        return Some(ThreadErrorAction::DisableThreads {
            reason: status.to_string(),
        });
    }
    None
}

fn normalize_message_for_thread_hash(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut next = serde_json::Map::new();
            for (key, val) in map {
                if key == "cache_control" {
                    continue;
                }
                if key == "content"
                    && let Some(text) = val.as_str()
                {
                    next.insert(key.clone(), json!([{"type": "text", "text": text}]));
                    continue;
                }
                next.insert(key.clone(), normalize_message_for_thread_hash(val));
            }
            Value::Object(next)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(normalize_message_for_thread_hash)
                .collect(),
        ),
        other => other.clone(),
    }
}

pub(crate) fn hash_thread_prefix(
    provider: &str,
    base_url: &str,
    betas: &[String],
    params: &Value,
    messages: &[Value],
) -> String {
    let settings = json!([
        provider,
        base_url,
        params.get("model"),
        params.get("system"),
        params.get("tools"),
        params.get("thinking"),
        params.get("output_config"),
        params.get("tool_choice"),
        betas,
        params.get("fallbacks"),
    ]);
    let normalized_messages: Vec<Value> = messages
        .iter()
        .map(normalize_message_for_thread_hash)
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(settings.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(Value::Array(normalized_messages).to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
