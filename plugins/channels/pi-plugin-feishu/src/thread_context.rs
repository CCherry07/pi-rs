use pi_plugin::AbortSignal;
use pi_plugin::channel::{ChannelDeliveryError, ChannelPrincipal, ThreadContextMessage, ThreadKey};
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::auth::FeishuAuthClient;
use crate::inbound::{
    FeishuMention, FeishuUserIds, non_empty_trimmed, parse_message_content, parse_timestamp_ms,
};

const FEISHU_MAX_PAGE_SIZE: usize = 50;
const MAX_CONTEXT_PAGES: usize = 10;

/// Fetches recent Feishu messages for `thread` via `GET /open-apis/im/v1/messages`,
/// returning up to `limit` non-deleted messages ordered oldest-to-newest.
pub(crate) async fn fetch_thread_context(
    auth: &FeishuAuthClient,
    thread: &ThreadKey,
    limit: usize,
    signal: AbortSignal,
) -> Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
    if signal.is_aborted() {
        return Err(ChannelDeliveryError::Aborted);
    }
    if limit == 0 {
        return Ok(Vec::new());
    }

    let (container_id_type, container_id, filter_root_id) =
        match non_empty_trimmed(thread.thread_id.as_deref()) {
            Some(tid) if tid.starts_with("omt_") => ("thread", tid, None),
            Some(tid) => ("chat", thread.conversation_id.trim(), Some(tid)),
            None => ("chat", thread.conversation_id.trim(), None),
        };

    if container_id.is_empty() {
        return Err(ChannelDeliveryError::permanent(
            "Feishu thread context request missing non-empty conversation/container id",
        ));
    }

    let bot_open_id = auth.cached_bot_open_id().await;
    let page_size = if filter_root_id.is_some() {
        FEISHU_MAX_PAGE_SIZE
    } else {
        limit.clamp(1, FEISHU_MAX_PAGE_SIZE)
    };

    let mut collected = Vec::with_capacity(limit.min(FEISHU_MAX_PAGE_SIZE));
    let mut page_token: Option<String> = None;

    for _ in 0..MAX_CONTEXT_PAGES {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }

        let mut url = Url::parse(&auth.api_url("/open-apis/im/v1/messages")).map_err(|err| {
            ChannelDeliveryError::permanent(format!("invalid Feishu messages URL: {err}"))
        })?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("container_id_type", container_id_type);
            pairs.append_pair("container_id", container_id);
            pairs.append_pair("sort_type", "ByCreateTimeDesc");
            pairs.append_pair("page_size", &page_size.to_string());
            if let Some(ref token) = page_token {
                pairs.append_pair("page_token", token);
            }
        }

        let payload = auth
            .request_json(Method::GET, url, None, Some(&signal))
            .await
            .map_err(|err| err.to_delivery_error())?;

        let Some(data) = payload.get("data") else {
            break;
        };
        let has_more = data
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next_token = data
            .get("page_token")
            .and_then(Value::as_str)
            .and_then(|s| non_empty_trimmed(Some(s)))
            .map(str::to_owned);

        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for raw_item in items {
            let Ok(item) = serde_json::from_value::<ImHistoryItem>(raw_item) else {
                continue;
            };
            if item.deleted {
                continue;
            }
            let Some(message_id) = non_empty_trimmed(Some(&item.message_id)).map(str::to_owned)
            else {
                continue;
            };

            if let Some(root_filter) = filter_root_id {
                let matches_thread = message_id == root_filter
                    || non_empty_trimmed(item.root_id.as_deref()) == Some(root_filter)
                    || non_empty_trimmed(item.parent_id.as_deref()) == Some(root_filter);
                if !matches_thread {
                    continue;
                }
            }

            let Some(text) = extract_history_item_text(&item, bot_open_id.as_deref()) else {
                continue;
            };

            let sender_id = item
                .sender
                .as_ref()
                .and_then(|s| non_empty_trimmed(s.id.as_deref()))
                .or_else(|| {
                    item.sender
                        .as_ref()
                        .and_then(|s| non_empty_trimmed(s.sender_type.as_deref()))
                })
                .unwrap_or("unknown");

            let timestamp_ms = parse_history_timestamp(item.create_time.as_ref());

            collected.push(ThreadContextMessage {
                external_message_id: message_id,
                sender: ChannelPrincipal::new(sender_id),
                text,
                timestamp_ms,
            });

            if collected.len() >= limit {
                break;
            }
        }

        if collected.len() >= limit || !has_more || next_token.is_none() {
            break;
        }
        page_token = next_token;
    }

    // `ByCreateTimeDesc` yields newest first; reverse into chronological oldest-to-newest order.
    collected.reverse();
    Ok(collected)
}

