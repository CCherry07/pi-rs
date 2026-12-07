import { z } from "zod";

import type {
  PiCommandOptions,
  PiExtensionApi,
  PiExtensionCommandContext,
  PiExtensionContext,
  PiToolDefinition,
  PiToolResult,
} from "../protocol/api.js";
import {
  toolExecutionModeSchema,
  toolNamespaceSchema,
  type CommandManifest,
  type ExtensionDiagnostic,
  type ProviderRegistrationManifest,
  type ToolManifest,
} from "../protocol/extension.js";
import type { McpServerConfig } from "../protocol/mcp-servers.js";
import type { MessagePresenter, ToolPresenter } from "../protocol/presentation.js";
import type { ToolRenderers } from "../protocol/ui-types.js";
import { isRecord, parseJson, parseWithSchema } from "../shared/validation.js";
import { createExtensionEventBus } from "./event-bus.js";
import type { ExecOptions } from "./extension-runtime.js";
import {
  AGENT_HOOKS,
  KNOWN_HOOKS,
  PROVIDER_HOOKS,
  SESSION_HOOKS,
  callableSchema,
  callDynamic,
  extensionContextInputSchema,
  jsonObjectSchema,
  nextCallbackId,
  registerGenerationCallback,
  replaceNamed,
  type Contribution,
  type GenerationState,
  type HookHandler,
  type HostGenerationCallbacks,
  type ResourcesDiscoverSubscription,
} from "./generation-state.js";
import { normalizeProviderRegistration, runProviderStreamCallback } from "./provider-stream.js";

const toolResultSchema = z.looseObject({
  content: z.array(z.unknown()),
  structuredContent: z.unknown().optional(),
  details: z.unknown().optional(),
  usage: z.unknown().optional(),
  isError: z.boolean().default(false),
  terminate: z.boolean().default(false),
});
const toolUpdateSchema = z.looseObject({
  content: z.array(z.unknown()),
  details: z.unknown().optional(),
});
const optionalStringSchema = z.string().nullable().transform((value) => value ?? undefined);

const toolDefinitionSchema = z.looseObject({
  name: z.string(),
  label: z.string().optional(),
  description: z.string().optional(),
  parameters: z.unknown(),
  promptSnippet: z.string().optional(),
  promptGuidelines: z.array(z.string()).optional(),
  namespace: toolNamespaceSchema.optional(),
  executionMode: toolExecutionModeSchema.optional(),
  prepareArguments: callableSchema.optional(),
  present: callableSchema.optional(),
  execute: callableSchema,
});
const commandOptionsSchema = z.looseObject({
  description: z.string().optional(),
  argumentHint: z.string().optional(),
  handler: callableSchema,
});
const toolInvocationPayloadSchema = z.looseObject({
  context: extensionContextInputSchema.extend({ toolCallId: z.string() }),
  input: z.unknown(),
});
const toolPreparationPayloadSchema = z.looseObject({
  input: z.unknown(),
  context: extensionContextInputSchema.default({}),
});
const commandInvocationPayloadSchema = z.looseObject({
  context: extensionContextInputSchema,
  arguments: z.string(),
});
const hookInvocationPayloadSchema = z.looseObject({
  context: extensionContextInputSchema,
  // Internal stream events have lazy getters. Validate their shape without
  // enumerating properties or replacing the object shared by this hook batch.
  event: z.custom<Record<string, unknown>>(
    (value) => typeof value === "object" && value !== null && !Array.isArray(value),
    "expected an event object",
  ),
});
const beforeAgentStartResultSchema = z.looseObject({
  message: z
    .looseObject({
      customType: z.string(),
      content: z.union([z.string(), z.array(z.unknown())]).nullish(),
      display: z.boolean().nullish(),
      details: z.unknown().optional(),
    })
    .optional(),
  systemPrompt: z.string().optional(),
});
const providerHeadersSchema = z.record(z.string(), z.union([z.string(), z.null()]));

type ParsedToolDefinition = Omit<
  PiToolDefinition<unknown>,
  "parameters" | "execute" | "prepareArguments" | "present" | "namespace"
