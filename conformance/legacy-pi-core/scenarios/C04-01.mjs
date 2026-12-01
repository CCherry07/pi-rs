import { mkdir } from "node:fs/promises";
import { join } from "node:path";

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
  return `c04-01:lazy-materialization:${operation}`;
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
    typeof supplied?.configureScriptedProvider === "function" &&
    typeof supplied?.completionFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

async function sessionHistoryFixture(fixtures) {
  const supplied = fixtures?.["session-history"];
  if (
    typeof supplied?.listJsonlFiles === "function" &&
    typeof supplied?.projectSessionDocument === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/session-history.mjs", import.meta.url));
}

function withSessionDir(baseArgs, sessionDir) {
  const args = [...baseArgs];
  const index = args.indexOf("--session-dir");
  if (index === -1) {
    args.push("--session-dir", sessionDir);
  } else {
    args[index + 1] = sessionDir;
  }
  return args;
}

export async function prepareLazyMaterialization({ sandbox, registry, cell, fixtures }) {
  if (cell.variantId !== "lazy-materialization") {
    throw new Error(`Unsupported C04-01 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const historyFixture = await sessionHistoryFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const baseArgs = await providerFixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
  });

  const quitDir = join(sandbox.sessionDir, "quit-before-response");
  const activeDir = join(sandbox.sessionDir, "shell-and-first-response");
  await Promise.all([
    mkdir(quitDir, { recursive: true }),
    mkdir(activeDir, { recursive: true }),
  ]);

  const observed = {
    quitDir,
    activeDir,
    filesAfterShellOnly: null,
    filesBeforePrompt: null,
    filesBeforeAssistantEnd: null,
    provider,
    historyFixture,
  };
  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), observed);

  return {
    productExecutions: [
      {
        arguments: withSessionDir(baseArgs, quitDir),
        rpcSteps: [
          responseStep({ type: "get_state", id: commandId("quit-state") }),
        ],
      },
      {
        arguments: withSessionDir(baseArgs, activeDir),
        rpcSteps: [
          responseStep({ type: "get_state", id: commandId("shell-state-before") }),
          responseStep({
            type: "bash",
            id: commandId("shell-run"),
            command: "printf shell-only-ok",
          }),
          responseStep({ type: "get_state", id: commandId("shell-state-after") }),
          responseStep({ type: "new_session", id: commandId("after-shell-new") }),
          {
            control: async () => {
              observed.filesAfterShellOnly = await historyFixture.listJsonlFiles(activeDir);
            },
          },
          responseStep({ type: "get_state", id: commandId("active-state-before") }),
          {
            control: async () => {
              observed.filesBeforePrompt = await historyFixture.listJsonlFiles(activeDir);
            },
          },
          responseStep({
            type: "prompt",
            id: commandId("prompt"),
            message: "Materialize this session.",
          }),
          {
            control: async () => {
              await provider.awaitRequest(0);
              observed.filesBeforeAssistantEnd = await historyFixture.listJsonlFiles(activeDir);
              await provider.release(0, {
                frames: providerFixture.completionFrames(["materialized reply"]),
              });
            },
          },
          eventStep({ type: "agent_settled", aborted: false }),
          responseStep({ type: "get_state", id: commandId("active-state-after") }),
        ],
      },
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

export async function projectLazyMaterialization(result) {
  const stored = runEvidence.get(evidenceKey(result.endpoint, "lazy-materialization"));
  const executions = Array.isArray(result.executions) ? result.executions : [];
  const quitRecords = executions[0] ? outputRecords(executions[0].stdout) : [];
  const activeRecords = executions[1] ? outputRecords(executions[1].stdout) : [];

  const quitState = responseById(quitRecords, "quit-state");
  const shellRun = responseById(activeRecords, "shell-run");
  const shellStateAfter = responseById(activeRecords, "shell-state-after");
  const afterShellNew = responseById(activeRecords, "after-shell-new");
  const activeStateBefore = responseById(activeRecords, "active-state-before");
  const activeStateAfter = responseById(activeRecords, "active-state-after");

  const historyFixture = stored?.historyFixture ??
    await import(new URL("../fixtures/session-history.mjs", import.meta.url));
  const quitFiles = stored ? await historyFixture.listJsonlFiles(stored.quitDir) : [];
  const shellFiles = Array.isArray(stored?.filesAfterShellOnly) ? stored.filesAfterShellOnly : [];
  const activeFiles = stored ? await historyFixture.listJsonlFiles(stored.activeDir) : [];
  const document = activeFiles.length > 0
    ? await historyFixture.projectSessionDocument(activeFiles[0])
    : null;

  const quitMaterialized = quitFiles.length > 0;
  const shellMaterialized = shellFiles.length > 0;
  const materializedBeforePrompt = Array.isArray(stored?.filesBeforePrompt)
    ? stored.filesBeforePrompt.length > 0
    : null;
  const materializedBeforeAssistantEnd = Array.isArray(stored?.filesBeforeAssistantEnd)
    ? stored.filesBeforeAssistantEnd.length > 0
    : null;
  const materializedAfterAssistantEnd = activeFiles.length === 1 && document?.exists === true;

  const healthy = result.outcome?.status === "exited" &&
    result.outcome?.exitCode === 0 &&
    executions.length === 2 &&
    executions.every((execution) =>
      execution.outcome?.status === "exited" && execution.outcome?.exitCode === 0
    );
  const roles = document?.reopenedContext?.messageRoles ?? [];
  const hasConversation = roles.includes("user") && roles.includes("assistant");
  const isRust = result.endpoint !== "legacy-node";
  const v4 = document?.nativeV4 ?? null;
  const v4Healthy = !isRust || (
    v4 !== null &&
    v4.headerVersion === 4 &&
    v4.strictlyIncreasingSequence === true &&
    v4.lanes.includes("main")
  );
  const preAssistantHealthy = !isRust || materializedBeforeAssistantEnd === false;

  const succeeded = healthy &&
    quitState?.success === true &&
    shellRun?.success === true &&
    shellStateAfter?.success === true &&
    afterShellNew?.success === true &&
    activeStateBefore?.success === true &&
    activeStateAfter?.success === true &&
    quitMaterialized === false &&
    shellMaterialized === false &&
    materializedBeforePrompt === false &&
    preAssistantHealthy &&
    materializedAfterAssistantEnd === true &&
    hasConversation &&
    v4Healthy;

  return {
    variant: "lazy-materialization",
    succeeded,
    quitBeforeResponse: {
      hasSessionId: typeof quitState?.data?.sessionId === "string" && quitState.data.sessionId.length > 0,
      materialized: quitMaterialized,
      fileCount: quitFiles.length,
    },
    shellOnly: {
      commandSucceeded: shellRun?.success === true,
      materialized: shellMaterialized,
      fileCount: shellFiles.length,
    },
    firstResponse: {
      materializedBeforePrompt,
      materializedBeforeAssistantEnd,
      materializedAfterAssistantEnd,
      fileCount: activeFiles.length,
      hasConversation,
    },
  };
}

export async function inspectLazyMaterializationDocument(endpoint) {
  const stored = runEvidence.get(evidenceKey(endpoint, "lazy-materialization"));
  if (!stored) return null;
  const files = await stored.historyFixture.listJsonlFiles(stored.activeDir);
  return files.length > 0 ? stored.historyFixture.projectSessionDocument(files[0]) : null;
}

export const C04_01 = {
  createScenario({ cell }) {
    if (cell.variantId !== "lazy-materialization") {
      throw new Error(`Unsupported C04-01 variant ${cell.variantId}`);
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
        contract: "lazy session materialization before first assistant response",
      },
      regressionReference: "crates/pi-session/src/history/journal/jsonl.rs",
      prepareExport: "prepareLazyMaterialization",
      projectorExport: "projectLazyMaterialization",
    };
  },
};
