import { z } from 'zod'
import { getAgentDir } from './extension-ui-paths.js'

const jsonObjectSchema = z.looseObject({})
const hostModeSchema = z.enum(['tui', 'print', 'json', 'rpc'])
const invocationKindSchema = z.enum([
  'tool',
  'toolPrepareArguments',
  'command',
  'agentHook',
  'providerHook',
  'providerStream',
  'providerRefreshModels',
  'providerOAuth',
  'sessionHook',
  'userBash',
])
export const toolExecutionModeSchema = z.enum(['parallel', 'sequential'])

const mcpServerMutationSchema = z.discriminatedUnion('type', [
  z.strictObject({
    type: z.literal('register'),
    extensionPath: z.string(),
    name: z.string(),
    config: jsonObjectSchema,
  }),
  z.strictObject({
    type: z.literal('unregister'),
    extensionPath: z.string(),
    name: z.string(),
  }),
])

const resourceDiscoverReasonSchema = z.enum(['startup', 'reload'])

const projectTrustRequestSchema = z.strictObject({
  agentDir: z.string().default(getAgentDir()),
  cwd: z.string().default(process.cwd()),
  extensionPaths: z.array(z.string()),
  mode: hostModeSchema.default('print'),
})

const projectTrustErrorSchema = z.strictObject({
  path: z.string(),
  message: z.string(),
})

const projectTrustOutcomeSchema = z.strictObject({
  decision: z.enum(['yes', 'no']).optional(),
  remember: z.boolean().default(false),
  errors: z.array(projectTrustErrorSchema).default([]),
})

const generationRequestSchema = z.strictObject({
  projectTrusted: z.boolean(),
  agentDir: z.string().default(getAgentDir()),
  extensionPaths: z.array(z.string()),
  outputPad: z.union([z.literal(0), z.literal(1)]).default(1),
  showImages: z.boolean().default(true),
  mode: hostModeSchema,
  cwd: z.string().default(process.cwd()),
  workspace: z.unknown().optional(),
  flagValues: z.record(z.string(), z.union([z.boolean(), z.string()])).default({}),
  mcpServerMutations: z.array(mcpServerMutationSchema).default([]),
  mcpServersChanged: z.boolean().default(false),
  reason: resourceDiscoverReasonSchema.default('startup'),
  offline: z.boolean().default(false),
  settings: z.record(z.string(), z.unknown()).default({}),
})

const invocationSchema = z.strictObject({
  invocationId: z.string(),
  generationId: z.string(),
  callbackId: z.string(),
  kind: invocationKindSchema,
  payload: jsonObjectSchema,
})

const hookBatchInvocationSchema = z.strictObject({
  invocationId: z.string(),
  generationId: z.string(),
  hook: z.string(),
  callbacks: z.array(z.strictObject({
    callbackId: z.string(),
    context: jsonObjectSchema,
  })),
  event: jsonObjectSchema,
})

const contextHookBatchInvocationSchema = z.strictObject({
  invocationId: z.string(),
  generationId: z.string(),
  callbacks: z.array(z.strictObject({ callbackId: z.string(), context: jsonObjectSchema })),
  messages: z.array(jsonObjectSchema),
})

const responseMetadataPatchSchema = z.strictObject({
  usage: jsonObjectSchema.nullish(),
  responseModel: z.string().nullable(),
  responseId: z.string().nullable(),
  diagnostics: z.array(z.unknown()).nullable(),
  deferred: jsonObjectSchema.nullable(),
  rawStopReason: z.string().nullable(),
  endTurn: z.boolean().nullable(),
})

const contentMetadataSchema = z.discriminatedUnion('type', [
  z.strictObject({ type: z.literal('thinking'), redacted: z.boolean().nullable() }),
  z.strictObject({ type: z.literal('toolCall'), namespace: z.string().nullable() }),
])

