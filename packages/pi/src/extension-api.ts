import type { ExtensionUI } from "./extension-ui.js";
import type { HostMode, ToolExecutionMode } from "./extension-protocol.js";
import type { McpServerConfig, McpServersChangeEvent, RegisteredMcpServer } from "./mcp-servers.js";

export interface PiContextUsage {
  tokens: number | null;
  contextWindow: number;
  percent: number | null;
}

export interface PiReadonlySessionManager {
  getCwd(): string;
  getSessionDir(): string;
  getSessionId(): string;
  getSessionFile(): string | undefined;
  getLeafId(): string | null;
  getLeafEntry(): unknown | undefined;
  getEntry(id: string): unknown | undefined;
  getLabel(id: string): string | undefined;
  getBranch(fromId?: string): unknown[];
  buildContextEntries(): unknown[];
  getHeader(): unknown | null;
  getEntries(): unknown[];
  getTree(): unknown[];
  getSessionName(): string | undefined;
  appendCustomEntry(customType: string, data?: unknown): void;
  appendCustomMessageEntry(
    customType: string,
    content?: unknown,
    display?: boolean,
    details?: unknown,
  ): void;
  appendSessionInfo(name?: string): void;
  setLabel(entryId: string, label: string | undefined): void;
}

export interface PiModelRegistry {
  getAll(): Record<string, unknown>[];
  getAvailable(): Record<string, unknown>[];
  find(provider: string, modelId: string): Record<string, unknown> | undefined;
  hasConfiguredAuth(model: Record<string, unknown>): boolean;
  getProviderDisplayName(provider: string): string;
  isUsingOAuth(modelOrProvider: string | Record<string, unknown>): boolean;
  getApiKeyForProvider(provider: string): Promise<string | undefined>;
  getApiKeyAndHeaders(model: Record<string, unknown>): Promise<
    | { ok: true; apiKey?: string; headers?: Record<string, string>; baseUrl?: string }
    | { ok: false; error: string }
  >;
  refreshModels(provider?: string): Promise<void>;
}

/** Interactive extension UI; non-interactive contexts provide inactive defaults. */
export type PiExtensionUI = Pick<ExtensionUI,
  | "select" | "confirm" | "input" | "editor" | "multiSelect" | "custom" | "mount" | "notify"
  | "hostOperation"
  | "setWidget" | "setHeader" | "setFooter" | "setStatus" | "setTitle"
  | "setEditorComponent" | "getEditorComponent" | "addAutocompleteProvider"
  | "theme" | "getAllThemes" | "getTheme" | "setTheme" | "setProgress" | "setProgramStatus"
  | "setEditorText" | "getEditorText" | "pasteToEditor"
  | "getToolsExpanded" | "setToolsExpanded"
  | "setWorkingMessage" | "setWorkingVisible" | "setWorkingIndicator" | "setHiddenThinkingLabel"
>;


export interface PiExtensionContext extends Record<string, unknown> {
  readonly cwd: string;
  readonly workspace: {
    readonly roots: readonly { readonly id: string; readonly name: string; readonly path: string; readonly ownership: { readonly kind: "external" } | { readonly kind: "managedWorktree"; readonly sourceRoot: string } }[];
    readonly primaryRoot: string;
    readonly executionDir: string;
  };
  hasUI: boolean;
  mode: HostMode;
  signal: AbortSignal;
  ui: PiExtensionUI;
  sessionManager: PiReadonlySessionManager;
  modelRegistry: PiModelRegistry;
  model: Record<string, unknown> | undefined;
  scopedModels: readonly Record<string, unknown>[];
  thinkingLevel?: string;
  isIdle(): boolean;
  isProjectTrusted(): boolean;
  abort(): void;
  hasPendingMessages(): boolean;
  shutdown(): void;
  getContextUsage(): PiContextUsage | undefined;
  compact(options?: { customInstructions?: string }): void;
  getSystemPrompt(): string;
}

export interface PiExtensionCommandContext extends PiExtensionContext {
  getSystemPromptOptions(): Record<string, unknown>;
  waitForIdle(): Promise<void>;
  newSession(options?: {
    parentSession?: string;
    setup?: (sessionManager: PiReadonlySessionManager) => Promise<void> | void;
    withSession?: (context: PiExtensionCommandContext) => Promise<void> | void;
  }): Promise<{ cancelled: boolean }>;
  fork(
    entryId: string,
    options?: {
      position?: "before" | "at";
      withSession?: (context: PiExtensionCommandContext) => Promise<void> | void;
    },
  ): Promise<{ cancelled: boolean }>;
  navigateTree(
    targetId: string,
    options?: {
      summarize?: boolean;
      customInstructions?: string;
      replaceInstructions?: boolean;
      label?: string;
    },
  ): Promise<{ cancelled: boolean }>;
  switchSession(
    sessionPath: string,
    options?: {
      withSession?: (context: PiExtensionCommandContext) => Promise<void> | void;
    },
  ): Promise<{ cancelled: boolean }>;
  reload(): Promise<void>;
  sendMessage(message: unknown, options?: unknown): Promise<void>;
  sendUserMessage(content: unknown, options?: unknown): Promise<void>;
}

