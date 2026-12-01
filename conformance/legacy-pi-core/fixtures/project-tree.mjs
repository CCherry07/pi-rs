import { mkdir, realpath, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";

export const AGENTS_CONTEXT_MARKER = "C01_AGENTS_MARKER_INDEPENDENT_OF_TRUST";

export async function writeModelCatalog(agentDir, baseUrl, modelIds = ["fixture-model"]) {
  await mkdir(agentDir, { recursive: true });
  await writeFile(join(agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: modelIds.map((id) => ({
          id,
          name: `Fixture ${id}`,
          contextWindow: 32_000,
          maxTokens: 1_024,
        })),
      },
    },
  }));
}

export async function writeSkill(rootDir, name, description, body) {
  const dir = join(rootDir, "skills", name);
  await mkdir(dir, { recursive: true });
  await writeFile(
    join(dir, "SKILL.md"),
    `---\nname: ${name}\ndescription: ${description}\n---\n\n${body}\n`,
  );
  return dir;
}

export async function writeTrustStore(agentDir, decisions) {
  await mkdir(agentDir, { recursive: true });
  const normalized = {};
  for (const [path, trusted] of Object.entries(decisions)) {
    const canonical = await realpath(path);
    normalized[canonical] = trusted;
  }
  const trustPath = join(agentDir, "trust.json");
  await writeFile(trustPath, `${JSON.stringify(normalized, null, 2)}\n`);
  return trustPath;
}

export async function setupTrustedProjectTree({
  sandbox,
  endpoint,
  baseUrl,
  trustMode,
}) {
  await writeModelCatalog(sandbox.agentDir, baseUrl, ["global-model", "project-model"]);
  await writeFile(join(sandbox.agentDir, "settings.json"), JSON.stringify({
    defaultProvider: "fixture",
    defaultModel: "global-model",
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  }));
  await writeSkill(
    sandbox.agentDir,
    "global-skill",
    "Global conformance skill",
    "Global skill instructions.",
  );

  const projectRoot = sandbox.cwd;
  const projectPiDir = join(projectRoot, ".pi");
  await mkdir(projectPiDir, { recursive: true });
  await writeFile(join(projectPiDir, "settings.json"), JSON.stringify({
    defaultProvider: "fixture",
    defaultModel: "project-model",
  }));
  await writeSkill(
    projectPiDir,
    "project-skill",
    "Project conformance skill",
    "Project skill instructions.",
  );
  await writeFile(
    join(projectRoot, "AGENTS.md"),
    `# Project Guidance\n\nAlways include ${AGENTS_CONTEXT_MARKER}.\n`,
  );

  if (trustMode === "remembered-ancestor") {
    await writeTrustStore(sandbox.agentDir, { [dirname(projectRoot)]: true });
  } else if (trustMode === "trusted-store") {
    await writeTrustStore(sandbox.agentDir, { [projectRoot]: true });
  } else if (trustMode === "rejected-store") {
    await writeTrustStore(sandbox.agentDir, { [projectRoot]: false });
  }

  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
  ];
  if (endpoint === "legacy-node") {
    arguments_.push("--agent-dir", sandbox.agentDir);
  }
  return {
    arguments: arguments_,
    projectRoot,
    effectiveCwd: projectRoot,
  };
}
