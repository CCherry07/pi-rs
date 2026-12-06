import { readFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { basename, dirname, isAbsolute, join, relative, resolve } from 'node:path'

import { createJiti } from 'jiti'
import { z } from 'zod'
import * as piTui from '@earendil-works/pi-tui'

import * as compatibilityApi from './compat-api.js'
import { CompatibilityResolver } from './compatibility-resolver.js'
import { ExtensionUI } from './extension-ui.js'
import type { ToolRenderers } from './extension-ui-transcript.js'
import type { MessagePresenter, ToolPresenter } from './presentation.js'
import { GenerationHookRegistry } from './generation-hook-registry.js'
import { createExtensionContext } from './extension-context.js'
import { ExtensionRuntime, type ExecOptions } from './extension-runtime.js'
import { McpServerRegistry, type McpServerConfig, type RegisteredMcpServer } from './mcp-servers.js'
import {
  RegistrationPlanner,
  type UnplannedAgentPluginManifest,
  type UnplannedCommandManifest,
} from './extension-registration.js'
import type { PiExtensionCommandContext, PiExtensionContext } from './extension-api.js'
import type { NativeExtensionContext } from './native-binding.js'
import {
  type GenerationManifest,
  type CommandManifest,
  type GenerationRequest,
  type HookBatchInvocation,
  type HookManifest,
  type HostMode,
  type Invocation,
  type ProjectTrustOutcome,
  type ProjectTrustRequest,
  type ProviderPluginManifest,
  type ProviderRegistrationManifest,
  type SessionPluginManifest,
  type StreamHookBatchInvocation,
  type ContextHookBatchInvocation,
  type StreamUpdate,
  type ToolExecutionMode,
  type ToolManifest,
  isRecord,
  parseHostOperation,
  parseJson,
  toolExecutionModeSchema,
  toolNamespaceSchema,
} from './extension-protocol.js'

const require = createRequire(import.meta.url)
const compatibilityResolver = new CompatibilityResolver(require, {
  pi: compatibilityApi,
  tui: piTui,
})

const jsonObjectSchema = z.looseObject({})
const toolResultSchema = z.looseObject({
  content: z.array(z.unknown()),
  structuredContent: z.unknown().optional(),
  details: z.unknown().optional(),
  usage: z.unknown().optional(),
  isError: z.boolean().default(false),
  terminate: z.boolean().default(false),
})
const toolUpdateSchema = z.looseObject({
  content: z.array(z.unknown()),
  details: z.unknown().optional(),
})
const optionalStringSchema = z.string().nullable().transform(value => value ?? undefined)
const callableSchema = z.custom<(...arguments_: never[]) => unknown>(value => typeof value === 'function', 'expected a function')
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
})
const commandOptionsSchema = z.looseObject({
  description: z.string().optional(),
  argumentHint: z.string().optional(),
  handler: callableSchema,
})
const extensionContextInputSchema = z.looseObject({
  cwd: z.string().optional(),
  session: z.looseObject({ cwd: z.string().optional() }).optional(),
})
const toolInvocationPayloadSchema = z.looseObject({
  context: extensionContextInputSchema.extend({ toolCallId: z.string() }),
  input: z.unknown(),
})
const toolPreparationPayloadSchema = z.looseObject({ input: z.unknown(), context: extensionContextInputSchema.default({}) })
const commandInvocationPayloadSchema = z.looseObject({
  context: extensionContextInputSchema,
  arguments: z.string(),
})
const hookInvocationPayloadSchema = z.looseObject({
  context: extensionContextInputSchema,
  // Internal stream events have lazy getters. Validate their shape without
  // enumerating properties or replacing the object shared by this hook batch.
  event: z.custom<Record<string, unknown>>(
    value => typeof value === 'object' && value !== null && !Array.isArray(value),
    'expected an event object',
  ),
})
const beforeAgentStartResultSchema = z.looseObject({
  message: z.looseObject({
    customType: z.string(),
    content: z.union([z.string(), z.array(z.unknown())]).nullish(),
    display: z.boolean().nullish(),
    details: z.unknown().optional(),
  }).optional(),
  systemPrompt: z.string().optional(),
})
const providerHeadersSchema = z.record(z.string(), z.union([z.string(), z.null()]))
const providerCostSchema = z.looseObject({
  input: z.number().optional(),
  output: z.number().optional(),
  cacheRead: z.number().optional(),
  cacheWrite: z.number().optional(),
  tiers: z.array(z.looseObject({
    inputTokensAbove: z.number(),
    input: z.number(),
    output: z.number(),
    cacheRead: z.number(),
    cacheWrite: z.number(),
  })).optional(),
})
const providerModelSchema = z.looseObject({
  id: z.string().min(1),
  name: z.string().optional(),
  api: z.string().optional(),
  baseUrl: z.string().optional(),
  reasoning: z.boolean().optional(),
  thinkingLevelMap: z.record(z.string(), z.string().nullable()).optional(),
  input: z.array(z.enum(['text', 'image'])).optional(),
  cost: providerCostSchema.optional(),
  contextWindow: z.number().int().positive().optional(),
  maxTokens: z.number().int().positive().optional(),
  samplingParams: z.record(z.string(), z.unknown()).optional(),
  headers: z.record(z.string(), z.string()).optional(),
  compat: jsonObjectSchema.optional(),
})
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
})

const SUPPORTED_PROVIDER_CONFIG_KEYS = new Set([
  'name', 'baseUrl', 'apiKey', 'api', 'headers', 'authHeader', 'models',
])
const KNOWN_PROVIDER_CONFIG_KEYS = new Set([
  ...SUPPORTED_PROVIDER_CONFIG_KEYS,
  'streamSimple', 'refreshModels', 'oauth',
])

const providerOAuthSchema = z.looseObject({
  name: z.string().optional(),
  isSubscription: z.boolean().optional(),
  usesCallbackServer: z.boolean().optional(),
  login: callableSchema.optional(),
  refreshToken: callableSchema.optional(),
  getApiKey: callableSchema.optional(),
  modifyModels: callableSchema.optional(),
})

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
})

type ProviderOAuthCallbacks = z.infer<typeof providerOAuthSchema>

interface NormalizedProviderRegistration {
  name: string
  config: Record<string, unknown>
  streamSimple?: (...arguments_: never[]) => unknown
  refreshModels?: (...arguments_: never[]) => unknown
  oauth?: ProviderOAuthCallbacks
}

function normalizeProviderOAuth(value: unknown, path: string): ProviderOAuthCallbacks | undefined {
  if (value === undefined || value === null) return undefined
  return parseExternal(providerOAuthSchema, value, `pi.registerProvider oauth (${path})`)
}

