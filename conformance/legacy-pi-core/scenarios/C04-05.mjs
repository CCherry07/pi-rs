import { createServer } from "node:http";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";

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

const navigationExtension = `
export default function navigationConformance(pi) {
  pi.registerCommand("c04-tree", {
    async handler(args, context) {
      const targetId = args.trim();
      if (targetId.length === 0) throw new Error("c04-tree requires an entry ID");
      const result = await context.navigateTree(targetId, { summarize: false });
      if (result.cancelled) throw new Error("c04-tree navigation was cancelled");
    },
  });
  pi.registerCommand("c04-label", {
    handler(args) {
      const separator = args.indexOf(" ");
      if (separator < 1) throw new Error("c04-label requires an entry ID and label");
      const entryId = args.slice(0, separator);
      const label = args.slice(separator + 1).trim();
      if (label.length === 0) throw new Error("c04-label requires a label");
      pi.setLabel(entryId, label);
    },
  });
}
`;

async function startProvider(registry) {
  const server = createServer(async (request, response) => {
    try {
      for await (const _chunk of request) {
        // Drain the deterministic provider request before responding.
      }
      const chunk = {
        id: "c04-navigation-fixture",
        object: "chat.completion.chunk",
        model: "fixture-model",
        choices: [{ index: 0, delta: { role: "assistant", content: "materialized" }, finish_reason: null }],
      };
      const end = {
        id: "c04-navigation-fixture",
        object: "chat.completion.chunk",
        model: "fixture-model",
        choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
        usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
      };
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(`data: ${JSON.stringify(chunk)}\n\ndata: ${JSON.stringify(end)}\n\ndata: [DONE]\n\n`);
    } catch (error) {
      if (!response.headersSent) response.writeHead(500, { "content-type": "text/plain" });
      response.end(error instanceof Error ? error.message : String(error));
    }
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  registry.registerCloseable(server);
  const address = server.address();
  return `http://127.0.0.1:${address.port}/v1`;
}

async function writeProductConfiguration(sandbox, baseUrl, endpoint) {
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [{
          id: "fixture-model",
          name: "Fixture Model",
          contextWindow: 128,
          maxTokens: 16,
        }],
      },
    },
  }));
  if (endpoint !== "legacy-node") return undefined;
  const extensions = join(sandbox.agentDir, "extensions");
  await mkdir(extensions, { recursive: true });
  const extensionPath = join(extensions, "c04-navigation.mjs");
  await writeFile(extensionPath, navigationExtension);
  return extensionPath;
}

async function sessionHistoryFixture(fixtures) {
  const supplied = fixtures?.["session-history"];
  if (typeof supplied?.materializeSessionHistory === "function") return supplied;
  return import(new URL("../fixtures/session-history.mjs", import.meta.url));
}

