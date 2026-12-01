import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";

export const ENV_CREDENTIAL_NAME = "PI_C05_FAKE_API_KEY";
export const ENV_CREDENTIAL_VALUE = "fake-env-credential-c05-marker";
export const STORED_CREDENTIAL_VALUE = "fake-stored-credential-c05-marker";
export const CUSTOM_ROUTE_HEADER = "x-c05-route";
export const CUSTOM_ROUTE_VALUE = "custom-models-json-route";

export async function writeModelsCatalog(agentDir, providers) {
  await mkdir(agentDir, { recursive: true });
  await writeFile(join(agentDir, "models.json"), JSON.stringify({ providers }, null, 2));
}

export async function writeAuthStorage(agentDir, credentials) {
  await mkdir(agentDir, { recursive: true });
  await writeFile(join(agentDir, "auth.json"), JSON.stringify(credentials, null, 2));
}

export async function writePrioritySettings(agentDir, { defaultProvider, defaultModel } = {}) {
  await mkdir(agentDir, { recursive: true });
  const settings = {
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  };
  if (defaultProvider !== undefined) settings.defaultProvider = defaultProvider;
  if (defaultModel !== undefined) settings.defaultModel = defaultModel;
  await writeFile(join(agentDir, "settings.json"), JSON.stringify(settings, null, 2));
}

export async function writeModelSelectionSession({ endpoint, cwd, path, provider, modelId }) {
  const legacy = endpoint === "legacy-node";
  const userMessage = { role: "user", content: "seed session", timestamp: 1_000 };
  const assistantMessage = {
    role: "assistant",
    content: [{ type: "text", text: "seed reply" }],
    api: "openai-completions",
    provider,
    model: modelId,
    usage: {
      input: 1,
      output: 1,
      cacheRead: 0,
      cacheWrite: 0,
      totalTokens: 2,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    },
    stopReason: "stop",
    timestamp: 2_000,
  };
  const records = legacy
    ? [
        {
          type: "session",
          version: 3,
          id: "c05-01-session-model",
          timestamp: "2025-01-01T00:00:00.000Z",
          cwd,
        },
        {
          type: "message",
          id: "seed-user",
          parentId: null,
          timestamp: "2025-01-01T00:00:01.000Z",
          message: userMessage,
        },
        {
          type: "message",
          id: "seed-assistant",
          parentId: "seed-user",
          timestamp: "2025-01-01T00:00:02.000Z",
          message: assistantMessage,
        },
        {
          type: "model_change",
          id: "seed-model",
          parentId: "seed-assistant",
          timestamp: "2025-01-01T00:00:03.000Z",
          provider,
          modelId,
        },
      ]
    : [
        {
          kind: "header",
          version: 4,
          id: "c05-01-session-model",
          createdAt: 1_735_689_600_000,
          cwd,
        },
        {
          kind: "entry",
          lane: "main",
          type: "message",
          id: "seed-user",
          seq: 1,
          parentId: null,
          timestamp: "2025-01-01T00:00:01.000Z",
          message: userMessage,
        },
        {
          kind: "entry",
          lane: "main",
          type: "message",
          id: "seed-assistant",
          seq: 2,
          parentId: "seed-user",
          timestamp: "2025-01-01T00:00:02.000Z",
          message: assistantMessage,
        },
        {
          kind: "entry",
          lane: "main",
          type: "model_change",
          id: "seed-model",
          seq: 3,
          parentId: "seed-assistant",
          timestamp: "2025-01-01T00:00:03.000Z",
          provider,
          modelId,
        },
      ];
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, `${records.map(JSON.stringify).join("\n")}\n`);
  return path;
}