function normalizeProviderRegistration(
  nameOrProvider: string | Record<string, unknown>,
  value: unknown,
  path: string,
): NormalizedProviderRegistration {
  if (typeof nameOrProvider === 'string') {
    if (!nameOrProvider.trim()) throw new Error(`registerProvider requires a non-empty name (${path})`)
    if (value === undefined) throw new Error(`Provider config is required when registering by name (${path})`)
    const parsed = parseExternal(providerConfigSchema, value, `pi.registerProvider config (${path})`)
    const unknown = Object.keys(parsed).filter(key => !KNOWN_PROVIDER_CONFIG_KEYS.has(key))
    if (unknown.length > 0) {
      throw new Error(`pi.registerProvider config has unknown field${unknown.length === 1 ? '' : 's'} ${unknown.map(key => JSON.stringify(key)).join(', ')} (${path})`)
    }
    const config = Object.fromEntries(
      Object.entries(parsed).filter(([key, entry]) => SUPPORTED_PROVIDER_CONFIG_KEYS.has(key) && entry !== undefined),
    )
    return {
      name: nameOrProvider,
      config,
      streamSimple: parsed.streamSimple,
      refreshModels: parsed.refreshModels,
      oauth: normalizeProviderOAuth(parsed.oauth, path),
    }
  }

  const parsed = parseExternal(providerObjectSchema, nameOrProvider, `pi.registerProvider(Provider) (${path})`)
  if (!parsed.id.trim()) throw new Error(`registerProvider requires a non-empty provider id (${path})`)
  let rawModels: unknown[] | undefined = parsed.models
  if (parsed.getAllModels) {
    const listed = callDynamic(parsed.getAllModels, nameOrProvider, [])
    if (Array.isArray(listed)) rawModels = listed
  } else if (parsed.getModels) {
    const listed = callDynamic(parsed.getModels, nameOrProvider, [])
    if (Array.isArray(listed)) rawModels = listed
  }
  const models = rawModels === undefined
    ? undefined
    : rawModels.map(entry => parseExternal(providerModelSchema, entry, `pi.registerProvider(Provider) model (${path})`))
  const inferredApi = parsed.api ?? models?.find(model => typeof model.api === 'string')?.api
  let apiKey = parsed.apiKey
  let oauth = normalizeProviderOAuth(parsed.oauth, path)
  if (isRecord(parsed.auth)) {
    if (apiKey === undefined && typeof parsed.auth.apiKey === 'string') {
      apiKey = parsed.auth.apiKey
    }
    if (!oauth && ('refreshToken' in parsed.auth || 'getApiKey' in parsed.auth || 'login' in parsed.auth)) {
      oauth = normalizeProviderOAuth(parsed.auth, path)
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
  }
  return {
    name: parsed.id,
    config,
    streamSimple: parsed.streamSimple,
    refreshModels: parsed.refreshModels,
    oauth,
  }
}

function emptyUsage(): Record<string, unknown> {
  return {
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    totalTokens: 0,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  }
}

function normalizeUsage(value: unknown): Record<string, unknown> {
  if (!isRecord(value)) return emptyUsage()
  const cost = isRecord(value.cost) ? value.cost : {}
  const input = typeof value.input === 'number' ? value.input : 0
  const output = typeof value.output === 'number' ? value.output : 0
  const cacheRead = typeof value.cacheRead === 'number' ? value.cacheRead : 0
  const cacheWrite = typeof value.cacheWrite === 'number' ? value.cacheWrite : 0
  const totalTokens = typeof value.totalTokens === 'number' ? value.totalTokens : input + output + cacheRead + cacheWrite
  const costInput = typeof cost.input === 'number' ? cost.input : 0
  const costOutput = typeof cost.output === 'number' ? cost.output : 0
  const costCacheRead = typeof cost.cacheRead === 'number' ? cost.cacheRead : 0
  const costCacheWrite = typeof cost.cacheWrite === 'number' ? cost.cacheWrite : 0
  const costTotal = typeof cost.total === 'number' ? cost.total : costInput + costOutput + costCacheRead + costCacheWrite
  return {
    input,
    output,
    cacheRead,
    cacheWrite,
    ...(typeof value.cacheWrite1h === 'number' ? { cacheWrite1h: value.cacheWrite1h } : {}),
    ...(typeof value.reasoning === 'number' ? { reasoning: value.reasoning } : {}),
    totalTokens,
    cost: {
      ...(typeof cost.totalFromProvider === 'boolean' ? { totalFromProvider: cost.totalFromProvider } : {}),
      input: costInput,
      output: costOutput,
      cacheRead: costCacheRead,
      cacheWrite: costCacheWrite,
      total: costTotal,
    },
  }
}

function buildStartMetadata(
  source: Record<string, unknown> | undefined,
  model: Record<string, unknown>,
): Record<string, unknown> {
  return {
    ...(typeof source?.providerThinkingLevel === 'string' ? { providerThinkingLevel: source.providerThinkingLevel } : {}),
    provider: typeof source?.provider === 'string' ? source.provider : String(model.provider ?? 'custom'),
    model: typeof source?.model === 'string' ? source.model : String(model.id ?? 'custom'),
    api: typeof source?.api === 'string' ? source.api : String(model.api ?? 'custom'),
    timestamp: typeof source?.timestamp === 'number' ? Math.trunc(source.timestamp) : Date.now(),
    responseModel: typeof source?.responseModel === 'string' ? source.responseModel : null,
    responseId: typeof source?.responseId === 'string' ? source.responseId : null,
    diagnostics: Array.isArray(source?.diagnostics) ? source.diagnostics : null,
    deferred: isRecord(source?.deferred) ? source.deferred : null,
    rawStopReason: typeof source?.rawStopReason === 'string' ? source.rawStopReason : null,
    endTurn: typeof source?.endTurn === 'boolean' ? source.endTurn : null,
  }
}

function mapProviderStreamEvent(
  raw: unknown,
  model: Record<string, unknown>,
): { kind: 'event'; event: Record<string, unknown> } | { kind: 'error'; message: string } | undefined {
  if (!isRecord(raw) || typeof raw.type !== 'string') return undefined
  const partial = isRecord(raw.partial) ? raw.partial : undefined
  const contentBlocks = Array.isArray(partial?.content) ? partial.content : undefined
  const blockAt = (index: unknown): Record<string, unknown> | undefined => {
    if (typeof index !== 'number' || !contentBlocks) return undefined
    const candidate = contentBlocks[index]
    return isRecord(candidate) ? candidate : undefined
  }
  switch (raw.type) {
    case 'start': {
      const metadata = isRecord(raw.metadata)
        ? buildStartMetadata(raw.metadata, model)
        : buildStartMetadata(partial, model)
      return { kind: 'event', event: { type: 'start', metadata } }
    }
    case 'metadata':
    case 'contentMetadata':
      return { kind: 'event', event: raw }
    case 'text_start':
    case 'textStart':
      return { kind: 'event', event: { type: 'textStart', contentIndex: raw.contentIndex } }
    case 'text_delta':
    case 'textDelta':
      return { kind: 'event', event: { type: 'textDelta', contentIndex: raw.contentIndex, delta: String(raw.delta ?? '') } }
    case 'text_end':
    case 'textEnd': {
      const block = blockAt(raw.contentIndex)
      const sig = typeof raw.textSignature === 'string'
        ? raw.textSignature
        : typeof block?.textSignature === 'string'
          ? block.textSignature
          : null
      return { kind: 'event', event: { type: 'textEnd', contentIndex: raw.contentIndex, textSignature: sig } }
    }
    case 'thinking_start':
    case 'thinkingStart':
      return { kind: 'event', event: { type: 'thinkingStart', contentIndex: raw.contentIndex } }
    case 'thinking_delta':
    case 'thinkingDelta':
      return { kind: 'event', event: { type: 'thinkingDelta', contentIndex: raw.contentIndex, delta: String(raw.delta ?? '') } }
    case 'thinking_end':
    case 'thinkingEnd': {
      const block = blockAt(raw.contentIndex)
      const sig = typeof raw.thinkingSignature === 'string'
        ? raw.thinkingSignature
        : typeof block?.thinkingSignature === 'string'
          ? block.thinkingSignature
          : null
      return { kind: 'event', event: { type: 'thinkingEnd', contentIndex: raw.contentIndex, thinkingSignature: sig } }
    }
    case 'toolcall_start':
    case 'toolCallStart': {
      const block = blockAt(raw.contentIndex)
      return {
        kind: 'event',
        event: {
          type: 'toolCallStart',
          contentIndex: raw.contentIndex,
          id: String(raw.id ?? block?.id ?? ''),
          name: String(raw.name ?? block?.name ?? ''),
        },
      }
    }
    case 'toolcall_delta':
    case 'toolCallDelta':
      return {
        kind: 'event',
        event: {
          type: 'toolCallDelta',
          contentIndex: raw.contentIndex,
          argumentsDelta: String(raw.argumentsDelta ?? raw.delta ?? ''),
        },
      }
    case 'toolcall_end':
    case 'toolCallEnd': {
      const block = blockAt(raw.contentIndex)
      const sig = typeof raw.thoughtSignature === 'string'
        ? raw.thoughtSignature
        : typeof block?.thoughtSignature === 'string'
          ? block.thoughtSignature
          : null
      return { kind: 'event', event: { type: 'toolCallEnd', contentIndex: raw.contentIndex, thoughtSignature: sig } }
    }
    case 'done': {
      const message = isRecord(raw.message) ? raw.message : undefined
      return {
        kind: 'event',
        event: {
          type: 'done',
          reason: typeof raw.reason === 'string' ? raw.reason : 'stop',
          usage: normalizeUsage(raw.usage ?? message?.usage),
        },
      }
    }
    case 'error': {
      const errObj = isRecord(raw.error) ? raw.error : undefined
      const message = typeof errObj?.errorMessage === 'string'
        ? errObj.errorMessage
        : typeof errObj?.message === 'string'
          ? errObj.message
          : typeof raw.message === 'string'
            ? raw.message
            : 'provider stream error'
      return { kind: 'error', message }
    }
    default:
      return undefined
  }
}

async function runProviderStreamCallback(
  handler: (...arguments_: never[]) => unknown,
  payload: Record<string, unknown>,
  signal: AbortSignal,
  nativeContext: NativeExtensionContext | undefined,
): Promise<Record<string, unknown>[]> {
  const model = isRecord(payload.model) ? payload.model : {}
  const context = isRecord(payload.context) ? payload.context : { systemPrompt: '', messages: [], tools: [] }
  const rawOptions = isRecord(payload.options) ? payload.options : {}
  const stream = await Promise.resolve(callDynamic(handler, undefined, [
    model,
    context,
    { ...rawOptions, signal },
  ]))
  if (!stream || typeof (stream as AsyncIterable<unknown>)[Symbol.asyncIterator] !== 'function') {
    throw new Error('provider streamSimple must return an AsyncIterable event stream')
  }
  const emitted: Record<string, unknown>[] = []
  let sawStart = false
  let sawDone = false
  const emit = (event: Record<string, unknown>): void => {
    emitted.push(event)
    nativeContext?.providerStreamEvent?.(JSON.stringify(event))
  }
  try {
    for await (const rawEvent of stream as AsyncIterable<unknown>) {
      if (signal.aborted) break
      const mapped = mapProviderStreamEvent(rawEvent, model)
      if (!mapped) continue
      if (mapped.kind === 'error') {
        throw new Error(mapped.message)
      }
      if (mapped.event.type === 'start') {
        sawStart = true
      } else if (!sawStart) {
        sawStart = true
        emit({ type: 'start', metadata: buildStartMetadata(undefined, model) })
      }
      if (mapped.event.type === 'done') {
        sawDone = true
      }
      emit(mapped.event)
    }
    if (!signal.aborted && sawStart && !sawDone) {
      emit({ type: 'done', reason: 'stop', usage: emptyUsage() })
    }
    return emitted
  } catch (error) {
    const message = callbackErrorMessage(error)
    if (nativeContext?.providerStreamError) {
      nativeContext.providerStreamError(message)
      return emitted
    }
    throw error
  }
}

function parseExternal<T>(schema: z.ZodType<T>, value: unknown, description: string): T {
  const result = schema.safeParse(value)
  if (result.success) return result.data
  throw new Error(`${description} is invalid: ${z.prettifyError(result.error)}`, {
    cause: result.error,
  })
}

const AGENT_HOOKS = new Set([
  'input',
  'before_agent_start',
  'agent_start',
  'agent_end',
  'agent_settled',
  'agent_before_settle',
  'turn_start',
  'turn_end',
  'message_start',
  'message_update',
  'message_end',
  'tool_execution_start',
  'tool_execution_update',
  'tool_execution_end',
  'context',
  'tool_call',
  'tool_result',
])
const PROVIDER_HOOKS = new Set([
  'before_provider_request',
  'before_provider_headers',
  'after_provider_response',
])
const SESSION_HOOKS = new Set([
  'session_start',
  'model_select',
  'thinking_level_select',
  'user_bash',
  'session_info_changed',
  'session_before_switch',
  'session_before_fork',
  'session_before_compact',
  'session_compact',
  'session_compact_failed',
  'session_shutdown',
  'session_before_tree',
  'session_tree',
])
const KNOWN_HOOKS = new Set([
  ...AGENT_HOOKS,
  ...PROVIDER_HOOKS,
  ...SESSION_HOOKS,
])
const projectTrustResultSchema = z.looseObject({
  trusted: z.enum(['yes', 'no', 'undecided']),
  remember: z.boolean().optional(),
})
const resourcesDiscoverResultSchema = z.looseObject({
  skillPaths: z.array(z.string()).optional(),
  promptPaths: z.array(z.string()).optional(),
  themePaths: z.array(z.string()).optional(),
})

type ExtensionContext = PiExtensionContext
type ExtensionCommandContext = PiExtensionCommandContext

interface ToolResult {
  content: unknown[]
  details?: unknown
  usage?: unknown
  isError: boolean
  terminate: boolean
}

interface ToolDefinition {
  name: string
  label?: string
  description?: string
  parameters: unknown
  promptSnippet?: string
  promptGuidelines?: string[]
  namespace?: ToolManifest['namespace']
  executionMode?: ToolExecutionMode
  prepareArguments?(input: unknown, context?: ExtensionContext): unknown
  execute(toolCallId: string, input: unknown, signal: AbortSignal, update: ((result: unknown) => void) | undefined, context: ExtensionContext): unknown | Promise<unknown>
}

interface CommandOptions {
  description?: string
  argumentHint?: string
  handler(arguments_: string, context: ExtensionCommandContext): unknown | Promise<unknown>
}

type HookHandler = (event: Record<string, unknown>, context: ExtensionContext) => unknown | Promise<unknown>
type ExtensionCallback = (
  invocation: Invocation,
  signal: AbortSignal,
  nativeContext: NativeExtensionContext | undefined,
  uiSignal?: AbortSignal,
) => Promise<unknown>

interface ActiveInvocation {
  cancel(): void
}

interface Contribution {
  tools: ToolManifest[]
  commands: UnplannedCommandManifest[]
  agentHooks: HookManifest[]
  providerHooks: HookManifest[]
  sessionHooks: HookManifest[]
}

interface ExtensionDiagnostic {
  pluginId: string
  path: string
  feature: string
  status: 'inactive' | 'error'
  message: string
}

interface ResourcesDiscoverSubscription {
  pluginId: string
  path: string
  handler: HookHandler
}

interface ProviderCallbackBundle {
  pluginId: string
  path: string
  refreshModels?: (...arguments_: never[]) => unknown
  modifyModels?: (...arguments_: never[]) => unknown
}

interface GenerationState {
  ui: ExtensionUI
  callbacks: Map<string, ExtensionCallback>
  active: Map<string, ActiveInvocation>
  events: ExtensionEventBus
  mode: HostMode
  projectTrusted: boolean
  workspace?: unknown
  settings: Record<string, unknown>
  runtime: ExtensionRuntime
  flagValues: Map<string, boolean | string | undefined>
  registeredFlags: Map<string, 'boolean' | 'string'>
  initializing: boolean
  providerRegistrations: ProviderRegistrationManifest[]
  providerCallbacks: Map<string, ProviderCallbackBundle>
  resourcesDiscoverHooks: ResourcesDiscoverSubscription[]
  mcpServers: McpServerRegistry
  streams: Map<string, AssistantStreamState>
  nextCallbackId: number
  hooks: GenerationHookRegistry
  sources: Map<string, string>
  registrations: RegistrationPlanner
}

interface AssistantStreamChunk {
  readonly text: string
  readonly previous?: AssistantStreamChunk
}

type AssistantStreamBlock =
  | { kind: 'text'; base: Record<string, unknown>; chunks: AssistantStreamChunk | undefined }
  | { kind: 'thinking'; base: Record<string, unknown>; chunks: AssistantStreamChunk | undefined }
  | { kind: 'toolCall'; base: Record<string, unknown>; argumentChunks: AssistantStreamChunk | undefined }
  | { kind: 'static'; base: Record<string, unknown> }

interface AssistantStreamState {
  readonly header: Record<string, unknown>
  readonly content: readonly (AssistantStreamBlock | undefined)[]
}

interface ExtensionEventBus {
  emit(channel: string, data: unknown): void
  on(channel: string, handler: unknown): () => void
  clear(): void
}

interface ExtensionApi {
  registerTool(definition: unknown): void
  on(event: string, handler: unknown): () => void
  registerCommand(name: string, options: unknown): void
  registerShortcut(key: string, options: unknown): void
  registerFlag(name: string, options: unknown): void
  registerProvider(nameOrProvider: string | Record<string, unknown>, config?: unknown): void
  registerMessageRenderer(customType: string, renderer: unknown): void
  registerMarkdownTransformer(transformer: unknown): void
  registerEntryRenderer(customType: string, renderer: unknown): void
  registerToolRenderer(resolver: unknown): void
  registerToolPresenter(presenter: ToolPresenter): void
  registerMessagePresenter(presenter: MessagePresenter): void
  sendMessage(message: unknown, options?: unknown): void
  sendUserMessage(content: unknown, options?: unknown): void
  appendEntry(customType: string, data?: unknown): void
  setSessionName(name: string): void
  setLabel(entryId: string, label: string | undefined): void
  getSessionName(): string | undefined
  exec(command: string, args: string[], options?: ExecOptions): Promise<{ stdout: string; stderr: string; code: number; killed: boolean }>
  getActiveTools(): string[]
  getAllTools(): Record<string, unknown>[]
  setActiveTools(toolNames: string[]): void
  getCommands(): Record<string, unknown>[]
  setModel(model: Record<string, unknown>): Promise<boolean>
  getThinkingLevel(): string
  setThinkingLevel(level: string): void
  unregisterProvider(name: string): void
  registerMcpServer(name: string, config: McpServerConfig): void
  unregisterMcpServer(name: string): void
  getMcpServers(): RegisteredMcpServer[]
  getFlag(name: string): boolean | string | undefined
  getSettings(): Record<string, unknown>
  events: ExtensionEventBus
}

function createExtensionEventBus(): ExtensionEventBus {
  const listeners = new Map<string, Set<(data: unknown) => unknown>>()
  return {
    emit: (channel, data) => {
      for (const listener of listeners.get(channel) ?? []) {
        try {
          Promise.resolve(listener(data)).catch(() => undefined)
        } catch {
          // Cross-extension event failures are isolated from the emitter.
        }
      }
    },
    on: (channel, value) => {
      const registeredHandler = parseExternal(callableSchema, value, `pi.events.on("${channel}") handler`)
      const handler = (data: unknown): unknown => callDynamic(registeredHandler, undefined, [data])
      const listenersForChannel = listeners.get(channel) ?? new Set()
      listenersForChannel.add(handler)
      listeners.set(channel, listenersForChannel)
      return () => {
        listenersForChannel.delete(handler)
        if (listenersForChannel.size === 0) listeners.delete(channel)
      }
    },
    clear: () => listeners.clear(),
  }
}

function cloneSchema(schema: unknown, toolName: string): Record<string, unknown> {
  try {
    const cloned = parseJson(JSON.stringify(schema), `JavaScript tool ${toolName} schema`)
    return parseExternal(jsonObjectSchema, cloned, `JavaScript tool ${toolName} schema`)
  } catch {
    throw new Error(`JavaScript tool ${toolName} parameters must be a JSON schema object`)
  }
}

function normalizeToolResult(result: unknown, toolName: string): ToolResult {
  return parseExternal(toolResultSchema, result, `JavaScript tool ${toolName} result`)
}

function callDynamic(callback: unknown, thisArgument: unknown, arguments_: readonly unknown[]): unknown {
  if (typeof callback !== 'function') throw new Error('dynamic callback is not callable')
  return Reflect.apply(callback, thisArgument, arguments_)
}

function streamBlock(value: unknown): AssistantStreamBlock {
  if (!isRecord(value) || typeof value.type !== 'string') {
    throw new Error('assistant stream initial content contains an invalid block')
  }
  const base = { ...value }
  switch (value.type) {
    case 'text':
      return { kind: 'text', base, chunks: { text: typeof value.text === 'string' ? value.text : '' } }
    case 'thinking':
      return { kind: 'thinking', base, chunks: { text: typeof value.thinking === 'string' ? value.thinking : '' } }
    case 'toolCall':
      return { kind: 'toolCall', base, argumentChunks: undefined }
    default:
      return { kind: 'static', base }
  }
}

function createAssistantStream(initialMessage: Record<string, unknown>): AssistantStreamState {
  if (!Array.isArray(initialMessage.content)) {
    throw new Error('assistant stream initial message is missing content')
  }
  const { content, ...header } = initialMessage
  return { header, content: content.map(streamBlock) }
}

function requireStreamBlock<K extends AssistantStreamBlock['kind']>(
  state: AssistantStreamState,
  index: number,
  kind: K,
): Extract<AssistantStreamBlock, { kind: K }> {
  const block = state.content[index]
  if (!block || block.kind !== kind) {
    throw new Error(`assistant stream content ${index} is not ${kind}`)
  }
  return block as Extract<AssistantStreamBlock, { kind: K }>
}

function setOptional(target: Record<string, unknown>, key: string, value: unknown): void {
  if (value === null || value === undefined) delete target[key]
  else target[key] = value
}

function withStreamBlock(state: AssistantStreamState, index: number, block: AssistantStreamBlock): AssistantStreamState {
  const content = state.content.slice()
  content[index] = block
  return { header: state.header, content }
}

function joinStreamChunks(chunk: AssistantStreamChunk | undefined): string {
  const parts: string[] = []
  for (let current = chunk; current; current = current.previous) parts.push(current.text)
  return parts.reverse().join('')
}

// Each event retains its own immutable stream version. Appending a chunk shares
// the previous prefix without joining/copying it or retaining future deltas.
function applyStreamUpdate(state: AssistantStreamState, update: StreamUpdate): AssistantStreamState {
  switch (update.type) {
    case 'start': {
      const metadata = update.metadata
      const header = { ...state.header, api: metadata.api, provider: metadata.provider, model: metadata.model, timestamp: metadata.timestamp }
      for (const key of ['providerThinkingLevel', 'responseModel', 'responseId', 'diagnostics', 'deferred', 'rawStopReason', 'endTurn']) {
        setOptional(header, key, metadata[key])
      }
      return { ...state, header }
    }
    case 'metadata': {
      const header = { ...state.header }
      for (const [key, value] of Object.entries(update.patch)) {
        if (value !== null) setOptional(header, key, value)
      }
      return { ...state, header }
    }
    case 'contentMetadata': {
      const metadata = update.metadata
      const block = requireStreamBlock(state, update.contentIndex, metadata.type === 'thinking' ? 'thinking' : 'toolCall')
      const base = { ...block.base }
      if (metadata.type === 'thinking') setOptional(base, 'redacted', metadata.redacted)
      else setOptional(base, 'namespace', metadata.namespace)
      return withStreamBlock(state, update.contentIndex, { ...block, base })
    }
    case 'textStart':
      return state.content[update.contentIndex] ? state : withStreamBlock(state, update.contentIndex, {
        kind: 'text',
        base: { type: 'text' },
        chunks: undefined,
      })
    case 'textDelta': {
      const block = requireStreamBlock(state, update.contentIndex, 'text')
      return withStreamBlock(state, update.contentIndex, { ...block, chunks: { text: update.delta, previous: block.chunks } })
    }
    case 'textEnd': {
      const block = requireStreamBlock(state, update.contentIndex, 'text')
      const base = { ...block.base }
      setOptional(base, 'textSignature', update.textSignature)
      return withStreamBlock(state, update.contentIndex, { ...block, base })
    }
    case 'thinkingStart':
      return state.content[update.contentIndex] ? state : withStreamBlock(state, update.contentIndex, {
        kind: 'thinking',
        base: { type: 'thinking' },
        chunks: undefined,
      })
    case 'thinkingDelta': {
      const block = requireStreamBlock(state, update.contentIndex, 'thinking')
      return withStreamBlock(state, update.contentIndex, { ...block, chunks: { text: update.delta, previous: block.chunks } })
    }
    case 'thinkingEnd': {
      const block = requireStreamBlock(state, update.contentIndex, 'thinking')
      const base = { ...block.base }
      setOptional(base, 'thinkingSignature', update.thinkingSignature)
      return withStreamBlock(state, update.contentIndex, { ...block, base })
    }
    case 'toolCallStart':
      return state.content[update.contentIndex] ? state : withStreamBlock(state, update.contentIndex, {
        kind: 'toolCall',
        base: { type: 'toolCall', id: update.id, name: update.name, arguments: null },
        argumentChunks: undefined,
      })
    case 'toolCallDelta': {
      const block = requireStreamBlock(state, update.contentIndex, 'toolCall')
      return withStreamBlock(state, update.contentIndex, {
        ...block, argumentChunks: { text: update.argumentsDelta, previous: block.argumentChunks },
      })
    }
    case 'toolCallEnd': {
      const block = requireStreamBlock(state, update.contentIndex, 'toolCall')
      const base = { ...block.base }
      const rawArguments = joinStreamChunks(block.argumentChunks)
      try {
        base.arguments = rawArguments.length === 0 ? {} : JSON.parse(rawArguments)
      } catch {
        base.arguments = null
      }
      setOptional(base, 'thoughtSignature', update.thoughtSignature)
      return withStreamBlock(state, update.contentIndex, { ...block, base })
    }
    case 'done':
      return { ...state, header: { ...state.header, usage: structuredClone(update.usage), stopReason: update.reason } }
  }
}

function materializeStreamBlock(block: AssistantStreamBlock): Record<string, unknown> {
  switch (block.kind) {
    case 'text':
      return { ...structuredClone(block.base), text: joinStreamChunks(block.chunks) }
    case 'thinking':
      return { ...structuredClone(block.base), thinking: joinStreamChunks(block.chunks) }
    case 'toolCall':
    case 'static':
      return structuredClone(block.base)
  }
}

function materializeAssistantStream(state: AssistantStreamState): Record<string, unknown> {
  return {
    ...structuredClone(state.header),
    content: state.content.map((block, index) => {
      if (!block) throw new Error(`assistant stream content ${index} is missing`)
      return materializeStreamBlock(block)
    }),
  }
}

function defineLazy(target: Record<string, unknown>, key: string, get: () => unknown): void {
  Object.defineProperty(target, key, { enumerable: true, get })
}

function createStreamHookEvent(
  streamId: string,
  state: AssistantStreamState,
  update: StreamUpdate,
): Record<string, unknown> | undefined {
  if (update.type === 'metadata' || update.type === 'contentMetadata') return undefined
  let message: Record<string, unknown> | undefined
  let partial: Record<string, unknown> | undefined
  const ensureSnapshot = (): void => {
    if (partial) return
    partial = materializeAssistantStream(state)
    message = { ...partial }
  }
  const getMessage = (): Record<string, unknown> => {
    ensureSnapshot()
    return message as Record<string, unknown>
  }
  const getPartial = (): Record<string, unknown> => {
    ensureSnapshot()
    return partial as Record<string, unknown>
  }
  const assistantMessageEvent: Record<string, unknown> = (() => {
    switch (update.type) {
      case 'start': return { type: 'start' }
      case 'textStart': return { type: 'text_start', contentIndex: update.contentIndex }
      case 'textDelta': return { type: 'text_delta', contentIndex: update.contentIndex, delta: update.delta }
      case 'textEnd': {
        const projected: Record<string, unknown> = { type: 'text_end', contentIndex: update.contentIndex }
        defineLazy(projected, 'content', () => (getMessage().content as Record<string, unknown>[])[update.contentIndex]?.text ?? '')
        return projected
      }
      case 'thinkingStart': return { type: 'thinking_start', contentIndex: update.contentIndex }
      case 'thinkingDelta': return { type: 'thinking_delta', contentIndex: update.contentIndex, delta: update.delta }
      case 'thinkingEnd': {
        const projected: Record<string, unknown> = { type: 'thinking_end', contentIndex: update.contentIndex }
        defineLazy(projected, 'content', () => (getMessage().content as Record<string, unknown>[])[update.contentIndex]?.thinking ?? '')
        return projected
      }
      case 'toolCallStart': return {
        type: 'toolcall_start', contentIndex: update.contentIndex, id: update.id, toolName: update.name,
      }
      case 'toolCallDelta': return {
        type: 'toolcall_delta', contentIndex: update.contentIndex, delta: update.argumentsDelta,
      }
      case 'toolCallEnd': {
        const projected: Record<string, unknown> = { type: 'toolcall_end', contentIndex: update.contentIndex }
        defineLazy(projected, 'toolCall', () => (getMessage().content as Record<string, unknown>[])[update.contentIndex])
        return projected
      }
      case 'done': return {
        type: update.reason === 'error' || update.reason === 'aborted' ? 'error' : 'done',
        reason: update.reason,
      }
    }
  })()
  if (update.type === 'done') {
    defineLazy(assistantMessageEvent, assistantMessageEvent.type === 'error' ? 'error' : 'message', getPartial)
  } else {
    defineLazy(assistantMessageEvent, 'partial', getPartial)
  }
  const event: Record<string, unknown> = {
    type: 'message_update',
    streamId,
    update,
    assistantMessageEvent,
  }
  defineLazy(event, 'message', getMessage)
  return event
}

function callbackErrorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function parseToolDefinition(value: unknown, path: string): ToolDefinition {
  const result = toolDefinitionSchema.safeParse(value)
  if (!result.success) {
    throw new Error(`registerTool received an invalid definition (${path}): ${z.prettifyError(result.error)}`, { cause: result.error })
  }
  const definition = result.data
  return {
    ...definition,
    execute: (toolCallId, input, signal, update, context) => callDynamic(definition.execute, definition, [toolCallId, input, signal, update, context]),
  }
}

function parseCommandOptions(value: unknown, path: string): CommandOptions {
  const result = commandOptionsSchema.safeParse(value)
  if (!result.success) {
    throw new Error(`registerCommand received invalid options (${path}): ${z.prettifyError(result.error)}`, { cause: result.error })
  }
  const options = result.data
  return {
    ...options,
    handler: (arguments_, context) => callDynamic(options.handler, options, [arguments_, context]),
  }
}

function extensionId(index: number, path: string): string {
  return `js:${index}:${basename(path).replace(/[^a-zA-Z0-9._-]/g, '-')}`
}

function commandSourceInfo(path: string, request: GenerationRequest): CommandManifest['sourceInfo'] {
  const roots = [
    { root: join(request.agentDir, 'extensions'), scope: 'user' as const },
    { root: join(request.cwd, '.pi', 'extensions'), scope: 'project' as const },
  ]
  const match = roots.find(({ root }) => {
    const child = relative(root, path)
    return child === '' || (!child.startsWith('..') && !isAbsolute(child))
  })
  return {
    path,
    source: 'local',
    scope: match?.scope ?? 'temporary',
    origin: 'top-level',
    baseDir: match?.root ?? dirname(path),
  }
}

function replaceNamed<T extends { name: string }>(registrations: T[], registration: T): void {
  const existing = registrations.findIndex(candidate => candidate.name === registration.name)
  if (existing === -1) registrations.push(registration)
  else registrations[existing] = registration
}

export class ExtensionHost {
  #generation = 0
  readonly #generations = new Map<string, GenerationState>()

  async dispatch(
    rawOperation: string,
    nativeContext?: NativeExtensionContext,
  ): Promise<string> {
    const operation = parseHostOperation(rawOperation)
    switch (operation.type) {
      case 'prepareGeneration':
        return JSON.stringify(await this.#prepareGeneration(operation.request))
      case 'evaluateProjectTrust':
        return JSON.stringify(await this.#evaluateProjectTrust(operation.request))
      case 'snapshotHooks': {
        const state = this.#requireGeneration(operation.generationId)
        return JSON.stringify({
          callbacks: state.hooks.snapshot(operation.hook).map(callback => ({
            ...callback, sourcePath: state.sources.get(callback.pluginId),
          })),
        })
      }
      case 'invoke':
        return JSON.stringify(await this.#invoke(operation.invocation, nativeContext) ?? null)
      case 'invokeHookBatch':
        return JSON.stringify(await this.#invokeHookBatch(operation.invocation, nativeContext))
      case 'invokeContextHookBatch':
        return JSON.stringify(await this.#invokeContextHookBatch(operation.invocation, nativeContext))
      case 'invokeStreamHookBatch':
        return JSON.stringify(await this.#invokeStreamHookBatch(operation.invocation, nativeContext))
      case 'releaseStream':
        this.#releaseStream(operation.generationId, operation.streamId)
        return 'null'
      case 'cancel':
        this.#cancel(operation.invocationId)
        return 'null'
      case 'retireGeneration':
        this.#retireGeneration(operation.generationId)
        return 'null'
    }
  }

  async #evaluateProjectTrust(request: ProjectTrustRequest): Promise<ProjectTrustOutcome> {
    const errors: ProjectTrustOutcome['errors'] = []
    const controller = new AbortController()
    const ui = new ExtensionUI({
      agentDir: request.agentDir,
      cwd: request.cwd,
      outputPad: 1,
      showImages: false,
    })
    const baseContext = createExtensionContext({
      payload: { cwd: request.cwd },
      mode: request.mode,
      projectTrusted: false,
      signal: controller.signal,
      command: false,
      assertActive: () => undefined,
    })
    const trustContext = {
      cwd: request.cwd,
      mode: request.mode === 'tui' ? 'interactive' : request.mode,
      hasUI: false,
      ui: baseContext.ui,
    }

    for (const path of request.extensionPaths) {
      const handlers: ((event: Record<string, unknown>, ctx: typeof trustContext) => unknown)[] = []
      const flagValues = new Map<string, boolean | string | undefined>()
      const api: ExtensionApi = {
        registerTool: () => undefined,
        on: (event, value) => {
          const registeredHandler = parseExternal(callableSchema, value, `pi.on("${event}") handler (${path})`)
          if (event !== 'project_trust') return () => undefined
          const handler = (eventValue: Record<string, unknown>, ctx: typeof trustContext): unknown =>
            callDynamic(registeredHandler, undefined, [eventValue, ctx])
          handlers.push(handler)
          let subscribed = true
          return () => {
            if (!subscribed) return
            subscribed = false
            const index = handlers.indexOf(handler)
            if (index !== -1) handlers.splice(index, 1)
          }
        },
        registerCommand: () => undefined,
        registerShortcut: () => undefined,
        registerFlag: (name, options) => {
          if (isRecord(options) && 'default' in options) {
            const value = options.default
            if (typeof value === 'boolean' || typeof value === 'string') flagValues.set(name, value)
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
        exec: async () => ({ stdout: '', stderr: '', code: 1, killed: false }),
        getActiveTools: () => [],
        getAllTools: () => [],
        setActiveTools: () => undefined,
        getCommands: () => [],
        setModel: async () => false,
        getThinkingLevel: () => 'off',
        setThinkingLevel: () => undefined,
        unregisterProvider: () => undefined,
        registerMcpServer: () => undefined,
        unregisterMcpServer: () => undefined,
        getMcpServers: () => [],
        getFlag: name => flagValues.get(name),
        getSettings: () => ({}),
        events: createExtensionEventBus(),
      }

      try {
        const jiti = createJiti(import.meta.url, {
          alias: compatibilityResolver.aliases,
          virtualModules: compatibilityResolver.virtualModules,
          moduleCache: false,
          interopDefault: true,
        })
        const imported = await ui.run(() => jiti.import<unknown>(path, { default: true }))
        const factory = parseExternal(callableSchema, imported, `Extension default export (${path})`)
        await ui.run(() => callDynamic(factory, undefined, [api]))
      } catch (error) {
        errors.push({ path, message: callbackErrorMessage(error) })
        continue
      }

      for (const handler of [...handlers]) {
        try {
          const rawResult = await ui.run(() => handler({ type: 'project_trust', cwd: request.cwd }, trustContext))
          if (rawResult === undefined || rawResult === null) continue
          const parsed = projectTrustResultSchema.safeParse(rawResult)
          if (!parsed.success) {
            errors.push({
              path,
              message: `pi.on("project_trust") returned an invalid result: ${z.prettifyError(parsed.error)}`,
            })
            continue
          }
          if (parsed.data.trusted === 'undecided') continue
          return {
            decision: parsed.data.trusted,
            remember: parsed.data.remember ?? false,
            errors,
          }
        } catch (error) {
          errors.push({ path, message: callbackErrorMessage(error) })
        }
      }
    }

    return { remember: false, errors }
  }

  async #prepareGeneration(request: GenerationRequest): Promise<GenerationManifest> {
    const generationId = `js-${++this.#generation}`
    const extensions = request.extensionPaths.map((path, index) => ({ id: extensionId(index, path), path }))
    const runtime = new ExtensionRuntime(request.cwd, () => {
      this.#requireGeneration(generationId)
    })
    const configuredThemePaths = Array.isArray(request.settings['themes'])
      ? request.settings['themes'].filter((entry): entry is string => typeof entry === 'string')
      : []
    const configuredThemeName = typeof request.settings['theme'] === 'string'
      ? request.settings['theme']
      : undefined
    const state: GenerationState = {
      ui: new ExtensionUI({
        agentDir: request.agentDir,
        cwd: request.cwd,
        projectTrusted: request.projectTrusted,
        extraThemePaths: configuredThemePaths,
        themeName: configuredThemeName,
        outputPad: request.outputPad,
        showImages: request.showImages,
      }),
      callbacks: new Map(),
      active: new Map(),
      events: createExtensionEventBus(),
      mode: request.mode,
      projectTrusted: request.projectTrusted,
      workspace: request.workspace,
      settings: structuredClone(request.settings),
      runtime,
      flagValues: new Map(Object.entries(request.flagValues)),
      registeredFlags: new Map(),
      initializing: true,
      providerRegistrations: [],
      providerCallbacks: new Map(),
      resourcesDiscoverHooks: [],
      mcpServers: new McpServerRegistry(),
      streams: new Map(),
      nextCallbackId: 0,
      hooks: new GenerationHookRegistry(extensions.map(extension => extension.id)),
      sources: new Map(extensions.map(extension => [extension.id, extension.path])),
      registrations: new RegistrationPlanner(),
    }
    this.#generations.set(generationId, state)
    try {
      const agentPlugins: UnplannedAgentPluginManifest[] = []
      const providerPlugins: ProviderPluginManifest[] = []
      const sessionPlugins: SessionPluginManifest[] = []
      const diagnostics: ExtensionDiagnostic[] = []

      for (const { id, path } of extensions) {
        const contribution: Contribution = {
          tools: [],
          commands: [],
          agentHooks: [],
          providerHooks: [],
          sessionHooks: [],
        }
        const api = this.#createExtensionApi(
          generationId,
          id,
          path,
          contribution,
          diagnostics,
          commandSourceInfo(path, request),
          request.mcpServersChanged,
        )
        const jiti = createJiti(import.meta.url, {
          alias: compatibilityResolver.aliases,
          virtualModules: compatibilityResolver.virtualModules,
          moduleCache: false,
          interopDefault: true,
        })
        try {
          const imported = await state.ui.run(() => jiti.import<unknown>(path, { default: true }))
          const factory = parseExternal(callableSchema, imported, `Extension default export (${path})`)
          await state.ui.run(() => callDynamic(factory, undefined, [api]))
        } catch (error) {
          const message = callbackErrorMessage(error)
          if (message.includes(path)) throw error
          throw new Error(`Failed to load extension "${path}": ${message}`, { cause: error })
        }
        agentPlugins.push({
          id,
          tools: contribution.tools,
          commands: contribution.commands,
          hooks: contribution.agentHooks,
        })
        providerPlugins.push({ id, hooks: contribution.providerHooks })
        if (contribution.sessionHooks.length) {
          sessionPlugins.push({ id, hooks: contribution.sessionHooks })
        }
      }

      const unknownFlags = [...state.flagValues.keys()].filter(name => !state.registeredFlags.has(name))
      if (unknownFlags.length > 0) {
        throw new Error(`Unknown JavaScript extension flag${unknownFlags.length === 1 ? '' : 's'}: ${unknownFlags.map(name => `--${name}`).join(', ')}`)
      }

      for (const mutation of request.mcpServerMutations) {
        const owner = extensions.find(extension => extension.path === mutation.extensionPath)
        if (!owner) {
          throw new Error(`stale MCP server mutation for extension ${mutation.extensionPath}`)
        }
        if (mutation.type === 'register') {
          state.mcpServers.register(owner.id, owner.path, mutation.name, mutation.config)
        } else {
          state.mcpServers.unregister(mutation.name, owner.path)
        }
      }

      state.initializing = false

      const discoveredSkillPaths: string[] = []
      const discoveredPromptPaths: string[] = []
      const discoveredThemePaths: string[] = []
      const appendUniquePaths = (target: string[], entries: readonly string[] | undefined, baseDir: string): void => {
        if (!entries?.length) return
        for (const rawPath of entries) {
          const resolved = isAbsolute(rawPath) || rawPath.startsWith('~')
            ? rawPath
            : resolve(baseDir, rawPath)
          if (!target.includes(resolved)) target.push(resolved)
        }
      }
      for (const subscription of [...state.resourcesDiscoverHooks]) {
        const controller = new AbortController()
        const ctx = this.#extensionContext(
          { cwd: request.cwd },
          generationId,
          controller.signal,
          undefined,
          false,
        )
        try {
          const rawResult = await state.ui.run(() =>
            subscription.handler(
              { type: 'resources_discover', cwd: request.cwd, reason: request.reason },
              ctx,
            ),
          )
          if (rawResult !== undefined && rawResult !== null) {
            const parsed = parseExternal(
              resourcesDiscoverResultSchema,
              rawResult,
              `pi.on("resources_discover") result (${subscription.path})`,
            )
            const extensionBaseDir = dirname(subscription.path)
            appendUniquePaths(discoveredSkillPaths, parsed.skillPaths, extensionBaseDir)
            appendUniquePaths(discoveredPromptPaths, parsed.promptPaths, extensionBaseDir)
            appendUniquePaths(discoveredThemePaths, parsed.themePaths, extensionBaseDir)
          }
        } catch (error) {
          diagnostics.push({
            pluginId: subscription.pluginId,
            path: subscription.path,
            feature: 'pi.on("resources_discover")',
            status: 'error',
            message: callbackErrorMessage(error),
          })
        } finally {
          controller.abort()
        }
      }
      if (discoveredThemePaths.length > 0) {
        state.ui.setExtraThemePaths(discoveredThemePaths)
      }

      let storedAuth: Record<string, unknown> = {}
      try {
        const rawAuth = await readFile(join(request.agentDir, 'auth.json'), 'utf8')
        const parsedAuth = parseJson(rawAuth, 'auth.json')
        if (isRecord(parsedAuth)) storedAuth = parsedAuth
      } catch {
        storedAuth = {}
      }

      for (const registration of state.providerRegistrations) {
        const bundle = state.providerCallbacks.get(registration.name)
        const rawCredential = storedAuth[registration.name]
        const storedCredential = isRecord(rawCredential) ? rawCredential : undefined
        const oauthCredentials = storedCredential && storedCredential['type'] === 'oauth'
          ? (() => {
              const { type: _ignored, ...rest } = storedCredential
              return rest
            })()
          : undefined

        if (!request.offline && bundle?.refreshModels) {
          const controller = new AbortController()
          let publishedModels: unknown[] | undefined
          try {
            const refreshResult = await state.ui.run(() =>
              callDynamic(bundle.refreshModels!, undefined, [{
                credential: storedCredential,
                stored: undefined,
                allowNetwork: true,
                force: false,
                signal: controller.signal,
                baseUrl: typeof registration.config.baseUrl === 'string' ? registration.config.baseUrl : undefined,
                publish: async (publication: unknown) => {
                  if (isRecord(publication) && Array.isArray(publication.models)) {
                    publishedModels = publication.models
                  }
                  return true
                },
              }]),
            )
            const refreshedModels = Array.isArray(refreshResult) ? refreshResult : publishedModels
            if (Array.isArray(refreshedModels)) {
              registration.config.models = refreshedModels.map(entry =>
                parseExternal(providerModelSchema, entry, `pi.registerProvider refreshModels model (${bundle.path})`),
              )
            }
          } catch (error) {
            diagnostics.push({
              pluginId: bundle.pluginId,
              path: bundle.path,
              feature: 'pi.registerProvider.refreshModels',
              status: 'error',
              message: callbackErrorMessage(error),
            })
          } finally {
            controller.abort()
          }
        }

        if (oauthCredentials && bundle?.modifyModels) {
          try {
            const currentModels = Array.isArray(registration.config.models) ? registration.config.models : []
            const modified = await state.ui.run(() =>
              callDynamic(bundle.modifyModels!, undefined, [currentModels, oauthCredentials]),
            )
            if (Array.isArray(modified)) {
              registration.config.models = modified.map(entry =>
                parseExternal(providerModelSchema, entry, `pi.registerProvider oauth.modifyModels (${bundle.path})`),
              )
            }
          } catch (error) {
            diagnostics.push({
              pluginId: bundle.pluginId,
              path: bundle.path,
              feature: 'pi.registerProvider.oauth.modifyModels',
              status: 'error',
              message: callbackErrorMessage(error),
            })
          }
        }
      }

      return {
        generationId,
        dynamicHooks: true,
        agentPlugins: state.registrations.plan(agentPlugins),
        providerPlugins,
        providerRegistrations: state.providerRegistrations,
        mcpServerRegistrations: state.mcpServers.list(),
        sessionPlugins,
        discoveredResources: {
          skillPaths: discoveredSkillPaths,
          promptPaths: discoveredPromptPaths,
          themePaths: discoveredThemePaths,
        },
        diagnostics,
      }
    } catch (error) {
      this.#retireGeneration(generationId)
      throw error
    }
  }

  #createExtensionApi(
    generationId: string,
    pluginId: string,
    path: string,
    contribution: Contribution,
    diagnostics: ExtensionDiagnostic[],
    sourceInfo: CommandManifest['sourceInfo'],
    mcpServersChanged: boolean,
  ): ExtensionApi {
    const state = this.#requireGeneration(generationId)
    const registeredFlags = new Set<string>()
    const inactive = (feature: string): void => {
      if (diagnostics.some(diagnostic => diagnostic.pluginId === pluginId && diagnostic.feature === feature)) return
      diagnostics.push({
        pluginId,
        path,
        feature,
        status: 'inactive',
        message: `${feature} is recognized but inactive in the pi-rs JavaScript host`,
      })
    }
    const enableUi = () => {
      if (contribution.sessionHooks.some(hook => hook.callbackId.endsWith(':ui-start'))) return
      const callbackId = `${pluginId}:ui-start`
      this.#registerCallback(state, callbackId, async (_invocation, _signal, nativeContext) => {
        if (nativeContext && state.mode === 'tui') { state.ui.bind(nativeContext); state.ui.activate() }
      })
      contribution.sessionHooks.push({ name: 'session_start', callbackId })
    }
    return {
      registerTool: value => {
        const definition = parseToolDefinition(value, path)
        const activeRegistration = state.registrations.acceptsTool(pluginId, definition.name)
        if (state.mode === 'tui' && activeRegistration) {
          state.ui.transcript.registerTool(definition.name, definition as ToolRenderers)
          enableUi()
        }
        const callbackId = this.#nextCallbackId(state, pluginId, 'tool')
        const prepareCallbackId = definition.prepareArguments === undefined
          ? undefined
          : this.#nextCallbackId(state, pluginId, 'tool-prepare')
        if (prepareCallbackId !== undefined) {
          this.#registerCallback(state, prepareCallbackId, async (invocation, signal, nativeContext, uiSignal) => {
            const payload = parseExternal(
              toolPreparationPayloadSchema,
              invocation.payload,
              `JavaScript tool ${definition.name} preparation payload`,
            )
            return definition.prepareArguments?.(payload.input, this.#extensionContext(payload.context, generationId, signal, nativeContext, false, undefined, uiSignal))
          })
        }
        this.#registerCallback(state, callbackId, async (invocation, signal, nativeContext, uiSignal) => {
          const payload = parseExternal(toolInvocationPayloadSchema, invocation.payload, `JavaScript tool ${definition.name} invocation payload`)
          const update = nativeContext?.update === undefined
            ? undefined
            : (partial: unknown): void => {
                const normalized = parseExternal(toolUpdateSchema, partial, `JavaScript tool ${definition.name} update`)
                nativeContext.update?.(JSON.stringify(normalized))
              }
          const result = await definition.execute(payload.context.toolCallId, payload.input, signal, update, this.#extensionContext(payload.context, generationId, signal, nativeContext, false, undefined, uiSignal))
          return normalizeToolResult(result, definition.name)
        })
        replaceNamed(contribution.tools, {
          callbackId,
          prepareCallbackId,
          name: definition.name,
          label: definition.label ?? definition.name,
          description: definition.description ?? '',
          parameters: cloneSchema(definition.parameters, definition.name),
          promptSnippet: definition.promptSnippet,
          promptGuidelines: definition.promptGuidelines ?? [],
          ...(definition.namespace === undefined ? {} : { namespace: definition.namespace }),
          executionMode: definition.executionMode ?? 'parallel',
        })
      },
      on: (event, value) => {
        this.#requireGeneration(generationId)
        const registeredHandler = parseExternal(callableSchema, value, `pi.on(\"${event}\") handler (${path})`)
        const handler: HookHandler = (eventValue, context) => callDynamic(registeredHandler, undefined, [eventValue, context])
        if (event === 'resources_discover') {
          const subscription: ResourcesDiscoverSubscription = { pluginId, path, handler }
          state.resourcesDiscoverHooks.push(subscription)
          let subscribed = true
          return () => {
            if (!subscribed) return
            subscribed = false
            const index = state.resourcesDiscoverHooks.indexOf(subscription)
            if (index !== -1) state.resourcesDiscoverHooks.splice(index, 1)
          }
        }
        if (event === 'project_trust') {
          return () => undefined
        }
        const mcpServersChange = event === 'mcp_servers_change'
        // Late MCP mutations publish a whole replacement generation. Deliver its complete registry
        // only after activation; ordinary reloads must not synthesize a change event.
        if (mcpServersChange && !mcpServersChanged) return () => undefined
        const nativeEvent = mcpServersChange ? 'session_start' : event
        const target = AGENT_HOOKS.has(nativeEvent) ? contribution.agentHooks : PROVIDER_HOOKS.has(nativeEvent) ? contribution.providerHooks : SESSION_HOOKS.has(nativeEvent) ? contribution.sessionHooks : undefined
        if (!target) {
          if (KNOWN_HOOKS.has(event)) {
            inactive(`pi.on(\"${event}\")`)
            return () => undefined
          }
          throw new Error(`pi.on(\"${event}\") is not a recognized Pi hook (${path})`)
        }
        const callbackId = this.#nextCallbackId(state, pluginId, `hook-${event}`)
        this.#registerCallback(state, callbackId, async (invocation, signal, nativeContext, uiSignal) => {
          const payload = parseExternal(hookInvocationPayloadSchema, invocation.payload, `JavaScript hook ${event} invocation payload`)
          const eventValue = mcpServersChange
            ? { type: 'mcp_servers_change', servers: state.mcpServers.publicList() }
            : payload.event
          const chainedSystemPrompt = event === 'before_agent_start' && typeof eventValue.systemPrompt === 'string'
            ? eventValue.systemPrompt
            : undefined
          const currentSystemPrompt = chainedSystemPrompt === undefined
            ? undefined
            : () => {
                this.#requireGeneration(generationId)
                if (eventValue.supportsSystemPromptOptions !== true || typeof nativeContext?.query !== 'function') {
                  return chainedSystemPrompt
                }
                return parseExternal(
                  z.string(),
                  parseJson(
                    nativeContext.query(JSON.stringify({
                      type: 'renderSystemPrompt',
                      options: eventValue.systemPromptOptions,
                    })),
                    'native extension context renderSystemPrompt result',
                  ),
                  'native extension context renderSystemPrompt result',
                )
              }
          if (currentSystemPrompt !== undefined) {
            Object.defineProperty(eventValue, 'systemPrompt', {
              configurable: true,
              enumerable: true,
              get: currentSystemPrompt,
            })
          }
          let result: unknown
          let boundaryError: string | undefined
          let promptError: string | undefined
          try {
            result = await handler(
              eventValue,
              this.#extensionContext(
                payload.context,
                generationId,
                signal,
                nativeContext,
                false,
                currentSystemPrompt,
                uiSignal,
              ),
            )
          } catch (error) {
            if (event === 'before_agent_start' && eventValue.supportsSystemPromptOptions === true) {
              promptError = error instanceof Error ? error.message : String(error)
            } else {
              if (event !== 'turn_end' && event !== 'agent_before_settle') throw error
              boundaryError = error instanceof Error ? error.message : String(error)
            }
          }
          const resultRecord = isRecord(result) ? result : undefined
          if (event === 'turn_end' || event === 'agent_before_settle') {
            return {
              entries: resultRecord?.entries !== undefined ? resultRecord.entries : eventValue.entries,
              continue: resultRecord?.continue,
              __boundaryError: boundaryError,
            }
          }
          if (event === 'before_agent_start' && (resultRecord || eventValue.systemPromptOptions !== undefined)) {
            return {
              ...(resultRecord ? parseExternal(
                beforeAgentStartResultSchema,
                resultRecord,
                `pi.on("before_agent_start") result (${path})`,
              ) : {}),
              __systemPromptOptions: eventValue.systemPromptOptions,
              ...(promptError === undefined ? {} : { __promptError: promptError }),
            }
          }
          if (event === 'tool_call') {
            return { ...(resultRecord ?? {}), input: eventValue.input }
          }
          if (event === 'before_provider_headers') {
            return parseExternal(
              providerHeadersSchema,
              eventValue.headers,
              `pi.on("before_provider_headers") mutated headers (${path})`,
            )
          }
          if (event === 'after_provider_response') return null
          if (event === 'user_bash') return this.#prepareUserBashResult(state, pluginId, result)
          return result ?? null
        })
        target.push({ name: nativeEvent, callbackId })
        return state.hooks.subscribe(pluginId, nativeEvent, callbackId)
      },
      registerCommand: (name, value) => {
        if (!name) throw new Error(`registerCommand requires a name and handler (${path})`)
        const options = parseCommandOptions(value, path)
        const callbackId = this.#nextCallbackId(state, pluginId, 'command')
        this.#registerCallback(state, callbackId, async (invocation, signal, nativeContext, uiSignal) => {
          const payload = parseExternal(commandInvocationPayloadSchema, invocation.payload, `JavaScript command ${name} invocation payload`)
          const context = this.#extensionContext(payload.context, generationId, signal, nativeContext, true, undefined, uiSignal) as ExtensionCommandContext
          const result = await options.handler(payload.arguments, context)
          if (typeof result === 'string') return { action: 'transform', text: result }
          return isRecord(result) && result.action ? result : { action: 'handled' }
        })
        replaceNamed(contribution.commands, {
          callbackId,
          name,
          description: options.description ?? '',
          argumentHint: options.argumentHint,
          sourceInfo,
        })
      },
      registerShortcut: (key, value) => {
        const handler = typeof value === 'function' ? value : isRecord(value) ? value.handler : undefined
        if (typeof handler !== 'function') throw new Error(`registerShortcut requires a handler (${path})`)
        state.ui.registerShortcut(key, async () => {
          await state.ui.run(async () => {
            const active = this.#startInvocation(state, `${pluginId}:shortcut:${key}:${Date.now()}`)
            try {
              const context = this.#extensionContext({}, generationId, active.signal, state.ui.nativeContext, false, undefined, active.uiSignal)
              await callDynamic(handler, undefined, [context])
            } finally { active.finish() }
          })
        })
        enableUi()
      },
      registerFlag: (name, value) => {
        if (!name) throw new Error(`registerFlag requires a non-empty name (${path})`)
        const options = parseExternal(z.looseObject({
          type: z.enum(['boolean', 'string']),
          default: z.union([z.boolean(), z.string()]).optional(),
        }), value, `pi.registerFlag("${name}") options`)
        if (options.default !== undefined && typeof options.default !== options.type) {
          throw new Error(`pi.registerFlag("${name}") default must be ${options.type}`)
        }
        const existingType = state.registeredFlags.get(name)
        if (existingType !== undefined) {
          registeredFlags.add(name)
          return
        }
        registeredFlags.add(name)
        state.registeredFlags.set(name, options.type)
        if (state.flagValues.has(name)) {
          const value = state.flagValues.get(name)
          if (typeof value !== options.type) {
            throw new Error(`JavaScript extension flag --${name} requires a ${options.type} value`)
          }
        } else {
          state.flagValues.set(name, options.default)
        }
      },
      registerProvider: (nameOrProvider, value) => {
        const normalized = normalizeProviderRegistration(nameOrProvider, value, path)
        if (!state.initializing) {
          state.runtime.notify({
            type: 'registerProvider',
            name: normalized.name,
            config: normalized.config,
          })
          return
        }

        let streamSimpleCallbackId: string | undefined
        if (normalized.streamSimple) {
          streamSimpleCallbackId = this.#nextCallbackId(state, pluginId, 'provider-stream')
          const handler = normalized.streamSimple
          this.#registerCallback(state, streamSimpleCallbackId, async (invocation, signal, nativeContext) => {
            const payload = parseExternal(jsonObjectSchema, invocation.payload, `JavaScript provider ${normalized.name} stream payload`)
            return runProviderStreamCallback(handler, payload, signal, nativeContext)
          })
        }

        let refreshModelsCallbackId: string | undefined
        if (normalized.refreshModels) {
          refreshModelsCallbackId = this.#nextCallbackId(state, pluginId, 'provider-refresh-models')
          const handler = normalized.refreshModels
          this.#registerCallback(state, refreshModelsCallbackId, async (invocation, signal) => {
            const payload = parseExternal(jsonObjectSchema, invocation.payload, `JavaScript provider ${normalized.name} refreshModels payload`)
            return callDynamic(handler, undefined, [{ ...payload, signal }])
          })
        }

        let oauthManifest: ProviderRegistrationManifest['oauth']
        if (normalized.oauth) {
          const oauth = normalized.oauth
          let loginCallbackId: string | undefined
          if (oauth.login) {
            loginCallbackId = this.#nextCallbackId(state, pluginId, 'provider-oauth-login')
            const handler = oauth.login
            this.#registerCallback(state, loginCallbackId, async invocation => callDynamic(handler, oauth, [invocation.payload]))
          }
          let refreshTokenCallbackId: string | undefined
          if (oauth.refreshToken) {
            refreshTokenCallbackId = this.#nextCallbackId(state, pluginId, 'provider-oauth-refresh')
            const handler = oauth.refreshToken
            this.#registerCallback(state, refreshTokenCallbackId, async (invocation, signal) => {
              const payload = parseExternal(jsonObjectSchema, invocation.payload, `JavaScript provider ${normalized.name} oauth.refreshToken payload`)
              const credentials = 'credentials' in payload ? payload.credentials : payload
              return callDynamic(handler, oauth, [credentials, signal])
            })
          }
          let getApiKeyCallbackId: string | undefined
          if (oauth.getApiKey) {
            getApiKeyCallbackId = this.#nextCallbackId(state, pluginId, 'provider-oauth-api-key')
            const handler = oauth.getApiKey
            this.#registerCallback(state, getApiKeyCallbackId, async invocation => {
              const payload = parseExternal(jsonObjectSchema, invocation.payload, `JavaScript provider ${normalized.name} oauth.getApiKey payload`)
              const credentials = 'credentials' in payload ? payload.credentials : payload
              return callDynamic(handler, oauth, [credentials])
            })
          }
          let modifyModelsCallbackId: string | undefined
          if (oauth.modifyModels) {
            modifyModelsCallbackId = this.#nextCallbackId(state, pluginId, 'provider-oauth-modify-models')
            const handler = oauth.modifyModels
            this.#registerCallback(state, modifyModelsCallbackId, async invocation => {
              const payload = parseExternal(jsonObjectSchema, invocation.payload, `JavaScript provider ${normalized.name} oauth.modifyModels payload`)
              return callDynamic(handler, oauth, [payload.models ?? [], payload.credentials])
            })
          }
          oauthManifest = {
            ...(oauth.name === undefined ? {} : { displayName: oauth.name }),
            ...(loginCallbackId === undefined ? {} : { loginCallbackId }),
            ...(refreshTokenCallbackId === undefined ? {} : { refreshTokenCallbackId }),
            ...(getApiKeyCallbackId === undefined ? {} : { getApiKeyCallbackId }),
            ...(modifyModelsCallbackId === undefined ? {} : { modifyModelsCallbackId }),
            ...(oauth.isSubscription ? { isSubscription: true } : {}),
            ...(oauth.usesCallbackServer ? { usesCallbackServer: true } : {}),
          }
        }

        const registration: ProviderRegistrationManifest = {
          pluginId,
          path,
          name: normalized.name,
          config: normalized.config,
          ...(streamSimpleCallbackId === undefined ? {} : { streamSimpleCallbackId }),
          ...(refreshModelsCallbackId === undefined ? {} : { refreshModelsCallbackId }),
          ...(oauthManifest === undefined ? {} : { oauth: oauthManifest }),
        }
        replaceNamed(state.providerRegistrations, registration)
        if (normalized.refreshModels || normalized.oauth?.modifyModels) {
          state.providerCallbacks.set(normalized.name, {
            pluginId,
            path,
            refreshModels: normalized.refreshModels,
            modifyModels: normalized.oauth?.modifyModels,
          })
        } else {
          state.providerCallbacks.delete(normalized.name)
        }
      },
      registerMessageRenderer: (customType, renderer) => {
        if (state.mode !== 'tui') return inactive('pi.registerMessageRenderer')
        state.ui.transcript.registerMessage(customType, renderer); enableUi()
      },
      registerMarkdownTransformer: transformer => {
        if (state.mode !== 'tui') return inactive('pi.registerMarkdownTransformer')
        state.ui.transcript.registerMarkdown(transformer); enableUi()
      },
      registerEntryRenderer: (customType, renderer) => {
        if (state.mode !== 'tui') return inactive('pi.registerEntryRenderer')
        state.ui.transcript.registerEntry(customType, renderer); enableUi()
      },
      registerToolRenderer: resolver => {
        if (state.mode !== 'tui') return inactive('pi.registerToolRenderer')
        state.ui.transcript.registerResolver(resolver); enableUi()
      },
      registerToolPresenter: presenter => {
        if (state.mode !== 'tui') return inactive('pi.registerToolPresenter')
        state.ui.transcript.registerToolPresenter(presenter); enableUi()
      },
      registerMessagePresenter: presenter => {
        if (state.mode !== 'tui') return inactive('pi.registerMessagePresenter')
        state.ui.transcript.registerMessagePresenter(presenter); enableUi()
      },
      sendMessage: (message, options) => state.runtime.notify({ type: 'sendMessage', message, options }),
      sendUserMessage: (content, options) => state.runtime.notify({ type: 'sendUserMessage', content, options }),
      appendEntry: (customType, data) => state.runtime.notify({ type: 'appendEntry', customType, data }),
      setSessionName: name => state.runtime.notify({ type: 'setSessionName', name }),
      setLabel: (entryId, label) => state.runtime.notify({ type: 'setLabel', entryId, label }),
      getSessionName: () => state.runtime.query(
        { type: 'sessionName' },
        optionalStringSchema,
        () => undefined,
      ),
      exec: (command, args, options) => state.runtime.exec(command, args, options),
      getActiveTools: () => state.runtime.query(
        { type: 'activeTools' },
        z.array(z.string()),
        () => [],
      ),
      getAllTools: () => state.runtime.query(
        { type: 'allTools' },
        z.array(jsonObjectSchema),
        () => [],
      ),
      setActiveTools: toolNames => state.runtime.notify({ type: 'setActiveTools', toolNames }),
      getCommands: () => state.runtime.query(
        { type: 'commands' },
        z.array(jsonObjectSchema),
        () => [],
      ),
      setModel: async model => {
        const provider = typeof model.provider === 'string' ? model.provider : undefined
        const modelId = typeof model.id === 'string' ? model.id : undefined
        if (!provider || !modelId) return false
        return state.runtime.request(
          { type: 'setModel', provider, modelId },
          z.boolean(),
        )
      },
      getThinkingLevel: () => state.runtime.query(
        { type: 'thinkingLevel' },
        z.string(),
        () => 'off',
      ),
      setThinkingLevel: level => state.runtime.notify({ type: 'setThinkingLevel', level }),
      unregisterProvider: name => {
        if (!name.trim()) throw new Error(`unregisterProvider requires a non-empty name (${path})`)
        if (state.initializing) {
          state.providerCallbacks.delete(name)
          state.providerRegistrations.splice(
            0,
            state.providerRegistrations.length,
            ...state.providerRegistrations.filter(registration => registration.name !== name),
          )
        } else {
          state.runtime.notify({ type: 'unregisterProvider', name })
        }
      },
      registerMcpServer: (name, config) => {
        const previous = state.mcpServers.get(name, path)
        state.mcpServers.register(pluginId, path, name, config)
        if (state.initializing) return
        const registered = state.mcpServers.get(name, path)
        if (!registered) throw new Error(`MCP server ${JSON.stringify(name)} was not registered (${path})`)
        try {
          state.runtime.notify({
            type: 'registerMcpServer',
            extensionPath: path,
            name: registered.name,
            config: registered.config,
          })
        } catch (error) {
          if (previous) state.mcpServers.register(previous.pluginId, previous.path, previous.name, previous.config)
          else state.mcpServers.unregister(name, path)
          throw error
        }
      },
      unregisterMcpServer: name => {
        const previous = state.mcpServers.get(name, path)
        if (!state.mcpServers.unregister(name, path) || state.initializing) return
        try {
          state.runtime.notify({ type: 'unregisterMcpServer', extensionPath: path, name })
        } catch (error) {
          if (previous) state.mcpServers.register(previous.pluginId, previous.path, previous.name, previous.config)
          throw error
        }
      },
      getMcpServers: () => state.mcpServers.publicList(),
      getFlag: name => registeredFlags.has(name) ? state.flagValues.get(name) : undefined,
      getSettings: () => {
        this.#requireGeneration(generationId)
        return structuredClone(state.settings)
      },
      events: state.events,
    }
  }

  #registerCallback(state: GenerationState, callbackId: string, callback: ExtensionCallback): void {
    if (state.callbacks.has(callbackId)) {
      throw new Error(`duplicate JavaScript callback id: ${callbackId}`)
    }
    state.callbacks.set(callbackId, (invocation, signal, native, uiSignal) => state.ui.run(() => callback(invocation, signal, native, uiSignal)))
  }

  #prepareUserBashResult(state: GenerationState, pluginId: string, value: unknown): unknown {
    if (value === undefined) return null
    const invalid = 'Invalid user_bash handler result: return undefined for local execution or exactly one valid { operations } or { result } object'
    if (!isRecord(value) || (value.operations !== undefined) === (value.result !== undefined)) throw new Error(invalid)
    if (value.result !== undefined) {
      if (!isRecord(value.result) || !('exitCode' in value.result)) throw new Error(invalid)
      const result = z.looseObject({
        output: z.string(), exitCode: z.number().int().optional(), cancelled: z.boolean(),
        truncated: z.boolean(), fullOutputPath: z.string().optional(),
      }).safeParse(value.result)
      if (!result.success) throw new Error(invalid)
      return { result: result.data }
    }
    const operations = z.looseObject({ exec: callableSchema }).safeParse(value.operations)
    if (!operations.success) throw new Error(invalid)
    const callbackId = this.#nextCallbackId(state, pluginId, 'user-bash-operations')
    this.#registerCallback(state, callbackId, async (invocation, signal, nativeContext) => {
      try {
        const payload = z.strictObject({ command: z.string(), cwd: z.string() }).parse(invocation.payload)
        if (!nativeContext?.bashData) throw new Error('Custom bash operations require native output streaming')
        const result = await callDynamic(operations.data.exec, value.operations, [payload.command, payload.cwd, {
          signal,
          onData: (bytes: Buffer) => nativeContext.bashData!(bytes),
        }])
        return z.looseObject({ exitCode: z.number().int().nullable() }).parse(result)
      } finally {
        state.callbacks.delete(callbackId)
      }
    })
    return { operationsCallbackId: callbackId }
  }

  #nextCallbackId(state: GenerationState, pluginId: string, kind: string): string {
    return `${pluginId}:${kind}:${state.nextCallbackId++}`
  }

  #requireGeneration(generationId: string): GenerationState {
    const state = this.#generations.get(generationId)
    if (!state) throw new Error(`JavaScript generation is retired: ${generationId}`)
    return state
  }

  #startInvocation(state: GenerationState, invocationId: string) {
    const invocation = new AbortController()
    const ui = new AbortController()
    state.active.set(invocationId, {
      cancel() {
        invocation.abort()
        ui.abort()
      },
    })
    return {
      signal: invocation.signal,
      uiSignal: ui.signal,
      finish() {
        // Normal completion ends the callback's invocation signal (`ctx.signal`)
        // while keeping `uiSignal` live for retained UI contexts (footers,
        // widgets, floating overlays) until explicit cancellation or retirement.
        invocation.abort()
        state.active.delete(invocationId)
      },
    }
  }

  #extensionContext(
    context: Record<string, unknown>,
    generationId: string,
    signal: AbortSignal,
    nativeContext: NativeExtensionContext | undefined,
    command: boolean,
    currentSystemPrompt?: () => string,
    uiSignal?: AbortSignal,
  ): ExtensionContext | ExtensionCommandContext {
    const parsedContext = extensionContextInputSchema.parse(context)
    const state = this.#requireGeneration(generationId)
    const contextFacade = createExtensionContext({
      ui: state.ui,
      payload: { workspace: state.workspace, ...context, ...parsedContext },
      nativeContext,
      mode: state.mode,
      projectTrusted: state.projectTrusted,
      signal,
      uiSignal,
      command,
      assertActive: () => {
        this.#requireGeneration(generationId)
      },
    })
    if (currentSystemPrompt !== undefined) {
      contextFacade.getSystemPrompt = currentSystemPrompt
    }
    return contextFacade
  }

  async #invoke(
    invocation: Invocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<unknown> {
    const state = this.#requireGeneration(invocation.generationId)
    state.runtime.bind(nativeContext)
    const callback = state.callbacks.get(invocation.callbackId)
    if (!callback) throw new Error(`Unknown JavaScript callback: ${invocation.callbackId}`)
    const active = this.#startInvocation(state, invocation.invocationId)
    try {
      return await callback(invocation, active.signal, nativeContext, active.uiSignal)
    } finally {
      active.finish()
    }
  }

  async #invokeHookBatch(
    invocation: HookBatchInvocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<{ errors: { callbackId: string; message: string }[] }> {
    const state = this.#requireGeneration(invocation.generationId)
    state.runtime.bind(nativeContext)
    const active = this.#startInvocation(state, invocation.invocationId)
    const event = invocation.event
    const errors: { callbackId: string; message: string }[] = []
    try {
      for (const entry of invocation.callbacks) {
        if (active.signal.aborted) break
        const callback = state.callbacks.get(entry.callbackId)
        if (!callback) {
          errors.push({
            callbackId: entry.callbackId,
            message: `Unknown JavaScript callback: ${entry.callbackId}`,
          })
          continue
        }
        const callbackInvocation: Invocation = {
          invocationId: invocation.invocationId,
          generationId: invocation.generationId,
          callbackId: entry.callbackId,
          kind: 'agentHook',
          payload: {
            hook: invocation.hook,
            context: entry.context,
            event,
          },
        }
        try {
          await callback(callbackInvocation, active.signal, nativeContext, active.uiSignal)
        } catch (error) {
          errors.push({ callbackId: entry.callbackId, message: callbackErrorMessage(error) })
        }
      }
      return { errors }
    } finally {
      active.finish()
    }
  }

  async #invokeContextHookBatch(
    invocation: ContextHookBatchInvocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<{ processed: number; errors: { callbackId: string; message: string }[]; replacement?: { messages: unknown } }> {
    const state = this.#requireGeneration(invocation.generationId)
    const active = this.#startInvocation(state, invocation.invocationId)
    const errors: { callbackId: string; message: string }[] = []
    let processed = 0
    try {
      for (const entry of invocation.callbacks) {
        if (active.signal.aborted) break
        processed++
        const callback = state.callbacks.get(entry.callbackId)
        if (!callback) {
          errors.push({ callbackId: entry.callbackId, message: `Unknown JavaScript callback: ${entry.callbackId}` })
          continue
        }
        // Keep the existing per-hook mutable input and signal lifetimes. Only
        // returned replacements advance the chain; retained inputs stay detached.
        const callbackController = new AbortController()
        const cancel = (): void => callbackController.abort()
        active.signal.addEventListener('abort', cancel, { once: true })
        try {
          // Another invocation may have rebound retained Pi APIs while the
          // preceding hook awaited. Match individual callback dispatch.
          state.runtime.bind(nativeContext)
          const result = await callback({
            invocationId: invocation.invocationId, generationId: invocation.generationId,
            callbackId: entry.callbackId, kind: 'agentHook',
            payload: { hook: 'context', context: entry.context, event: { type: 'context', messages: structuredClone(invocation.messages) } },
          }, callbackController.signal, nativeContext, active.uiSignal)
          // Individual dispatch ends the callback before encoding its result.
          callbackController.abort()
          // Preserve JSON result semantics, including unserializable hook errors.
          // Rust remains the sole validator/normalizer of message replacements.
          const wireResult: unknown = JSON.parse(JSON.stringify(result ?? null))
          if (isRecord(wireResult) && wireResult.messages !== undefined) {
            return { processed, errors, replacement: { messages: wireResult.messages } }
          }
        } catch (error) {
          errors.push({ callbackId: entry.callbackId, message: callbackErrorMessage(error) })
        } finally {
          callbackController.abort()
          active.signal.removeEventListener('abort', cancel)
        }
      }
      return { processed, errors }
    } finally {
      active.finish()
    }
  }

  async #invokeStreamHookBatch(
    invocation: StreamHookBatchInvocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<{ errors: { callbackId: string; message: string }[] }> {
    const generation = this.#requireGeneration(invocation.generationId)
    generation.runtime.bind(nativeContext)
    let stream: AssistantStreamState
    if (invocation.initialMessage) {
      stream = createAssistantStream(invocation.initialMessage)
      generation.streams.set(invocation.streamId, stream)
    } else {
      const current = generation.streams.get(invocation.streamId)
      if (!current) {
        throw new Error(`Assistant stream ${invocation.streamId} has no initial message`)
      }
      stream = applyStreamUpdate(current, invocation.update)
      generation.streams.set(invocation.streamId, stream)
    }
    const event = createStreamHookEvent(invocation.streamId, stream, invocation.update)
    if (!event) return { errors: [] }

    const active = this.#startInvocation(generation, invocation.invocationId)
    const errors: { callbackId: string; message: string }[] = []
    try {
      for (const entry of invocation.callbacks) {
        if (active.signal.aborted) break
        const callback = generation.callbacks.get(entry.callbackId)
        if (!callback) {
          errors.push({
            callbackId: entry.callbackId,
            message: `Unknown JavaScript callback: ${entry.callbackId}`,
          })
          continue
        }
        const callbackInvocation: Invocation = {
          invocationId: invocation.invocationId,
          generationId: invocation.generationId,
          callbackId: entry.callbackId,
          kind: 'agentHook',
          payload: {
            hook: 'message_update',
            context: entry.context,
            event,
          },
        }
        try {
          await callback(callbackInvocation, active.signal, nativeContext, active.uiSignal)
        } catch (error) {
          errors.push({ callbackId: entry.callbackId, message: callbackErrorMessage(error) })
        }
      }
      return { errors }
    } finally {
      active.finish()
      if (invocation.update.type === 'done') generation.streams.delete(invocation.streamId)
    }
  }

  #cancel(invocationId: string): void {
    for (const state of this.#generations.values()) {
      const active = state.active.get(invocationId)
      if (active) {
        active.cancel()
        return
      }
    }
  }

  #releaseStream(generationId: string, streamId: string): void {
    this.#generations.get(generationId)?.streams.delete(streamId)
  }

  #retireGeneration(generationId: string): void {
    const state = this.#generations.get(generationId)
    if (!state) return
    for (const active of state.active.values()) active.cancel()
    state.active.clear()
    state.callbacks.clear()
    state.streams.clear()
    state.hooks.clear()
    state.events.clear()
    state.ui.retire()
    state.runtime.retire()
    this.#generations.delete(generationId)
  }
}