const streamUpdateSchema = z.discriminatedUnion('type', [
  z.strictObject({ type: z.literal('start'), metadata: jsonObjectSchema }),
  z.strictObject({ type: z.literal('metadata'), patch: responseMetadataPatchSchema }),
  z.strictObject({
    type: z.literal('contentMetadata'),
    contentIndex: z.number().int().nonnegative(),
    metadata: contentMetadataSchema,
  }),
  z.strictObject({ type: z.literal('textStart'), contentIndex: z.number().int().nonnegative() }),
  z.strictObject({
    type: z.literal('textDelta'),
    contentIndex: z.number().int().nonnegative(),
    delta: z.string(),
  }),
  z.strictObject({
    type: z.literal('textEnd'),
    contentIndex: z.number().int().nonnegative(),
    textSignature: z.string().nullable(),
  }),
  z.strictObject({ type: z.literal('thinkingStart'), contentIndex: z.number().int().nonnegative() }),
  z.strictObject({
    type: z.literal('thinkingDelta'),
    contentIndex: z.number().int().nonnegative(),
    delta: z.string(),
  }),
  z.strictObject({
    type: z.literal('thinkingEnd'),
    contentIndex: z.number().int().nonnegative(),
    thinkingSignature: z.string().nullable(),
  }),
  z.strictObject({
    type: z.literal('toolCallStart'),
    contentIndex: z.number().int().nonnegative(),
    id: z.string(),
    name: z.string(),
  }),
  z.strictObject({
    type: z.literal('toolCallDelta'),
    contentIndex: z.number().int().nonnegative(),
    argumentsDelta: z.string(),
  }),
  z.strictObject({
    type: z.literal('toolCallEnd'),
    contentIndex: z.number().int().nonnegative(),
    thoughtSignature: z.string().nullable(),
  }),
  z.strictObject({
    type: z.literal('done'),
    reason: z.enum(['stop', 'pending', 'length', 'toolUse', 'error', 'aborted', 'deferred']),
    usage: jsonObjectSchema,
  }),
])

const streamHookBatchInvocationSchema = z.strictObject({
  invocationId: z.string(),
  generationId: z.string(),
  callbacks: z.array(z.strictObject({
    callbackId: z.string(),
    context: jsonObjectSchema,
  })),
  streamId: z.string(),
  initialMessage: jsonObjectSchema.optional(),
  update: streamUpdateSchema,
})

const hostOperationSchema = z.discriminatedUnion('type', [
  z.strictObject({ type: z.literal('prepareGeneration'), request: generationRequestSchema }),
  z.strictObject({ type: z.literal('evaluateProjectTrust'), request: projectTrustRequestSchema }),
  z.strictObject({ type: z.literal('snapshotHooks'), generationId: z.string(), hook: z.string() }),
  z.strictObject({ type: z.literal('invoke'), invocation: invocationSchema }),
  z.strictObject({ type: z.literal('invokeHookBatch'), invocation: hookBatchInvocationSchema }),
  z.strictObject({ type: z.literal('invokeContextHookBatch'), invocation: contextHookBatchInvocationSchema }),
  z.strictObject({ type: z.literal('invokeStreamHookBatch'), invocation: streamHookBatchInvocationSchema }),
  z.strictObject({ type: z.literal('releaseStream'), generationId: z.string(), streamId: z.string() }),
  z.strictObject({ type: z.literal('cancel'), invocationId: z.string() }),
  z.strictObject({ type: z.literal('retireGeneration'), generationId: z.string() }),
])

const hookManifestSchema = z.strictObject({
  name: z.string(),
  callbackId: z.string(),
})

export const toolNamespaceSchema = z.strictObject({
  name: z.string(),
  aliases: z.array(z.string()).optional(),
  description: z.string().optional(),
  instructions: z.string().optional(),
})

const toolManifestSchema = z.strictObject({
  callbackId: z.string(),
  prepareCallbackId: z.string().optional(),
  name: z.string(),
  label: z.string(),
  description: z.string(),
  parameters: jsonObjectSchema,
  promptSnippet: z.string().optional(),
  promptGuidelines: z.array(z.string()),
  namespace: toolNamespaceSchema.optional(),
  executionMode: toolExecutionModeSchema,
})

const commandManifestSchema = z.strictObject({
  callbackId: z.string(),
  name: z.string(),
  invocationName: z.string(),
  description: z.string(),
  argumentHint: z.string().optional(),
  sourceInfo: z.strictObject({
    path: z.string(),
    source: z.string(),
    scope: z.enum(['user', 'project', 'temporary']),
    origin: z.enum(['package', 'top-level']),
    baseDir: z.string().optional(),
    changelogPath: z.string().optional(),
  }).optional(),
})

const providerOAuthManifestSchema = z.strictObject({
  displayName: z.string().optional(),
  loginCallbackId: z.string().optional(),
  refreshTokenCallbackId: z.string().optional(),
  getApiKeyCallbackId: z.string().optional(),
  modifyModelsCallbackId: z.string().optional(),
  isSubscription: z.boolean().optional(),
  usesCallbackServer: z.boolean().optional(),
})

const providerRegistrationManifestSchema = z.strictObject({
  pluginId: z.string(),
  path: z.string(),
  name: z.string(),
  config: jsonObjectSchema,
  streamSimpleCallbackId: z.string().optional(),
  refreshModelsCallbackId: z.string().optional(),
  oauth: providerOAuthManifestSchema.optional(),
})

