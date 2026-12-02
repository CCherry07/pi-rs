import { mkdir, realpath, writeFile } from "node:fs/promises";
import { join } from "node:path";

export async function writeContextFile(dir, filename, content) {
  await mkdir(dir, { recursive: true });
  const filePath = join(dir, filename);
  await writeFile(filePath, `${content}\n`, "utf8");
  return filePath;
}

export async function writeSkill(rootDir, name, description, body) {
  const dir = join(rootDir, "skills", name);
  await mkdir(dir, { recursive: true });
  const filePath = join(dir, "SKILL.md");
  await writeFile(
    filePath,
    `---\nname: ${name}\ndescription: ${description}\n---\n\n${body}\n`,
    "utf8",
  );
  return filePath;
}

export async function writePromptTemplate(rootDir, name, description, body) {
  const dir = join(rootDir, "prompts");
  await mkdir(dir, { recursive: true });
  const filePath = join(dir, `${name}.md`);
  await writeFile(
    filePath,
    `---\ndescription: ${description}\n---\n\n${body}\n`,
    "utf8",
  );
  return filePath;
}

export async function writeTrustStore(agentDir, decisions) {
  await mkdir(agentDir, { recursive: true });
  const normalized = {};
  for (const [path, trusted] of Object.entries(decisions)) {
    const canonical = await realpath(path);
    normalized[canonical] = trusted;
  }
  const trustPath = join(agentDir, "trust.json");
  await writeFile(trustPath, `${JSON.stringify(normalized, null, 2)}\n`, "utf8");
  return trustPath;
}

export function extractSystemPrompt(body) {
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

export function extractUserMessages(body) {
  if (!body || typeof body !== "object" || !Array.isArray(body.messages)) {
    return [];
  }
  return body.messages
    .filter((entry) => entry?.role === "user")
    .map((entry) => {
      if (typeof entry.content === "string") {
        return entry.content;
      }
      if (Array.isArray(entry.content)) {
        return entry.content
          .map((part) => (typeof part?.text === "string" ? part.text : ""))
          .join("");
      }
      return "";
    });
}
