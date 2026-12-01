const variants = new Set([
  "fake-oauth",
  "anthropic-messages",
  "openai-chat-completions",
  "openai-responses",
  "google-generate-content",
  "aws-bedrock-eventstream",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c05-04:${variant}:${operation}`;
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

async function familyFixture(fixtures) {
  const supplied = fixtures?.["provider-families"];
  if (typeof supplied?.startProviderFamilyServer === "function") return supplied;
  return import(new URL("../fixtures/provider-families.mjs", import.meta.url));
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

function providerConfigForVariant(variant, origin, secrets) {
  if (variant === "fake-oauth") {
    return {
      providerId: "fixture-oauth",
      config: {
        baseUrl: `${origin}/v1`,
        api: "openai-completions",
        models: [{ id: "family-model", name: "OAuth Model", contextWindow: 32_000, maxTokens: 1_024 }],
      },
      auth: {
        "fixture-oauth": {
          type: "oauth",
          access: secrets["fake-oauth"].access,
          refresh: secrets["fake-oauth"].refresh,
          expires: 4_102_444_800_000,
        },
      },
      environment: {},
      secretMarkers: [secrets["fake-oauth"].access, secrets["fake-oauth"].refresh],
    };
  }
  if (variant === "anthropic-messages") {
    return {
      providerId: "fixture-anthropic",
      config: {
        baseUrl: origin,
        api: "anthropic-messages",
        apiKey: secrets["anthropic-messages"].key,
        models: [{ id: "family-model", name: "Anthropic Model", contextWindow: 32_000, maxTokens: 1_024 }],
      },
      auth: null,
      environment: {},
      secretMarkers: [secrets["anthropic-messages"].key],
    };
  }
  if (variant === "openai-chat-completions") {
    return {
      providerId: "fixture-openai-chat",
      config: {
        baseUrl: `${origin}/v1`,
        api: "openai-completions",
        apiKey: secrets["openai-chat-completions"].key,
        models: [{ id: "family-model", name: "OpenAI Chat Model", contextWindow: 32_000, maxTokens: 1_024 }],
      },
      auth: null,
      environment: {},
      secretMarkers: [secrets["openai-chat-completions"].key],
    };
  }
  if (variant === "openai-responses") {
    return {
      providerId: "fixture-openai-resp",
      config: {
        baseUrl: `${origin}/v1`,
        api: "openai-responses",
        apiKey: secrets["openai-responses"].key,
        models: [{ id: "family-model", name: "OpenAI Responses Model", contextWindow: 32_000, maxTokens: 1_024 }],
      },
      auth: null,
      environment: {},
      secretMarkers: [secrets["openai-responses"].key],
    };
  }
  if (variant === "google-generate-content") {
    return {
      providerId: "fixture-google",
      config: {
        baseUrl: `${origin}/v1beta`,
        api: "google-generative-ai",
        apiKey: secrets["google-generate-content"].key,
        models: [{ id: "family-model", name: "Google Model", contextWindow: 32_000, maxTokens: 1_024 }],
      },
      auth: null,
      environment: {},
      secretMarkers: [secrets["google-generate-content"].key],
    };
  }
  return {
    providerId: "fixture-bedrock",
    config: {
      baseUrl: origin,
      api: "bedrock-converse-stream",
      apiKey: secrets["aws-bedrock-eventstream"].key,
      models: [{ id: "family-model", name: "Bedrock Model", contextWindow: 32_000, maxTokens: 1_024 }],
    },
    auth: null,
    environment: {
      AWS_REGION: "us-east-1",
      AWS_BEARER_TOKEN_BEDROCK: secrets["aws-bedrock-eventstream"].key,
    },
    secretMarkers: [secrets["aws-bedrock-eventstream"].key],
  };
}

export async function prepareProviderFamily({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C05-04 variant ${cell.variantId}`);
  }
  const family = await familyFixture(fixtures);
  const catalog = await catalogFixture(fixtures);
  const server = await family.startProviderFamilyServer(cell.variantId);
  registry.registerCloseable(server);

  const spec = providerConfigForVariant(cell.variantId, server.origin, family.FAMILY_SECRETS);
  await catalog.writeModelsCatalog(sandbox.agentDir, { [spec.providerId]: spec.config });
  if (spec.auth !== null) {
    await catalog.writeAuthStorage(sandbox.agentDir, spec.auth);
  }
  await catalog.writePrioritySettings(sandbox.agentDir, {
    defaultProvider: spec.providerId,
    defaultModel: "family-model",
  });

  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--provider",
    spec.providerId,
    "--model",
    "family-model",
    "--no-approve",
  ];
  if (cell.endpoint === "legacy-node") {
    arguments_.push("--agent-dir", sandbox.agentDir);
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    server,
    secretMarkers: spec.secretMarkers,
  });

  return {
    arguments: arguments_,
    environment: spec.environment,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Test wire family ${cell.variantId}.`,
      }),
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
  const id = records.find((record) => record.id?.startsWith("c05-04:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function messageText(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((block) => block?.type === "text" && typeof block.text === "string")
    .map((block) => block.text)
    .join("");
}

export async function projectProviderFamily(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const requests = stored?.server?.requests() ?? [];
  const assistantEnd = [...records]
    .reverse()
    .find((record) => record.type === "message_end" && record.message?.role === "assistant");
  const text = messageText(assistantEnd?.message?.content);
  const stopReason = assistantEnd?.message?.stopReason ?? null;
  const combinedOutput = `${result.stdout ?? ""}\n${result.stderr ?? ""}`;
  const secretLeakedInOutput = (stored?.secretMarkers ?? []).some((marker) =>
    combinedOutput.includes(marker),
  );
  const schemaValid = requests.length === 1 && requests[0].schemaValid === true;
  const authValid = requests.length === 1 && requests[0].authValid === true;
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;

  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      schemaValid &&
      authValid &&
      !secretLeakedInOutput &&
      text === `family-${variant}-ok` &&
      stopReason === "stop",
    text,
    stopReason,
    schemaValid,
    authValid,
    secretLeakedInOutput,
  };
}

export const C05_04 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C05-04 variant ${cell.variantId}`);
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
        contract: "strict request/header/SSE projection across all five protocol families and fake OAuth",
      },
      regressionReference: "plugins/providers/pi-plugin-models/src/provider.rs",
      prepareExport: "prepareProviderFamily",
      projectorExport: "projectProviderFamily",
    };
  },
};