> & {
  parameters: unknown;
  namespace?: ToolManifest["namespace"];
  present?: (...arguments_: never[]) => unknown;
  prepareArguments?: (input: unknown, context?: PiExtensionContext) => unknown;
  execute(
    toolCallId: string,
    input: unknown,
    signal: AbortSignal,
    update: ((result: unknown) => void) | undefined,
    context: PiExtensionContext,
  ): unknown | Promise<unknown>;
};

function cloneSchema(schema: unknown, toolName: string): Record<string, unknown> {
  try {
    const cloned = parseJson(JSON.stringify(schema), `JavaScript tool ${toolName} schema`);
    return parseWithSchema(jsonObjectSchema, cloned, `JavaScript tool ${toolName} schema`);
  } catch {
    throw new Error(`JavaScript tool ${toolName} parameters must be a JSON schema object`);
  }
}

function normalizeToolResult(result: unknown, toolName: string): PiToolResult {
  return parseWithSchema(toolResultSchema, result, `JavaScript tool ${toolName} result`);
}

function parseToolDefinition(value: unknown, path: string): ParsedToolDefinition {
  const result = toolDefinitionSchema.safeParse(value);
  if (!result.success) {
    throw new Error(`registerTool received an invalid definition (${path}): ${z.prettifyError(result.error)}`, {
      cause: result.error,
    });
  }
  const definition = result.data;
  return {
    ...definition,
    prepareArguments: definition.prepareArguments
      ? (input, context) => callDynamic(definition.prepareArguments, definition, [input, context])
      : undefined,
    execute: (toolCallId, input, signal, update, context) =>
      callDynamic(definition.execute, definition, [toolCallId, input, signal, update, context]),
  };
}

function parseCommandOptions(value: unknown, path: string): PiCommandOptions {
  const result = commandOptionsSchema.safeParse(value);
  if (!result.success) {
    throw new Error(`registerCommand received invalid options (${path}): ${z.prettifyError(result.error)}`, {
      cause: result.error,
    });
  }
  const options = result.data;
  return {
    ...options,
    handler: (arguments_, context) => callDynamic(options.handler, options, [arguments_, context]),
  };
}

function prepareUserBashResult(state: GenerationState, pluginId: string, value: unknown): unknown {
  if (value === undefined) return null;
  const invalid =
    "Invalid user_bash handler result: return undefined for local execution or exactly one valid { operations } or { result } object";
  if (!isRecord(value) || (value.operations !== undefined) === (value.result !== undefined)) throw new Error(invalid);
  if (value.result !== undefined) {
    if (!isRecord(value.result) || !("exitCode" in value.result)) throw new Error(invalid);
    const result = z
      .looseObject({
        output: z.string(),
        exitCode: z.number().int().optional(),
        cancelled: z.boolean(),
        truncated: z.boolean(),
        fullOutputPath: z.string().optional(),
      })
      .safeParse(value.result);
    if (!result.success) throw new Error(invalid);
    return { result: result.data };
  }
  const operations = z.looseObject({ exec: callableSchema }).safeParse(value.operations);
  if (!operations.success) throw new Error(invalid);
  const callbackId = nextCallbackId(state, pluginId, "user-bash-operations");
  registerGenerationCallback(state, callbackId, async (invocation, signal, nativeContext) => {
    try {
      const payload = z.strictObject({ command: z.string(), cwd: z.string() }).parse(invocation.payload);
      if (!nativeContext?.bashData) throw new Error("Custom bash operations require native output streaming");
      const result = await callDynamic(operations.data.exec, value.operations, [
        payload.command,
        payload.cwd,
        {
          signal,
          onData: (bytes: Buffer) => nativeContext.bashData!(bytes),
        },
      ]);
      return z.looseObject({ exitCode: z.number().int().nullable() }).parse(result);
    } finally {
      state.callbacks.delete(callbackId);
    }
  });
  return { operationsCallbackId: callbackId };
}