fn extract_history_item_text(item: &ImHistoryItem, bot_open_id: Option<&str>) -> Option<String> {
    let raw_content = item
        .body
        .as_ref()
        .and_then(|b| b.content.as_deref())
        .unwrap_or_default();
    let msg_type = item.msg_type.trim().to_ascii_lowercase();

    match msg_type.as_str() {
        "text" | "post" => {
            let mentions: Vec<FeishuMention> = item
                .mentions
                .iter()
                .map(|m| FeishuMention {
                    key: m.key.clone(),
                    id: m
                        .id
                        .as_ref()
                        .and_then(extract_mention_open_id)
                        .map(|oid| FeishuUserIds { open_id: Some(oid) }),
                    name: m.name.clone(),
                })
                .collect();
            let parsed = parse_message_content(&msg_type, raw_content, &mentions, bot_open_id);
            let trimmed = parsed.text.trim();
            if !trimmed.is_empty() {
                Some(trimmed.to_owned())
            } else if !parsed.resources.is_empty() {
                Some(format!("[{} attachment(s)]", parsed.resources.len()))
            } else {
                None
            }
        }
        "interactive" => extract_interactive_card_text(raw_content),
        "image" => Some("[image]".to_owned()),
        "file" => {
            let file_name = serde_json::from_str::<Value>(raw_content)
                .ok()
                .and_then(|v| {
                    v.get("file_name")
                        .and_then(Value::as_str)
                        .and_then(|s| non_empty_trimmed(Some(s)))
                        .map(str::to_owned)
                });
            Some(match file_name {
                Some(name) => format!("[file: {name}]"),
                None => "[file]".to_owned(),
            })
        }
        _ => None,
    }
}

fn extract_interactive_card_text(raw_content: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw_content).ok()?;
    let mut parts = Vec::new();

    if let Some(title) = parsed
        .get("header")
        .and_then(|h| h.get("title"))
        .and_then(|t| t.get("content"))
        .and_then(Value::as_str)
        .or_else(|| parsed.get("title").and_then(Value::as_str))
        .and_then(|s| non_empty_trimmed(Some(s)))
    {
        parts.push(title.to_owned());
    }

    if let Some(elements) = parsed
        .get("body")
        .and_then(|b| b.get("elements"))
        .or_else(|| parsed.get("elements"))
    {
        collect_card_text(elements, &mut parts);
    }

    let joined = parts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_simplified_inline_row(items: &[Value]) -> bool {
    !items.is_empty()
        && items.iter().all(|item| {
            item.as_object()
                .and_then(|map| map.get("tag"))
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|tag| matches!(tag, "text" | "a" | "at"))
        })
}

fn format_card_link(map: &serde_json::Map<String, Value>) -> Option<String> {
    let link_text = map
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let href = map
        .get("href")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !link_text.is_empty() && !href.is_empty() && link_text != href {
        Some(format!("{link_text} ({href})"))
    } else if !link_text.is_empty() {
        Some(link_text.to_owned())
    } else if !href.is_empty() {
        Some(href.to_owned())
    } else {
        None
    }
}

