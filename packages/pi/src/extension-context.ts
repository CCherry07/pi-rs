import { z } from 'zod'
import { AgentSession, theme as defaultCompatTheme } from './compat-api.js'
import type { ExtensionUI } from './extension-ui.js'

import type {
  PiExtensionCommandContext,
  PiExtensionContext,
  PiModelRegistry,
  PiReadonlySessionManager,
} from './extension-api.js'
import { parseJson, type HostMode } from './extension-protocol.js'
import type { NativeExtensionContext } from './native-binding.js'

const stringSchema = z.string()
const booleanSchema = z.boolean()
const nullableStringSchema = z.string().nullable()
const optionalStringSchema = z.string().nullable().transform(value => value ?? undefined)
const unknownArraySchema = z.array(z.unknown())
const recordArraySchema = z.array(z.looseObject({}))
const optionalRecordSchema = z.looseObject({}).nullable().transform(value => value ?? undefined)
const replacementSchema = z.strictObject({ cancelled: z.boolean() })
const contextUsageSchema = z.strictObject({
  tokens: z.number().nullable(),
  contextWindow: z.number(),
  percent: z.number().nullable(),
}).nullable().transform(value => value ?? undefined)
const stringArraySchema = z.array(z.string())
const pendingMessagesSchema = z.strictObject({
  steering: z.array(z.string()),
  followUp: z.array(z.string()),
})
const promptOptionsSchema = z.looseObject({})

type ContextOperation = Record<string, unknown> & { type: string }

interface ContextClient {
  query<T>(operation: ContextOperation, schema: z.ZodType<T>, fallback: () => T): T
  notify(operation: ContextOperation): void
  request<T>(operation: ContextOperation, schema: z.ZodType<T>): Promise<T>
}

class NativeContextClient implements ContextClient {
  readonly #nativeContext: NativeExtensionContext | undefined

  constructor(nativeContext: NativeExtensionContext | undefined) {
    this.#nativeContext = nativeContext
  }

