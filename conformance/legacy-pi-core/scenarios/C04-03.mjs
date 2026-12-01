import { writeFile } from "node:fs/promises";
import { basename, join } from "node:path";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(operation) {
  return `c04-03:native-v4-reopen:${operation}`;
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
  if (
    typeof supplied?.ScriptedTurnServer?.start === "function" &&
    typeof supplied?.completionFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

async function sessionHistoryFixture(fixtures) {
  const supplied = fixtures?.["session-history"];
  if (
    typeof supplied?.materializePersistenceHistory === "function" &&
    typeof supplied?.projectSessionDocument === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/session-history.mjs", import.meta.url));
}

async function configureReopenModels(sandbox, endpoint, baseUrl) {
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl,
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
          {
            id: "fixture-model-alt",
            name: "Fixture Model Alt",
            reasoning: true,
            contextWindow: 32_000,
            maxTokens: 1_024,
          },
        ],
      },
    },
  }));
  await writeFile(join(sandbox.agentDir, "settings.json"), JSON.stringify({
    defaultProvider: "fixture",
    defaultModel: "fixture-model",
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  }));
  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--no-approve",
  ];
  if (endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  return arguments_;
}

export async function prepareNativeReopen({ sandbox, registry, cell, fixtures }) {
  if (cell.variantId !== "native-v4-reopen") {
    throw new Error(`Unsupported C04-03 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const historyFixture = await sessionHistoryFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const arguments_ = await configureReopenModels(sandbox, cell.endpoint, provider.baseUrl);

  const source = join(sandbox.cwd, "native-reopen.jsonl");
  const materialized = await historyFixture.materializePersistenceHistory({
    endpoint: cell.endpoint,
    scenarioId: "C04-03",
    variant: cell.variantId,
    cwd: sandbox.cwd,
    path: source,
  });

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    source,
    initialMaxSequence: materialized.initialMaxSequence,
    provider,
    historyFixture,
  });

  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "switch_session",
        id: commandId("switch"),
        sessionPath: source,
      }),
      responseStep({
        type: "get_state",
        id: commandId("state-before"),
      }),
      responseStep({
        type: "get_entries",
        id: commandId("entries-before"),
      }),
      responseStep({
        type: "prompt",
        id: commandId("prompt"),
        message: "append after reopen",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(["reopened continuation"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
      responseStep({
        type: "get_state",
        id: commandId("state-after"),
      }),
      responseStep({
        type: "get_entries",
        id: commandId("entries-after"),
      }),
    ],
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function responseById(records, operation) {
  return records.find((record) => record.type === "response" && record.id === commandId(operation));
}

export async function projectNativeReopen(result) {
  const records = outputRecords(result.stdout);
  const stored = runEvidence.get(evidenceKey(result.endpoint, "native-v4-reopen"));
  const history = stored?.provider?.history() ?? [];
  const documentAfter = stored
    ? await stored.historyFixture.projectSessionDocument(stored.source)
    : null;

  const switchResp = responseById(records, "switch");
  const stateBefore = responseById(records, "state-before")?.data;
  const entriesBefore = responseById(records, "entries-before")?.data?.entries ?? [];
  const stateAfter = responseById(records, "state-after")?.data;
  const entriesAfter = responseById(records, "entries-after")?.data?.entries ?? [];

  const retainedPath = typeof stored?.source === "string" &&
    stateBefore?.sessionFile === stored.source &&
    stateAfter?.sessionFile === stored.source;
  const restoredModelId = stateBefore?.model?.id ?? null;
  const restoredThinkingLevel = stateBefore?.thinkingLevel ?? null;
  const providerUsedRestoredModel = history.length === 1 &&
    history[0]?.body?.model === "fixture-model-alt";
  const unknownExtensionSurvivedEntries = entriesBefore.some(
    (entry) =>
      entry?.id === "seed-assistant" &&
      entry?.message?.futureExtension?.schema === "vnext" &&
      entry?.message?.futureExtension?.keep === true,
  ) && entriesAfter.some(
    (entry) =>
      entry?.id === "seed-assistant" &&
      entry?.message?.futureExtension?.schema === "vnext" &&
      entry?.message?.futureExtension?.keep === true,
  );
  const unknownExtensionSurvivedDisk = (documentAfter?.unknownExtensions ?? []).some(
    (item) =>
      item.entryId === "seed-assistant" &&
      item.fields?.futureExtension?.schema === "vnext" &&
      item.fields?.futureExtension?.keep === true,
  );
  const customEntrySurvivedDisk = (documentAfter?.customEntries ?? []).some(
    (item) =>
      item.id === "seed-custom" &&
      item.customType === "conformance.extension" &&
      item.data?.marker === "preserved" &&
      item.data?.count === 2,
  );

  const isRust = result.endpoint !== "legacy-node";
  const v4 = documentAfter?.nativeV4 ?? null;
  const continuedFromNextSequence = v4 === null
    ? null
    : v4.strictlyIncreasingSequence &&
      typeof stored?.initialMaxSequence === "number" &&
      v4.maxSequence > stored.initialMaxSequence &&
      v4.sequences.slice(0, stored.initialMaxSequence).every((seq, idx) => seq === idx + 1) &&
      v4.sequences[stored.initialMaxSequence] === stored.initialMaxSequence + 1;
  const textOf = (content) => {
    if (typeof content === "string") return content;
    if (!Array.isArray(content)) return "";
    return content
      .filter((block) => block?.type === "text" && typeof block.text === "string")
      .map((block) => block.text)
      .join("");
  };
  const appendedContinuation = entriesAfter.some(
    (entry) =>
      entry?.type === "message" &&
      entry?.message?.role === "user" &&
      textOf(entry?.message?.content) === "append after reopen",
  ) && entriesAfter.some(
    (entry) =>
      entry?.type === "message" &&
      entry?.message?.role === "assistant" &&
      textOf(entry?.message?.content) === "reopened continuation",
  );

  const healthy = result.outcome?.status === "exited" &&
    result.outcome?.exitCode === 0 &&
    switchResp?.success === true;
  const v4Healthy = !isRust || (
    v4 !== null &&
    v4.headerVersion === 4 &&
    v4.lanes.includes("main") &&
    continuedFromNextSequence === true
  );
  const succeeded = healthy &&
    retainedPath &&
    restoredModelId === "fixture-model-alt" &&
    restoredThinkingLevel === "high" &&
    providerUsedRestoredModel &&
    unknownExtensionSurvivedEntries &&
    unknownExtensionSurvivedDisk &&
    customEntrySurvivedDisk &&
    appendedContinuation &&
    v4Healthy;

  return {
    variant: "native-v4-reopen",
    succeeded,
    reopen: {
      retainedPath,
      sessionBasename: typeof stateAfter?.sessionFile === "string"
        ? basename(stateAfter.sessionFile)
        : null,
      restoredModelId,
      restoredThinkingLevel,
      providerUsedRestoredModel,
      unknownExtensionSurvivedEntries,
      unknownExtensionSurvivedDisk,
      customEntrySurvivedDisk,
      appendedContinuation,
    },
  };
}

export async function inspectNativeReopenDocument(endpoint) {
  const stored = runEvidence.get(evidenceKey(endpoint, "native-v4-reopen"));
  if (!stored) return null;
  return stored.historyFixture.projectSessionDocument(stored.source);
}

export const C04_03 = {
  createScenario({ cell }) {
    if (cell.variantId !== "native-v4-reopen") {
      throw new Error(`Unsupported C04-03 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 512 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "direct current-format reopen retains path, entries, model/config, unknown extensions, and sequence",
      },
      regressionReference: "crates/pi-session/src/history/journal/jsonl.rs",
      prepareExport: "prepareNativeReopen",
      projectorExport: "projectNativeReopen",
    };
  },
};