const mcpServerRegistrationManifestSchema = z.strictObject({
  pluginId: z.string(),
  path: z.string(),
  name: z.string(),
  config: jsonObjectSchema,
})

const discoveredResourcesSchema = z.strictObject({
  skillPaths: z.array(z.string()).default([]),
  promptPaths: z.array(z.string()).default([]),
  themePaths: z.array(z.string()).default([]),
})

const generationManifestSchema = z.strictObject({
  generationId: z.string(),
  dynamicHooks: z.boolean().default(false),
  agentPlugins: z.array(
    z.strictObject({
      id: z.string(),
      tools: z.array(toolManifestSchema),
      commands: z.array(commandManifestSchema),
      hooks: z.array(hookManifestSchema),
    }),
  ),
  providerPlugins: z.array(
    z.strictObject({
      id: z.string(),
      hooks: z.array(hookManifestSchema),
    }),
  ),
  providerRegistrations: z.array(providerRegistrationManifestSchema).default([]),
  mcpServerRegistrations: z.array(mcpServerRegistrationManifestSchema).default([]),
  sessionPlugins: z.array(
    z.strictObject({
      id: z.string(),
      hooks: z.array(hookManifestSchema),
    }),
  ),
  discoveredResources: discoveredResourcesSchema.default({
    skillPaths: [],
    promptPaths: [],
    themePaths: [],
  }),
  diagnostics: z.array(
    z.strictObject({
      pluginId: z.string(),
      path: z.string(),
      feature: z.string(),
      status: z.enum(['inactive', 'error']),
      message: z.string(),
    }),
  ).default([]),
})

export type HostMode = z.infer<typeof hostModeSchema>
export type InvocationKind = z.infer<typeof invocationKindSchema>
export type ToolExecutionMode = z.infer<typeof toolExecutionModeSchema>
export type ProjectTrustRequest = z.infer<typeof projectTrustRequestSchema>
export type ProjectTrustOutcome = z.infer<typeof projectTrustOutcomeSchema>
export type GenerationRequest = z.infer<typeof generationRequestSchema>
export type Invocation = z.infer<typeof invocationSchema>
export type HookBatchInvocation = z.infer<typeof hookBatchInvocationSchema>
export type ContextHookBatchInvocation = z.infer<typeof contextHookBatchInvocationSchema>
export type StreamUpdate = z.infer<typeof streamUpdateSchema>
export type StreamHookBatchInvocation = z.infer<typeof streamHookBatchInvocationSchema>
export type HostOperation = z.infer<typeof hostOperationSchema>
export type HookManifest = z.infer<typeof hookManifestSchema>
export type ToolManifest = z.infer<typeof toolManifestSchema>
export type CommandManifest = z.infer<typeof commandManifestSchema>
export type AgentPluginManifest = z.infer<typeof generationManifestSchema>['agentPlugins'][number]
export type ProviderPluginManifest = z.infer<typeof generationManifestSchema>['providerPlugins'][number]
export type ProviderRegistrationManifest = z.infer<typeof providerRegistrationManifestSchema>
export type McpServerRegistrationManifest = z.infer<typeof mcpServerRegistrationManifestSchema>
export type SessionPluginManifest = z.infer<typeof generationManifestSchema>['sessionPlugins'][number]
export type ExtensionDiagnostic = z.infer<typeof generationManifestSchema>['diagnostics'][number]
export type GenerationManifest = z.infer<typeof generationManifestSchema>

export function parseJson(raw: string, description = 'JSON value'): unknown {
  try {
    const decoded: unknown = JSON.parse(raw)
    return decoded
  } catch (error) {
    throw new Error(`${description} is not valid JSON`, { cause: error })
  }
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return jsonObjectSchema.safeParse(value).success
}

function parseWithSchema<T>(schema: z.ZodType<T>, value: unknown, description: string): T {
  const result = schema.safeParse(value)
  if (result.success) return result.data
  throw new Error(`${description} is invalid: ${z.prettifyError(result.error)}`, {
    cause: result.error,
  })
}

export function parseGenerationManifest(rawManifest: string): GenerationManifest {
  return parseWithSchema(generationManifestSchema, parseJson(rawManifest, 'generation manifest'), 'generation manifest')
}

export function parseHostOperation(rawOperation: string): HostOperation {
  return parseWithSchema(hostOperationSchema, parseJson(rawOperation, 'pi-rs host operation'), 'pi-rs host operation')
}