fn collect_card_text(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Array(items) => {
            if is_simplified_inline_row(items) {
                let mut row = String::new();
                for item in items {
                    let Some(map) = item.as_object() else {
                        continue;
                    };
                    let tag = map
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim();
                    match tag {
                        "text" => {
                            if let Some(text) = map.get("text").and_then(Value::as_str) {
                                row.push_str(text);
                            }
                        }
                        "a" => {
                            if let Some(link) = format_card_link(map) {
                                row.push_str(&link);
                            }
                        }
                        "at" => {
                            if let Some(name) = map
                                .get("user_name")
                                .or_else(|| map.get("name"))
                                .and_then(Value::as_str)
                                .and_then(|s| non_empty_trimmed(Some(s)))
                            {
                                row.push('@');
                                row.push_str(name);
                            }
                        }
                        _ => {}
                    }
                }
                let trimmed = row.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            } else {
                for item in items {
                    collect_card_text(item, out);
                }
            }
        }
        Value::Object(map) => {
            let tag = map
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            match tag {
                "markdown" | "lark_md" | "plain_text" => {
                    if let Some(content) = map
                        .get("content")
                        .or_else(|| map.get("text"))
                        .and_then(Value::as_str)
                        .and_then(|s| non_empty_trimmed(Some(s)))
                    {
                        out.push(content.to_owned());
                    }
                }
                "text" => {
                    if let Some(text) = map
                        .get("text")
                        .and_then(Value::as_str)
                        .and_then(|s| non_empty_trimmed(Some(s)))
                    {
                        out.push(text.to_owned());
                    }
                }
                "a" => {
                    if let Some(link) = format_card_link(map) {
                        out.push(link);
                    }
                }
                "div" => {
                    if let Some(text_obj) = map.get("text") {
                        collect_card_text(text_obj, out);
                    }
                    if let Some(fields) = map.get("fields").and_then(Value::as_array) {
                        for field in fields {
                            if let Some(text_obj) = field.get("text") {
                                collect_card_text(text_obj, out);
                            } else {
                                collect_card_text(field, out);
                            }
                        }
                    }
                }
                _ => {
                    if let Some(children) = map.get("elements").or_else(|| map.get("columns")) {
                        collect_card_text(children, out);
                    }
                }
            }
        }
        _ => {}
    }
}

fn extract_mention_open_id(raw: &Value) -> Option<String> {
    match raw {
        Value::String(s) => non_empty_trimmed(Some(s)).map(str::to_owned),
        Value::Object(map) => map
            .get("open_id")
            .and_then(Value::as_str)
            .and_then(|s| non_empty_trimmed(Some(s)))
            .map(str::to_owned),
        _ => None,
    }
}

