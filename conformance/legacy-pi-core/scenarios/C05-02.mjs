const variants = new Set([
  "models-json-custom-routing",
  "environment-fake-credentials",
  "stored-fake-credentials",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c05-02:${variant}:${operation}`;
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
    typeof supplied?.writeAuthStorage === "function" &&
    typeof supplied?.writePrioritySettings === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/model-catalog.mjs", import.meta.url));
}

export async function prepareModelRouting({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C05-02 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);

  const origin = new URL(provider.baseUrl).origin;
  const environment = {};
  let secretMarker = null;

  if (cell.variantId === "models-json-custom-routing") {
    await catalog.writeModelsCatalog(sandbox.agentDir, {
      fixture: {
        baseUrl: `${origin}/custom-route/v1`,
        api: "openai-completions",
        apiKey: "fixture-route-key",
        headers: { [catalog.CUSTOM_ROUTE_HEADER]: catalog.CUSTOM_ROUTE_VALUE },
        models: [{
          id: "routed-model",
          name: "Routed Model",
          contextWindow: 32_000,
          maxTokens: 1_024,
        }],
      },
    });
  } else if (cell.variantId === "environment-fake-credentials") {
    secretMarker = catalog.ENV_CREDENTIAL_VALUE;
    environment[catalog.ENV_CREDENTIAL_NAME] = catalog.ENV_CREDENTIAL_VALUE;
    await catalog.writeModelsCatalog(sandbox.agentDir, {
      fixture: {
        baseUrl: provider.baseUrl,
        api: "openai-completions",
        apiKey: `\${${catalog.ENV_CREDENTIAL_NAME}}`,
        models: [{
          id: "routed-model",
          name: "Env Credential Model",
          contextWindow: 32_000,
          maxTokens: 1_024,
        }],
      },
    });
  } else {
    secretMarker = catalog.STORED_CREDENTIAL_VALUE;
    await catalog.writeAuthStorage(sandbox.agentDir, {
      fixture: {
        type: "api_key",
        key: catalog.STORED_CREDENTIAL_VALUE,
      },
    });
    await catalog.writeModelsCatalog(sandbox.agentDir, {
      fixture: {
        baseUrl: provider.baseUrl,
        api: "openai-completions",
        models: [{
          id: "routed-model",
          name: "Stored Credential Model",
          contextWindow: 32_000,
          maxTokens: 1_024,
        }],
      },
    });
  }

  await catalog.writePrioritySettings(sandbox.agentDir, {
    defaultProvider: "fixture",
    defaultModel: "routed-model",
  });

  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--provider",
    "fixture",
    "--model",
    "routed-model",
    "--no-approve",
  ];
  if (cell.endpoint === "legacy-node") {
    arguments_.push("--agent-dir", sandbox.agentDir);
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    secretMarker,
    customHeader: catalog.CUSTOM_ROUTE_HEADER,
    customValue: catalog.CUSTOM_ROUTE_VALUE,
  });

  return {
    arguments: arguments_,
    environment,
    rpcSteps: [
      responseStep({ type: "get_state", id: commandId(cell.variantId, "state") }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Verify routing ${cell.variantId}.`,
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames([`routing-${cell.variantId}-ok`]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c05-02:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

export async function projectModelRouting(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];
  const request = history[0];
  const headers = request?.headers ?? {};
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const combinedOutput = `${result.stdout ?? ""}\n${result.stderr ?? ""}`;
  const credentialLeakedInOutput = typeof stored?.secretMarker === "string" &&
    combinedOutput.includes(stored.secretMarker);

  const customRouteMatched = variant !== "models-json-custom-routing" || (
    request?.url === "/custom-route/v1/chat/completions" &&
    headers[stored?.customHeader] === stored?.customValue
  );
  const credentialMatched = variant === "models-json-custom-routing" || (
    typeof stored?.secretMarker === "string" &&
    headers.authorization === `Bearer ${stored.secretMarker}`
  );

  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      history.length === 1 &&
      request?.body?.model === "routed-model" &&
      customRouteMatched &&
      credentialMatched &&
      !credentialLeakedInOutput,
    requestPath: request?.url ?? null,
    customHeaderMatched: variant === "models-json-custom-routing" ? customRouteMatched : null,
    credentialAuthorized: credentialMatched,
    credentialLeakedInOutput,
  };
}

export const C05_02 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C05-02 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 512 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: {
        contract: "models.json custom routing, request-time env credentials, and stored credentials without leakage",
      },
      regressionReference: "plugins/providers/pi-plugin-models/src/config.rs",
      prepareExport: "prepareModelRouting",
      projectorExport: "projectModelRouting",
    };
  },
};
