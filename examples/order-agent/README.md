# Order agent

A pure programmable, diskless non-Coding domain built with the single-crate `pi` SDK. It composes:

- A `Client::agent(...)` builder with an explicit order-assistance `.preamble(...)` and inline `.skill(...)`.
- A type-safe `#[pi::tool]` function (`lookup_order`) whose JSON Schema is derived automatically via `schemars`.
- A factory-backed deterministic provider (`CustomClient`; swap for `pi::providers::anthropic::Client::new(api_key)` in production).
- Stateless one-shot execution via `agent.prompt(...)`—requiring no temporary directories, `.jsonl` paths, or `.pi` discovery.

```sh
cargo run -p pi-order-agent-example
```

Expected output:

```text
Order ORD-42 has shipped. Tracking number: DEMO-0042.
```

For multi-turn or database-backed sessions, call `agent.session().journal(|| Ok(my_backend)).open().await?`
to attach any `SessionJournalBackend` implementation (or `.jsonl_path(path)` for local Pi v4 JSONL persistence).

SDK integration tests cover Rig-style client routing, typed tools, inline skills, custom journal backends,
saved-session resume, and reloads:

```sh
cargo test -p pi
```
