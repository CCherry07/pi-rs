# pi

Single-crate, pure programmable Rust SDK for building AI agents on the Pi runtime.

By default, `pi` performs no credential, settings, project instruction, skill, or package discovery on disk, writes no `.jsonl` files unless configured, and reads no ambient OS environment variables unless explicitly requested (`Client::from_env()` / `with_process_env()`).

## Fluent Client & Agent API

```rust
use pi::{
    prelude::*,
    providers::{anthropic, Catalog},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct LookupOrderArgs {
    order_id: String,
}

#[derive(Serialize)]
struct OrderSummary {
    order_id: String,
    status: &'static str,
}

/// Look up an order by identifier.
#[pi::tool]
async fn lookup_order(args: LookupOrderArgs) -> Result<Json<OrderSummary>, String> {
    Ok(Json(OrderSummary {
        order_id: args.order_id,
        status: "shipped",
    }))
}

# async fn demo() -> Result<(), Box<dyn std::error::Error>> {
let client = anthropic::Client::new("sk-ant-...")?;
let agent = client
    .agent(anthropic::CLAUDE_SONNET_4_5)
    .preamble("You answer order questions using lookup_order.")
    .skill(Skill::inline("refund-policy", "Refund policy", "Approve within 30 days."))
    .tool(lookup_order)
    .build();

// Stateless single-turn invocation (ephemeral in-memory session):
let reply = agent.prompt("Has ORD-42 shipped?").await?;
println!("{}", reply.text());
# Ok(())
# }
```

## Explicit Domain-Neutral Embedding (`AgentHarness`)

For applications that assemble custom `Plugin` and `ProviderPlugin` generation factories directly (or compile `pi` with `default-features = false` for zero bundled plugin dependencies), `AgentHarness` and `AgentHarnessBuilder` expose the shared `MultiSessionManager` and `SystemPrompt` lifecycle:

```rust
use pi::{
    AgentHarness, CreateSessionOptions, InMemorySessionRepository, ModelSelection,
    SessionRepository,
};

let repo = InMemorySessionRepository::new(); // or your SQLite / Postgres / S3 SessionRepository
let harness = AgentHarness::builder(
    ModelSelection::new("custom-provider", "custom-model"),
    "Explicit domain prompt",
)
.session_repository(repo.clone())
.plugin_factory(|| MyDomainPlugin::new())
.provider_factory(|| MyProviderPlugin::new())
.build();
```

`pi` re-exports `SessionStore`, `SessionJournalBackend`, `SessionBackendSpec`, `SessionRepository`, `InMemorySessionRepository`, and `RepositorySessionFactory` from `pi-session-store` / `pi-session`, keeping the generic SDK completely free of local `.jsonl` file I/O. For the complete local CLI/TUI Coding product (disk discovery of `.pi/*`, `auth.json`, `models.json`, `settings.json`, local `.jsonl` sessions via `pi-session-jsonl`, QuickJS and native plugins), use `pi-coding`.
