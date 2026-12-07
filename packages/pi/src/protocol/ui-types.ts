import type {
  AutocompleteProvider,
  Component,
  EditorComponent,
  EditorTheme,
  Focusable,
  KeybindingsManager,
  OverlayHandle,
  OverlayOptions,
  getKeybindings,
} from "@earendil-works/pi-tui";

import type { ToolPresentFn } from "./presentation.js";
import type { UiComponentEvent, UiHostOperation, UiMultiSelectRequest, UiMultiSelectResponse, UiNode, UiRegion, Placement } from "./ui-frame.js";

export type PiComponent = Component & Partial<Focusable> & { dispose?(): void };

export type PiInputListener = (data: string) => { consume?: boolean; data?: string } | undefined;

export interface CustomTui {
  readonly terminal: { readonly columns: number; readonly rows: number };
  requestRender(): void;
  setFocus(component: PiComponent | null): void;
  addInputListener(listener: PiInputListener): () => void;
}

export interface PiThemeContract {
  readonly name: string;
  fg(token: string, text: string): string;
  bg(token: string, text: string): string;
  getFgAnsi(token: string): string;
  getBgAnsi(token: string): string;
  bold(text: string): string;
  dim(text: string): string;
  italic(text: string): string;
  underline(text: string): string;
  inverse(text: string): string;
  strikethrough(text: string): string;
  getBashModeBorderColor(): (text: string) => string;
  getThinkingBorderColor(level: string): (text: string) => string;
}

export type CustomFactory<T = unknown> = (
  tui: CustomTui,
  theme: PiThemeContract,
  keys: ReturnType<typeof getKeybindings>,
  done: (value: T) => void,
) => PiComponent | Promise<PiComponent>;

export interface CustomOptions {
  signal?: AbortSignal;
  timeout?: number;
  overlay?: boolean;
  overlayOptions?:
    | (OverlayOptions & { nonModal?: boolean; modal?: boolean })
    | (() => OverlayOptions & { nonModal?: boolean; modal?: boolean });
  onHandle?: (handle: OverlayHandle) => void;
}

export interface DialogOptions {
  signal?: AbortSignal;
  timeout?: number;
}

export interface MountOptions extends DialogOptions {
  id?: string;
  placement?: Placement;
  overlay?: UiRegion["overlay"];
  onEvent?: (event: UiComponentEvent) => void;
  onClose?: () => void;
}

export interface UiMount {
  readonly id: string;
  update(node: UiNode): void;
  focus(nodeId: string): void;
  unmount(): void;
}

export type UiTheme = "light" | "dark" | "system" | (string & {});

export interface ThemeInfo {
  name: string;
  path: string | undefined;
}

export interface WorkingIndicatorOptions {
  /** Animation frames. Use an empty array to hide the indicator entirely. Custom frames are rendered verbatim. */
  frames?: string[];
  /** Frame interval in milliseconds for animated indicators. */
  intervalMs?: number;
}

export interface WorkingStatusIndicator {
  readonly kind?: string;
  renderInBorder?(width: number): string;
  renderSpinnerInBorder?(width: number): string;
}

export interface FooterDataProvider {
  getGitBranch(): string | null;
  getExtensionStatuses(): ReadonlyMap<string, string>;
  getAvailableProviderCount(): number;
  onBranchChange(callback: () => void): () => void;
}

/** Wrap the current autocomplete provider with additional behavior. */
export type AutocompleteProviderFactory = (current: AutocompleteProvider) => AutocompleteProvider;
export type SlotFactory = (tui: CustomTui, theme: PiThemeContract) => PiComponent;
export type FooterFactory = (tui: CustomTui, theme: PiThemeContract, data: FooterDataProvider) => PiComponent;

export type CustomEditorComponent = EditorComponent & {
  dispose?(): void;
  embedWorkingStatus?: boolean;
  setWorkingStatusIndicator?(indicator: WorkingStatusIndicator | undefined): void;
  actionHandlers?: Map<string, () => void>;
  onEscape?: () => void;
  onCtrlD?: () => void;
  onPasteImage?: () => void;
  onExtensionShortcut?: (data: string) => boolean;
  insertTextAtCursor?(text: string): void;
  getExpandedText?(): string;
  addToHistory?(text: string): void;
  borderColor?: (str: string) => string;
  onSubmit?: (text: string) => void;
  onChange?: (text: string) => void;
  setAutocompleteProvider?(provider: AutocompleteProvider): void;
};

