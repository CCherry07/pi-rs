import { fileURLToPath } from "node:url";

import { detectProtocolLeak } from "../drivers/frontend.mjs";

const VARIANTS = new Set([
  "print-final-output",
  "print-error-output",
]);

const FINAL_TEXT = "C09_01_PRINT_FINAL_TEXT_ONLY";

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

export async function preparePrintFrontend({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C09-01 variant ${cell.variantId}`);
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

  if (cell.variantId === "print-final-output") {
    provider.awaitRequest(0).then(
      () => provider.release(0, {
        frames: providerFixture.completionFrames([FINAL_TEXT]),
      }),
      () => {},
    );
  } else {
    provider.awaitRequest(0).then(
      () => provider.release(0, {
        status: 500,
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ error: { message: "C09_01_PROVIDER_FAILURE", type: "server_error" } }),
      }),
      () => {},
    );
  }

  const args = ["--no-session", "--no-approve", "--no-extensions", "--no-mcp"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }
  args.push(`Run C09-01 ${cell.variantId}.`);

  return { arguments: args };
}

export async function projectPrintFrontend(result) {
  const stdout = String(result.stdout ?? "").trim();
  const stderr = String(result.stderr ?? "").trim();
  const combined = `${stdout}\n${stderr}`.trim();
  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    exitCode: result.outcome?.exitCode ?? null,
    finalTextMatched: stdout === FINAL_TEXT,
    protocolLeakedOnStdout: detectProtocolLeak(stdout),
    hasErrorOutput: combined.length > 0,
  };
}

export const C09_01 = {
  id: "C09-01",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C09-01 variant ${cell.variantId}`);
    }
    return {
      id: `C09-01-${cell.variantId}`,
      cell,
      mode: "print",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "preparePrintFrontend",
      projectorExport: "projectPrintFrontend",
      arguments: [],
    };
  },
};
