import { z } from "zod";

import type { StreamUpdate } from "../protocol/extension.js";
import type { NativeExtensionContext } from "../protocol/native-types.js";
import { isRecord, parseWithSchema } from "../shared/validation.js";

const jsonObjectSchema = z.looseObject({});
const callableSchema = z.custom<(...arguments_: never[]) => unknown>(
  (value) => typeof value === "function",
  "expected a function",
);

function callDynamic(callback: unknown, thisArgument: unknown, arguments_: readonly unknown[]): unknown {
  if (typeof callback !== "function") throw new Error("dynamic callback is not callable");
  return Reflect.apply(callback, thisArgument, arguments_);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

const providerCostSchema = z.looseObject({
  input: z.number().optional(),
  output: z.number().optional(),
  cacheRead: z.number().optional(),
  cacheWrite: z.number().optional(),
  tiers: z
    .array(
      z.looseObject({
        inputTokensAbove: z.number(),
        input: z.number(),
        output: z.number(),
        cacheRead: z.number(),
        cacheWrite: z.number(),
      }),
    )
    .optional(),
});

export const providerModelSchema = z.looseObject({
  id: z.string().min(1),
  name: z.string().optional(),
  api: z.string().optional(),
  baseUrl: z.string().optional(),
  reasoning: z.boolean().optional(),
  thinkingLevelMap: z.record(z.string(), z.string().nullable()).optional(),
  input: z.array(z.enum(["text", "image"])).optional(),
  cost: providerCostSchema.optional(),
  contextWindow: z.number().int().positive().optional(),
  maxTokens: z.number().int().positive().optional(),
  samplingParams: z.record(z.string(), z.unknown()).optional(),
  headers: z.record(z.string(), z.string()).optional(),
  compat: jsonObjectSchema.optional(),
});

const providerConfigSchema = z.looseObject({
  name: z.string().optional(),
  baseUrl: z.string().optional(),
  apiKey: z.string().optional(),
  api: z.string().optional(),
  headers: z.record(z.string(), z.string()).optional(),
  authHeader: z.boolean().optional(),
  models: z.array(providerModelSchema).optional(),
  streamSimple: callableSchema.optional(),
  refreshModels: callableSchema.optional(),
  oauth: z.unknown().optional(),
});

const SUPPORTED_PROVIDER_CONFIG_KEYS = new Set([
  "name",
  "baseUrl",
  "apiKey",
  "api",
  "headers",
  "authHeader",
  "models",
]);
const KNOWN_PROVIDER_CONFIG_KEYS = new Set([
  ...SUPPORTED_PROVIDER_CONFIG_KEYS,
  "streamSimple",
  "refreshModels",
  "oauth",
]);

const providerOAuthSchema = z.looseObject({
  name: z.string().optional(),
  isSubscription: z.boolean().optional(),
  usesCallbackServer: z.boolean().optional(),
  login: callableSchema.optional(),
  refreshToken: callableSchema.optional(),
  getApiKey: callableSchema.optional(),
  modifyModels: callableSchema.optional(),
});

const providerObjectSchema = z.looseObject({
  id: z.string().min(1),
  name: z.string().optional(),
  baseUrl: z.string().optional(),
  apiKey: z.string().optional(),
  api: z.string().optional(),
  headers: z.record(z.string(), z.string()).optional(),
  authHeader: z.boolean().optional(),
  models: z.array(providerModelSchema).optional(),
  getModels: callableSchema.optional(),
  getAllModels: callableSchema.optional(),
  streamSimple: callableSchema.optional(),
  refreshModels: callableSchema.optional(),
  oauth: providerOAuthSchema.optional(),
  auth: z.unknown().optional(),
});

export type ProviderOAuthCallbacks = z.infer<typeof providerOAuthSchema>;

export interface NormalizedProviderRegistration {
  name: string;
  config: Record<string, unknown>;
  streamSimple?: (...arguments_: never[]) => unknown;
  refreshModels?: (...arguments_: never[]) => unknown;
  oauth?: ProviderOAuthCallbacks;
}

export function normalizeProviderOAuth(value: unknown, path: string): ProviderOAuthCallbacks | undefined {
  if (value === undefined || value === null) return undefined;
  return parseWithSchema(providerOAuthSchema, value, `pi.registerProvider oauth (${path})`);
}

export function normalizeProviderRegistration(
  nameOrProvider: string | Record<string, unknown>,
  value: unknown,
  path: string,
): NormalizedProviderRegistration {
  if (typeof nameOrProvider === "string") {
    if (!nameOrProvider.trim()) throw new Error(`registerProvider requires a non-empty name (${path})`);
    if (value === undefined) throw new Error(`Provider config is required when registering by name (${path})`);
    const parsed = parseWithSchema(providerConfigSchema, value, `pi.registerProvider config (${path})`);
    const unknown = Object.keys(parsed).filter((key) => !KNOWN_PROVIDER_CONFIG_KEYS.has(key));
    if (unknown.length > 0) {
      throw new Error(
        `pi.registerProvider config has unknown field${unknown.length === 1 ? "" : "s"} ${unknown
          .map((key) => JSON.stringify(key))
          .join(", ")} (${path})`,
      );
    }
    const config = Object.fromEntries(
      Object.entries(parsed).filter(([key, entry]) => SUPPORTED_PROVIDER_CONFIG_KEYS.has(key) && entry !== undefined),
    );
    return {
      name: nameOrProvider,
      config,
      streamSimple: parsed.streamSimple,
      refreshModels: parsed.refreshModels,
      oauth: normalizeProviderOAuth(parsed.oauth, path),
    };
  }

  const parsed = parseWithSchema(providerObjectSchema, nameOrProvider, `pi.registerProvider(Provider) (${path})`);
  if (!parsed.id.trim()) throw new Error(`registerProvider requires a non-empty provider id (${path})`);
  let rawModels: unknown[] | undefined = parsed.models;
  if (parsed.getAllModels) {
    const listed = callDynamic(parsed.getAllModels, nameOrProvider, []);
    if (Array.isArray(listed)) rawModels = listed;
  } else if (parsed.getModels) {
    const listed = callDynamic(parsed.getModels, nameOrProvider, []);
    if (Array.isArray(listed)) rawModels = listed;
  }
  const models =
    rawModels === undefined
      ? undefined
      : rawModels.map((entry) => parseWithSchema(providerModelSchema, entry, `pi.registerProvider(Provider) model (${path})`));
  const inferredApi = parsed.api ?? models?.find((model) => typeof model.api === "string")?.api;
  let apiKey = parsed.apiKey;
  let oauth = normalizeProviderOAuth(parsed.oauth, path);
  if (isRecord(parsed.auth)) {
    if (apiKey === undefined && typeof parsed.auth.apiKey === "string") {
      apiKey = parsed.auth.apiKey;
    }
    if (!oauth && ("refreshToken" in parsed.auth || "getApiKey" in parsed.auth || "login" in parsed.auth)) {
      oauth = normalizeProviderOAuth(parsed.auth, path);
    }
  }
  const config: Record<string, unknown> = {
    ...(parsed.name === undefined ? {} : { name: parsed.name }),
    ...(parsed.baseUrl === undefined ? {} : { baseUrl: parsed.baseUrl }),
    ...(apiKey === undefined ? {} : { apiKey }),
    ...(inferredApi === undefined ? {} : { api: inferredApi }),
    ...(parsed.headers === undefined ? {} : { headers: parsed.headers }),
    ...(parsed.authHeader === undefined ? {} : { authHeader: parsed.authHeader }),
    ...(models === undefined ? {} : { models }),
  };
  return {
    name: parsed.id,
    config,
    streamSimple: parsed.streamSimple,
    refreshModels: parsed.refreshModels,
    oauth,
  };
}

function emptyUsage(): Record<string, unknown> {
  return {
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    totalTokens: 0,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
}

function normalizeUsage(value: unknown): Record<string, unknown> {
  if (!isRecord(value)) return emptyUsage();
  const cost = isRecord(value.cost) ? value.cost : {};
  const input = typeof value.input === "number" ? value.input : 0;
  const output = typeof value.output === "number" ? value.output : 0;
  const cacheRead = typeof value.cacheRead === "number" ? value.cacheRead : 0;
  const cacheWrite = typeof value.cacheWrite === "number" ? value.cacheWrite : 0;
  const totalTokens = typeof value.totalTokens === "number" ? value.totalTokens : input + output + cacheRead + cacheWrite;
  const costInput = typeof cost.input === "number" ? cost.input : 0;
  const costOutput = typeof cost.output === "number" ? cost.output : 0;
  const costCacheRead = typeof cost.cacheRead === "number" ? cost.cacheRead : 0;
  const costCacheWrite = typeof cost.cacheWrite === "number" ? cost.cacheWrite : 0;
  const costTotal = typeof cost.total === "number" ? cost.total : costInput + costOutput + costCacheRead + costCacheWrite;
  return {
    input,
    output,
    cacheRead,
    cacheWrite,
    ...(typeof value.cacheWrite1h === "number" ? { cacheWrite1h: value.cacheWrite1h } : {}),
    ...(typeof value.reasoning === "number" ? { reasoning: value.reasoning } : {}),
    totalTokens,
    cost: {
      ...(typeof cost.totalFromProvider === "boolean" ? { totalFromProvider: cost.totalFromProvider } : {}),
      input: costInput,
      output: costOutput,
      cacheRead: costCacheRead,
      cacheWrite: costCacheWrite,
      total: costTotal,
    },
  };
}

function buildStartMetadata(
  source: Record<string, unknown> | undefined,
  model: Record<string, unknown>,
): Record<string, unknown> {
  return {
    ...(typeof source?.providerThinkingLevel === "string"
      ? { providerThinkingLevel: source.providerThinkingLevel }
      : {}),
    provider: typeof source?.provider === "string" ? source.provider : String(model.provider ?? "custom"),
    model: typeof source?.model === "string" ? source.model : String(model.id ?? "custom"),
    api: typeof source?.api === "string" ? source.api : String(model.api ?? "custom"),
    timestamp: typeof source?.timestamp === "number" ? Math.trunc(source.timestamp) : Date.now(),
    responseModel: typeof source?.responseModel === "string" ? source.responseModel : null,
    responseId: typeof source?.responseId === "string" ? source.responseId : null,
    diagnostics: Array.isArray(source?.diagnostics) ? source.diagnostics : null,
    deferred: isRecord(source?.deferred) ? source.deferred : null,
    rawStopReason: typeof source?.rawStopReason === "string" ? source.rawStopReason : null,
    endTurn: typeof source?.endTurn === "boolean" ? source.endTurn : null,
  };
}

function mapProviderStreamEvent(
  raw: unknown,
  model: Record<string, unknown>,
): { kind: "event"; event: Record<string, unknown> } | { kind: "error"; message: string } | undefined {
  if (!isRecord(raw) || typeof raw.type !== "string") return undefined;
  const partial = isRecord(raw.partial) ? raw.partial : undefined;
  const contentBlocks = Array.isArray(partial?.content) ? partial.content : undefined;
  const blockAt = (index: unknown): Record<string, unknown> | undefined => {
    if (typeof index !== "number" || !contentBlocks) return undefined;
    const candidate = contentBlocks[index];
    return isRecord(candidate) ? candidate : undefined;
  };
  switch (raw.type) {
    case "start": {
      const metadata = isRecord(raw.metadata)
        ? buildStartMetadata(raw.metadata, model)
        : buildStartMetadata(partial, model);
      return { kind: "event", event: { type: "start", metadata } };
    }
    case "metadata":
    case "contentMetadata":
      return { kind: "event", event: raw };
    case "text_start":
    case "textStart":
      return { kind: "event", event: { type: "textStart", contentIndex: raw.contentIndex } };
    case "text_delta":
    case "textDelta":
      return { kind: "event", event: { type: "textDelta", contentIndex: raw.contentIndex, delta: String(raw.delta ?? "") } };
    case "text_end":
    case "textEnd": {
      const block = blockAt(raw.contentIndex);
      const sig =
        typeof raw.textSignature === "string"
          ? raw.textSignature
          : typeof block?.textSignature === "string"
            ? block.textSignature
            : null;
      return { kind: "event", event: { type: "textEnd", contentIndex: raw.contentIndex, textSignature: sig } };
    }
    case "thinking_start":
    case "thinkingStart":
      return { kind: "event", event: { type: "thinkingStart", contentIndex: raw.contentIndex } };
    case "thinking_delta":
    case "thinkingDelta":
      return { kind: "event", event: { type: "thinkingDelta", contentIndex: raw.contentIndex, delta: String(raw.delta ?? "") } };
    case "thinking_end":
    case "thinkingEnd": {
      const block = blockAt(raw.contentIndex);
      const sig =
        typeof raw.thinkingSignature === "string"
          ? raw.thinkingSignature
          : typeof block?.thinkingSignature === "string"
            ? block.thinkingSignature
            : null;
      return { kind: "event", event: { type: "thinkingEnd", contentIndex: raw.contentIndex, thinkingSignature: sig } };
    }
    case "toolcall_start":
    case "toolCallStart": {
      const block = blockAt(raw.contentIndex);
      return {
        kind: "event",
        event: {
          type: "toolCallStart",
          contentIndex: raw.contentIndex,
          id: String(raw.id ?? block?.id ?? ""),
          name: String(raw.name ?? block?.name ?? ""),
        },
      };
    }
    case "toolcall_delta":
    case "toolCallDelta":
      return {
        kind: "event",
        event: {
          type: "toolCallDelta",
          contentIndex: raw.contentIndex,
          argumentsDelta: String(raw.argumentsDelta ?? raw.delta ?? ""),
        },
      };
    case "toolcall_end":
    case "toolCallEnd": {
      const block = blockAt(raw.contentIndex);
      const sig =
        typeof raw.thoughtSignature === "string"
          ? raw.thoughtSignature
          : typeof block?.thoughtSignature === "string"
            ? block.thoughtSignature
            : null;
      return { kind: "event", event: { type: "toolCallEnd", contentIndex: raw.contentIndex, thoughtSignature: sig } };
    }
    case "done": {
      const message = isRecord(raw.message) ? raw.message : undefined;
      return {
        kind: "event",
        event: {
          type: "done",
          reason: typeof raw.reason === "string" ? raw.reason : "stop",
          usage: normalizeUsage(raw.usage ?? message?.usage),
        },
      };
    }
    case "error": {
      const errObj = isRecord(raw.error) ? raw.error : undefined;
      const message =
        typeof errObj?.errorMessage === "string"
          ? errObj.errorMessage
          : typeof errObj?.message === "string"
            ? errObj.message
            : typeof raw.message === "string"
              ? raw.message
              : "provider stream error";
      return { kind: "error", message };
    }
    default:
      return undefined;
  }
}

export async function runProviderStreamCallback(
  handler: (...arguments_: never[]) => unknown,
  payload: Record<string, unknown>,
  signal: AbortSignal,
  nativeContext: NativeExtensionContext | undefined,
): Promise<Record<string, unknown>[]> {
  const model = isRecord(payload.model) ? payload.model : {};
  const context = isRecord(payload.context) ? payload.context : { systemPrompt: "", messages: [], tools: [] };
  const rawOptions = isRecord(payload.options) ? payload.options : {};
  const stream = await Promise.resolve(callDynamic(handler, undefined, [model, context, { ...rawOptions, signal }]));
  if (!stream || typeof (stream as AsyncIterable<unknown>)[Symbol.asyncIterator] !== "function") {
    throw new Error("provider streamSimple must return an AsyncIterable event stream");
  }
  const emitted: Record<string, unknown>[] = [];
  let sawStart = false;
  let sawDone = false;
  const emit = (event: Record<string, unknown>): void => {
    emitted.push(event);
    nativeContext?.providerStreamEvent?.(JSON.stringify(event));
  };
  try {
    for await (const rawEvent of stream as AsyncIterable<unknown>) {
      if (signal.aborted) break;
      const mapped = mapProviderStreamEvent(rawEvent, model);
      if (!mapped) continue;
      if (mapped.kind === "error") {
        throw new Error(mapped.message);
      }
      if (mapped.event.type === "start") {
        sawStart = true;
      } else if (!sawStart) {
        sawStart = true;
        emit({ type: "start", metadata: buildStartMetadata(undefined, model) });
      }
      if (mapped.event.type === "done") {
        sawDone = true;
      }
      emit(mapped.event);
    }
    if (!signal.aborted && sawStart && !sawDone) {
      emit({ type: "done", reason: "stop", usage: emptyUsage() });
    }
    return emitted;
  } catch (error) {
    const message = errorMessage(error);
    if (nativeContext?.providerStreamError) {
      nativeContext.providerStreamError(message);
      return emitted;
    }
    throw error;
  }
}

interface AssistantStreamChunk {
  readonly text: string;
  readonly previous?: AssistantStreamChunk;
}

type AssistantStreamBlock =
  | { kind: "text"; base: Record<string, unknown>; chunks: AssistantStreamChunk | undefined }
  | { kind: "thinking"; base: Record<string, unknown>; chunks: AssistantStreamChunk | undefined }
  | { kind: "toolCall"; base: Record<string, unknown>; argumentChunks: AssistantStreamChunk | undefined }
  | { kind: "static"; base: Record<string, unknown> };

export interface AssistantStreamState {
  readonly header: Record<string, unknown>;
  readonly content: readonly (AssistantStreamBlock | undefined)[];
}

function streamBlock(value: unknown): AssistantStreamBlock {
  if (!isRecord(value) || typeof value.type !== "string") {
    throw new Error("assistant stream initial content contains an invalid block");
  }
  const base = { ...value };
  switch (value.type) {
    case "text":
      return { kind: "text", base, chunks: { text: typeof value.text === "string" ? value.text : "" } };
    case "thinking":
      return { kind: "thinking", base, chunks: { text: typeof value.thinking === "string" ? value.thinking : "" } };
    case "toolCall":
      return { kind: "toolCall", base, argumentChunks: undefined };
    default:
      return { kind: "static", base };
  }
}

export function createAssistantStream(initialMessage: Record<string, unknown>): AssistantStreamState {
  if (!Array.isArray(initialMessage.content)) {
    throw new Error("assistant stream initial message is missing content");
  }
  const { content, ...header } = initialMessage;
  return { header, content: content.map(streamBlock) };
}

function requireStreamBlock<K extends AssistantStreamBlock["kind"]>(
  state: AssistantStreamState,
  index: number,
  kind: K,
): Extract<AssistantStreamBlock, { kind: K }> {
  const block = state.content[index];
  if (!block || block.kind !== kind) {
    throw new Error(`assistant stream content ${index} is not ${kind}`);
  }
  return block as Extract<AssistantStreamBlock, { kind: K }>;
}

function setOptional(target: Record<string, unknown>, key: string, value: unknown): void {
  if (value === null || value === undefined) delete target[key];
  else target[key] = value;
}

function withStreamBlock(state: AssistantStreamState, index: number, block: AssistantStreamBlock): AssistantStreamState {
  const content = state.content.slice();
  content[index] = block;
  return { header: state.header, content };
}

function joinStreamChunks(chunk: AssistantStreamChunk | undefined): string {
  const parts: string[] = [];
  for (let current = chunk; current; current = current.previous) parts.push(current.text);
  return parts.reverse().join("");
}

// Each event retains its own immutable stream version. Appending a chunk shares
// the previous prefix without joining/copying it or retaining future deltas.
export function applyStreamUpdate(state: AssistantStreamState, update: StreamUpdate): AssistantStreamState {
  switch (update.type) {
    case "start": {
      const metadata = update.metadata;
      const header = {
        ...state.header,
        api: metadata.api,
        provider: metadata.provider,
        model: metadata.model,
        timestamp: metadata.timestamp,
      };
      for (const key of [
        "providerThinkingLevel",
        "responseModel",
        "responseId",
        "diagnostics",
        "deferred",
        "rawStopReason",
        "endTurn",
      ]) {
        setOptional(header, key, metadata[key]);
      }
      return { ...state, header };
    }
    case "metadata": {
      const header = { ...state.header };
      for (const [key, value] of Object.entries(update.patch)) {
        if (value !== null) setOptional(header, key, value);
      }
      return { ...state, header };
    }
    case "contentMetadata": {
      const metadata = update.metadata;
      const block = requireStreamBlock(state, update.contentIndex, metadata.type === "thinking" ? "thinking" : "toolCall");
      const base = { ...block.base };
      if (metadata.type === "thinking") setOptional(base, "redacted", metadata.redacted);
      else setOptional(base, "namespace", metadata.namespace);
      return withStreamBlock(state, update.contentIndex, { ...block, base });
    }
    case "textStart":
      return state.content[update.contentIndex]
        ? state
        : withStreamBlock(state, update.contentIndex, {
            kind: "text",
            base: { type: "text" },
            chunks: undefined,
          });
    case "textDelta": {
      const block = requireStreamBlock(state, update.contentIndex, "text");
      return withStreamBlock(state, update.contentIndex, { ...block, chunks: { text: update.delta, previous: block.chunks } });
    }
    case "textEnd": {
      const block = requireStreamBlock(state, update.contentIndex, "text");
      const base = { ...block.base };
      setOptional(base, "textSignature", update.textSignature);
      return withStreamBlock(state, update.contentIndex, { ...block, base });
    }
    case "thinkingStart":
      return state.content[update.contentIndex]
        ? state
        : withStreamBlock(state, update.contentIndex, {
            kind: "thinking",
            base: { type: "thinking" },
            chunks: undefined,
          });
    case "thinkingDelta": {
      const block = requireStreamBlock(state, update.contentIndex, "thinking");
      return withStreamBlock(state, update.contentIndex, { ...block, chunks: { text: update.delta, previous: block.chunks } });
    }
    case "thinkingEnd": {
      const block = requireStreamBlock(state, update.contentIndex, "thinking");
      const base = { ...block.base };
      setOptional(base, "thinkingSignature", update.thinkingSignature);
      return withStreamBlock(state, update.contentIndex, { ...block, base });
    }
    case "toolCallStart":
      return state.content[update.contentIndex]
        ? state
        : withStreamBlock(state, update.contentIndex, {
            kind: "toolCall",
            base: { type: "toolCall", id: update.id, name: update.name, arguments: null },
            argumentChunks: undefined,
          });
    case "toolCallDelta": {
      const block = requireStreamBlock(state, update.contentIndex, "toolCall");
      return withStreamBlock(state, update.contentIndex, {
        ...block,
        argumentChunks: { text: update.argumentsDelta, previous: block.argumentChunks },
      });
    }
    case "toolCallEnd": {
      const block = requireStreamBlock(state, update.contentIndex, "toolCall");
      const base = { ...block.base };
      const rawArguments = joinStreamChunks(block.argumentChunks);
      try {
        base.arguments = rawArguments.length === 0 ? {} : JSON.parse(rawArguments);
      } catch {
        base.arguments = null;
      }
      setOptional(base, "thoughtSignature", update.thoughtSignature);
      return withStreamBlock(state, update.contentIndex, { ...block, base });
    }
    case "done":
      return { ...state, header: { ...state.header, usage: structuredClone(update.usage), stopReason: update.reason } };
  }
}

function materializeStreamBlock(block: AssistantStreamBlock): Record<string, unknown> {
  switch (block.kind) {
    case "text":
      return { ...structuredClone(block.base), text: joinStreamChunks(block.chunks) };
    case "thinking":
      return { ...structuredClone(block.base), thinking: joinStreamChunks(block.chunks) };
    case "toolCall":
    case "static":
      return structuredClone(block.base);
  }
}

export function materializeAssistantStream(state: AssistantStreamState): Record<string, unknown> {
  return {
    ...structuredClone(state.header),
    content: state.content.map((block, index) => {
      if (!block) throw new Error(`assistant stream content ${index} is missing`);
      return materializeStreamBlock(block);
    }),
  };
}

function defineLazy(target: Record<string, unknown>, key: string, get: () => unknown): void {
  Object.defineProperty(target, key, { enumerable: true, get });
}

export function createStreamHookEvent(
  streamId: string,
  state: AssistantStreamState,
  update: StreamUpdate,
): Record<string, unknown> | undefined {
  if (update.type === "metadata" || update.type === "contentMetadata") return undefined;
  let message: Record<string, unknown> | undefined;
  let partial: Record<string, unknown> | undefined;
  const ensureSnapshot = (): void => {
    if (partial) return;
    partial = materializeAssistantStream(state);
    message = { ...partial };
  };
  const getMessage = (): Record<string, unknown> => {
    ensureSnapshot();
    return message as Record<string, unknown>;
  };
  const getPartial = (): Record<string, unknown> => {
    ensureSnapshot();
    return partial as Record<string, unknown>;
  };
  const assistantMessageEvent: Record<string, unknown> = (() => {
    switch (update.type) {
      case "start":
        return { type: "start" };
      case "textStart":
        return { type: "text_start", contentIndex: update.contentIndex };
      case "textDelta":
        return { type: "text_delta", contentIndex: update.contentIndex, delta: update.delta };
      case "textEnd": {
        const projected: Record<string, unknown> = { type: "text_end", contentIndex: update.contentIndex };
        defineLazy(projected, "content", () => (getMessage().content as Record<string, unknown>[])[update.contentIndex]?.text ?? "");
        return projected;
      }
      case "thinkingStart":
        return { type: "thinking_start", contentIndex: update.contentIndex };
      case "thinkingDelta":
        return { type: "thinking_delta", contentIndex: update.contentIndex, delta: update.delta };
      case "thinkingEnd": {
        const projected: Record<string, unknown> = { type: "thinking_end", contentIndex: update.contentIndex };
        defineLazy(projected, "content", () => (getMessage().content as Record<string, unknown>[])[update.contentIndex]?.thinking ?? "");
        return projected;
      }
      case "toolCallStart":
        return {
          type: "toolcall_start",
          contentIndex: update.contentIndex,
          id: update.id,
          toolName: update.name,
        };
      case "toolCallDelta":
        return {
          type: "toolcall_delta",
          contentIndex: update.contentIndex,
          delta: update.argumentsDelta,
        };
      case "toolCallEnd": {
        const projected: Record<string, unknown> = { type: "toolcall_end", contentIndex: update.contentIndex };
        defineLazy(projected, "toolCall", () => (getMessage().content as Record<string, unknown>[])[update.contentIndex]);
        return projected;
      }
      case "done":
        return {
          type: update.reason === "error" || update.reason === "aborted" ? "error" : "done",
          reason: update.reason,
        };
    }
  })();
  if (update.type === "done") {
    defineLazy(assistantMessageEvent, assistantMessageEvent.type === "error" ? "error" : "message", getPartial);
  } else {
    defineLazy(assistantMessageEvent, "partial", getPartial);
  }
  const event: Record<string, unknown> = {
    type: "message_update",
    streamId,
    update,
    assistantMessageEvent,
  };
  defineLazy(event, "message", getMessage);
  return event;
}
