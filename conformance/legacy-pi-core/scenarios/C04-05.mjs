import { writeFile } from "node:fs/promises";
import { join } from "node:path";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
]);

const prepareNames = Object.freeze({
  "new-session": "prepareNewSession",
  "resume-session": "prepareResumeSession",
  "fork-before-entry": "prepareForkBeforeEntry",
  "fork-at-entry": "prepareForkAtEntry",
  "tree-navigation": "prepareTreeNavigation",
  labels: "prepareLabels",
  "session-naming": "prepareSessionNaming",
});

function commandId(variant, operation) {
  return `c04-05:${variant}:${operation}`;
}

function userMessage(text, timestamp) {
  return { role: "user", content: text, timestamp };
}

function assistantMessage(text, timestamp) {
  return {
    role: "assistant",
    content: [{ type: "text", text }],
    api: "openai-completions",
    provider: "fixture",
    model: "fixture-model",
    usage: {
      input: 1,
      output: 1,
      cacheRead: 0,
      cacheWrite: 0,
      totalTokens: 2,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    },
    stopReason: "stop",
    timestamp,
  };
}

function entry(type, id, parentId, second, payload) {
  return {
    type,
    id,
    parentId,
    timestamp: `2025-01-01T00:00:0${second}.000Z`,
    ...payload,
  };
}

function navigationFixture(cwd, variant) {
  const entries = [
    entry("message", "root-user", null, 1, { message: userMessage("root question", 1) }),
    entry("message", "root-assistant", "root-user", 2, {
      message: assistantMessage("root answer", 2),
    }),
  ];
  if (variant === "tree-navigation") {
    entries.push(
      entry("message", "branch-a-user", "root-assistant", 3, {
        message: userMessage("branch a", 3),
      }),
      entry("message", "branch-a-assistant", "branch-a-user", 4, {
        message: assistantMessage("branch a answer", 4),
      }),
      entry("message", "branch-b-user", "root-assistant", 5, {
        message: userMessage("branch b", 5),
      }),
      entry("message", "branch-b-assistant", "branch-b-user", 6, {
        message: assistantMessage("branch b answer", 6),
      }),
    );
  }
  if (variant === "labels") {
    entries.push(entry("label", "label-entry", "root-assistant", 3, {
      targetId: "root-assistant",
      label: "bookmark",
    }));
  }
  if (variant === "session-naming") {
    entries.push(entry("session_info", "session-name", "root-assistant", 3, {
      name: "initial checkpoint",
    }));
  }
  return [
    JSON.stringify({
      type: "session",
      version: 3,
      id: `c04-05-${variant}`,
      timestamp: "2025-01-01T00:00:00.000Z",
      cwd,
    }),
    ...entries.map(JSON.stringify),
    "",
  ].join("\n");
}

function rpcSteps(commands) {
  return commands.map((command) => ({
    send: command,
    waitFor: {
      type: "response",
      id: command.id,
      command: command.type,
      success: true,
    },
  }));
}

async function writeModelConfiguration(sandbox) {
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl: "http://127.0.0.1:1/v1",
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [{ id: "fixture-model", name: "Fixture Model" }],
      },
    },
  }));
}

function prepareNavigation(variant) {
  return async ({ sandbox }) => {
    await writeModelConfiguration(sandbox);
    const arguments_ = [
      "--session-dir",
      sandbox.sessionDir,
      "--provider",
      "fixture",
      "--model",
      "fixture-model",
    ];
    if (variant === "new-session") {
      return {
        arguments: arguments_,
        rpcSteps: rpcSteps([
          { type: "get_state", id: commandId(variant, "before") },
          {
            type: "new_session",
            id: commandId(variant, "transition"),
            parentSession: "parent.jsonl",
          },
          { type: "get_state", id: commandId(variant, "after") },
        ]),
      };
    }

    const source = join(sandbox.cwd, `${variant}.jsonl`);
    await writeFile(source, navigationFixture(sandbox.cwd, variant));
    const commands = [];
    if (variant === "resume-session") {
      commands.push({ type: "get_state", id: commandId(variant, "before") });
    }
    commands.push({
      type: "switch_session",
      id: commandId(variant, "resume"),
      sessionPath: source,
    });
    if (["fork-before-entry", "fork-at-entry"].includes(variant)) {
      commands.push({ type: "get_state", id: commandId(variant, "before") });
    }
    if (variant === "fork-before-entry") {
      commands.push({
        type: "fork",
        id: commandId(variant, "transition"),
        entryId: "root-user",
      });
    } else if (variant === "fork-at-entry") {
      commands.push({ type: "clone", id: commandId(variant, "transition") });
    }
    if (["resume-session", "fork-before-entry", "fork-at-entry"].includes(variant)) {
      commands.push({ type: "get_state", id: commandId(variant, "after") });
    }
    if (["tree-navigation", "labels"].includes(variant)) {
      commands.push({ type: "get_tree", id: commandId(variant, "tree") });
      commands.push({ type: "get_entries", id: commandId(variant, "entries") });
    }
    if (variant === "session-naming") {
      commands.push({
        type: "set_session_name",
        id: commandId(variant, "name"),
        name: "  release checkpoint  ",
      });
      commands.push({ type: "get_state", id: commandId(variant, "after") });
    }
    return { arguments: arguments_, rpcSteps: rpcSteps(commands) };
  };
}

