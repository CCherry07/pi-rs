import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "default-prompt",
  "restricted-tool-prompt",
  "custom-prompt",
  "appended-prompt",
  "forced-prompt",
]);

const CUSTOM_PROMPT_TEXT = "Custom conformance system role.";
const APPENDED_PROMPT_TEXT = "Conformance appended instruction.";
const FORCED_PROMPT_TEXT = "FORCED_CONFORMANCE_SYSTEM_PROMPT_ONLY";
const DEFAULT_PREAMBLE =
  "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.";
const BASH_FILE_RULE = "Use bash for file operations like ls, rg, find";

const runEvidence = new Map();
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const historicalFixturePath = join(
  repositoryRoot,
  "domains",
  "coding",
  "tests",
  "fixtures",
  "prompt-conformance.json",
);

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

async function readHistoricalPromptRevision() {
  const raw = JSON.parse(await readFile(historicalFixturePath, "utf8"));
  return typeof raw.oracleRevision === "string" ? raw.oracleRevision : null;
}

function extractSystemPrompt(body) {
  if (!body || typeof body !== "object") {
    return "";
  }
  if (typeof body.instructions === "string") {
    return body.instructions;
  }
  const messages = Array.isArray(body.messages) ? body.messages : [];
  const systemMessage = messages.find(
    (entry) => entry?.role === "system" || entry?.role === "developer",
  );
  if (!systemMessage) {
    return "";
  }
  if (typeof systemMessage.content === "string") {
    return systemMessage.content;
  }
  if (Array.isArray(systemMessage.content)) {
    return systemMessage.content
      .map((part) => (typeof part?.text === "string" ? part.text : ""))
      .join("");
  }
  return "";
}

function extractToolNames(body) {
  if (!body || !Array.isArray(body.tools)) {
    return [];
  }
  return body.tools
    .map((tool) => tool?.function?.name ?? tool?.name ?? null)
    .filter((name) => typeof name === "string")
    .sort();
}

function extractTopLevelSections(prompt) {
  const names = [];
  const regex = /^<([a-z][a-z0-9_-]*)>\n([\s\S]*?)\n<\/\1>$/gm;
  let match;
  while ((match = regex.exec(prompt)) !== null) {
    names.push({ name: match[1], content: match[2] });
  }
  return names;
}

function slashPath(path) {
  return String(path).replaceAll("\\", "/");
}

export async function preparePromptComposition({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C06-01 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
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

  const args = [
    "--no-session",
    "--no-approve",
    "--no-extensions",
    "--no-mcp",
  ];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  if (cell.variantId === "restricted-tool-prompt") {
    args.push("--tools", "read,grep");
  } else if (cell.variantId === "custom-prompt") {
    await writeFile(join(sandbox.agentDir, "SYSTEM.md"), `${CUSTOM_PROMPT_TEXT}\n`, "utf8");
  } else if (cell.variantId === "appended-prompt") {
    await writeFile(
      join(sandbox.agentDir, "APPEND_SYSTEM.md"),
      `${APPENDED_PROMPT_TEXT}\n`,
      "utf8",
    );
  } else if (cell.variantId === "forced-prompt") {
    await writeFile(
      join(sandbox.agentDir, "APPEND_SYSTEM.md"),
      `${APPENDED_PROMPT_TEXT}\n`,
      "utf8",
    );
    const extPath = join(sandbox.agentDir, "forced-prompt-ext.mjs");
    await writeFile(
      extPath,
      [
        "export default function (pi) {",
        '  pi.on("before_agent_start", async () => ({',
        `    systemPrompt: ${JSON.stringify(FORCED_PROMPT_TEXT)},`,
        "  }));",
        "}",
        "",
      ].join("\n"),
      "utf8",
    );
    args.push("-e", extPath);
  }

  provider.awaitRequest(0).then(
    () => provider.release(0, {
      frames: providerFixture.completionFrames([`Prompt captured for ${cell.variantId}.`]),
    }),
    () => {},
  );

  args.push(`Confirm prompt for ${cell.variantId}`);

  const historicalPromptFixtureRevision = await readHistoricalPromptRevision();
  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    cwd: sandbox.cwd,
    historicalPromptFixtureRevision,
  });

  return { arguments: args };
}

function findVariantFromOutput(result) {
  if (typeof result?.variantId === "string") {
    return result.variantId;
  }
  if (typeof result?.variant === "string") {
    return result.variant;
  }
  const stdout = typeof result?.stdout === "string" ? result.stdout : "";
  for (const variant of VARIANTS) {
    if (stdout.includes(`Prompt captured for ${variant}.`)) {
      return variant;
    }
  }
  return null;
}

export async function projectPromptComposition(result) {
  const variant = findVariantFromOutput(result);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const requests = evidence ? evidence.provider.history() : [];
  const firstBody = requests[0]?.body ?? null;
  const systemPrompt = extractSystemPrompt(firstBody);
  const sections = extractTopLevelSections(systemPrompt);
  const sectionNames = sections.map((entry) => entry.name);
  const toolsSection = sections.find((entry) => entry.name === "tools")?.content ?? "";
  const cwdSection = sections.find((entry) => entry.name === "cwd")?.content ?? "";
  const normalizedCwd = evidence ? slashPath(evidence.cwd) : "";
  const declaredTools = extractToolNames(firstBody);

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    historicalPromptFixtureRevision: evidence?.historicalPromptFixtureRevision ?? null,
    requestCount: requests.length,
    declaredTools,
    sectionNames,
    hasDefaultPreamble: systemPrompt.startsWith(DEFAULT_PREAMBLE),
    startsWithCustomPrompt: systemPrompt.startsWith(CUSTOM_PROMPT_TEXT),
    includesAppendedText: systemPrompt.includes(APPENDED_PROMPT_TEXT),
    exactForcedMatch: systemPrompt === FORCED_PROMPT_TEXT,
    mentionsBashFileRule: systemPrompt.includes(BASH_FILE_RULE),
    toolsSectionIncludesRead: toolsSection.includes("- read:"),
    toolsSectionIncludesGrep: toolsSection.includes("- grep:"),
    toolsSectionIncludesBash: toolsSection.includes("- bash:"),
    includesNormalizedCwd: normalizedCwd.length > 0 && cwdSection === normalizedCwd,
  };
}

export const C06_01 = {
  id: "C06-01",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C06-01 variant ${cell.variantId}`);
    }
  return {
    id: `C06-01-${cell.variantId}`,
    cell,
    mode: "print",
    modulePath: fileURLToPath(import.meta.url),
    prepareExport: "preparePromptComposition",
    projectorExport: "projectPromptComposition",
    arguments: [],
  };
  },
};
