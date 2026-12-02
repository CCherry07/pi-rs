import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "skill-discovery",
  "template-discovery",
  "collision-diagnostics",
  "invocation",
  "reload-rerendering",
]);

const MARKERS = {
  globalSkillName: "c06-global-skill",
  projectSkillName: "c06-project-skill",
  globalTemplateName: "c06-global-tpl",
  projectTemplateName: "c06-project-tpl",
  sharedSkillName: "c06-shared-skill",
  sharedTemplateName: "c06-shared-tpl",
  globalSkillBody: "C06_03_GLOBAL_SKILL_BODY_MARKER",
  projectSkillBody: "C06_03_PROJECT_SKILL_BODY_MARKER",
  templateExpandedPrefix: "C06_03_TEMPLATE_EXPANDED",
  templateArg: "conformance-arg-42",
  reloadSkillName: "c06-reload-skill",
  reloadSkillV1Desc: "Reload skill version one description",
  reloadSkillV2Desc: "Reload skill version two description",
  reloadContextV1: "C06_03_RELOAD_CONTEXT_V1",
  reloadContextV2: "C06_03_RELOAD_CONTEXT_V2",
};

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c06-03:${variant}:${operation}`;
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

async function catalogFixture(fixtures) {
  const supplied = fixtures?.["model-catalog"];
  if (
    typeof supplied?.writeModelsCatalog === "function" &&
    typeof supplied?.writePrioritySettings === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/model-catalog.mjs", import.meta.url));
}

async function resourcesFixture(fixtures) {
  const supplied = fixtures?.resources;
  if (typeof supplied?.writeSkill === "function") {
    return supplied;
  }
  return import(new URL("../fixtures/resources.mjs", import.meta.url));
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

function findVariantFromRecords(records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c06-03:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

function responseById(records, variant, operation) {
  const id = commandId(variant, operation);
  return records.find((record) => record?.type === "response" && record.id === id);
}

export async function prepareSkillTemplateResources({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C06-03 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const resources = await resourcesFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);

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

  // Trust sandbox.cwd via trust.json (works identically on Rust and Legacy).
  await resources.writeTrustStore(sandbox.agentDir, { [sandbox.cwd]: true });

  const projectPiDir = join(sandbox.cwd, ".pi");
  const baseArgs = [
    "--no-extensions",
    "--no-mcp",
  ];
  if (cell.endpoint === "legacy-node") {
    baseArgs.push("--agent-dir", sandbox.agentDir);
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    extractSystemPrompt: resources.extractSystemPrompt,
    extractUserMessages: resources.extractUserMessages,
  });

  if (cell.variantId === "skill-discovery") {
    await resources.writeSkill(
      sandbox.agentDir,
      MARKERS.globalSkillName,
      "Global conformance skill",
      MARKERS.globalSkillBody,
    );
    await resources.writeSkill(
      projectPiDir,
      MARKERS.projectSkillName,
      "Project conformance skill",
      MARKERS.projectSkillBody,
    );
    return {
      arguments: [...baseArgs, "--no-session"],
      rpcSteps: [
        responseStep({ type: "get_commands", id: commandId(cell.variantId, "commands") }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Inspect discovered skills.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["skills-discovered"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "template-discovery") {
    await resources.writePromptTemplate(
      sandbox.agentDir,
      MARKERS.globalTemplateName,
      "Global conformance template",
      `${MARKERS.templateExpandedPrefix} global $1`,
    );
    await resources.writePromptTemplate(
      projectPiDir,
      MARKERS.projectTemplateName,
      "Project conformance template",
      `${MARKERS.templateExpandedPrefix} project $1`,
    );
    return {
      arguments: [...baseArgs, "--no-session"],
      rpcSteps: [
        responseStep({ type: "get_commands", id: commandId(cell.variantId, "commands") }),
      ],
    };
  }

  if (cell.variantId === "collision-diagnostics") {
    await resources.writeSkill(
      sandbox.agentDir,
      MARKERS.sharedSkillName,
      "Global shared skill",
      MARKERS.globalSkillBody,
    );
    await resources.writeSkill(
      projectPiDir,
      MARKERS.sharedSkillName,
      "Project shared skill",
      MARKERS.projectSkillBody,
    );
    await resources.writePromptTemplate(
      sandbox.agentDir,
      MARKERS.sharedTemplateName,
      "Global shared template",
      "Global shared template body",
    );
    await resources.writePromptTemplate(
      projectPiDir,
      MARKERS.sharedTemplateName,
      "Project shared template",
      "Project shared template body",
    );
    return {
      arguments: [...baseArgs, "--no-session"],
      rpcSteps: [
        responseStep({ type: "get_commands", id: commandId(cell.variantId, "commands") }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "invoke-shared"),
          message: `/skill:${MARKERS.sharedSkillName}`,
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["shared-skill-invoked"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "invocation") {
    await resources.writeSkill(
      sandbox.agentDir,
      MARKERS.globalSkillName,
      "Global conformance skill",
      MARKERS.globalSkillBody,
    );
    await resources.writePromptTemplate(
      sandbox.agentDir,
      MARKERS.globalTemplateName,
      "Global conformance template",
      `${MARKERS.templateExpandedPrefix} $1`,
    );
    return {
      arguments: [...baseArgs, "--no-session"],
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "invoke-skill"),
          message: `/skill:${MARKERS.globalSkillName}`,
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["skill-ok"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "invoke-template"),
          message: `/${MARKERS.globalTemplateName} ${MARKERS.templateArg}`,
        }),
        {
          control: async () => {
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["template-ok"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  // reload-rerendering: hold turn 1 at provider barrier, mutate disk to v2 while in-flight,
  // release turn 1, then start segment 2 (next generation) and verify v2 is rendered.
  await resources.writeSkill(
    sandbox.agentDir,
    MARKERS.reloadSkillName,
    MARKERS.reloadSkillV1Desc,
    "Reload skill body v1.",
  );
  await resources.writeContextFile(sandbox.cwd, "AGENTS.md", MARKERS.reloadContextV1);

  const sessionPath = join(sandbox.cwd, "c06-03-reload.jsonl");
  const segmentArgs = [...baseArgs, "--session", sessionPath];

  return {
    productExecutions: [
      {
        arguments: segmentArgs,
        rpcSteps: [
          responseStep({
            type: "prompt",
            id: commandId(cell.variantId, "prompt-v1"),
            message: "Turn one before reload.",
          }),
          {
            control: async () => {
              await provider.awaitRequest(0);
              // Mutate resources on disk WHILE turn 1 is held at the barrier.
              await resources.writeSkill(
                sandbox.agentDir,
                MARKERS.reloadSkillName,
                MARKERS.reloadSkillV2Desc,
                "Reload skill body v2.",
              );
              await resources.writeContextFile(sandbox.cwd, "AGENTS.md", MARKERS.reloadContextV2);
              await provider.release(0, {
                frames: providerFixture.completionFrames(["turn-v1-done"]),
              });
            },
          },
          eventStep({ type: "agent_settled", aborted: false }),
        ],
      },
      {
        arguments: segmentArgs,
        rpcSteps: [
          responseStep({
            type: "prompt",
            id: commandId(cell.variantId, "prompt-v2"),
            message: "Turn two after reload.",
          }),
          {
            control: async () => {
              await provider.awaitRequest(1);
              await provider.release(1, {
                frames: providerFixture.completionFrames(["turn-v2-done"]),
              });
            },
          },
          eventStep({ type: "agent_settled", aborted: false }),
        ],
      },
    ],
  };
}

export async function projectSkillTemplateResources(result) {
  const executions = Array.isArray(result.executions) ? result.executions : [];
  const allRecords = executions.length > 0
    ? executions.flatMap((exec) => outputRecords(exec.stdout))
    : outputRecords(result.stdout);
  const variant = findVariantFromRecords(allRecords);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const history = evidence ? evidence.provider.history() : [];
  const commandsResponse = variant === null ? undefined : responseById(allRecords, variant, "commands");
  const commands = Array.isArray(commandsResponse?.data?.commands)
    ? commandsResponse.data.commands
    : [];
  const commandNames = commands.map((cmd) => cmd?.name).filter((name) => typeof name === "string");

  const firstPrompt = evidence && history[0] ? evidence.extractSystemPrompt(history[0].body) : "";
  const secondPrompt = evidence && history[1] ? evidence.extractSystemPrompt(history[1].body) : "";
  const firstUsers = evidence && history[0] ? evidence.extractUserMessages(history[0].body) : [];
  const secondUsers = evidence && history[1] ? evidence.extractUserMessages(history[1].body) : [];
  const firstUserText = firstUsers.join("\n");
  const secondUserText = secondUsers.join("\n");

  const sharedSkillCmds = commandNames.filter((name) => name === `skill:${MARKERS.sharedSkillName}`);
  const sharedTemplateCmds = commandNames.filter((name) => name === MARKERS.sharedTemplateName);

  // Determine which source won the collision (global vs project):
  // both global and project bodies are distinct markers; exactly one must be sent.
  const sentGlobalBody = firstUserText.includes(MARKERS.globalSkillBody);
  const sentProjectBody = firstUserText.includes(MARKERS.projectSkillBody);

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    requestCount: history.length,
    hasGlobalSkillInPrompt: firstPrompt.includes(MARKERS.globalSkillName),
    hasProjectSkillInPrompt: firstPrompt.includes(MARKERS.projectSkillName),
    hasGlobalSkillCommand: commandNames.includes(`skill:${MARKERS.globalSkillName}`),
    hasProjectSkillCommand: commandNames.includes(`skill:${MARKERS.projectSkillName}`),
    hasGlobalTemplateCommand: commandNames.includes(MARKERS.globalTemplateName),
    hasProjectTemplateCommand: commandNames.includes(MARKERS.projectTemplateName),
    sharedSkillCommandCount: sharedSkillCmds.length,
    sharedTemplateCommandCount: sharedTemplateCmds.length,
    winningSkillBodySent: sentGlobalBody !== sentProjectBody,
    losingSkillBodySent: sentGlobalBody && sentProjectBody,
    skillExpandedInRequest: firstUserText.includes(MARKERS.globalSkillBody),
    templateExpandedInRequest: secondUserText.includes(
      `${MARKERS.templateExpandedPrefix} ${MARKERS.templateArg}`,
    ),
    inFlightKeptV1Skill: firstPrompt.includes(MARKERS.reloadSkillV1Desc),
    inFlightSawV2Skill: firstPrompt.includes(MARKERS.reloadSkillV2Desc),
    inFlightKeptV1Context: firstPrompt.includes(MARKERS.reloadContextV1),
    inFlightSawV2Context: firstPrompt.includes(MARKERS.reloadContextV2),
    reloadedSawV2Skill: secondPrompt.includes(MARKERS.reloadSkillV2Desc),
    reloadedSawV1Skill: secondPrompt.includes(MARKERS.reloadSkillV1Desc),
    reloadedSawV2Context: secondPrompt.includes(MARKERS.reloadContextV2),
    reloadedSawV1Context: secondPrompt.includes(MARKERS.reloadContextV1),
  };
}

export const C06_03 = {
  id: "C06-03",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C06-03 variant ${cell.variantId}`);
    }
    return {
      id: `C06-03-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareSkillTemplateResources",
      projectorExport: "projectSkillTemplateResources",
      arguments: [],
    };
  },
};