export interface CreateExtensionApiParams {
  host: HostGenerationCallbacks;
  generationId: string;
  pluginId: string;
  path: string;
  contribution: Contribution;
  diagnostics: ExtensionDiagnostic[];
  sourceInfo: CommandManifest["sourceInfo"];
  mcpServersChanged: boolean;
}

export function createExtensionApi({
  host,
  generationId,
  pluginId,
  path,
  contribution,
  diagnostics,
  sourceInfo,
  mcpServersChanged,
}: CreateExtensionApiParams): PiExtensionApi {
  const state = host.requireGeneration(generationId);
  const registeredFlags = new Set<string>();
  const inactive = (feature: string): void => {
    if (diagnostics.some((diagnostic) => diagnostic.pluginId === pluginId && diagnostic.feature === feature)) return;
    diagnostics.push({
      pluginId,
      path,
      feature,
      status: "inactive",
      message: `${feature} is recognized but inactive in the pi-rs JavaScript host`,
    });
  };
  const enableUi = () => {
    if (contribution.sessionHooks.some((hook) => hook.callbackId.endsWith(":ui-start"))) return;
    const callbackId = `${pluginId}:ui-start`;
    registerGenerationCallback(state, callbackId, async (_invocation, _signal, nativeContext) => {
      if (nativeContext && state.mode === "tui") {
        state.ui.bind(nativeContext);
        state.ui.activate();
      }
    });
    contribution.sessionHooks.push({ name: "session_start", callbackId });
  };

  return {
    registerTool: (value: unknown) => {
      const definition = parseToolDefinition(value, path);
      const activeRegistration = state.registrations.acceptsTool(pluginId, definition.name);
      if (state.mode === "tui" && activeRegistration) {
        state.ui.transcript.registerTool(definition.name, definition as unknown as ToolRenderers);
        enableUi();
      }
      const callbackId = nextCallbackId(state, pluginId, "tool");
      const prepareCallbackId =
        definition.prepareArguments === undefined ? undefined : nextCallbackId(state, pluginId, "tool-prepare");
      if (prepareCallbackId !== undefined) {
        registerGenerationCallback(state, prepareCallbackId, async (invocation, signal, nativeContext, uiSignal) => {
          const payload = parseWithSchema(
            toolPreparationPayloadSchema,
            invocation.payload,
            `JavaScript tool ${definition.name} preparation payload`,
          );
          return definition.prepareArguments?.(
            payload.input,
            host.extensionContext(payload.context, generationId, signal, nativeContext, false, undefined, uiSignal),
          );
        });
      }
      registerGenerationCallback(state, callbackId, async (invocation, signal, nativeContext, uiSignal) => {
        const payload = parseWithSchema(
          toolInvocationPayloadSchema,
          invocation.payload,
          `JavaScript tool ${definition.name} invocation payload`,
        );
        const update =
          nativeContext?.update === undefined
            ? undefined
            : (partial: unknown): void => {
                const normalized = parseWithSchema(toolUpdateSchema, partial, `JavaScript tool ${definition.name} update`);
                nativeContext.update?.(JSON.stringify(normalized));
              };
        const result = await definition.execute(
          payload.context.toolCallId,
          payload.input,
          signal,
          update,
          host.extensionContext(payload.context, generationId, signal, nativeContext, false, undefined, uiSignal),
        );
        return normalizeToolResult(result, definition.name);
      });
      replaceNamed(contribution.tools, {
        callbackId,
        prepareCallbackId,
        name: definition.name,
        label: definition.label ?? definition.name,
        description: definition.description ?? "",
        parameters: cloneSchema(definition.parameters, definition.name),
        promptSnippet: definition.promptSnippet,
        promptGuidelines: definition.promptGuidelines ?? [],
        ...(definition.namespace === undefined ? {} : { namespace: definition.namespace }),
        executionMode: definition.executionMode ?? "parallel",
      });
    },
    on: (event: string, value: unknown) => {
      host.requireGeneration(generationId);
      const registeredHandler = parseWithSchema(callableSchema, value, `pi.on("${event}") handler (${path})`);
      const handler: HookHandler = (eventValue, context) => callDynamic(registeredHandler, undefined, [eventValue, context]);
      if (event === "resources_discover") {
        const subscription: ResourcesDiscoverSubscription = { pluginId, path, handler };
        state.resourcesDiscoverHooks.push(subscription);
        let subscribed = true;
        return () => {
          if (!subscribed) return;
          subscribed = false;
          const index = state.resourcesDiscoverHooks.indexOf(subscription);
          if (index !== -1) state.resourcesDiscoverHooks.splice(index, 1);
        };
      }
      if (event === "project_trust") {
        return () => undefined;
      }
      const mcpServersChange = event === "mcp_servers_change";
      // Late MCP mutations publish a whole replacement generation. Deliver its complete registry
      // only after activation; ordinary reloads must not synthesize a change event.
      if (mcpServersChange && !mcpServersChanged) return () => undefined;
      const nativeEvent = mcpServersChange ? "session_start" : event;
      const target = AGENT_HOOKS.has(nativeEvent)
        ? contribution.agentHooks
        : PROVIDER_HOOKS.has(nativeEvent)
          ? contribution.providerHooks
          : SESSION_HOOKS.has(nativeEvent)
            ? contribution.sessionHooks
            : undefined;
      if (!target) {
        if (KNOWN_HOOKS.has(event)) {
          inactive(`pi.on("${event}")`);
          return () => undefined;
        }
        throw new Error(`pi.on("${event}") is not a recognized Pi hook (${path})`);
      }
      const callbackId = nextCallbackId(state, pluginId, `hook-${event}`);
      registerGenerationCallback(state, callbackId, async (invocation, signal, nativeContext, uiSignal) => {
        const payload = parseWithSchema(
          hookInvocationPayloadSchema,
          invocation.payload,
          `JavaScript hook ${event} invocation payload`,
        );
        const eventValue = mcpServersChange
          ? { type: "mcp_servers_change", servers: state.mcpServers.publicList() }
          : payload.event;
        const chainedSystemPrompt =
          event === "before_agent_start" && typeof eventValue.systemPrompt === "string"
            ? eventValue.systemPrompt
            : undefined;
        const currentSystemPrompt =
          chainedSystemPrompt === undefined
            ? undefined
            : () => {
                host.requireGeneration(generationId);
                if (eventValue.supportsSystemPromptOptions !== true || typeof nativeContext?.query !== "function") {
                  return chainedSystemPrompt;
                }
                return parseWithSchema(
                  z.string(),
                  parseJson(
                    nativeContext.query(
                      JSON.stringify({
                        type: "renderSystemPrompt",
                        options: eventValue.systemPromptOptions,
                      }),
                    ),
                    "native extension context renderSystemPrompt result",
                  ),
                  "native extension context renderSystemPrompt result",
                );
              };
        if (currentSystemPrompt !== undefined) {
          Object.defineProperty(eventValue, "systemPrompt", {
            configurable: true,
            enumerable: true,
            get: currentSystemPrompt,
          });
        }
        let result: unknown;
        let boundaryError: string | undefined;
        let promptError: string | undefined;
        try {
          result = await handler(
            eventValue,
            host.extensionContext(
              payload.context,
              generationId,
              signal,
              nativeContext,
              false,
              currentSystemPrompt,
              uiSignal,
            ),
          );
        } catch (error) {
          if (event === "before_agent_start" && eventValue.supportsSystemPromptOptions === true) {
            promptError = error instanceof Error ? error.message : String(error);
          } else {
            if (event !== "turn_end" && event !== "agent_before_settle") throw error;
            boundaryError = error instanceof Error ? error.message : String(error);
          }
        }
        const resultRecord = isRecord(result) ? result : undefined;
        if (event === "turn_end" || event === "agent_before_settle") {
          return {
            entries: resultRecord?.entries !== undefined ? resultRecord.entries : eventValue.entries,
            continue: resultRecord?.continue,
            __boundaryError: boundaryError,
          };
        }
        if (event === "before_agent_start" && (resultRecord || eventValue.systemPromptOptions !== undefined)) {
          return {
            ...(resultRecord
              ? parseWithSchema(beforeAgentStartResultSchema, resultRecord, `pi.on("before_agent_start") result (${path})`)
              : {}),
            __systemPromptOptions: eventValue.systemPromptOptions,
            ...(promptError === undefined ? {} : { __promptError: promptError }),
          };
        }
        if (event === "tool_call") {
          return { ...(resultRecord ?? {}), input: eventValue.input };
        }
        if (event === "before_provider_headers") {
          return parseWithSchema(
            providerHeadersSchema,
            eventValue.headers,
            `pi.on("before_provider_headers") mutated headers (${path})`,
          );
        }
        if (event === "after_provider_response") return null;
        if (event === "user_bash") return prepareUserBashResult(state, pluginId, result);
        return result ?? null;
      });
      target.push({ name: nativeEvent, callbackId });
      return state.hooks.subscribe(pluginId, nativeEvent, callbackId);
    },
    registerCommand: (name: string, value: unknown) => {
      if (!name) throw new Error(`registerCommand requires a name and handler (${path})`);
      const options = parseCommandOptions(value, path);
      const callbackId = nextCallbackId(state, pluginId, "command");
      registerGenerationCallback(state, callbackId, async (invocation, signal, nativeContext, uiSignal) => {
        const payload = parseWithSchema(
          commandInvocationPayloadSchema,
          invocation.payload,
          `JavaScript command ${name} invocation payload`,
        );
        const context = host.extensionContext(
          payload.context,
          generationId,
          signal,
          nativeContext,
          true,
          undefined,
          uiSignal,
        ) as PiExtensionCommandContext;
        const result = await options.handler(payload.arguments, context);
        if (typeof result === "string") return { action: "transform", text: result };
        return isRecord(result) && result.action ? result : { action: "handled" };
      });
      replaceNamed(contribution.commands, {
        callbackId,
        name,
        description: options.description ?? "",
        argumentHint: options.argumentHint,
        sourceInfo,
      });
    },
    registerShortcut: (key: string, value: unknown) => {
      const handler = typeof value === "function" ? value : isRecord(value) ? value.handler : undefined;
      if (typeof handler !== "function") throw new Error(`registerShortcut requires a handler (${path})`);
      state.ui.registerShortcut(key, async () => {
        await state.ui.run(async () => {
          const active = host.startInvocation(state, `${pluginId}:shortcut:${key}:${Date.now()}`);
          try {
            const context = host.extensionContext(
              {},
              generationId,
              active.signal,
              state.ui.nativeContext,
              false,
              undefined,
              active.uiSignal,
            );
            await callDynamic(handler, undefined, [context]);
          } finally {
            active.finish();
          }
        });
      });
      enableUi();
    },
    registerFlag: (name: string, value: unknown) => {
      if (!name) throw new Error(`registerFlag requires a non-empty name (${path})`);
      const options = parseWithSchema(
        z.looseObject({
          type: z.enum(["boolean", "string"]),
          default: z.union([z.boolean(), z.string()]).optional(),
        }),
        value,
        `pi.registerFlag("${name}") options`,
      );
      if (options.default !== undefined && typeof options.default !== options.type) {
        throw new Error(`pi.registerFlag("${name}") default must be ${options.type}`);
      }
      const existingType = state.registeredFlags.get(name);
      if (existingType !== undefined) {
        registeredFlags.add(name);
        return;
      }
      registeredFlags.add(name);
      state.registeredFlags.set(name, options.type);
      if (state.flagValues.has(name)) {
        const flagValue = state.flagValues.get(name);
        if (typeof flagValue !== options.type) {
          throw new Error(`JavaScript extension flag --${name} requires a ${options.type} value`);
        }
      } else {
        state.flagValues.set(name, options.default);
      }
    },
    registerProvider: (nameOrProvider: string | Record<string, unknown>, value?: unknown) => {
      const normalized = normalizeProviderRegistration(nameOrProvider, value, path);
      if (!state.initializing) {
        state.runtime.notify({
          type: "registerProvider",
          name: normalized.name,
          config: normalized.config,
        });
        return;
      }

      let streamSimpleCallbackId: string | undefined;
      if (normalized.streamSimple) {
        streamSimpleCallbackId = nextCallbackId(state, pluginId, "provider-stream");
        const handler = normalized.streamSimple;
        registerGenerationCallback(state, streamSimpleCallbackId, async (invocation, signal, nativeContext) => {
          const payload = parseWithSchema(
            jsonObjectSchema,
            invocation.payload,
            `JavaScript provider ${normalized.name} stream payload`,
          );
          return runProviderStreamCallback(handler, payload, signal, nativeContext);
        });
      }

      let refreshModelsCallbackId: string | undefined;
      if (normalized.refreshModels) {
        refreshModelsCallbackId = nextCallbackId(state, pluginId, "provider-refresh-models");
        const handler = normalized.refreshModels;
        registerGenerationCallback(state, refreshModelsCallbackId, async (invocation, signal) => {
          const payload = parseWithSchema(
            jsonObjectSchema,
            invocation.payload,
            `JavaScript provider ${normalized.name} refreshModels payload`,
          );
          return callDynamic(handler, undefined, [{ ...payload, signal }]);
        });
      }

      let oauthManifest: ProviderRegistrationManifest["oauth"];
      if (normalized.oauth) {
        const oauth = normalized.oauth;
        let loginCallbackId: string | undefined;
        if (oauth.login) {
          loginCallbackId = nextCallbackId(state, pluginId, "provider-oauth-login");
          const handler = oauth.login;
          registerGenerationCallback(state, loginCallbackId, async (invocation) =>
            callDynamic(handler, oauth, [invocation.payload]),
          );
        }
        let refreshTokenCallbackId: string | undefined;
        if (oauth.refreshToken) {
          refreshTokenCallbackId = nextCallbackId(state, pluginId, "provider-oauth-refresh");
          const handler = oauth.refreshToken;
          registerGenerationCallback(state, refreshTokenCallbackId, async (invocation, signal) => {
            const payload = parseWithSchema(
              jsonObjectSchema,
              invocation.payload,
              `JavaScript provider ${normalized.name} oauth.refreshToken payload`,
            );
            const credentials = "credentials" in payload ? payload.credentials : payload;
            return callDynamic(handler, oauth, [credentials, signal]);
          });
        }
        let getApiKeyCallbackId: string | undefined;
        if (oauth.getApiKey) {
          getApiKeyCallbackId = nextCallbackId(state, pluginId, "provider-oauth-api-key");
          const handler = oauth.getApiKey;
          registerGenerationCallback(state, getApiKeyCallbackId, async (invocation) => {
            const payload = parseWithSchema(
              jsonObjectSchema,
              invocation.payload,
              `JavaScript provider ${normalized.name} oauth.getApiKey payload`,
            );
            const credentials = "credentials" in payload ? payload.credentials : payload;
            return callDynamic(handler, oauth, [credentials]);
          });
        }
        let modifyModelsCallbackId: string | undefined;
        if (oauth.modifyModels) {
          modifyModelsCallbackId = nextCallbackId(state, pluginId, "provider-oauth-modify-models");
          const handler = oauth.modifyModels;
          registerGenerationCallback(state, modifyModelsCallbackId, async (invocation) => {
            const payload = parseWithSchema(
              jsonObjectSchema,
              invocation.payload,
              `JavaScript provider ${normalized.name} oauth.modifyModels payload`,
            );
            return callDynamic(handler, oauth, [payload.models ?? [], payload.credentials]);
          });
        }
        oauthManifest = {
          ...(oauth.name === undefined ? {} : { displayName: oauth.name }),
          ...(loginCallbackId === undefined ? {} : { loginCallbackId }),
          ...(refreshTokenCallbackId === undefined ? {} : { refreshTokenCallbackId }),
          ...(getApiKeyCallbackId === undefined ? {} : { getApiKeyCallbackId }),
          ...(modifyModelsCallbackId === undefined ? {} : { modifyModelsCallbackId }),
          ...(oauth.isSubscription ? { isSubscription: true } : {}),
          ...(oauth.usesCallbackServer ? { usesCallbackServer: true } : {}),
        };
      }

      const registration: ProviderRegistrationManifest = {
        pluginId,
        path,
        name: normalized.name,
        config: normalized.config,
        ...(streamSimpleCallbackId === undefined ? {} : { streamSimpleCallbackId }),
        ...(refreshModelsCallbackId === undefined ? {} : { refreshModelsCallbackId }),
        ...(oauthManifest === undefined ? {} : { oauth: oauthManifest }),
      };
      replaceNamed(state.providerRegistrations, registration);
      if (normalized.refreshModels || normalized.oauth?.modifyModels) {
        state.providerCallbacks.set(normalized.name, {
          pluginId,
          path,
          refreshModels: normalized.refreshModels,
          modifyModels: normalized.oauth?.modifyModels,
        });
      } else {
        state.providerCallbacks.delete(normalized.name);
      }
    },
    registerMessageRenderer: (customType: string, renderer: unknown) => {
      if (state.mode !== "tui") return inactive("pi.registerMessageRenderer");
      state.ui.transcript.registerMessage(customType, renderer);
      enableUi();
    },
    registerMarkdownTransformer: (transformer: unknown) => {
      if (state.mode !== "tui") return inactive("pi.registerMarkdownTransformer");
      state.ui.transcript.registerMarkdown(transformer);
      enableUi();
    },
    registerEntryRenderer: (customType: string, renderer: unknown) => {
      if (state.mode !== "tui") return inactive("pi.registerEntryRenderer");
      state.ui.transcript.registerEntry(customType, renderer);
      enableUi();
    },
    registerToolRenderer: (resolver: unknown) => {
      if (state.mode !== "tui") return inactive("pi.registerToolRenderer");
      state.ui.transcript.registerResolver(resolver);
      enableUi();
    },
    registerToolPresenter: (presenter: ToolPresenter) => {
      if (state.mode !== "tui") return inactive("pi.registerToolPresenter");
      state.ui.transcript.registerToolPresenter(presenter);
      enableUi();
    },
    registerMessagePresenter: (presenter: MessagePresenter) => {
      if (state.mode !== "tui") return inactive("pi.registerMessagePresenter");
      state.ui.transcript.registerMessagePresenter(presenter);
      enableUi();
    },
    sendMessage: (message, options) => state.runtime.notify({ type: "sendMessage", message, options }),
    sendUserMessage: (content, options) => state.runtime.notify({ type: "sendUserMessage", content, options }),
    appendEntry: (customType, data) => state.runtime.notify({ type: "appendEntry", customType, data }),
    setSessionName: (name) => state.runtime.notify({ type: "setSessionName", name }),
    setLabel: (entryId, label) => state.runtime.notify({ type: "setLabel", entryId, label }),
    getSessionName: () => state.runtime.query({ type: "sessionName" }, optionalStringSchema, () => undefined),
    exec: (command: string, args: string[], options?: ExecOptions) => state.runtime.exec(command, args, options),
    getActiveTools: () => state.runtime.query({ type: "activeTools" }, z.array(z.string()), () => []),
    getAllTools: () => state.runtime.query({ type: "allTools" }, z.array(jsonObjectSchema), () => []),
    setActiveTools: (toolNames) => state.runtime.notify({ type: "setActiveTools", toolNames }),
    getCommands: () => state.runtime.query({ type: "commands" }, z.array(jsonObjectSchema), () => []),
    setModel: async (model) => {
      const provider = typeof model.provider === "string" ? model.provider : undefined;
      const modelId = typeof model.id === "string" ? model.id : undefined;
      if (!provider || !modelId) return false;
      return state.runtime.request({ type: "setModel", provider, modelId }, z.boolean());
    },
    getThinkingLevel: () => state.runtime.query({ type: "thinkingLevel" }, z.string(), () => "off"),
    setThinkingLevel: (level) => state.runtime.notify({ type: "setThinkingLevel", level }),
    unregisterProvider: (name) => {
      if (!name.trim()) throw new Error(`unregisterProvider requires a non-empty name (${path})`);
      if (state.initializing) {
        state.providerCallbacks.delete(name);
        state.providerRegistrations.splice(
          0,
          state.providerRegistrations.length,
          ...state.providerRegistrations.filter((registration) => registration.name !== name),
        );
      } else {
        state.runtime.notify({ type: "unregisterProvider", name });
      }
    },
    registerMcpServer: (name: string, config: McpServerConfig) => {
      const previous = state.mcpServers.get(name, path);
      state.mcpServers.register(pluginId, path, name, config);
      if (state.initializing) return;
      const registered = state.mcpServers.get(name, path);
      if (!registered) throw new Error(`MCP server ${JSON.stringify(name)} was not registered (${path})`);
      try {
        state.runtime.notify({
          type: "registerMcpServer",
          extensionPath: path,
          name: registered.name,
          config: registered.config,
        });
      } catch (error) {
        if (previous) state.mcpServers.register(previous.pluginId, previous.path, previous.name, previous.config);
        else state.mcpServers.unregister(name, path);
        throw error;
      }
    },
    unregisterMcpServer: (name: string) => {
      const previous = state.mcpServers.get(name, path);
      if (!state.mcpServers.unregister(name, path) || state.initializing) return;
      try {
        state.runtime.notify({ type: "unregisterMcpServer", extensionPath: path, name });
      } catch (error) {
        if (previous) state.mcpServers.register(previous.pluginId, previous.path, previous.name, previous.config);
        throw error;
      }
    },
    getMcpServers: () => state.mcpServers.publicList(),
    getFlag: (name) => (registeredFlags.has(name) ? state.flagValues.get(name) : undefined),
    getSettings: () => {
      host.requireGeneration(generationId);
      return structuredClone(state.settings);
    },
    events: state.events,
  };
}