function prepareNavigation(variant) {
  return async ({ sandbox, registry, cell, fixtures }) => {
    const baseUrl = await startProvider(registry);
    const extensionPath = await writeProductConfiguration(sandbox, baseUrl, cell.endpoint);
    const arguments_ = [
      "--session-dir",
      sandbox.sessionDir,
      "--provider",
      "fixture",
      "--model",
      "fixture-model",
    ];
    if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
    if (extensionPath !== undefined) arguments_.push("--extension", extensionPath);
    if (variant === "new-session") {
      return {
        arguments: arguments_,
        rpcSteps: [
          responseStep({ type: "get_state", id: commandId(variant, "before") }),
          responseStep({
            type: "new_session",
            id: commandId(variant, "transition"),
            parentSession: "parent.jsonl",
          }),
          responseStep({ type: "get_state", id: commandId(variant, "after") }),
          responseStep({
            type: "prompt",
            id: commandId(variant, "materialize"),
            message: "materialize the parent reference",
          }),
          eventStep({ type: "agent_settled", aborted: false }),
        ],
      };
    }

    const source = join(sandbox.cwd, `${variant}.jsonl`);
    const fixture = await sessionHistoryFixture(fixtures);
    await fixture.materializeSessionHistory({
      endpoint: cell.endpoint,
      scenarioId: "C04-05",
      variant,
      cwd: sandbox.cwd,
      path: source,
    });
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
    if (["fork-before-entry", "fork-at-entry"].includes(variant)) {
      commands.push({ type: "get_entries", id: commandId(variant, "entries") });
    }
    if (variant === "fork-before-entry") {
      commands.push({
        type: "prompt",
        id: commandId(variant, "materialize"),
        message: "materialize the fork parent reference",
      });
    }
    if (variant === "tree-navigation") {
      commands.push(
        { type: "get_tree", id: commandId(variant, "tree-before") },
        cell.endpoint === "legacy-node"
          ? {
              type: "prompt",
              id: commandId(variant, "navigate"),
              message: "/c04-tree branch-a-assistant",
            }
          : {
              type: "navigate_tree",
              id: commandId(variant, "navigate"),
              entryId: "branch-a-assistant",
              summarize: false,
            },
        { type: "get_tree", id: commandId(variant, "tree") },
        { type: "get_entries", id: commandId(variant, "entries") },
      );
    }
    if (variant === "labels") {
      commands.push(
        { type: "get_tree", id: commandId(variant, "tree-before") },
        cell.endpoint === "legacy-node"
          ? {
              type: "prompt",
              id: commandId(variant, "label"),
              message: "/c04-label root-assistant bookmark",
            }
          : {
              type: "set_label",
              id: commandId(variant, "label"),
              entryId: "root-assistant",
              label: "bookmark",
            },
        { type: "get_tree", id: commandId(variant, "tree") },
        { type: "get_entries", id: commandId(variant, "entries") },
      );
    }
    if (variant === "session-naming") {
      commands.push(
        {
          type: "set_session_name",
          id: commandId(variant, "name"),
          name: "  release checkpoint  ",
        },
        { type: "get_state", id: commandId(variant, "after") },
      );
    }
    const steps = commands.map(responseStep);
    if (variant === "fork-before-entry") {
      steps.push(eventStep({ type: "agent_settled", aborted: false }));
    }
    return { arguments: arguments_, rpcSteps: steps };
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
  "new-session": ["before", "transition", "after", "materialize"],
  "resume-session": ["before", "resume", "after"],
  "fork-before-entry": ["resume", "before", "transition", "after", "entries", "materialize"],
  "fork-at-entry": ["resume", "before", "transition", "after", "entries"],
  "tree-navigation": ["resume", "tree-before", "navigate", "tree", "entries"],
  labels: ["resume", "tree-before", "label", "tree", "entries"],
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

function semanticLeafId(entries, leafId) {
  const byId = new Map(entries.map((entry) => [entry?.id, entry]));
  let entry = byId.get(leafId);
  while (entry !== undefined && entry.type !== "message") {
    entry = byId.get(entry.parentId);
  }
  return entry?.id ?? null;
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

async function persistedHeader(path) {
  if (typeof path !== "string" || path.length === 0) return undefined;
  try {
    const line = (await readFile(path, "utf8")).split(/\r?\n/u).find(Boolean);
    return line === undefined ? undefined : JSON.parse(line);
  } catch {
    return undefined;
  }
}

function parentReference(header) {
  return header?.parentSession ??
    header?.metadata?.["pi.coding-agent.parentSession"] ??
    null;
}

function parentProvenance(header, before, variant) {
  const reference = parentReference(header);
  if (variant === "new-session") return reference;
  if (
    reference === before?.sessionFile ||
    header?.parentSessionId === before?.sessionId
  ) {
    return "source-session";
  }
  return null;
}

export async function projectNavigation(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const responses = variant === null ? [] : commandResponses(records, variant);
  const before = variant === null ? undefined : response(records, variant, "before")?.data;
  const after = variant === null ? undefined : response(records, variant, "after")?.data;
  const entriesData = variant === null ? undefined : response(records, variant, "entries")?.data;
  const entries = entriesData?.entries ?? [];
  const treeBefore = variant === null
    ? []
    : response(records, variant, "tree-before")?.data?.tree ?? [];
  const reportedLeafBefore = variant === null
    ? null
    : response(records, variant, "tree-before")?.data?.leafId ?? null;
  const tree = variant === null ? [] : response(records, variant, "tree")?.data?.tree ?? [];
  const reportedActiveLeaf = variant === null
    ? null
    : response(records, variant, "tree")?.data?.leafId ?? entriesData?.leafId ?? null;
  const nodesBefore = flattenTree(treeBefore);
  const nodes = flattenTree(tree);
  const leafBefore = semanticLeafId(nodesBefore.map((node) => node.entry), reportedLeafBefore);
  const activeLeaf = semanticLeafId(
    [...nodes.map((node) => node.entry), ...entries],
    reportedActiveLeaf,
  );
  const branchRoot = nodes.find((node) => node.entry?.id === "root-assistant");
  const leafText = nodes
    .map((node) => messageText(node.entry))
    .find((text) => text === "branch b answer") ?? null;
  const transitionResponse = variant === null
    ? undefined
    : response(records, variant, "transition") ?? response(records, variant, "resume");
  const header = await persistedHeader(after?.sessionFile);
  const parent = parentProvenance(header, before, variant);
  const sourceEntryIds = entries
    .filter((entry) => entry.type === "message")
    .map((entry) => entry.id);
  const complete = variant !== null && completeSuccessfulResponses(records, variant);
  const transitionChanged = before !== undefined && after !== undefined
    ? before.sessionId !== after.sessionId || before.sessionFile !== after.sessionFile
    : transitionResponse?.success === true;
  const semanticComplete = variant === "tree-navigation"
    ? leafBefore === "branch-b-assistant" &&
      activeLeaf === "branch-a-assistant" &&
      branchRoot?.children?.length === 2 &&
      leafText === "branch b answer"
    : variant === "labels"
      ? !nodesBefore.some((node) => node.label === "bookmark") &&
        nodes.some((node) => node.entry?.id === "root-assistant" && node.label === "bookmark")
      : variant === "session-naming"
        ? after?.sessionName === "release checkpoint"
        : variant === "fork-before-entry"
          ? transitionChanged &&
            sourceEntryIds.length === 0 &&
            activeLeaf === null &&
            parent === "source-session"
          : variant === "fork-at-entry"
            ? transitionChanged &&
              sourceEntryIds.join("\0") === [
                "root-user",
                "root-assistant",
                "branch-b-user",
                "branch-b-assistant",
              ].join("\0") &&
              activeLeaf === "branch-b-assistant" &&
              parent === "source-session"
            : variant === "new-session"
              ? transitionChanged && parent === "parent.jsonl"
              : transitionChanged && typeof after?.sessionFile === "string";
  const sessionPath = typeof after?.sessionFile !== "string"
    ? null
    : ["new-session", "fork-before-entry", "fork-at-entry"].includes(variant)
      ? "<generated-session>.jsonl"
      : basename(after.sessionFile);
  return {
    variant,
    succeeded: result.outcome?.status === "exited" &&
      result.outcome?.exitCode === 0 &&
      complete &&
      responses.length === requiredOperations[variant]?.length &&
      semanticComplete,
    transition: {
      reason: complete ? transitionResponse?.command ?? null : null,
      changed: complete && transitionChanged,
      path: sessionPath,
      parent: complete ? parent : null,
      text: transitionResponse?.data?.text ?? null,
    },
    lane: {
      sourceEntryIds,
      activeLeaf,
    },
    tree: {
      previousLeaf: leafBefore,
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
