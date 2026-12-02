import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "context-precedence",
  "multi-directory-context",
  "project-trust-context",
]);

const MARKERS = {
  cwdOverride: "C06_02_CWD_AGENTS_OVERRIDE_WINNER",
  cwdAgents: "C06_02_CWD_AGENTS_SHADOWED",
  cwdClaude: "C06_02_CWD_CLAUDE_SHADOWED",
  parentAgents: "C06_02_PARENT_AGENTS_WINNER",
  parentClaude: "C06_02_PARENT_CLAUDE_SHADOWED",
  agentContext: "C06_02_AGENT_CONTEXT_FIRST",
  parentContext: "C06_02_PARENT_CONTEXT_SECOND",
  cwdContext: "C06_02_CWD_CONTEXT_THIRD",
  untrustedContext: "C06_02_UNTRUSTED_CONTEXT_ALLOWED",
  untrustedSystem: "C06_02_UNTRUSTED_PROJECT_SYSTEM_BLOCKED",
  untrustedSkill: "c06-02-untrusted-project-skill",
};

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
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
  if (typeof supplied?.writeContextFile === "function") {
    return supplied;
  }
  return import(new URL("../fixtures/resources.mjs", import.meta.url));
}

export async function prepareContextResources({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C06-02 variant ${cell.variantId}`);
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

  const parentDir = dirname(sandbox.cwd);

  if (cell.variantId === "context-precedence") {
    await resources.writeContextFile(sandbox.cwd, "AGENTS.override.md", MARKERS.cwdOverride);
    await resources.writeContextFile(sandbox.cwd, "AGENTS.md", MARKERS.cwdAgents);
    await resources.writeContextFile(sandbox.cwd, "CLAUDE.md", MARKERS.cwdClaude);
    await resources.writeContextFile(parentDir, "AGENTS.md", MARKERS.parentAgents);
    await resources.writeContextFile(parentDir, "CLAUDE.md", MARKERS.parentClaude);
  } else if (cell.variantId === "multi-directory-context") {
    await resources.writeContextFile(sandbox.agentDir, "AGENTS.md", MARKERS.agentContext);
    await resources.writeContextFile(parentDir, "AGENTS.md", MARKERS.parentContext);
    await resources.writeContextFile(sandbox.cwd, "AGENTS.md", MARKERS.cwdContext);
  } else if (cell.variantId === "project-trust-context") {
    await resources.writeContextFile(sandbox.cwd, "AGENTS.md", MARKERS.untrustedContext);
    const projectPiDir = join(sandbox.cwd, ".pi");
    await mkdir(projectPiDir, { recursive: true });
    await writeFile(join(projectPiDir, "SYSTEM.md"), `${MARKERS.untrustedSystem}\n`, "utf8");
    await resources.writeSkill(
      projectPiDir,
      MARKERS.untrustedSkill,
      "Untrusted project skill must remain blocked",
      "Should not load without project trust.",
    );
  }

  provider.awaitRequest(0).then(
    () => provider.release(0, {
      frames: providerFixture.completionFrames([`Context captured for ${cell.variantId}.`]),
    }),
    () => {},
  );

  const args = [
    "--no-session",
    "--no-extensions",
    "--no-mcp",
  ];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }
  args.push(`Confirm context for ${cell.variantId}`);

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    extractSystemPrompt: resources.extractSystemPrompt,
  });

  return { arguments: args };
}

function findVariantFromOutput(result) {
  if (typeof result?.variantId === "string") {
    return result.variantId;
  }
  const stdout = typeof result?.stdout === "string" ? result.stdout : "";
  for (const variant of VARIANTS) {
    if (stdout.includes(`Context captured for ${variant}.`)) {
      return variant;
    }
  }
  return null;
}

export async function projectContextResources(result) {
  const variant = findVariantFromOutput(result);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const requests = evidence ? evidence.provider.history() : [];
  const systemPrompt = evidence && requests[0]
    ? evidence.extractSystemPrompt(requests[0].body)
    : "";

  const orderMarkers = [
    ["agent", systemPrompt.indexOf(MARKERS.agentContext)],
    ["parent", systemPrompt.indexOf(MARKERS.parentContext)],
    ["cwd", systemPrompt.indexOf(MARKERS.cwdContext)],
  ]
    .filter(([, index]) => index >= 0)
    .sort((left, right) => left[1] - right[1])
    .map(([label]) => label);

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    requestCount: requests.length,
    hasCwdOverrideMarker: systemPrompt.includes(MARKERS.cwdOverride),
    hasCwdAgentsMarker: systemPrompt.includes(MARKERS.cwdAgents),
    hasCwdClaudeMarker: systemPrompt.includes(MARKERS.cwdClaude),
    hasParentAgentsMarker: systemPrompt.includes(MARKERS.parentAgents),
    hasParentClaudeMarker: systemPrompt.includes(MARKERS.parentClaude),
    contextOrder: orderMarkers,
    hasUntrustedContextMarker: systemPrompt.includes(MARKERS.untrustedContext),
    hasUntrustedSystemMarker: systemPrompt.includes(MARKERS.untrustedSystem),
    hasUntrustedSkillMarker: systemPrompt.includes(MARKERS.untrustedSkill),
  };
}

export const C06_02 = {
  id: "C06-02",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C06-02 variant ${cell.variantId}`);
    }
    return {
      id: `C06-02-${cell.variantId}`,
      cell,
      mode: "print",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareContextResources",
      projectorExport: "projectContextResources",
      arguments: [],
    };
  },
};