  query<T>(operation: ContextOperation, schema: z.ZodType<T>, fallback: () => T): T {
    if (!this.#nativeContext) return fallback()
    const value = parseJson(
      this.#nativeContext.query(JSON.stringify(operation)),
      `native extension context ${operation.type} result`,
    )
    return parseContextResult(schema, value, operation.type)
  }

  notify(operation: ContextOperation): void {
    this.#nativeContext?.notify(JSON.stringify(operation))
  }

  async request<T>(operation: ContextOperation, schema: z.ZodType<T>): Promise<T> {
    if (!this.#nativeContext) {
      throw new Error(`${operation.type} requires the native Pi extension context`)
    }
    const value = parseJson(
      await this.#nativeContext.request(JSON.stringify(operation)),
      `native extension context ${operation.type} result`,
    )
    return parseContextResult(schema, value, operation.type)
  }
}

function parseContextResult<T>(schema: z.ZodType<T>, value: unknown, operation: string): T {
  const result = schema.safeParse(value)
  if (result.success) return result.data
  throw new Error(`native extension context ${operation} returned an invalid value: ${z.prettifyError(result.error)}`, {
    cause: result.error,
  })
}

interface ExtensionContextOptions {
  ui?: ExtensionUI
  payload: Record<string, unknown>
  nativeContext?: NativeExtensionContext
  mode: HostMode
  projectTrusted: boolean
  signal: AbortSignal
  uiSignal?: AbortSignal
  command: boolean
  assertActive(): void
}

function createInactiveExtensionUI(
  publishNotice: (message: string, level: 'info' | 'warning' | 'error') => void,
) {
  const noOp = (): void => {}
  return Object.freeze({
    select: async () => undefined,
    confirm: async () => false,
    input: async () => undefined,
    editor: async () => undefined,
    custom: async () => undefined,
    hostOperation: async () => { throw new Error('Extension UI is unavailable') },
    mount: () => Object.freeze({ id: '', update: noOp, focus: noOp, unmount: noOp }),
    notify: (message: unknown, level?: unknown) => publishNotice(
      typeof message === 'string' ? message : String(message),
      level === 'warning' || level === 'error' ? level : 'info',
    ),
    setStatus: noOp,
    setWorkingMessage: noOp,
    setWorkingVisible: noOp,
    setWorkingIndicator: noOp,
    setHiddenThinkingLabel: noOp,
    setWidget: noOp,
    setFooter: noOp,
    setHeader: noOp,
    setEditorComponent: noOp,
    getEditorComponent: () => undefined,
    addAutocompleteProvider: noOp,
    setTitle: noOp,
    theme: defaultCompatTheme,
    getAllThemes: () => [],
    getTheme: () => undefined,
    setTheme: () => ({ success: false, error: 'Theme switching is unavailable without UI' }),
    setProgress: noOp,
    setProgramStatus: noOp,
    pasteToEditor: noOp,
    setEditorText: noOp,
    getEditorText: () => '',
    getToolsExpanded: () => false,
    setToolsExpanded: noOp,
  })
}

interface NewSessionOptions {
  parentSession?: string
  setup?: (sessionManager: PiReadonlySessionManager) => unknown | Promise<unknown>
  withSession?: (context: PiExtensionCommandContext) => unknown | Promise<unknown>
}

interface ReplacementOptions {
  withSession?: (context: PiExtensionCommandContext) => unknown | Promise<unknown>
}

interface ForkOptions extends ReplacementOptions {
  position?: 'before' | 'at'
}

interface NavigateTreeOptions {
  summarize?: boolean
  customInstructions?: string
  replaceInstructions?: boolean
  label?: string
}

export function createExtensionContext(
  options: ExtensionContextOptions,
): PiExtensionContext | PiExtensionCommandContext {
  const client = new NativeContextClient(options.nativeContext)
  const payloadSession = isRecord(options.payload.session) ? options.payload.session : undefined
  const fallbackCwd = typeof options.payload.cwd === 'string'
    ? options.payload.cwd
    : typeof payloadSession?.cwd === 'string'
      ? payloadSession.cwd
      : process.cwd()
  const query = <T>(operation: ContextOperation, schema: z.ZodType<T>, fallback: () => T): T => {
    options.assertActive()
    return client.query(operation, schema, fallback)
  }
  const notify = (operation: ContextOperation): void => {
    options.assertActive()
    client.notify(operation)
  }
  const request = async <T>(operation: ContextOperation, schema: z.ZodType<T>): Promise<T> => {
    options.assertActive()
    const result = await client.request(operation, schema)
    options.assertActive()
    return result
  }
  const hasUI = () => query({ type: 'hasUi' }, booleanSchema, () => false)
  const inactiveUI = createInactiveExtensionUI((message, level) => notify({
    type: 'uiNotify',
    message,
    level,
  }))

  const sessionManager: PiReadonlySessionManager = {
    getCwd: () => query({ type: 'sessionCwd' }, stringSchema, () => fallbackCwd),
    getSessionDir: () => query({ type: 'sessionDir' }, stringSchema, () => ''),
    getSessionId: () => query({ type: 'sessionId' }, stringSchema, () => ''),
    getSessionFile: () => query({ type: 'sessionFile' }, optionalStringSchema, () => undefined),
    getLeafId: () => query({ type: 'sessionLeafId' }, nullableStringSchema, () => null),
    getLeafEntry: () => normalizeSessionEntry(query({ type: 'sessionLeafEntry' }, z.unknown(), () => undefined)),
    getEntry: id => normalizeSessionEntry(query({ type: 'sessionEntry', id }, z.unknown(), () => undefined)),
    getLabel: id => query({ type: 'sessionLabel', id }, optionalStringSchema, () => undefined),
    getBranch: fromId => query({ type: 'sessionBranch', ...(fromId === undefined ? {} : { fromId }) }, unknownArraySchema, () => []).map(normalizeSessionEntry),
    buildContextEntries: () => query({ type: 'sessionContextEntries' }, unknownArraySchema, () => []).map(normalizeSessionEntry),
    getHeader: () => normalizeSessionHeader(query({ type: 'sessionHeader' }, z.unknown(), () => null)),
    getEntries: () => query({ type: 'sessionEntries' }, unknownArraySchema, () => []).map(normalizeSessionEntry),
    getTree: () => query({ type: 'sessionTree' }, unknownArraySchema, () => []).map(normalizeSessionTreeNode),
    getSessionName: () => query({ type: 'sessionName' }, optionalStringSchema, () => undefined),
    appendCustomEntry: (customType, data) => notify({ type: 'appendEntry', customType, data }),
    appendCustomMessageEntry: (customType, content, display, details) => notify({
      type: 'sendMessage',
      message: { customType, content, display, details },
      options: { triggerTurn: false },
    }),
    appendSessionInfo: name => notify({ type: 'setSessionName', name: name ?? '' }),
    setLabel: (entryId, label) => notify({ type: 'setLabel', entryId, label }),
  }

  const models = (available: boolean): Record<string, unknown>[] => query(
    { type: available ? 'availableModels' : 'models' },
    recordArraySchema,
    () => [],
  )
  const modelRegistry: PiModelRegistry = {
    getAll: () => models(false),
    getAvailable: () => models(true),
    find: (provider, modelId) => models(false).find(model => model.provider === provider && model.id === modelId),
    hasConfiguredAuth: model => models(true).some(candidate => candidate.provider === model.provider && candidate.id === model.id),
    getProviderDisplayName: provider => query(
      { type: 'providerDisplayName', provider },
      stringSchema,
      () => provider,
    ),
    isUsingOAuth: modelOrProvider => {
      const provider = typeof modelOrProvider === 'string'
        ? modelOrProvider
        : typeof modelOrProvider?.provider === 'string'
          ? modelOrProvider.provider
          : ''
      if (!provider) return false
      return query({ type: 'isUsingOAuth', provider }, booleanSchema, () => false)
    },
    getApiKeyForProvider: async provider => {
      if (!options.nativeContext) return undefined
      return request({ type: 'getApiKeyForProvider', provider }, optionalStringSchema)
    },
    getApiKeyAndHeaders: async model => {
      const provider = typeof model?.provider === 'string' ? model.provider : ''
      if (!provider) return { ok: false, error: 'Model is missing provider' }
      const headers: Record<string, string> = {}
      if (isRecord(model.headers)) {
        for (const [key, value] of Object.entries(model.headers)) {
          if (typeof value === 'string') headers[key] = value
        }
      }
      try {
        const apiKey = options.nativeContext
          ? await request({ type: 'getApiKeyForProvider', provider }, optionalStringSchema)
          : undefined
        if (model.authHeader === true && !apiKey) {
          return { ok: false, error: `No API key found for "${provider}"` }
        }
        return {
          ok: true,
          ...(apiKey ? { apiKey } : {}),
          ...(Object.keys(headers).length > 0 ? { headers } : {}),
        }
      } catch (error) {
        return {
          ok: false,
          error: error instanceof Error ? error.message : String(error),
        }
      }
    },
    refreshModels: async provider => {
      if (!options.nativeContext) return undefined
      await request(
        {
          type: 'refreshModels',
          ...(provider === undefined ? {} : { provider }),
        },
        z.null(),
      )
    },
  }

  const liveSession = new AgentSession({
    getContextUsage: () => query({ type: 'contextUsage' }, contextUsageSchema, () => undefined),
    getAvailableThinkingLevels: () => query(
      { type: 'availableThinkingLevels' },
      stringArraySchema,
      () => ['off', 'minimal', 'low', 'medium', 'high'],
    ),
    getThinkingLevel: () => query({ type: 'thinkingLevel' }, stringSchema.optional(), () => undefined),
    setThinkingLevel: level => notify({ type: 'setThinkingLevel', level }),
    getPendingMessages: () => query(
      { type: 'pendingMessages' },
      pendingMessagesSchema,
      () => ({ steering: [], followUp: [] }),
    ),
    prompt: async text => {
      notify({ type: 'sendUserMessage', content: text, options: {} })
    },
  })

  const context = {
    ...options.payload,
    get ui() {
      if (!options.ui || !hasUI()) return inactiveUI
      if (options.nativeContext) options.ui.bind(options.nativeContext)
      return options.ui.forContext(options.uiSignal ?? options.signal)
    },
    sessionManager,
    modelRegistry,
    signal: options.signal,
    isIdle: () => query({ type: 'isIdle' }, booleanSchema, () => true),
    isProjectTrusted: () => query({ type: 'isProjectTrusted' }, booleanSchema, () => options.projectTrusted),
    abort: () => notify({ type: 'abort' }),
    hasPendingMessages: () => query({ type: 'hasPendingMessages' }, booleanSchema, () => false),
    shutdown: () => notify({ type: 'shutdown' }),
    getContextUsage: () => liveSession.getContextUsage(),
    compact: (compactOptions?: { customInstructions?: string }) => notify({
      type: 'compact',
      ...(compactOptions?.customInstructions === undefined
        ? {}
        : { customInstructions: compactOptions.customInstructions }),
    }),
    getSystemPrompt: () => query({ type: 'systemPrompt' }, stringSchema, () => ''),
  } as Record<string, unknown>

  Object.defineProperties(context, {
    workspace: {
      enumerable: true,
      get: () => query({ type: "workspace" }, z.unknown(), () => options.payload.workspace ?? ({
        roots: [{ id: "primary", name: "primary", path: fallbackCwd, ownership: { kind: "external" } }],
        primaryRoot: "primary", executionDir: fallbackCwd,
      })),
    },
    cwd: {
      enumerable: true,
      get: () => query({ type: 'cwd' }, stringSchema, () => fallbackCwd),
    },
    mode: {
      enumerable: true,
      get: () => {
        options.assertActive()
        return options.mode
      },
    },
    hasUI: {
      enumerable: true,
      get: () => {
        options.assertActive()
        return hasUI()
      },
    },
    model: {
      enumerable: true,
      get: () => query({ type: 'model' }, optionalRecordSchema, () => undefined),
    },
    scopedModels: {
      enumerable: true,
      get: () => query({ type: 'scopedModels' }, recordArraySchema, () => []),
    },
    thinkingLevel: {
      enumerable: true,
      get: () => query({ type: 'thinkingLevel' }, stringSchema.optional(), () => undefined),
    },
  })

  if (!options.command) return context as PiExtensionContext

  const commandContext = context as unknown as PiExtensionCommandContext
  commandContext.getSystemPromptOptions = () => query(
    { type: 'systemPromptOptions' },
    promptOptionsSchema,
    () => ({ cwd: fallbackCwd }),
  )
  commandContext.waitForIdle = async () => {
    await request({ type: 'waitForIdle' }, z.null())
  }
  commandContext.newSession = async (newSessionOptions?: NewSessionOptions) => {
    const result = await request({
      type: 'newSession',
      ...(newSessionOptions?.parentSession === undefined
        ? {}
        : { parentSession: newSessionOptions.parentSession }),
    }, replacementSchema)
    if (!result.cancelled) {
      await newSessionOptions?.setup?.(sessionManager)
      await newSessionOptions?.withSession?.(commandContext)
    }
    return result
  }
  commandContext.fork = async (entryId: string, forkOptions?: ForkOptions) => {
    const result = await request({
      type: 'fork',
      entryId,
      position: forkOptions?.position ?? 'before',
    }, replacementSchema)
    if (!result.cancelled) await forkOptions?.withSession?.(commandContext)
    return result
  }
  commandContext.navigateTree = (targetId: string, navigateOptions?: NavigateTreeOptions) => request({
    type: 'navigateTree',
    targetId,
    summarize: navigateOptions?.summarize ?? false,
    ...(navigateOptions?.customInstructions === undefined
      ? {}
      : { customInstructions: navigateOptions.customInstructions }),
    replaceInstructions: navigateOptions?.replaceInstructions ?? false,
    ...(navigateOptions?.label === undefined ? {} : { label: navigateOptions.label }),
  }, replacementSchema)
  commandContext.switchSession = async (sessionPath: string, switchOptions?: ReplacementOptions) => {
    const result = await request({ type: 'switchSession', sessionPath }, replacementSchema)
    if (!result.cancelled) await switchOptions?.withSession?.(commandContext)
    return result
  }
  commandContext.reload = async () => {
    await request({ type: 'reload' }, z.null())
  }
  commandContext.sendMessage = async (message: unknown, sendOptions?: unknown) => {
    await request({ type: 'sendMessage', message, options: sendOptions }, z.null())
  }
  commandContext.sendUserMessage = async (content: unknown, sendOptions?: unknown) => {
    await request({ type: 'sendUserMessage', content, options: sendOptions }, z.null())
  }
  return commandContext
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function normalizeSessionEntry(value: unknown): unknown | undefined {
  if (!isRecord(value)) return undefined
  const entry = { ...value }
  delete entry.seq
  if (typeof entry.timestamp === 'number') {
    entry.timestamp = new Date(entry.timestamp).toISOString()
  }
  return entry
}

function normalizeSessionHeader(value: unknown): unknown | null {
  if (!isRecord(value)) return null
  if (value.kind !== 'header') return value
  return {
    type: 'session',
    version: 3,
    id: value.id,
    timestamp: typeof value.createdAt === 'number'
      ? new Date(value.createdAt).toISOString()
      : value.createdAt,
    cwd: value.cwd,
  }
}

function normalizeSessionTreeNode(value: unknown): unknown {
  if (!isRecord(value)) return value
  return {
    ...value,
    entry: normalizeSessionEntry(value.entry),
    children: Array.isArray(value.children)
      ? value.children.map(normalizeSessionTreeNode)
      : [],
  }
}