export const prepareNewSession = prepareNavigation("new-session");
export const prepareResumeSession = prepareNavigation("resume-session");
export const prepareForkBeforeEntry = prepareNavigation("fork-before-entry");
export const prepareForkAtEntry = prepareNavigation("fork-at-entry");
export const prepareTreeNavigation = prepareNavigation("tree-navigation");
export const prepareLabels = prepareNavigation("labels");
export const prepareSessionNaming = prepareNavigation("session-naming");

function outputRecords(result) {
  return String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function commandResponses(records, variant) {
  const prefix = `c04-05:${variant}:`;
  return records.filter(
    (record) => record.type === "response" && record.id?.startsWith(prefix),
  );
}

function response(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

const requiredOperations = Object.freeze({
  "new-session": ["before", "transition", "after"],
  "resume-session": ["before", "resume", "after"],
  "fork-before-entry": ["resume", "before", "transition", "after"],
  "fork-at-entry": ["resume", "before", "transition", "after"],
  "tree-navigation": ["resume", "tree", "entries"],
  labels: ["resume", "tree", "entries"],
  "session-naming": ["resume", "name", "after"],
});

function completeSuccessfulResponses(records, variant) {
  const operations = requiredOperations[variant] ?? [];
  return operations.length > 0 && operations.every((operation) => {
    const matches = records.filter(
      (record) => record.type === "response" && record.id === commandId(variant, operation),
    );
    return matches.length === 1 && matches[0].success === true;
  });
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c04-05:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function flattenTree(nodes, flattened = []) {
  for (const node of nodes ?? []) {
    flattened.push(node);
    flattenTree(node.children, flattened);
  }
  return flattened;
}

function messageText(entry) {
  const content = entry?.message?.content;
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return null;
  return content
    .filter((item) => item?.type === "text" && typeof item.text === "string")
    .map((item) => item.text)
    .join("");
}

export function projectNavigation(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const responses = variant === null ? [] : commandResponses(records, variant);
  const before = variant === null ? undefined : response(records, variant, "before")?.data;
  const after = variant === null ? undefined : response(records, variant, "after")?.data;
  const tree = variant === null ? [] : response(records, variant, "tree")?.data?.tree ?? [];
  const nodes = flattenTree(tree);
  const branchRoot = nodes.find((node) => node.entry?.id === "root-assistant");
  const leafText = nodes
    .map((node) => messageText(node.entry))
    .find((text) => text === "branch b answer") ?? null;
  const transitionResponse = variant === null
    ? undefined
    : response(records, variant, "transition") ?? response(records, variant, "resume");
  const complete = variant !== null && completeSuccessfulResponses(records, variant);
  const transitionChanged = before !== undefined && after !== undefined
    ? before.sessionId !== after.sessionId || before.sessionFile !== after.sessionFile
    : transitionResponse?.success === true;
  const semanticComplete = variant === "tree-navigation"
    ? branchRoot?.children?.length === 2 && leafText === "branch b answer"
    : variant === "labels"
      ? nodes.some((node) => node.label === "bookmark")
      : variant === "session-naming"
        ? after?.sessionName === "release checkpoint"
        : transitionChanged && typeof after?.sessionFile === "string";
  return {
    variant,
    succeeded: result.outcome?.status === "exited" &&
      result.outcome?.exitCode === 0 &&
      complete &&
      responses.length === requiredOperations[variant]?.length &&
      semanticComplete,
    transition: {
      reason: complete ? variant : null,
      changed: complete && transitionChanged,
      path: after?.sessionFile ?? null,
      parent: complete && variant === "new-session" ? "parent.jsonl" : null,
      text: transitionResponse?.data?.text ?? null,
    },
    tree: {
      branchCount: branchRoot?.children?.length ?? 0,
      leafText,
    },
    labels: [...new Set(nodes.map((node) => node.label).filter((label) => typeof label === "string"))],
    name: after?.sessionName ?? null,
  };
}

export const C04_05 = {
  createScenario({ cell }) {
    const prepareExport = prepareNames[cell.variantId];
    if (prepareExport === undefined) {
      throw new Error(`Unsupported C04-05 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 512 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "session transition, path, parent, tree, label, and name semantics",
      },
      regressionReference: "crates/pi-rpc/tests/commands.rs",
      prepareExport,
      projectorExport: "projectNavigation",
    };
  },
};