fn parse_history_timestamp(raw: Option<&Value>) -> Option<i64> {
    match raw? {
        Value::String(s) => parse_timestamp_ms(Some(s)),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct ImHistoryItem {
    message_id: String,
    #[serde(default)]
    root_id: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    msg_type: String,
    #[serde(default)]
    create_time: Option<Value>,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    sender: Option<ImHistorySender>,
    #[serde(default)]
    body: Option<ImHistoryBody>,
    #[serde(default)]
    mentions: Vec<ImHistoryMention>,
}

#[derive(Debug, Deserialize)]
struct ImHistorySender {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    sender_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImHistoryBody {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImHistoryMention {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    name: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use pi_plugin::AbortHandle;
    use pi_plugin::channel::ThreadKey;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    use super::*;
    use crate::FeishuOptions;

    #[derive(Clone, Default)]
    struct MockContextState {
        message_hits: Arc<AtomicUsize>,
        queries: Arc<Mutex<Vec<HashMap<String, String>>>>,
    }

    async fn spawn_mock_context_server(state: MockContextState) -> String {
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "tenant_access_token": "t-ctx-tok",
                            "expire": 7200
                        })),
                    )
                }),
            )
            .route(
                "/open-apis/im/v1/messages",
                get(
                    |State(state): State<MockContextState>,
                     Query(params): Query<HashMap<String, String>>| async move {
                        state.message_hits.fetch_add(1, Ordering::SeqCst);
                        state.queries.lock().await.push(params.clone());

                        let container_type = params
                            .get("container_id_type")
                            .map(String::as_str)
                            .unwrap_or_default();
                        let page_token = params.get("page_token").map(String::as_str);

                        if container_type == "thread" {
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "code": 0,
                                    "msg": "ok",
                                    "data": {
                                        "has_more": false,
                                        "items": [
                                            {
                                                "message_id": "om_t4",
                                                "thread_id": "omt_99",
                                                "msg_type": "interactive",
                                                "create_time": "1730000004000",
                                                "deleted": false,
                                                "sender": { "id": "cli_bot_1", "id_type": "app_id", "sender_type": "app" },
                                                "body": {
                                                    "content": json!({
                                                        "title": "Simplified Reply",
                                                        "elements": [[
                                                            { "tag": "text", "text": "Merged fix in " },
                                                            { "tag": "a", "text": "PR #42", "href": "https://example.com/pr/42" }
                                                        ]]
                                                    }).to_string()
                                                }
                                            },
                                            {
                                                "message_id": "om_t3",
                                                "thread_id": "omt_99",
                                                "msg_type": "interactive",
                                                "create_time": "1730000003000",
                                                "deleted": false,
                                                "sender": { "id": "cli_bot_1", "id_type": "app_id", "sender_type": "app" },
                                                "body": {
                                                    "content": json!({
                                                        "schema": "2.0",
                                                        "header": { "title": { "tag": "plain_text", "content": "Summary" } },
                                                        "body": {
                                                            "elements": [
                                                                { "tag": "markdown", "content": "Patched auth retry." },
                                                                {
                                                                    "tag": "div",
                                                                    "fields": [
                                                                        { "text": { "tag": "lark_md", "content": "**Status**: Green" } }
                                                                    ]
                                                                }
                                                            ]
                                                        }
                                                    }).to_string()
                                                }
                                            },
                                            {
                                                "message_id": "om_t2",
                                                "thread_id": "omt_99",
                                                "msg_type": "text",
                                                "create_time": "1730000002000",
                                                "deleted": false,
                                                "sender": { "id": "ou_bob", "id_type": "open_id", "sender_type": "user" },
                                                "body": { "content": "{\"text\":\"follow up in omt thread\"}" }
                                            },
                                            {
                                                "message_id": "om_t1",
                                                "thread_id": "omt_99",
                                                "msg_type": "text",
                                                "create_time": "1730000001000",
                                                "deleted": false,
                                                "sender": { "id": "ou_alice", "id_type": "open_id", "sender_type": "user" },
                                                "body": { "content": "{\"text\":\"root of omt thread\"}" }
                                            }
                                        ]
                                    }
                                })),
                            );
                        }

                        // container_id_type=chat with pagination (newest first = ByCreateTimeDesc).
                        let payload: Value = if page_token.is_none() {
                            json!({
                                "code": 0,
                                "msg": "ok",
                                "data": {
                                    "has_more": true,
                                    "page_token": "page-2",
                                    "items": [
                                        {
                                            "message_id": "om_other_chat_msg",
                                            "msg_type": "text",
                                            "create_time": "1730000005000",
                                            "deleted": false,
                                            "sender": { "id": "ou_charlie", "id_type": "open_id", "sender_type": "user" },
                                            "body": { "content": "{\"text\":\"unrelated topic\"}" }
                                        },
                                        {
                                            "message_id": "om_deleted",
                                            "root_id": "om_root_1",
                                            "msg_type": "text",
                                            "create_time": "1730000004500",
                                            "deleted": true,
                                            "sender": { "id": "ou_bob", "id_type": "open_id", "sender_type": "user" },
                                            "body": { "content": "{\"text\":\"deleted\"}" }
                                        },
                                        {
                                            "message_id": "om_reply_3",
                                            "root_id": "om_root_1",
                                            "msg_type": "post",
                                            "create_time": "1730000004000",
                                            "deleted": false,
                                            "sender": { "id": "ou_bob", "id_type": "open_id", "sender_type": "user" },
                                            "body": {
                                                "content": json!({
                                                    "title": "Build Error",
                                                    "content": [[
                                                        { "tag": "text", "text": "See " },
                                                        { "tag": "a", "text": "CI log", "href": "https://ci.example/1" }
                                                    ]]
                                                }).to_string()
                                            }
                                        },
                                        {
                                            "message_id": "om_reply_2",
                                            "root_id": "om_root_1",
                                            "msg_type": "text",
                                            "create_time": "1730000003000",
                                            "deleted": false,
                                            "sender": { "id": "ou_alice", "id_type": "open_id", "sender_type": "user" },
                                            "mentions": [
                                                { "key": "@_user_1", "id": "ou_carol", "id_type": "open_id", "name": "Carol" }
                                            ],
                                            "body": { "content": "{\"text\":\"@_user_1 please check\"}" }
                                        }
                                    ]
                                }
                            })
                        } else {
                            json!({
                                "code": 0,
                                "msg": "ok",
                                "data": {
                                    "has_more": false,
                                    "items": [
                                        {
                                            "message_id": "om_reply_1",
                                            "root_id": "om_root_1",
                                            "msg_type": "text",
                                            "create_time": "1730000002000",
                                            "deleted": false,
                                            "sender": { "id": "ou_bob", "id_type": "open_id", "sender_type": "user" },
                                            "body": { "content": "{\"text\":\"first reply\"}" }
                                        },
                                        {
                                            "message_id": "om_root_1",
                                            "msg_type": "text",
                                            "create_time": "1730000001000",
                                            "deleted": false,
                                            "sender": { "id": "ou_alice", "id_type": "open_id", "sender_type": "user" },
                                            "body": { "content": "{\"text\":\"root question\"}" }
                                        }
                                    ]
                                }
                            })
                        };
                        (StatusCode::OK, Json(payload))
                    },
                ),
            )
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn read_thread_context_fetches_and_parses_text_and_post_messages_respecting_limit() {
        let state = MockContextState::default();
        let base_url = spawn_mock_context_server(state.clone()).await;
        let options = FeishuOptions {
            domain: base_url,
            app_id: "cli_ctx_test".to_owned(),
            app_secret: Some("sec_ctx_test".to_owned()),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let (_abort, signal) = AbortHandle::new();

        // 1. limit == 0 returns empty without hitting HTTP.
        let empty = fetch_thread_context(
            &auth,
            &ThreadKey::thread("feishu", "oc_grp_1", "om_root_1"),
            0,
            signal.clone(),
        )
        .await
        .expect("limit 0");
        assert!(empty.is_empty());
        assert_eq!(state.message_hits.load(Ordering::SeqCst), 0);

        // 2. Threaded om_root_1 fetches across pages, skips deleted/unrelated, respects limit=3,
        //    and returns oldest-to-newest chronological order.
        let msgs = fetch_thread_context(
            &auth,
            &ThreadKey::thread("feishu", "oc_grp_1", "om_root_1"),
            3,
            signal.clone(),
        )
        .await
        .expect("fetch thread context with limit=3");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].external_message_id, "om_reply_1");
        assert_eq!(msgs[0].sender.external_user_id, "ou_bob");
        assert_eq!(msgs[0].text, "first reply");
        assert_eq!(msgs[0].timestamp_ms, Some(1_730_000_002_000));

        assert_eq!(msgs[1].external_message_id, "om_reply_2");
        assert_eq!(msgs[1].sender.external_user_id, "ou_alice");
        assert_eq!(msgs[1].text, "@Carol please check");
        assert_eq!(msgs[1].timestamp_ms, Some(1_730_000_003_000));

        assert_eq!(msgs[2].external_message_id, "om_reply_3");
        assert_eq!(msgs[2].sender.external_user_id, "ou_bob");
        assert!(msgs[2].text.contains("Build Error"));
        assert!(msgs[2].text.contains("CI log (https://ci.example/1)"));
        assert_eq!(msgs[2].timestamp_ms, Some(1_730_000_004_000));

        // 3. Explicit Feishu `omt_*` thread id queries `container_id_type=thread`.
        let omt_msgs = fetch_thread_context(
            &auth,
            &ThreadKey::thread("feishu", "oc_grp_1", "omt_99"),
            10,
            signal,
        )
        .await
        .expect("fetch omt thread context");
        assert_eq!(omt_msgs.len(), 4);
        assert_eq!(omt_msgs[0].external_message_id, "om_t1");
        assert_eq!(omt_msgs[1].external_message_id, "om_t2");
        assert_eq!(omt_msgs[2].external_message_id, "om_t3");
        assert!(omt_msgs[2].text.contains("Summary"));
        assert!(omt_msgs[2].text.contains("Patched auth retry."));
        assert!(omt_msgs[2].text.contains("**Status**: Green"));
        assert_eq!(omt_msgs[3].external_message_id, "om_t4");
        assert!(omt_msgs[3].text.contains("Simplified Reply"));
        assert!(
            omt_msgs[3]
                .text
                .contains("Merged fix in PR #42 (https://example.com/pr/42)")
        );

        let queries = state.queries.lock().await;
        assert_eq!(
            queries[0].get("container_id_type").map(String::as_str),
            Some("chat")
        );
        assert_eq!(
            queries[0].get("container_id").map(String::as_str),
            Some("oc_grp_1")
        );
        assert_eq!(
            queries[0].get("sort_type").map(String::as_str),
            Some("ByCreateTimeDesc")
        );
        let last_q = queries.last().unwrap();
        assert_eq!(
            last_q.get("container_id_type").map(String::as_str),
            Some("thread")
        );
        assert_eq!(
            last_q.get("container_id").map(String::as_str),
            Some("omt_99")
        );
    }
}