export type EditorFactory = (
  tui: CustomTui,
  theme: EditorTheme,
  keybindings: KeybindingsManager,
) => CustomEditorComponent;

export interface PresentationContext {
  expanded: boolean;
  outputPad: number;
}

export type MessageRenderer = (
  entry: Record<string, unknown>,
  context: PresentationContext,
  theme: PiThemeContract,
) => UiNode | PiComponent | undefined;

export type EntryRenderer = MessageRenderer;

export type MarkdownTransformer = (
  text: string,
  context: { messageType: "user" | "assistant" | "assistant-thinking"; isStreaming: boolean },
) => string;

export interface ToolRenderContext extends PresentationContext {
  args: Record<string, unknown>;
  toolCallId: string;
  invalidate(): void;
  lastComponent: PiComponent | undefined;
  state: unknown;
  cwd: string;
  executionStarted: boolean;
  argsComplete: boolean;
  isPartial: boolean;
  showImages: boolean;
  isError: boolean;
  durationMs: number | undefined;
}

export interface ToolRenderers {
  renderCall?(
    args: Record<string, unknown>,
    theme: PiThemeContract & ToolRenderContext,
    context: ToolRenderContext,
  ): UiNode | PiComponent | undefined;
  renderResult?(
    result: Record<string, unknown>,
    options: ToolRenderContext,
    theme: PiThemeContract,
    context: ToolRenderContext,
  ): UiNode | PiComponent | undefined;
  present?: ToolPresentFn;
}

export type ToolRendererResolver = (
  name: string,
  next: () => ToolRenderers | undefined,
) => ToolRenderers | undefined;

export interface PiExtensionUIContract {
  select(title: string, options: string[], opts?: DialogOptions): Promise<string | undefined>;
  confirm(title: string, message: string, opts?: DialogOptions): Promise<boolean>;
  input(title: string, placeholder?: string, opts?: DialogOptions): Promise<string | undefined>;
  editor(title: string, prefill?: string, opts?: DialogOptions): Promise<string | undefined>;
  multiSelect(request: UiMultiSelectRequest, opts?: DialogOptions): Promise<UiMultiSelectResponse | undefined>;
  custom(node: UiNode, options?: MountOptions): Promise<unknown | undefined>;
  custom<T = unknown>(node: CustomFactory<T>, options?: CustomOptions): Promise<T | undefined>;
  custom(node: UiNode | CustomFactory, options?: MountOptions | CustomOptions): Promise<unknown | undefined>;
  mount(node: UiNode, options?: MountOptions): UiMount;
  notify(message: unknown, level?: "info" | "warning" | "error"): void;
  hostOperation(operation: UiHostOperation): Promise<string | undefined>;
  setWidget(
    key: string,
    content?: UiNode | string[] | SlotFactory,
    options?: { placement?: "aboveEditor" | "belowEditor" },
  ): void;
  setHeader(content?: UiNode | SlotFactory): void;
  setFooter(content?: UiNode | FooterFactory): void;
  setStatus(key: string, text?: string): void;
  setTitle(title: string): void;
  setEditorComponent(factory?: EditorFactory): void;
  getEditorComponent(): EditorFactory | undefined;
  addAutocompleteProvider(factory: AutocompleteProviderFactory): void;
  readonly theme: PiThemeContract;
  getAllThemes(): ThemeInfo[];
  getTheme(name: string): PiThemeContract | undefined;
  setTheme(themeOrName: UiTheme | PiThemeContract): { success: boolean; error?: string };
  setProgress(active: boolean): void;
  setProgramStatus(status: {
    state: "working" | "error" | "success" | "clear";
    text?: string;
    progress?: number;
  }): void;
  setEditorText(text: string): void;
  getEditorText(): string;
  pasteToEditor(text: string): void;
  getToolsExpanded(): boolean;
  setToolsExpanded(expanded: boolean): void;
  setWorkingMessage(message?: string): void;
  setWorkingVisible(visible: boolean): void;
  setWorkingIndicator(options?: WorkingIndicatorOptions): void;
  setHiddenThinkingLabel(label?: string): void;
}
