# MCP client conformance

Runs the official [`@modelcontextprotocol/conformance`](https://github.com/modelcontextprotocol/conformance) client suite (`@modelcontextprotocol/conformance@0.2.0-alpha.11`) against `pi-rs`'s real HTTP MCP + OAuth product path (`plugins/features/pi-plugin-mcp/examples/mcp_conformance_client.rs`, backed by `McpLibrary::prepare_supervised_generation`, `McpSupervisor`, `/mcp login`, `McpOAuthCredentialStore::memory()`, and the loopback OAuth callback listener), comparing every check against `baseline.json`.

## Running

```sh
node conformance/mcp-conformance/run.mjs
# or from packages/pi:
npm run test:mcp-conformance
```

CI runs it in the `mcp-conformance` job of `.github/workflows/ci.yml`.

A single scenario or protocol version:

```sh
node conformance/mcp-conformance/run.mjs --mode 2025-11-25 --scenario sse-retry
node conformance/mcp-conformance/run.mjs --scenario auth/scope-step-up --verbose --keep-results
```

The runner builds `mcp_conformance_client` once via Cargo and invokes `@modelcontextprotocol/conformance` with `npx --ignore-scripts`. Each scenario takes a couple of seconds, and the full 3-version suite (`2025-03-26`, `2025-06-18`, `2025-11-25`) runs in roughly one minute; keep it as a dedicated conformance gate rather than inside `cargo test`.

## Baseline

`baseline.json` lists every check of every scenario across `2025-03-26`, `2025-06-18`, and `2025-11-25`, plus `pi-client` (whether `mcp_conformance_client` itself exited cleanly). A run exits non-zero when a check that passed in the baseline fails, when an unbaselined check fails, or when a baselined check or scenario is missing.

Known failures remain visible in the output and match `legacy/pi`:

- `elicitation-sep1034-client-defaults`: `pi-rs` (like `legacy/pi`) does not advertise or implement MCP elicitation.
- `auth/basic-cimd` (`cimd-client-id-used`): `pi-rs` identifies with Pi's `https://pi.dev/oauth/...` Client ID Metadata Document rather than the conformance fixture's synthetic `https://conformance-test.local/client-metadata.json`.
- `auth/scope-retry-limit` (`pi-client`): all server-side retry-limit checks pass, and the simulated user intentionally stops after `MAX_SIGN_INS = 3`, causing the client process to report the expected sign-in exhaustion error.

After fixing a check or deliberately bumping `CONFORMANCE_PACKAGE` in `run.mjs`:

```sh
node conformance/mcp-conformance/run.mjs --update-baseline
```

Review `git diff conformance/mcp-conformance/baseline.json` carefully before committing so regressions are never hidden by regenerating the baseline.