export interface PiToolResult {
  content: unknown[];
  details?: unknown;
  usage?: unknown;
  isError?: boolean;
  terminate?: boolean;
}

export interface PiToolNamespace {
  name: string;
  aliases?: readonly string[];
  description?: string;
  instructions?: string;
}

export interface PiToolDefinition<TInput = Record<string, unknown>> {
  renderCall?: import("./extension-ui-transcript.js").ToolRenderers["renderCall"];
  renderResult?: import("./extension-ui-transcript.js").ToolRenderers["renderResult"];
  /** Optional declarative Presentation IR presenter for this tool. */
  present?: import("./presentation.js").ToolPresentFn;
  name: string;
  label?: string;
  description?: string;
  parameters: Record<string, unknown>;
  promptSnippet?: string;
  promptGuidelines?: string[];
  namespace?: PiToolNamespace;
  executionMode?: ToolExecutionMode;
  prepareArguments?(input: TInput, context?: PiExtensionContext): TInput | Promise<TInput>;
  execute(
    toolCallId: string,
    input: TInput,
    signal: AbortSignal,
    update: ((result: Pick<PiToolResult, "content" | "details">) => void) | undefined,
    context: PiExtensionContext,
  ): PiToolResult | Promise<PiToolResult>;
}

export interface PiCommandOptions {
  description?: string;
  argumentHint?: string;
  handler(
    arguments_: string,
    context: PiExtensionCommandContext,
  ): unknown | Promise<unknown>;
}

export interface PiExtensionApi {
  registerTool<TInput>(definition: PiToolDefinition<TInput>): void;
  registerCommand(name: string, options: PiCommandOptions): void;
  registerShortcut(shortcut: string, options: unknown): void;
  registerFlag(name: string, options: unknown): void;
  getFlag(name: string): boolean | string | undefined;
  getSettings(): Record<string, unknown>;
  registerMessageRenderer(customType: string, renderer: import("./extension-ui-transcript.js").MessageRenderer): void;
  registerMarkdownTransformer(transformer: import("./extension-ui-transcript.js").MarkdownTransformer): void;
  registerEntryRenderer(customType: string, renderer: import("./extension-ui-transcript.js").EntryRenderer): void;
  registerToolRenderer(resolver: import("./extension-ui-transcript.js").ToolRendererResolver): void;
  /** Registers a declarative Presentation IR tool presenter (middleware supporting `next()`). */
  registerToolPresenter(presenter: import("./presentation.js").ToolPresenter): void;
  /** Registers a declarative Presentation IR custom-message presenter (middleware supporting `next()`). */
  registerMessagePresenter(presenter: import("./presentation.js").MessagePresenter): void;
  sendMessage(message: unknown, options?: unknown): void;
  sendUserMessage(content: unknown, options?: unknown): void;
  appendEntry(customType: string, data?: unknown): void;
  setSessionName(name: string): void;
  getSessionName(): string | undefined;
  setLabel(entryId: string, label: string | undefined): void;
  exec(
    command: string,
    args: string[],
    options?: { signal?: AbortSignal; timeout?: number; cwd?: string },
  ): Promise<{ stdout: string; stderr: string; code: number; killed: boolean }>;
  getActiveTools(): string[];
  getAllTools(): unknown[];
  setActiveTools(toolNames: string[]): void;
  getCommands(): unknown[];
  setModel(model: Record<string, unknown>): Promise<boolean>;
  getThinkingLevel(): string;
  setThinkingLevel(level: string): void;
  registerProvider(nameOrProvider: string | Record<string, unknown>, config?: unknown): void;
  unregisterProvider(name: string): void;
  registerMcpServer(name: string, config: McpServerConfig): void;
  unregisterMcpServer(name: string): void;
  getMcpServers(): RegisteredMcpServer[];
  readonly events: {
    emit(channel: string, data: unknown): void;
    on(channel: string, handler: (data: unknown) => unknown): () => void;
  };
  on<TResult = unknown>(
    event: 'mcp_servers_change',
    handler: (
      event: McpServersChangeEvent,
      context: PiExtensionContext,
    ) => TResult | Promise<TResult>,
  ): () => void;
  on<TEvent extends Record<string, unknown>, TResult = unknown>(
    event: string,
    handler: (
      event: TEvent,
      context: PiExtensionContext,
    ) => TResult | Promise<TResult>,
  ): () => void;
}
