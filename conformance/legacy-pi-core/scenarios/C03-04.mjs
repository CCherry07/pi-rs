import { createHash } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";

const variants = new Set(["image-input", "tool-result-image-normalization"]);
const journeyEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function responseStep(command) {
  return {
    send: command,
    waitFor: { type: "response", id: command.id, command: command.type, success: true },
  };
}

function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

function imageData(value) {
  const matches = [];
  const visit = (current) => {
    if (typeof current === "string") {
      const match = /^data:([^;,]+);base64,(.+)$/u.exec(current);
      if (match) matches.push({ mimeType: match[1], data: match[2] });
    } else if (Array.isArray(current)) {
      current.forEach(visit);
    } else if (current && typeof current === "object") {
      Object.values(current).forEach(visit);
    }
  };
  visit(value);
  return matches;
}

function pngDimensions(bytes) {
  if (
    bytes.length < 24 ||
    !bytes.subarray(0, 8).equals(Buffer.from("89504e470d0a1a0a", "hex")) ||
    bytes.subarray(12, 16).toString("ascii") !== "IHDR"
  ) {
    return null;
  }
  return { width: bytes.readUInt32BE(16), height: bytes.readUInt32BE(20) };
}

function outputRecords(result) {
  return String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

export async function prepareImageJourney({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-04 variant ${cell.variantId}`);
  const providerApi = fixtures?.["provider-script"];
  const codingTools = fixtures?.["coding-tools"];
  if (
    typeof providerApi?.ScriptedTurnServer?.start !== "function" ||
    typeof providerApi?.configureScriptedProvider !== "function" ||
    typeof providerApi?.toolCallFrames !== "function" ||
    typeof providerApi?.completionFrames !== "function"
  ) {
    throw new TypeError("C03-04 requires the provider-script fixture");
  }
  if (typeof codingTools?.imagePlan !== "function") {
    throw new TypeError("C03-04 requires the coding-tools image fixture");
  }
  const plan = codingTools.imagePlan();
  const original = await readFile(plan.imagePath);
  const provider = await providerApi.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const evidence = {
    provider,
    plan,
    originalSha256: sha256(original),
    originalBytes: original.length,
    releaseError: null,
    releasePromise: null,
  };
  journeyEvidence.set(evidenceKey(cell.endpoint, cell.variantId), evidence);
  const arguments_ = await providerApi.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  });

  if (cell.variantId === "image-input") {
    evidence.releasePromise = (async () => {
      await provider.awaitRequest(0);
      await provider.release(0, {
        frames: providerApi.completionFrames(["image input complete"]),
      });
    })().catch((error) => {
      evidence.releaseError = error instanceof Error ? error.message : String(error);
    });
    return {
      arguments: [...arguments_, `@${plan.imagePath}`, "Describe the attached image."],
    };
  }

  await writeFile(join(sandbox.agentDir, "mcp.json"), JSON.stringify({
    mcpServers: {
      images: {
        type: "stdio",
        command: process.execPath,
        args: [plan.toolServerPath, "--image-tool-server"],
        env: { PI_CONFORMANCE_IMAGE_PATH: plan.imagePath },
        exposure: "direct",
      },
    },
  }));
  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: "c03-04:tool-result-image-normalization:prompt",
        message: "Call the image fixture tool.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerApi.toolCallFrames([{
              id: "c03-image",
              name: "mcp__images__raw_image",
              arguments: {},
            }]),
          });
        },
      },
      {
        control: async () => {
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerApi.completionFrames(["image tool journey complete"]),
          });
        },
      },
      { waitFor: { type: "agent_settled", aborted: false } },
    ],
  };
}

export async function projectImageJourney(result) {
  const variant = result.cell?.variantId ?? (result.mode === "print"
    ? "image-input"
    : "tool-result-image-normalization");
  const stored = journeyEvidence.get(evidenceKey(result.endpoint, variant));
  await stored?.releasePromise;
  const history = Array.isArray(result.providerHistory)
    ? result.providerHistory
    : stored?.provider.history() ?? [];
  const images = history.flatMap(({ body }) => imageData(body));
  const normalized = images.at(-1);
  const normalizedBytes = normalized ? Buffer.from(normalized.data, "base64") : Buffer.alloc(0);
  const dimensions = pngDimensions(normalizedBytes);
  const expectedDimensions = stored?.plan.normalizedDimensions ?? { width: 1_000, height: 2_000 };
  const expectedHint = "[Image: original 2400x4800, displayed at 1000x2000. Multiply coordinates by 2.40 to map to original image.]";
  const requestText = history
    .flatMap(({ body }) => body?.messages ?? [])
    .map((message) => typeof message?.content === "string"
      ? message.content
      : JSON.stringify(message?.content ?? ""))
    .join("\n");
  const records = result.mode === "rpc" ? outputRecords(result) : [];
  const toolResult = records.find(
    (record) => record.type === "message_end" && record.message?.role === "toolResult",
  )?.message;
  const durableToolResult = records
    .filter((record) => record.type === "agent_end")
    .flatMap((record) => record.messages ?? [])
    .find((message) => message?.role === "toolResult");
  const structuredContent = toolResult?.structuredContent ?? durableToolResult?.structuredContent ?? null;
  const toolBlocks = toolResult?.content ?? [];
  const toolImage = toolBlocks.find((block) => block?.type === "image");
  const toolText = toolBlocks
    .filter((block) => block?.type === "text")
    .map((block) => block.text)
    .join("\n");
  const toolOrder = toolBlocks.map((block) => block?.type ?? null);
  const settled = records.filter((record) => record.type === "agent_settled");
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const commonMatches = stored?.releaseError === null &&
    stored?.originalSha256 === stored?.plan.originalSha256 &&
    normalized?.mimeType === "image/png" &&
    dimensions?.width === expectedDimensions.width &&
    dimensions?.height === expectedDimensions.height &&
    sha256(normalizedBytes) !== stored?.originalSha256;
  const contractMatches = variant === "image-input"
    ? history.length === 1 && images.length === 1 && requestText.includes(expectedHint)
    : history.length === 2 &&
      images.length === 1 &&
      toolOrder.join(",") === "text,image,text,text" &&
      toolText.includes("before-image") &&
      toolText.includes(expectedHint) &&
      toolText.includes("after-image") &&
      toolImage?.mimeType === normalized?.mimeType &&
      toolImage?.data === normalized?.data &&
      settled.length === 1 &&
      settled[0].aborted === false;
  return {
    variant,
    succeeded: healthy && commonMatches && contractMatches,
    original: {
      sha256: stored?.originalSha256 ?? null,
      bytes: stored?.originalBytes ?? null,
      dimensions: stored?.plan.originalDimensions ?? null,
    },
    normalized: {
      sha256: normalized ? sha256(normalizedBytes) : null,
      bytes: normalizedBytes.length,
      mimeType: normalized?.mimeType ?? null,
      dimensions,
      hintPresent: requestText.includes(expectedHint) || toolText.includes(expectedHint),
    },
    toolResult: {
      order: toolOrder,
      structuredContent,
    },
    provider: {
      requestCount: history.length,
      requests: history,
    },
    terminal: {
      settled: settled.length,
      aborted: settled.at(-1)?.aborted ?? null,
    },
    releaseError: stored?.releaseError ?? null,
    events: records,
  };
}

export const C03_04 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-04 variant ${cell.variantId}`);
    return {
      cell,
      mode: cell.variantId === "image-input" ? "print" : "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 8 * 1024 * 1024,
      normalizers: ["temp-paths", "timestamps"],
      normalizerContext: {},
      comparisonContract: { contract: "image input and tool-result image normalization" },
      regressionReference: "crates/pi-media/tests/images.rs",
      prepareExport: "prepareImageJourney",
      projectorExport: "projectImageJourney",
    };
  },
};
