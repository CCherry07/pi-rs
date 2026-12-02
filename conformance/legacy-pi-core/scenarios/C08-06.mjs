import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { StringDecoder } from "node:string_decoder";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "oauth-storage",
  "oauth-login",
  "oauth-logout",
  "oauth-refresh",
  "oauth-crash-interoperability",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-06:${variant}:${operation}`;
}

function responseStep(command) {
  return {
    send: command,
    waitFor: {
      type: "response",
      id: command.id,
      command: command.type,
      success: true,
    },
  };
}

function eventStep(waitFor) {
  return { waitFor };
}

async function scriptedProvider(fixtures) {
  const supplied = fixtures?.["provider-script"];
  if (typeof supplied?.ScriptedTurnServer?.start === "function") return supplied;
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

async function catalogFixture(fixtures) {
  const supplied = fixtures?.["model-catalog"];
  if (typeof supplied?.writeModelsCatalog === "function") return supplied;
  return import(new URL("../fixtures/model-catalog.mjs", import.meta.url));
}

async function mcpFixture(fixtures) {
  const supplied = fixtures?.["mcp-servers"];
  if (
    typeof supplied?.McpHttpServer?.start === "function" &&
    typeof supplied?.McpOAuthServer?.start === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/mcp-servers.mjs", import.meta.url));
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0)
    .map((line) => {
      try {
        return JSON.parse(line);
      } catch {
        return null;
      }
    })
    .filter((record) => record !== null);
}

function findVariant(records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-06:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) return variant;
    }
  }
  return null;
}

function extractToolResultsText(body) {
  if (!body || !Array.isArray(body.messages)) return "";
  return body.messages
    .filter((msg) => msg?.role === "tool")
    .map((msg) => {
      if (typeof msg.content === "string") return msg.content;
      if (Array.isArray(msg.content)) {
        return msg.content.map((p) => (typeof p?.text === "string" ? p.text : "")).join("");
      }
      return "";
    })
    .join("\n");
}

function attachOAuthRedirectResponder(child) {
  const decoder = new StringDecoder("utf8");
  let buffered = "";
  let pendingRedirectPromise = null;
  const responded = new Set();

  const onData = (chunk) => {
    buffered += decoder.write(chunk);
    while (true) {
      const nl = buffered.indexOf("\n");
      if (nl < 0) break;
      const line = buffered.slice(0, nl).trim();
      buffered = buffered.slice(nl + 1);
      if (!line) continue;
      let record;
      try {
        record = JSON.parse(line);
      } catch {
        continue;
      }
      if (record?.type !== "extension_ui_request") continue;
      if (record.method === "notify" && typeof record.message === "string") {
        const match = record.message.match(/https?:\/\/127\.0\.0\.1:\d+\/authorize\S+/u);
        if (match) {
          pendingRedirectPromise = fetch(match[0], { redirect: "manual" })
            .then((res) => res.headers.get("location") ?? "")
            .catch(() => "");
        }
      } else if (
        record.method === "input" &&
        typeof record.id === "string" &&
        !responded.has(record.id)
      ) {
        responded.add(record.id);
        const inputId = record.id;
        const promise = pendingRedirectPromise ?? Promise.resolve("");
        promise.then((redirectLocation) => {
          if (child.stdin && !child.stdin.destroyed) {
            child.stdin.write(
              `${JSON.stringify({
                type: "extension_ui_response",
                id: inputId,
                value: redirectLocation,
              })}\n`,
            );
          }
        });
      }
    }
  };
  child.stdout.on("data", onData);
  child.once("close", () => child.stdout.off("data", onData));
}

async function expireStoredAccessTokens(storePath) {
  const raw = await readFile(storePath, "utf8");
  const doc = JSON.parse(raw);
  function visit(node) {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) {
      for (const item of node) visit(item);
      return;
    }
    if (typeof node.token_received_at === "number") {
      node.token_received_at = 1;
    }
    if (typeof node.expires_at === "number") {
      node.expires_at = 1;
    }
    if (typeof node.expiresAt === "number") {
      node.expiresAt = 1;
    }
    if (typeof node.expires_in === "number" && typeof node.access_token === "string") {
      node.expires_in = 1;
    }
    for (const value of Object.values(node)) visit(value);
  }
  visit(doc);
  await writeFile(storePath, `${JSON.stringify(doc, null, 2)}\n`, "utf8");
}

export async function prepareMcpOAuth({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-06 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const mcp = await mcpFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const oauth = await mcp.McpOAuthServer.start();
  registry.registerCloseable(oauth);
  const httpServer = await mcp.McpHttpServer.start({
    responseMode: "json",
    requireBearerToken: (authHeader) => oauth.isValidBearer(authHeader),
    oauthResourceMetadataUrl: oauth.resourceMetadataUrl,
    oauthIssuer: oauth.issuer,
  });
  registry.registerCloseable(httpServer);
  oauth.setResourceUrl(httpServer.url);

  await catalog.writeModelsCatalog(sandbox.agentDir, {
    fixture: {
      baseUrl: provider.baseUrl,
      api: "openai-completions",
      apiKey: "fixture-key",
      models: [
        {
          id: "fixture-model",
          name: "Fixture Model",
          reasoning: false,
          contextWindow: 32_000,
          maxTokens: 1_024,
        },
      ],
    },
  });
  await catalog.writePrioritySettings(sandbox.agentDir, {
    defaultProvider: "fixture",
    defaultModel: "fixture-model",
  });
  await writeFile(
    join(sandbox.agentDir, "mcp.json"),
    `${JSON.stringify(
      {
        version: 1,
        mcpServers: {
          demo: {
            url: httpServer.url,
            exposure: "direct",
            oauth: {},
          },
        },
      },
      null,
      2,
    )}\n`,
    "utf8",
  );

  const environment = {};
  const args = ["--no-session", "--no-approve"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  const storePath = join(sandbox.agentDir, "mcp-auth.json");
  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    oauth,
    httpServer,
    storePath,
  });

  const attachStep = {
    control: async (child) => {
      attachOAuthRedirectResponder(child);
    },
  };

  if (cell.variantId === "oauth-login") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        attachStep,
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "login"),
          message: "/mcp login demo",
        }),
      ],
    };
  }

  if (cell.variantId === "oauth-logout") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        attachStep,
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "login"),
          message: "/mcp login demo",
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "logout"),
          message: "/mcp logout demo",
        }),
      ],
    };
  }

  if (cell.variantId === "oauth-storage") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        attachStep,
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "login"),
          message: "/mcp login demo",
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "call-auth"),
          message: "Invoke authenticated MCP echo tool.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-oauth-storage",
                  name: "mcp__demo__c08_echo",
                  arguments: { text: "C08_06_OAUTH_STORAGE_OK" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["oauth-storage-done"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  // oauth-refresh and oauth-crash-interoperability use 2 segments:
  // Segment 1 logs in and writes mcp-auth.json, then mutates store/lockfile before segment 2.
  return {
    productExecutions: [
      {
        arguments: args,
        environment,
        rpcSteps: [
          attachStep,
          responseStep({
            type: "prompt",
            id: commandId(cell.variantId, "login"),
            message: "/mcp login demo",
          }),
          {
            control: async () => {
              if (cell.variantId === "oauth-refresh") {
                await expireStoredAccessTokens(storePath);
              } else {
                // Simulate a stale lockfile left behind by a crashed writer.
                await writeFile(join(sandbox.agentDir, ".mcp-auth.json.lock"), "", "utf8");
              }
            },
          },
        ],
      },
      {
        arguments: args,
        environment,
        rpcSteps: [
          responseStep({
            type: "prompt",
            id: commandId(cell.variantId, "call-seg2"),
            message: `Invoke authenticated tool for ${cell.variantId}.`,
          }),
          {
            control: async () => {
              await provider.awaitRequest(0);
              await provider.release(0, {
                frames: providerFixture.toolCallFrames([
                  {
                    id: `call-${cell.variantId}`,
                    name: "mcp__demo__c08_echo",
                    arguments: { text: `C08_06_${cell.variantId}_OK` },
                  },
                ]),
              });
              await provider.awaitRequest(1);
              await provider.release(1, {
                frames: providerFixture.completionFrames([`${cell.variantId}-done`]),
              });
            },
          },
          eventStep({ type: "agent_settled", aborted: false }),
        ],
      },
    ],
  };
}

export async function projectMcpOAuth(result) {
  const executions = Array.isArray(result.executions) ? result.executions : [];
  const allRecords = executions.length > 0
    ? executions.flatMap((exec) => outputRecords(exec.stdout))
    : outputRecords(result.stdout);
  const variant = findVariant(allRecords);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) runEvidence.delete(key);

  const history = evidence ? evidence.provider.history() : [];
  const lastToolText = history.length > 0 ? extractToolResultsText(history.at(-1).body) : "";
  const combinedOut = executions.length > 0
    ? executions.map((e) => `${e.stdout ?? ""}\n${e.stderr ?? ""}`).join("\n")
    : `${result.stdout ?? ""}\n${result.stderr ?? ""}`;

  let storeRaw = "";
  if (evidence?.storePath) {
    try {
      storeRaw = await readFile(evidence.storePath, "utf8");
    } catch {
      storeRaw = "";
    }
  }

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    tokenExchanged: evidence ? evidence.oauth.tokenExchanges().length >= 1 : false,
    tokenRefreshed: evidence ? evidence.oauth.refreshes().length >= 1 : false,
    storeWritten: storeRaw.includes("c08-access-token-"),
    credentialsClearedAfterLogout: !storeRaw.includes("c08-access-token-"),
    authenticatedToolSucceeded:
      lastToolText.includes("C08_06_OAUTH_STORAGE_OK") ||
      lastToolText.includes("C08_06_oauth-refresh_OK") ||
      lastToolText.includes("C08_06_oauth-crash-interoperability_OK"),
    tokenLeakedInOutput:
      combinedOut.includes("c08-access-token-") || combinedOut.includes("c08-refresh-token-"),
  };
}

export const C08_06 = {
  id: "C08-06",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-06 variant ${cell.variantId}`);
    }
    return {
      id: `C08-06-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareMcpOAuth",
      projectorExport: "projectMcpOAuth",
      arguments: [],
    };
  },
};
