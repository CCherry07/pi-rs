//! End-to-end verification of the Rig-style single-crate `pi` programmable SDK:
//! - `#[pi::tool]` macro & `ToolFn` stateful closures
//! - `Skill::inline(...)` injected into system prompts without `read`/`bash` filesystem tools
//! - `providers::openai_compatible::Client` & `providers::Catalog`
//! - Stateless `agent.prompt(...)` & custom-backed `agent.session().journal(...)`

use std::sync::{Arc, Mutex};

use axum::{Json as AxumJson, Router, extract::State, http::HeaderMap, routing::post};
use pi::prelude::*;
use pi::providers::{Catalog, openai_compatible};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, JsonSchema)]
struct CheckOrderArgs {
    /// Order identifier such as ORD-42.
    order_id: String,
}

#[derive(Serialize)]
struct OrderLookupOutput {
    order_id: String,
    age_days: u32,
    status: &'static str,
    session_id: String,
}

/// Looks up order age and fulfillment status by identifier.
#[pi::tool]
async fn check_order(
    context: ToolContext,
    args: CheckOrderArgs,
) -> Result<Json<OrderLookupOutput>, String> {
    let session_id = context.session.id().map_err(|error| error.to_string())?;
    if args.order_id != "ORD-42" {
        return Err(format!("unknown order {}", args.order_id));
    }
    Ok(Json(OrderLookupOutput {
        order_id: args.order_id,
        age_days: 12,
        status: "delivered",
        session_id,
    }))
}

type CapturedRequests = Arc<Mutex<Vec<(Option<String>, Value)>>>;

#[tokio::test]
async fn rig_style_client_executes_typed_tool_and_inline_skill_without_disk_or_env() {
    let captured_requests: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(captured): State<CapturedRequests>,
                 headers: HeaderMap,
                 AxumJson(body): AxumJson<Value>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let turn_index = {
                        let mut guard = captured.lock().unwrap();
                        let index = guard.len();
                        guard.push((auth, body));
                        index
                    };
                    let sse = if turn_index == 0 {
                        concat!(
                            "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"check_order\",\"arguments\":\"{\\\"order_id\\\":\\\"ORD-42\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":8,\"total_tokens\":28}}\n\n",
                            "data: [DONE]\n\n",
                        )
                    } else {
                        concat!(
                            "data: {\"id\":\"cmpl-2\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Order ORD-42 is 12 days old and eligible for a refund.\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"cmpl-2\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":35,\"completion_tokens\":12,\"total_tokens\":47}}\n\n",
                            "data: [DONE]\n\n",
                        )
                    };
                    ([("content-type", "text/event-stream")], sse)
                },
            ),
        )
        .with_state(Arc::clone(&captured_requests));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = openai_compatible::Client::new(&base_url, "tenant-secret-key").unwrap();
    let agent = client
        .agent("support-model")
        .preamble("You handle customer refund requests.")
        .skill(Skill::inline(
            "refund-policy",
            "Standard refund eligibility policy",
            "Approve refunds when age_days <= 30.",
        ))
        .tool(check_order)
        .build();

    let response = agent.prompt("Can order ORD-42 be refunded?").await.unwrap();
    assert_eq!(
        response.text(),
        "Order ORD-42 is 12 days old and eligible for a refund."
    );
    assert_eq!(response.usage().total_tokens, 75);
    assert!(agent.harness().sessions().sessions().is_empty());

    {
        let requests = captured_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0.as_deref(), Some("Bearer tenant-secret-key"));
        let system_text = requests[0].1["messages"][0]["content"].as_str().unwrap();
        assert!(system_text.contains("You handle customer refund requests."));
        assert!(system_text.contains("refund-policy"));
        assert!(system_text.contains("Approve refunds when age_days <= 30."));
    }

    agent.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn catalog_router_and_custom_session_journal_operate_purely_in_memory() {
    #[derive(Default)]
    struct MemoryJournal {
        materialized: bool,
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl SessionJournalBackend for MemoryJournal {
        fn append_mutations(
            &mut self,
            mutations: &[pi::session::SessionMutation],
        ) -> Result<(), HistoryError> {
            let encoded = pi::session::encode_mutations_jsonl(mutations)?;
            let text = std::str::from_utf8(&encoded).unwrap();
            self.lines
                .lock()
                .unwrap()
                .extend(text.lines().map(str::to_owned));
            Ok(())
        }

        fn materialize(&mut self, header: &SessionHeader) -> Result<bool, HistoryError> {
            if self.materialized {
                return Ok(false);
            }
            self.materialized = true;
            self.lines
                .lock()
                .unwrap()
                .insert(0, serde_json::to_string(header).unwrap());
            Ok(true)
        }

        fn is_materialized(&self) -> bool {
            self.materialized
        }
    }

    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            let sse = concat!(
                "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Routed via catalog.\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\n",
                "data: [DONE]\n\n",
            );
            ([("content-type", "text/event-stream")], sse)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let catalog = Catalog::builder()
        .api_key("tenant-gw", "gw-key")
        .provider_model_config(
            "tenant-gw",
            json!({
                "baseUrl": base_url,
                "api": "openai-completions",
                "models": [{
                    "id": "biz-fast",
                    "name": "Biz Fast",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 32000,
                    "maxTokens": 4096
                }]
            }),
        )
        .build()
        .await
        .unwrap();

    let agent = catalog
        .agent("tenant-gw/biz-fast")
        .unwrap()
        .preamble("Concise router test.")
        .build();

    let journal_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let lines_clone = Arc::clone(&journal_lines);
    let session = agent
        .session()
        .session_id("ticket-1001")
        .journal(move || {
            Ok(MemoryJournal {
                materialized: false,
                lines: Arc::clone(&lines_clone),
            })
        })
        .open()
        .await
        .unwrap();

    assert_eq!(session.id(), "ticket-1001");
    let reply = session.prompt("Hello").await.unwrap();
    assert_eq!(reply.output(), "Routed via catalog.");
    assert!(journal_lines.lock().unwrap().len() >= 3);

    agent.shutdown().await.unwrap();
    server.abort();
}