export function createTrustProbeApi<TContext>(
  path: string,
  handlers: ((event: Record<string, unknown>, ctx: TContext) => unknown)[],
): PiExtensionApi {
  const flagValues = new Map<string, boolean | string | undefined>();
  return {
    registerTool: () => undefined,
    on: (event: string, value: unknown) => {
      const registeredHandler = parseWithSchema(callableSchema, value, `pi.on("${event}") handler (${path})`);
      if (event !== "project_trust") return () => undefined;
      const handler = (eventValue: Record<string, unknown>, ctx: TContext): unknown =>
        callDynamic(registeredHandler, undefined, [eventValue, ctx]);
      handlers.push(handler);
      let subscribed = true;
      return () => {
        if (!subscribed) return;
        subscribed = false;
        const index = handlers.indexOf(handler);
        if (index !== -1) handlers.splice(index, 1);
      };
    },
    registerCommand: () => undefined,
    registerShortcut: () => undefined,
    registerFlag: (name, options) => {
      if (isRecord(options) && "default" in options) {
        const value = options.default;
        if (typeof value === "boolean" || typeof value === "string") flagValues.set(name, value);
      }
    },
    registerProvider: () => undefined,
    registerMessageRenderer: () => undefined,
    registerMarkdownTransformer: () => undefined,
    registerEntryRenderer: () => undefined,
    registerToolRenderer: () => undefined,
    registerToolPresenter: () => undefined,
    registerMessagePresenter: () => undefined,
    sendMessage: () => undefined,
    sendUserMessage: () => undefined,
    appendEntry: () => undefined,
    setSessionName: () => undefined,
    setLabel: () => undefined,
    getSessionName: () => undefined,
    exec: async () => ({ stdout: "", stderr: "", code: 1, killed: false }),
    getActiveTools: () => [],
    getAllTools: () => [],
    setActiveTools: () => undefined,
    getCommands: () => [],
    setModel: async () => false,
    getThinkingLevel: () => "off",
    setThinkingLevel: () => undefined,
    unregisterProvider: () => undefined,
    registerMcpServer: () => undefined,
    unregisterMcpServer: () => undefined,
    getMcpServers: () => [],
    getFlag: (name) => flagValues.get(name),
    getSettings: () => ({}),
    events: createExtensionEventBus(),
  };
}
