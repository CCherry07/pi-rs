//! Pure programmable order-support agent built on the single-crate `pi` SDK:
//! zero `.pi` directory scanning, zero `tempdir()`, zero `.jsonl` paths, and zero ambient env reads.

use pi::prelude::*;
use pi::providers::CustomClient;
use pi_core::ToolCall;
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn, raw_json_value};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct LookupOrderArgs {
    order_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OrderRecord {
    found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracking_number: Option<&'static str>,
    session_id: String,
}

/// Finds the fulfillment status of an order by its identifier.
#[pi::tool]
async fn lookup_order(
    context: ToolContext,
    args: LookupOrderArgs,
) -> Result<Json<OrderRecord>, String> {
    let session_id = context.session.id().map_err(|error| error.to_string())?;
    if args.order_id != "ORD-42" {
        return Ok(Json(OrderRecord {
            found: false,
            order_id: None,
            status: None,
            tracking_number: None,
            session_id,
        }));
    }
    Ok(Json(OrderRecord {
        found: true,
        order_id: Some(args.order_id),
        status: Some("shipped"),
        tracking_number: Some("DEMO-0042"),
        session_id,
    }))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // In production, replace `CustomClient` with e.g. `pi::providers::anthropic::Client::new(api_key)`.
    let client = CustomClient::new("scripted", || {
        ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "lookup-42",
                "lookup_order",
                raw_json_value(&json!({"orderId": "ORD-42"})),
            )]),
            ScriptedTurn::Text("Order ORD-42 has shipped. Tracking number: DEMO-0042.".into()),
        ])
    });

    let agent = client
        .agent("test")
        .preamble("You help customers track orders. Look up order facts before answering.")
        .skill(Skill::inline(
            "shipping-policy",
            "Order status reporting rules",
            "Always include the exact tracking number when an order has shipped.",
        ))
        .tool(lookup_order)
        .build();

    let response = agent.prompt("Where is order ORD-42?").await?;
    println!("{response}");

    agent.shutdown().await?;
    Ok(())
}
