import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const SECRET_MARKER = "C07_SECRET_MARKER_DO_NOT_LEAK_9f8e7d";

const VARIANTS = new Set([
  "rpc-eof-callback-cleanup",
  "process-exit-callback-cleanup",
  "secret-safe-diagnostics",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c07-05:${variant}:${operation}`;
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
    typeof supplied?.completionFrames === "function" &&
    typeof supplied?.toolCallFrames === "function"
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

async function extensionFixture(fixtures) {
  const supplied = fixtures?.["javascript-extensions"];
  if (
    typeof supplied?.ExtensionControlServer?.start === "function" &&
    supplied?.EXTENSION_FIXTURES?.lifecycle
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/javascript-extensions.mjs", import.meta.url));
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

function findVariant(records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c07-05:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

export async function prepareExtensionExitCleanup({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C07-05 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const extFixture = await extensionFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const control = await extFixture.ExtensionControlServer.start();
  registry.registerCloseable(control);

  await catalog.writeModelsCatalog(sandbox.agentDir, {
    fixture: {
      baseUrl: provider.baseUrl,
      api: "openai-completions",
      apiKey: "${PI_C07_SECRET_TOKEN}",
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

  const environment = {
    PI_CONFORMANCE_CONTROL_URL: control.baseUrl,
    PI_C07_GEN_TAG: `c07-05-${cell.variantId}`,
    PI_C07_SECRET_TOKEN: SECRET_MARKER,
  };

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    control,
    variant: cell.variantId,
  });

  if (
    cell.variantId === "rpc-eof-callback-cleanup" ||
    cell.variantId === "process-exit-callback-cleanup"
  ) {
    const gateName = cell.variantId === "rpc-eof-callback-cleanup" ? "eof-hold" : "term-hold";
    args.push("-e", extFixture.EXTENSION_FIXTURES.lifecycle);
    return {
      arguments: args,
      environment,
      timeoutMs: 15_000,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "hold"),
          message: `Hold callback at ${gateName}.`,
        }),
        {
          control: async (child) => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: `call-${gateName}`,
                  name: "c07_lifecycle_tool",
                  arguments: { gate: gateName },
                },
              ]),
            });
            await control.awaitGateWaiter(gateName);
            if (cell.variantId === "rpc-eof-callback-cleanup") {
              if (child.stdin && !child.stdin.destroyed) {
                child.stdin.end();
              }
            } else {
              child.kill("SIGTERM");
            }
          },
        },
      ],
    };
  }

  // secret-safe-diagnostics: extension triggers a hook/validation diagnostic while
  // SECRET_MARKER is present in provider auth/env; verify no output leaks SECRET_MARKER.
  const diagExtPath = join(sandbox.agentDir, "c07-secret-diag-ext.ts");
  await writeFile(
    diagExtPath,
    [
      "export default function (pi: any) {",
      '  pi.on("before_agent_start", async () => {',
      '    throw new Error("C07 diagnostic failure without secrets");',
      "  });",
      "}",
      "",
    ].join("\n"),
    "utf8",
  );
  args.push("-e", diagExtPath);

  return {
    arguments: args,
    environment,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "diag"),
        message: "Run diagnostic turn with secret env configured.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(["diag-ok"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectExtensionExitCleanup(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const controlEvents = evidence ? evidence.control.events : [];
  const rawCombined = `${result.stdout ?? ""}\n${result.stderr ?? ""}`;
  const outcome = result.outcome ?? {};
  const timedOut = outcome.status === "timed-out";
  const terminatedCleanly =
    outcome.status === "exited" ||
    (outcome.status === "signaled" && (outcome.signal === "SIGTERM" || outcome.signal === "SIGINT"));

  return {
    succeeded: outcome.status === "exited" && outcome.exitCode === 0,
    timedOut,
    terminatedCleanly,
    callbackEnteredBeforeShutdown: controlEvents.some(
      (e) => e.callback === "c07_lifecycle_tool" && e.phase === "enter",
    ),
    secretMarkerLeaked: rawCombined.includes(SECRET_MARKER),
  };
}

export const C07_05 = {
  id: "C07-05",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C07-05 variant ${cell.variantId}`);
    }
    return {
      id: `C07-05-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareExtensionExitCleanup",
      projectorExport: "projectExtensionExitCleanup",
      arguments: [],
    };
  },
};
