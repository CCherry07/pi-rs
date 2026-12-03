//! Session roots and non-blocking progress delivery for MCP calls.

use serde_json::value::RawValue;
use std::sync::Arc;

use std::path::Path;

use async_trait::async_trait;
use pi_core::json::parse_raw_value;
use serde::Serialize;
use tokio::sync::{broadcast, watch};

use crate::diagnostics::{ServerLog, StderrCapture};
use crate::peer::{McpHandlerError, McpNotification, McpPeerHandler, McpServerRequest};
use crate::wire::{member, optional_string_member};

#[derive(Clone, Debug)]
pub(crate) struct McpProgress {
    pub(crate) progress_token: Vec<u8>,
    pub(crate) progress: String,
    pub(crate) total: Option<String>,
    pub(crate) message: Option<String>,
}

#[derive(Clone)]
pub(crate) struct McpClientHandler {
    roots: Arc<RawValue>,
    pub(crate) log: Option<ServerLog>,
    pub(crate) stderr: StderrCapture,
    pub(crate) progress: broadcast::Sender<McpProgress>,
    pub(crate) tools_changed: watch::Sender<u64>,
}

impl McpClientHandler {
    pub(crate) fn new(cwd: Option<&Path>) -> Self {
        let fallback = std::env::current_dir().ok();
        let root = cwd.or(fallback.as_deref());
        Self {
            roots: roots_document(root),
            log: None,
            stderr: StderrCapture::default(),
            progress: broadcast::channel(64).0,
            tools_changed: watch::channel(0).0,
        }
    }
}

#[async_trait]
impl McpPeerHandler for McpClientHandler {
    async fn handle_request(
        &self,
        request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError> {
        match request.method() {
            "roots/list" => Ok(self.roots.clone()),
            "ping" => Ok(parse_raw_value(b"{}").expect("empty MCP result is valid JSON")),
            method => Err(McpHandlerError::new(
                -32601,
                format!("unsupported MCP server request: {method}"),
                None,
            )),
        }
    }

    async fn handle_progress(&self, notification: McpNotification) {
        let Some(params) = notification.params() else {
            return;
        };
        let Ok(Some(token)) = member(params, "progressToken") else {
            return;
        };
        let Ok(Some(progress)) = member(params, "progress") else {
            return;
        };
        if !is_number_or_string(&progress) {
            return;
        }
        let total = member(params, "total")
            .ok()
            .flatten()
            .filter(|value| is_number_or_string(value))
            .map(|value| String::from_utf8_lossy(value.get().as_bytes()).into_owned());
        let message = optional_string_member(params, "message").ok().flatten();
        let _ = self.progress.send(McpProgress {
            progress_token: token.get().as_bytes().to_vec(),
            progress: String::from_utf8_lossy(progress.get().as_bytes()).into_owned(),
            total,
            message,
        });
    }

    async fn handle_notification(&self, notification: McpNotification) {
        match notification.method() {
            "notifications/tools/list_changed" => self
                .tools_changed
                .send_modify(|revision| *revision = revision.wrapping_add(1)),
            "notifications/message" | "notifications/logging/message" => {
                if let (Some(log), Some(params)) = (&self.log, notification.params()) {
                    log.write_raw(params);
                }
            }
            _ => {}
        }
    }
}

fn roots_document(path: Option<&Path>) -> Arc<RawValue> {
    #[derive(Serialize)]
    struct Root {
        uri: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    }
    #[derive(Serialize)]
    struct Roots {
        roots: Vec<Root>,
    }
    let roots = path
        .and_then(|path| {
            url::Url::from_file_path(path).ok().map(|uri| Root {
                uri: uri.into(),
                name: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
            })
        })
        .into_iter()
        .collect();
    let bytes = serde_json::to_vec(&Roots { roots }).expect("MCP roots serialize");
    parse_raw_value(&bytes).expect("MCP roots are valid JSON")
}

fn is_number_or_string(value: &RawValue) -> bool {
    value.get().starts_with('"')
        || value
            .get()
            .as_bytes()
            .first()
            .is_some_and(|byte| *byte == b'-' || byte.is_ascii_digit())
}
