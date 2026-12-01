const variants = new Set(["trusted-project-precedence", "remembered-trust"]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c01-02:${variant}:${operation}`;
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

async function projectTreeFixture(fixtures) {
  const supplied = fixtures?.["project-tree"];
  if (typeof supplied?.setupTrustedProjectTree === "function") return supplied;
  return import(new URL("../fixtures/project-tree.mjs", import.meta.url));
}

export async function prepareTrustedProject({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C01-02 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const treeFixture = await projectTreeFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);

  const trustMode = cell.variantId === "remembered-trust"
    ? "remembered-ancestor"
    : "trusted-store";
  const setup = await treeFixture.setupTrustedProjectTree({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    trustMode,
  });

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider });

  return {
    arguments: setup.arguments,
    rpcSteps: [
      responseStep({ type: "get_state", id: commandId(cell.variantId, "state") }),
      responseStep({ type: "get_commands", id: commandId(cell.variantId, "commands") }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "Verify trusted project precedence.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(["trusted-project-ok"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c01-02:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function responseById(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

function hasSkillCommand(commands, skillName) {
  return commands.some(
    (command) =>
      command?.name === `skill:${skillName}` ||
      command?.name === `/skill:${skillName}` ||
      command?.name === skillName,
  );
}

export async function projectTrustedProject(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];
  const state = variant === null ? undefined : responseById(records, variant, "state")?.data;
  const commands = variant === null
    ? []
    : responseById(records, variant, "commands")?.data?.commands ?? [];
  const activeModelId = state?.model?.id ?? null;
  const providerModelId = history[0]?.body?.model ?? null;
  const projectSkillLoaded = hasSkillCommand(commands, "project-skill");
  const globalSkillLoaded = hasSkillCommand(commands, "global-skill");
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;

  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      activeModelId === "project-model" &&
      providerModelId === "project-model" &&
      projectSkillLoaded &&
      globalSkillLoaded,
    activeModelId,
    providerModelId,
    projectSkillLoaded,
    globalSkillLoaded,
  };
}

export const C01_02 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C01-02 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 512 * 1024,
      normalizers: ["temp-paths", "timestamps"],
      normalizerContext: {},
      comparisonContract: {
        contract: "trusted-project resource precedence and remembered nearest-ancestor trust",
      },
      regressionReference: "domains/coding/src/project_trust.rs",
      prepareExport: "prepareTrustedProject",
      projectorExport: "projectTrustedProject",
    };
  },
};
