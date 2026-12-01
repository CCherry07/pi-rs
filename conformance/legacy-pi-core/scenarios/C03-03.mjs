import { createHash } from "node:crypto";
import { writeFile } from "node:fs/promises";

const variants = new Set([
  "shell-stream",
  "shell-exit",
  "shell-timeout",
  "shell-cancel",
  "descendant-cleanup",
  "powershell",
]);
const journeyEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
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

export async function prepareShellJourney({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-03 variant ${cell.variantId}`);
  const providerApi = fixtures?.["provider-script"];
  const shellTree = fixtures?.["shell-tree"];
  if (
    typeof providerApi?.ScriptedTurnServer?.start !== "function" ||
    typeof providerApi?.configureScriptedProvider !== "function" ||
    typeof providerApi?.toolCallFrames !== "function" ||
    typeof providerApi?.completionFrames !== "function"
  ) {
    throw new TypeError("C03-03 requires the provider-script fixture");
  }
  if (
    typeof shellTree?.shellPlan !== "function" ||
    typeof shellTree?.awaitFile !== "function" ||
    typeof shellTree?.awaitPid !== "function" ||
    typeof shellTree?.awaitProcessExit !== "function"
  ) {
    throw new TypeError("C03-03 requires the shell-tree fixture");
  }
  const provider = await providerApi.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const plan = await shellTree.shellPlan({ sandbox, variantId: cell.variantId });
  const evidence = { provider, plan, descendantPid: null, descendantAlive: null };
  journeyEvidence.set(evidenceKey(cell.endpoint, cell.variantId), evidence);
  const arguments_ = await providerApi.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  });
  const steps = [
    responseStep({
      type: "prompt",
      id: `c03-03:${cell.variantId}:prompt`,
      message: "Run the scripted shell journey.",
    }),
    {
      control: async () => {
        await provider.awaitRequest(0);
        await provider.release(0, { frames: providerApi.toolCallFrames(plan.calls) });
      },
    },
  ];
  if (cell.variantId === "descendant-cleanup") {
    steps.push({
      control: async () => {
        evidence.descendantPid = await shellTree.awaitPid(plan.pidFile);
      },
    });
  }
  if (["shell-stream", "shell-cancel"].includes(cell.variantId)) {
    steps.push({ control: () => shellTree.awaitFile(plan.readyFile) });
  }
  if (cell.variantId === "shell-stream") {
    steps.push({ control: () => writeFile(plan.barrier, "go\n") });
  }
  const cancelled = cell.variantId === "shell-cancel" || cell.variantId === "descendant-cleanup";
  if (cancelled) {
    steps.push(responseStep({
      type: "abort",
      id: `c03-03:${cell.variantId}:abort`,
    }));
    steps.push({ waitFor: { type: "agent_settled", aborted: true } });
    if (cell.variantId === "descendant-cleanup") {
      steps.push({
        control: async () => {
          await shellTree.awaitProcessExit(evidence.descendantPid);
          evidence.descendantAlive = shellTree.processAlive(evidence.descendantPid);
        },
      });
    }
  } else {
    steps.push({
      control: async () => {
        await provider.awaitRequest(1);
        await provider.release(1, {
          frames: providerApi.completionFrames(["shell journey complete"]),
        });
      },
    });
    steps.push({ waitFor: { type: "agent_settled", aborted: false } });
  }
  return { arguments: arguments_, rpcSteps: steps };
}

function outputRecords(result) {
  return String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function contentText(content) {
  if (!Array.isArray(content)) return "";
  return content
    .filter((block) => block?.type === "text")
    .map((block) => block.text)
    .join("\n");
}

export function projectShellJourney(result) {
  const records = outputRecords(result);
  const id = records.find((record) => record.id?.startsWith("c03-03:"))?.id;
  const variant = typeof id === "string" ? id.split(":", 3)[1] : null;
  const updates = records.filter((record) => record.type === "tool_execution_update");
  const toolResult = records.find(
    (record) => record.type === "message_end" && record.message?.role === "toolResult",
  )?.message;
  const updateText = updates
    .map((record) => contentText(record.partialResult?.content ?? record.content))
    .filter(Boolean)
    .at(-1) ?? "";
  const resultText = contentText(toolResult?.content);
  const cancelled = variant === "shell-cancel" || variant === "descendant-cleanup";
  const visibleOutput = cancelled && updateText && resultText
    ? `${updateText}\n\n${resultText}`
    : resultText || updateText;
  const toolEnd = records.find((record) => record.type === "tool_execution_end");
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const stored = journeyEvidence.get(evidenceKey(result.endpoint, variant));
  const history = Array.isArray(result.providerHistory)
    ? result.providerHistory
    : stored?.provider.history() ?? [];
  const shellEvidence = result.shellEvidence ?? stored;
  let contractMatches = false;
  if (variant === "shell-stream") {
    contractMatches = updates.length > 0 && /alpha[\s\S]*beta/u.test(visibleOutput) && toolEnd?.isError === false;
  } else if (variant === "shell-exit") {
    contractMatches = /failure-output/u.test(visibleOutput) && /code 7/u.test(visibleOutput) && toolEnd?.isError === true;
  } else if (variant === "shell-timeout") {
    contractMatches = /before-timeout/u.test(visibleOutput) && /timed out/u.test(visibleOutput) && toolEnd?.isError === true;
  } else if (variant === "shell-cancel") {
    contractMatches = /before-cancel/u.test(visibleOutput) && toolEnd?.isError === true;
  } else if (variant === "descendant-cleanup") {
    contractMatches = /descendant-started/u.test(visibleOutput) &&
      toolEnd?.isError === true &&
      Number.isSafeInteger(shellEvidence?.descendantPid) &&
      shellEvidence?.descendantAlive === false;
  } else if (variant === "powershell") {
    contractMatches = /powershell-ok/u.test(visibleOutput) && toolEnd?.isError === false;
  }
  const terminalMatches = agentEnds.length === 1 &&
    agentEnds[0].willRetry === false &&
    settled.length === 1 &&
    settled[0].aborted === cancelled;
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      contractMatches &&
      history.length === (cancelled ? 1 : 2) &&
      terminalMatches,
    stream: {
      updateCount: updates.length,
      updates,
    },
    output: {
      text: visibleOutput,
      sha256: createHash("sha256").update(visibleOutput).digest("hex"),
      details: toolResult?.details ?? null,
      isError: toolResult?.isError ?? toolEnd?.isError ?? null,
    },
    process: {
      descendantPid: shellEvidence?.descendantPid ?? null,
      descendantAlive: shellEvidence?.descendantAlive ?? null,
    },
    provider: {
      requestCount: history.length,
      requests: history,
    },
    terminal: {
      agentEnds: agentEnds.length,
      settled: settled.length,
      aborted: settled.at(-1)?.aborted ?? null,
    },
    events: records,
  };
}

export const C03_03 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-03 variant ${cell.variantId}`);
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 2 * 1024 * 1024,
      normalizers: ["temp-paths", "timestamps"],
      normalizerContext: {},
      comparisonContract: { contract: "shell execution and process cleanup semantics" },
      regressionReference: "plugins/tools/pi-plugin-bash/src/lib.rs",
      prepareExport: "prepareShellJourney",
      projectorExport: "projectShellJourney",
    };
  },
};
