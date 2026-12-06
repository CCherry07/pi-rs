import { randomUUID } from "node:crypto";
import {
  CombinedAutocompleteProvider,
  setKeybindings,
  truncateToWidth,
  type AutocompleteProvider,
  type EditorComponent,
  type EditorTheme,
  type KeybindingsManager,
  type SlashCommand,
} from "@earendil-works/pi-tui";
import { discoverThemes, resolveThemeByName, type ThemeDiscoveryOptions, type ThemeInfo } from "./compat/themes.js";
import { createAppKeybindings, type WorkingStatusIndicator } from "./custom-editor.js";
import { getAgentDir, withAgentDir } from "./extension-ui-paths.js";
import { ExtensionTranscript } from "./extension-ui-transcript.js";
import {
  PiComponentAdapter,
  PiTheme,
  customLayout,
  getEditorTheme,
  piTheme,
  type CustomOptions,
  type CustomFactory,
  type CustomTui,
  type PiComponent,
} from "./pi-component-adapter.js";
import { ExtensionFooter, type FooterDataProvider } from "./extension-footer.js";
import {
  uiCommandSchema, uiEventSchema, uiMultiSelectResponseSchema, uiNodeSchema, uiSnapshotSchema,
  type UiAppAction, type UiCommand, type UiHostOperation, type UiNode, type UiSnapshot, type UiComponentEvent, type UiMouseResult,
  type UiMultiSelectRequest, type UiMultiSelectResponse, type Placement, type UiRegion,
} from "./extension-ui-frame.js";
import type { NativeExtensionContext } from "./native-binding.js";

const EDITOR_REGION_ID = "editor";
const WORKING_SPINNER_FRAMES = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"] as const;
const WORKING_SPINNER_INTERVAL_MS = 80;
const BUILTIN_SLASH_COMMANDS: readonly SlashCommand[] = [
  { name: "login", description: "configure provider authentication" },
  { name: "logout", description: "remove provider authentication" },
  { name: "model", argumentHint: "[provider/model|id]", description: "list or change model" },
  { name: "thinking", argumentHint: "<level>", description: "change the thinking level" },
  { name: "settings", description: "open settings menu" },
  { name: "theme", argumentHint: "[name]", description: "select or preview color theme" },
  { name: "hotkeys", description: "show keyboard shortcuts" },
  { name: "scoped-models", description: "enable/disable models for Ctrl+P cycling" },
  { name: "compact", argumentHint: "[instructions]", description: "compact context" },
  { name: "fork", description: "fork from a previous user message" },
  { name: "clone", description: "clone the session at its current position" },
  { name: "tree", description: "navigate the current session tree" },
  { name: "name", argumentHint: "[name]", description: "set or show session name" },
  { name: "session", description: "show session info and stats" },
  { name: "copy", description: "copy last assistant message" },
  { name: "clear", description: "clear display" },
  { name: "new", description: "start a new session" },
  { name: "resume", description: "resume a previous session" },
  { name: "reload", description: "reload extensions and resources" },
  { name: "trust", description: "manage project trust" },
  { name: "help", description: "show commands" },
  { name: "quit", description: "exit" },
];

export interface DialogOptions { signal?: AbortSignal; timeout?: number }
// These are RPC facade defaults, not terminal capabilities. In particular, an
// arbitrary theme name/object must return Pi's failure result before TUI validation.
const rpcInactiveUI = {
  getAllThemes: () => [],
  getTheme: () => undefined,
  setTheme: () => ({ success: false, error: "Theme switching not supported in RPC mode" }),
  onTerminalInput: () => () => {},
  getEditorText: () => "",
  getToolsExpanded: () => false,
  setWorkingIndicator: () => {},
  addAutocompleteProvider: () => {},
  setEditorComponent: () => {},
  getEditorComponent: () => undefined,
};
type RpcDialogRequest =
  | { method: "confirm"; title: string; message: string }
  | { method: "select"; title: string; options: string[] }
  | { method: "input"; title: string; placeholder?: string }
  | { method: "editor"; title: string; prefill?: string };
type RpcDialogResponse = { type: "confirmed"; value: boolean } | { type: "value"; value: string } | { type: "cancelled" };
type RpcUiNotification =
  | { type: "notify"; message: string; level?: "info" | "warning" | "error" }
  | { type: "status"; key: string; text?: string }
  | { type: "widget"; key: string; lines?: string[]; placement?: "aboveEditor" | "belowEditor" }
  | { type: "title"; title: string }
  | { type: "editorText"; text: string };
function rpcDialogResponse(value: unknown): RpcDialogResponse | undefined {
  if (typeof value !== "object" || value === null || !("type" in value)) return;
  if (value.type === "cancelled") return { type: "cancelled" };
  if (!("value" in value)) return;
  if (value.type === "confirmed" && typeof value.value === "boolean") return { type: "confirmed", value: value.value };
  if (value.type === "value" && typeof value.value === "string") return { type: "value", value: value.value };
}
function rpcDialogTimeout(timeout: number): number {
  // Match Node timers before crossing the integer native boundary, including fractional/overflow inputs.
  return timeout >= 1 && timeout <= 2_147_483_647 ? Math.trunc(timeout) : 1;
}
export type UiTheme = "light" | "dark" | "system" | (string & {});
export interface WorkingIndicatorOptions {
  /** Animation frames. Use an empty array to hide the indicator entirely. Custom frames are rendered verbatim. */
  frames?: string[];
  /** Frame interval in milliseconds for animated indicators. */
  intervalMs?: number;
}
/** Wrap the current autocomplete provider with additional behavior. */
export type AutocompleteProviderFactory = (current: AutocompleteProvider) => AutocompleteProvider;
export type SlotFactory = (tui: CustomTui, theme: PiTheme) => PiComponent;
export type FooterFactory = (tui: CustomTui, theme: PiTheme, data: FooterDataProvider) => PiComponent;
export type CustomEditorComponent = EditorComponent & {
  dispose?(): void;
  embedWorkingStatus?: boolean;
  setWorkingStatusIndicator?(indicator: WorkingStatusIndicator | undefined): void;
  actionHandlers?: Map<string, () => void>;
  onEscape?: () => void;
  onCtrlD?: () => void;
  onPasteImage?: () => void;
  onExtensionShortcut?: (data: string) => boolean;
};
export type EditorFactory = (tui: CustomTui, theme: EditorTheme, keybindings: KeybindingsManager) => CustomEditorComponent;
export interface MountOptions extends DialogOptions {
  id?: string;
  placement?: Placement;
  overlay?: UiRegion["overlay"];
  onEvent?(event: UiComponentEvent): void;
}
export interface UiMount {
  readonly id: string;
  update(node: UiNode): void;
  focus(nodeId: string): void;
  unmount(): void;
}
type NodeIdentities = Map<string, { type: UiNode["type"] }>;
interface Mounted {
  region: UiRegion;
  nodes: NodeIdentities;
  render?(snapshot: UiSnapshot): Pick<UiRegion, "root" | "overlay"> | undefined;
  onEvent?: (event: UiComponentEvent) => void;
  cleanup(): void;
  onError?(error: unknown): void;
}
interface SurfaceFrame {
  owner: string; revision: number; regions: UiRegion[]; hideWorking: boolean; renderTranscript: boolean;
  transcript: ReturnType<ExtensionTranscript["render"]>; shortcuts: { key: string }[];
}
function nodeIdentities(root: UiNode, previous?: NodeIdentities): NodeIdentities {
  const nodes: NodeIdentities = new Map();
  const visit = (node: UiNode) => {
    const identity = previous?.get(node.id);
    nodes.set(node.id, identity?.type === node.type ? identity : { type: node.type });
    if (node.type === "column" || node.type === "row") node.children.forEach(visit);
    else if (node.type === "panel" || node.type === "scroll") visit(node.child);
  };
  visit(root);
  return nodes;
}
interface ExtensionUIOptions {
  agentDir?: string;
  cwd?: string;
  projectTrusted?: boolean;
  extraThemePaths?: readonly string[];
  themeName?: string;
  outputPad?: 0 | 1;
  showImages?: boolean;
}
/** Generation-owned mounts and transport. Rust owns regions; Pi components own their local state. */
export class ExtensionUI {
  readonly owner = randomUUID();
  readonly transcript: ExtensionTranscript;
  readonly #regions = new Map<string, Mounted>();
  readonly #components = new Map<string, PiComponentAdapter>();
  readonly #shortcuts = new Map<string, () => Promise<void>>();
  readonly #statuses = new Map<string, string>();
  readonly #pending = new Set<() => void>();
  readonly #hostRequests = new Map<number, { resolve(value: string | undefined): void; reject(error: Error): void }>();
  readonly #agentDir: string;
  readonly #cwd: string;
  readonly #projectTrusted: boolean;
  #extraThemePaths: string[];
  #activeTheme: PiTheme;
  readonly #autocompleteWrappers: AutocompleteProviderFactory[] = [];
  #native?: NativeExtensionContext;
  #running = false;
  #retired = false;
  #revision = 0;
  #lastDocument = "";
  #hostId = 0;
  #dirty = true;
  #lastFrame?: SurfaceFrame;
  #workingConfigured = false;
  #workingVisible = true;
  #workingMessage = "Working...";
  #workingIndicator?: WorkingIndicatorOptions;
  #workingRowFrameIndex = 0;
  #workingRowTimer?: ReturnType<typeof setInterval>;
  #snapshot: UiSnapshot = uiSnapshotSchema.parse({ columns: 80, rows: 24, editorText: "", toolsExpanded: false });
  #keybindings?: KeybindingsManager;
  #editorFactory?: EditorFactory;
  #editorSlot?: {
    component: CustomEditorComponent;
    adapter: PiComponentAdapter;
    mounted: Mounted;
    updateBorderColor: (text: string) => void;
    workingTimer?: ReturnType<typeof setInterval>;
    workingFrameIndex: number;
    workingActive: boolean;
  };
  #lastSnapshotEditorText = "";
  #pendingEditorClear = false;
  #lastExternalAction?: "paste" | "restore";

  constructor(options: ExtensionUIOptions = {}) {
    this.#agentDir = options.agentDir ?? getAgentDir();
    this.#cwd = options.cwd ?? process.cwd();
    this.#projectTrusted = options.projectTrusted ?? false;
    this.#extraThemePaths = [...(options.extraThemePaths ?? [])];
    this.#activeTheme =
      (options.themeName ? resolveThemeByName(options.themeName, this.#themeDiscoveryOptions()) : undefined)
      ?? piTheme;
    this.transcript = new ExtensionTranscript(() => this.#wake(), options.outputPad ?? 1, options.showImages ?? true);
  }
  run<T>(callback: () => T): T { return withAgentDir(this.#agentDir, callback); }
  get nativeContext() { return this.#native; }
  get theme(): PiTheme { return this.#activeTheme; }
  setExtraThemePaths(paths: readonly string[]) {
    const seen = new Set(this.#extraThemePaths);
    for (const candidate of paths) {
      if (candidate && !seen.has(candidate)) {
        seen.add(candidate);
        this.#extraThemePaths.push(candidate);
      }
    }
  }
  #themeDiscoveryOptions(): ThemeDiscoveryOptions {
    return {
      agentDir: this.#agentDir,
      cwd: this.#cwd,
      projectTrusted: this.#projectTrusted,
      extraThemePaths: this.#extraThemePaths,
    };
  }
  #workingFrames(): readonly string[] {
    return this.#workingIndicator?.frames ?? WORKING_SPINNER_FRAMES;
  }
  #workingIntervalMs(): number {
    const raw = this.#workingIndicator?.intervalMs ?? WORKING_SPINNER_INTERVAL_MS;
    return Number.isFinite(raw) && raw > 0 ? Math.max(16, Math.round(raw)) : WORKING_SPINNER_INTERVAL_MS;
  }
  #buildAutocompleteProvider(): AutocompleteProvider {
    let provider: AutocompleteProvider = new CombinedAutocompleteProvider(this.#slashCommands(), this.#cwd);
    for (const wrapper of this.#autocompleteWrappers) {
      provider = wrapper(provider);
    }
    return provider;
  }
  #getKeybindings(): KeybindingsManager {
    if (!this.#keybindings) {
      this.#keybindings = createAppKeybindings(this.#agentDir);
      setKeybindings(this.#keybindings);
    }
    return this.#keybindings;
  }
  #hasEditorDialog(): boolean {
    for (const mounted of this.#regions.values()) {
      if (mounted.region.placement === "editor") return true;
    }
    return false;
  }
  #lookupMounted(regionId: string): Mounted | undefined {
    const direct = this.#regions.get(regionId);
    if (direct) return direct;
    if (regionId === EDITOR_REGION_ID && this.#editorSlot && !this.#hasEditorDialog()) {
      return this.#editorSlot.mounted;
    }
    return undefined;
  }
  bind(native: NativeExtensionContext) { this.#assertActive(); this.#native = native; }
  activate() { if (this.#shortcuts.size || this.transcript.active || this.#regions.size || this.#editorSlot) this.#wake(); }
  #assertActive() { if (this.#retired) throw new Error("Extension UI generation retired"); }
  forContext(signal: AbortSignal): object {
    return new Proxy(this, {
      get: (target, property) => {
        target.#assertActive();
        const value = target.#isRpc() && Object.hasOwn(rpcInactiveUI, property)
          ? Reflect.get(rpcInactiveUI, property)
          : Reflect.get(target, property, target);
        if (typeof value !== "function") return value;
        return (...args: unknown[]) => {
          target.#assertActive();
          const index = property === "custom" ? 1 : ["select", "confirm", "input", "editor"].includes(String(property)) ? 2 : -1;
          if (index >= 0) {
            const opts = args[index] as DialogOptions | undefined;
            args[index] = { ...opts, signal: opts?.signal ? AbortSignal.any([signal, opts.signal]) : signal };
          }
          return target.run(() => Reflect.apply(value, target, args));
        };
      },
    });
  }
  #query() {
    if (this.#native && !this.#isRpc()) this.#snapshot = uiSnapshotSchema.parse(JSON.parse(this.#native.query('{"type":"uiSnapshot"}')));
    return this.#snapshot;
  }
  #isRpc() { return this.#native && JSON.parse(this.#native.query('{"type":"mode"}')) === "rpc"; }
  #rpcNotification(notification: RpcUiNotification) {
    this.#native?.notify(JSON.stringify({ type: "uiNotification", notification }));
  }
  #command(command: UiCommand) {
    if (!this.#retired && !this.#isRpc()) this.#native?.notify(JSON.stringify({ type: "uiCommand", owner: this.owner, command: uiCommandSchema.parse(command) }));
  }
  #wake() {
    if (this.#retired || !this.#native || this.#isRpc()) return;
    this.#dirty = true;
    if (this.#running) this.#command({ channel: "surface", command: { type: "wake" } });
    else { this.#running = true; void this.#pump(); }
  }
  #changed() { this.#wake(); }
  #frame(): SurfaceFrame {
    if (!this.#dirty && this.#lastFrame) return this.#lastFrame;
    this.#dirty = false;
    const snapshot = this.#query();
    for (const [id, state] of this.#regions) {
      if (!state.render) continue;
      const rendered = this.run(() => state.render!(snapshot));
      if (!rendered || this.#regions.get(id) !== state) continue;
      const root = uiNodeSchema.parse(rendered.root);
      state.region = { ...state.region, root, overlay: rendered.overlay };
      state.nodes = nodeIdentities(root, state.nodes);
    }
    const transcript = this.run(() => this.transcript.render(snapshot));
    const regions = [...this.#regions.values()].map(({ region }) => region);
    let hideWorking = this.#workingConfigured;
    const editorSlot = this.#editorSlot;
    if (editorSlot) {
      if (this.#hasEditorDialog()) {
        editorSlot.adapter.setVisible(false);
        editorSlot.adapter.setFocused(false);
        this.#components.delete(EDITOR_REGION_ID);
      } else {
        try {
          const width = snapshot.areas.find(area => area.placement === "editor")?.width || snapshot.columns;
          const state = snapshot.regions.find(region => region.owner === this.owner && region.regionId === EDITOR_REGION_ID);
          const focused = state?.focused ?? !regions.some(region => region.placement === "overlay" && !region.overlay?.hidden && !region.overlay?.nonCapturing);
          editorSlot.adapter.setVisible(true);
          editorSlot.adapter.setFocused(focused);
          const root = this.run(() => editorSlot.adapter.render(width, true, focused));
          editorSlot.mounted.region = { id: EDITOR_REGION_ID, placement: "editor", root };
          editorSlot.mounted.nodes = nodeIdentities(root, editorSlot.mounted.nodes);
          this.#components.set(EDITOR_REGION_ID, editorSlot.adapter);
          regions.push(editorSlot.mounted.region);
          if (editorSlot.component.embedWorkingStatus === true) hideWorking = true;
        } catch (error) {
          this.#clearEditorSlot();
          this.#editorFactory = undefined;
          this.#report(error);
        }
      }
    }
    if (this.#statuses.size && !this.#regions.has("footer")) {
      const sorted = [...this.#statuses.entries()].sort(([a], [b]) => a.localeCompare(b)).map(([, v]) => v).join(" ");
      regions.push({ id: "_statuses", placement: "footer", root: { id: "statuses", type: "text", text: sorted, tone: "muted" } });
    }
    if (this.#workingConfigured && this.#workingVisible && snapshot.isRunning && !editorSlot?.component.embedWorkingStatus) {
      if (this.#workingIndicator !== undefined) {
        const frames = this.#workingFrames();
        if (frames.length === 0) {
          regions.push({
            id: "_working",
            placement: "aboveEditor",
            root: { id: "working", type: "text", text: this.#workingMessage, tone: "muted" },
          });
        } else {
          const frame = frames[this.#workingRowFrameIndex % frames.length] ?? "";
          regions.push({
            id: "_working",
            placement: "aboveEditor",
            root: {
              id: "working",
              type: "custom",
              lines: [`${frame} ${this.#workingMessage}`],
              interactive: false,
              mouse: false,
              instanceId: "working-indicator",
              keyRelease: false,
            },
          });
        }
      } else {
        regions.push({ id: "_working", placement: "aboveEditor", root: { id: "working", type: "progress", text: this.#workingMessage } });
      }
    }
    const document = {
      regions,
      hideWorking, renderTranscript: this.transcript.active,
      transcript,
      shortcuts: [...this.#shortcuts.keys()].map((key) => ({ key })),
    };
    const signature = JSON.stringify(document);
    if (signature !== this.#lastDocument) { this.#lastDocument = signature; this.#revision++; }
    return this.#lastFrame = { owner: this.owner, revision: this.#revision, ...document };
  }
  #syncExternalEditorText(snapshot: UiSnapshot) {
    const slot = this.#editorSlot;
    if (!slot) {
      this.#lastSnapshotEditorText = snapshot.editorText;
      this.#pendingEditorClear = false;
      return;
    }
    if (snapshot.editorText === "") {
      this.#pendingEditorClear = false;
      this.#lastSnapshotEditorText = "";
      return;
    }
    if (this.#pendingEditorClear || snapshot.editorText === this.#lastSnapshotEditorText) {
      return;
    }
    const incoming = snapshot.editorText;
    const action = this.#lastExternalAction;
    this.#lastExternalAction = undefined;
    this.#lastSnapshotEditorText = incoming;
    try {
      this.run(() => {
        const current = slot.component.getText();
        if (action === "paste" && typeof slot.component.insertTextAtCursor === "function") {
          slot.component.insertTextAtCursor(incoming);
        } else if (action === "restore" && current.length > 0) {
          slot.component.setText(`${incoming}\n\n${current}`);
        } else {
          slot.component.setText(incoming);
        }
        slot.updateBorderColor(slot.component.getText());
      });
      this.#pendingEditorClear = true;
      this.#command({ channel: "product", command: { type: "editorText", text: "", append: false } });
      this.#dirty = true;
    } catch (error) {
      this.#report(error);
    }
  }
  #syncWorkingRowTimer(isRunning: boolean) {
    const needsRowTimer =
      isRunning
      && this.#workingConfigured
      && this.#workingVisible
      && this.#workingIndicator !== undefined
      && this.#workingFrames().length > 1
      && !this.#editorSlot?.component.embedWorkingStatus;
    if (needsRowTimer && !this.#workingRowTimer) {
      const interval = this.#workingIntervalMs();
      this.#workingRowTimer = setInterval(() => {
        const frames = this.#workingFrames();
        if (this.#retired || !this.#snapshot.isRunning || frames.length <= 1) {
          this.#stopWorkingRowTimer();
          return;
        }
        this.#workingRowFrameIndex = (this.#workingRowFrameIndex + 1) % frames.length;
        this.#changed();
      }, interval);
      this.#workingRowTimer.unref?.();
    } else if (!needsRowTimer && this.#workingRowTimer) {
      this.#stopWorkingRowTimer();
    }
  }
  #stopWorkingRowTimer() {
    if (this.#workingRowTimer) {
      clearInterval(this.#workingRowTimer);
      this.#workingRowTimer = undefined;
    }
  }
  #syncEditorWorkingIndicator(isRunning: boolean) {
    this.#syncWorkingRowTimer(isRunning);
    const slot = this.#editorSlot;
    if (!slot || slot.component.embedWorkingStatus !== true || typeof slot.component.setWorkingStatusIndicator !== "function") {
      return;
    }
    const shouldShow = isRunning && this.#workingVisible;
    if (shouldShow && !slot.workingActive) {
      slot.workingActive = true;
      slot.workingFrameIndex = 0;
      const indicator: WorkingStatusIndicator = {
        kind: "working",
        renderInBorder: (width: number) => {
          const frames = this.#workingFrames();
          if (frames.length === 0) return truncateToWidth(this.#workingMessage, Math.max(1, width), "");
          const frame = frames[slot.workingFrameIndex % frames.length] ?? "";
          return truncateToWidth(`${frame} ${this.#workingMessage}`, Math.max(1, width), "");
        },
        renderSpinnerInBorder: () => {
          const frames = this.#workingFrames();
          if (frames.length === 0) return "";
          return frames[slot.workingFrameIndex % frames.length] ?? "";
        },
      };
      try {
        this.run(() => slot.component.setWorkingStatusIndicator?.(indicator));
      } catch (error) {
        this.#report(error);
      }
      if (this.#workingFrames().length > 1) {
        slot.workingTimer = setInterval(() => {
          const frames = this.#workingFrames();
          if (this.#retired || this.#editorSlot !== slot || !slot.workingActive || frames.length <= 1) {
            clearInterval(slot.workingTimer);
            slot.workingTimer = undefined;
            return;
          }
          slot.workingFrameIndex = (slot.workingFrameIndex + 1) % frames.length;
          this.#changed();
        }, this.#workingIntervalMs());
        slot.workingTimer.unref?.();
      }
      this.#dirty = true;
    } else if (!shouldShow && slot.workingActive) {
      slot.workingActive = false;
      if (slot.workingTimer) {
        clearInterval(slot.workingTimer);
        slot.workingTimer = undefined;
      }
      try {
        this.run(() => slot.component.setWorkingStatusIndicator?.(undefined));
      } catch (error) {
        this.#report(error);
      }
      this.#dirty = true;
    }
  }
  #clearEditorSlot() {
    const slot = this.#editorSlot;
    if (!slot) return;
    this.#editorSlot = undefined;
    this.#components.delete(EDITOR_REGION_ID);
    this.#pendingEditorClear = false;
    this.#lastExternalAction = undefined;
    if (slot.workingTimer) {
      clearInterval(slot.workingTimer);
      slot.workingTimer = undefined;
    }
    if (slot.workingActive) {
      slot.workingActive = false;
      try {
        this.run(() => slot.component.setWorkingStatusIndicator?.(undefined));
      } catch (error) {
        this.#report(error);
      }
    }
    try {
      this.run(() => slot.adapter.dispose());
    } catch (error) {
      this.#report(error);
    }
  }
  #slashCommands(): SlashCommand[] {
    const commands = new Map<string, SlashCommand>();
    for (const builtin of BUILTIN_SLASH_COMMANDS) {
      commands.set(builtin.name, builtin);
    }
    if (this.#native) {
      try {
        const raw: unknown = JSON.parse(this.#native.query('{"type":"commands"}'));
        if (Array.isArray(raw)) {
          for (const entry of raw) {
            if (!entry || typeof entry !== "object") continue;
            const rawName = Reflect.get(entry, "name");
            if (typeof rawName !== "string" || !rawName.trim()) continue;
            const name = rawName.startsWith("/") ? rawName.slice(1) : rawName;
            const description = Reflect.get(entry, "description");
            const argumentHint = Reflect.get(entry, "argumentHint");
            commands.set(name, {
              name,
              ...(typeof description === "string" ? { description } : {}),
              ...(typeof argumentHint === "string" ? { argumentHint } : {}),
            });
          }
        }
      } catch {
        // Built-in slash commands remain available even if command metadata query fails.
      }
    }
    return [...commands.values()];
  }
  async #pump() {
    try {
      while (!this.#retired && this.#native) {
        const frame = this.#frame();
        const sentRegions = new Map([...this.#regions].map(([id, mounted]) => [id, { mounted, nodes: mounted.nodes }]));
        if (this.#editorSlot && !this.#hasEditorDialog()) {
          sentRegions.set(EDITOR_REGION_ID, { mounted: this.#editorSlot.mounted, nodes: this.#editorSlot.mounted.nodes });
        }
        const sentShortcuts = new Map(this.#shortcuts);
        const event = uiEventSchema.parse(JSON.parse(await this.#native.request(JSON.stringify({ type: "uiExchange", frame }))));
        if (event.type === "closed") { this.retire(); break; }
        this.#snapshot = event.snapshot;
        this.#syncExternalEditorText(event.snapshot);
        this.#syncEditorWorkingIndicator(event.snapshot.isRunning);
        if (event.type !== "interaction" || event.event.type !== "customMouse") this.#dirty = true;
        if (event.type === "hostResult") {
          const request = this.#hostRequests.get(event.id);
          this.#hostRequests.delete(event.id);
          if (event.error) request?.reject(new Error(event.error)); else request?.resolve(event.result ?? undefined);
        } else if (event.type === "interaction") {
          if (event.event.type === "customMouse") {
            const request = event.event;
            let result: UiMouseResult = { handled: false, capture: false, focus: false, cancelled: true };
            const mounted = this.#lookupMounted(event.regionId);
            const sent = sentRegions.get(event.regionId);
            const adapter = this.#components.get(event.regionId);
            const identity = mounted?.nodes.get(event.nodeId);
            try {
              if (event.revision === frame.revision && mounted && mounted === sent?.mounted && identity && identity === sent.nodes.get(event.nodeId)
                && !mounted.region.overlay?.hidden && adapter && adapter.instanceId === request.instanceId) {
                const { wheelDelta, clickCount, ...mouse } = request.event;
                result = this.run(() => adapter.handleMouse({ ...mouse,
                  ...(wheelDelta == null ? {} : { wheelDelta }), ...(clickCount == null ? {} : { clickCount }),
                }, request.target));
                if (result.render) this.#dirty = true;
              }
            } catch (error) {
              if (mounted?.onError) mounted.onError(error); else this.#report(error);
            } finally {
              this.#command({ channel: "surface", command: { type: "mouseResult", id: request.id, result } });
            }
            continue;
          }
          if (event.revision !== frame.revision) continue;
          if (event.event.type === "shortcut") {
            const handler = this.#shortcuts.get(event.event.key);
            if (handler && handler === sentShortcuts.get(event.event.key)) void this.run(handler).catch((error) => this.notify(String(error), "error"));
          } else {
            const mounted = this.#lookupMounted(event.regionId);
            const sent = sentRegions.get(event.regionId);
            const identity = mounted?.nodes.get(event.nodeId);
            if (mounted && mounted === sent?.mounted && identity && identity === sent.nodes.get(event.nodeId)) this.run(() => mounted.onEvent?.(event));
          }
        }
      }
    } catch (error) {
      if (!this.#retired) { try { this.notify(`Extension UI: ${String(error)}`, "error"); } catch {} this.retire(); }
    } finally { this.#running = false; }
  }

  mount(node: UiNode, options: MountOptions = {}): UiMount {
    return this.#mount(node, options);
  }
  #mount(node: UiNode, options: MountOptions, render?: Mounted["render"], onUnmount?: () => void, onError?: Mounted["onError"]): UiMount {
    this.#assertActive();
    const id = options.id ?? randomUUID();
    const parsed = uiNodeSchema.parse(node);
    if (this.#regions.has(id)) throw new Error(`UI region ${id} is already mounted`);
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const unmount = () => {
      if (!active) return;
      active = false;
      const mounted = this.#regions.get(id);
      if (mounted === state) this.#regions.delete(id);
      this.#components.delete(id);
      state.cleanup();
      this.#changed();
    };
    const state: Mounted = {
      region: { id, placement: options.placement ?? "aboveEditor", root: parsed, ...(options.overlay ? { overlay: options.overlay } : {}) },
      nodes: nodeIdentities(parsed),
      render,
      onError,
      onEvent: options.onEvent,
      cleanup: () => { clearTimeout(timer); options.signal?.removeEventListener("abort", unmount); onUnmount?.(); },
    };
    if (!options.signal?.aborted) {
      this.#regions.set(id, state);
      options.signal?.addEventListener("abort", unmount, { once: true });
      if (options.timeout !== undefined) timer = setTimeout(unmount, options.timeout);
      this.#changed();
    } else active = false;
    return Object.freeze({
      id,
      update: (value: UiNode) => { this.#assertActive(); if (!active || this.#regions.get(id) !== state) throw new Error("UI region unmounted"); const root = uiNodeSchema.parse(value); state.region = { ...state.region, root }; state.nodes = nodeIdentities(root, state.nodes); this.#changed(); },
      focus: (nodeId: string) => { this.#assertActive(); if (active && this.#regions.get(id) === state) this.#command({ channel: "surface", command: { type: "focus", regionId: id, nodeId } }); },
      unmount,
    });
  }
  custom<T>(factory: CustomFactory<T>, options?: CustomOptions): Promise<T | undefined>;
  custom(node: UiNode, options?: MountOptions): Promise<unknown | undefined>;
  custom(node: UiNode | CustomFactory, options: MountOptions | CustomOptions = {}): Promise<unknown | undefined> {
    this.#assertActive();
    if (options.signal?.aborted || this.#isRpc()) return Promise.resolve(undefined);
    return new Promise((resolve, reject) => {
      let mount: UiMount | undefined;
      let timer: ReturnType<typeof setTimeout> | undefined;
      let settled = false;
      let hidden = false;
      let removed = false;
      const adapter = typeof node === "function" ? new PiComponentAdapter("custom-content") : undefined;
      const finish = (value?: unknown, error?: unknown) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        options.signal?.removeEventListener("abort", cancel);
        this.#pending.delete(cancel);
        if (mount) this.#components.delete(mount.id);
        try { mount?.unmount(); } catch (cleanupError) { error ??= cleanupError; }
        try { this.run(() => adapter?.dispose()); } catch (disposeError) { error ??= disposeError; }
        if (error !== undefined) reject(error); else resolve(value);
      };
      const cancel = () => finish();
      this.#pending.add(cancel);
      options.signal?.addEventListener("abort", cancel, { once: true });
      if (options.timeout !== undefined) timer = setTimeout(cancel, options.timeout);
      const show = (root: UiNode, settings: MountOptions, render?: Mounted["render"]) => {
        if (settled) return;
        mount = this.#mount(root, {
          ...settings, signal: undefined, timeout: undefined,
          placement: settings.placement ?? "overlay",
          onEvent: event => {
            if (settled || removed || hidden || mount && this.#regions.get(mount.id)?.region.overlay?.hidden) return;
            try {
              settings.onEvent?.(event);
              if (event.event.type === "cancel") finish();
              else if (event.event.type === "submit") finish(event.event.value);
              else if (event.event.type === "activate") finish(event.nodeId);
              else if (event.event.type === "customInput" && adapter) {
                adapter.handleInput(event.event.data);
                if (!settled) this.#changed();
              }
            } catch (error) { finish(undefined, error); }
          },
        }, render, () => { if (!removed) cancel(); }, error => finish(undefined, error));
        if (settled) { mount.unmount(); return; }
        if (adapter) this.#components.set(mount.id, adapter);
      };
      try {
        if (typeof node !== "function") { show(node, options as MountOptions); return; }
        const component = adapter!;
        const created = this.run(() => node(component.tui(() => this.#query(), () => this.#changed()), this.theme, this.#getKeybindings(), value => finish(value)));
        void Promise.resolve(created).then(value => {
          this.run(() => component.setComponent(value));
          if (settled) return;
          let layout: ReturnType<typeof customLayout>;
          let root: UiNode = { id: "custom-content", type: "custom", lines: [], interactive: true };
          const render: NonNullable<Mounted["render"]> = snapshot => {
            if (settled) return;
            try {
              const width = component.component && Reflect.get(component.component, "width");
              layout = customLayout(snapshot, options as CustomOptions, typeof width === "number" ? width : undefined);
              if (layout.overlay) layout.overlay.hidden ||= hidden || removed;
              const regionId = mount?.id;
              const state = snapshot.regions.find(region => region.owner === this.owner && region.regionId === regionId);
              const focused = !layout.overlay?.hidden && (state?.focused ?? !layout.overlay?.nonCapturing);
              component.setVisible(!layout.overlay?.hidden);
              component.setFocused(focused);
              if (!layout.overlay?.hidden) root = component.render(layout.width, true, focused);
              return { root, overlay: layout.overlay };
            } catch (error) { finish(undefined, error); return; }
          };
          const snapshot = this.#query();
          const initial = this.run(() => render(snapshot));
          if (!initial) return;
          show(initial.root, layout!, render);
          if ((options as CustomOptions).overlay && mount && !settled) {
            const active = () => !settled && !removed;
            const visible = () => active() && !hidden && !this.#regions.get(mount!.id)?.region.overlay?.hidden;
            const state = () => this.#query().regions.find(region => region.owner === this.owner && region.regionId === mount!.id);
            (options as CustomOptions).onHandle?.({
              hide: () => {
                if (!active()) return;
                removed = true;
                component.setVisible(false);
                component.setFocused(false);
                this.#components.delete(mount!.id);
                mount!.unmount();
              },
              setHidden: value => { if (active() && value !== hidden) { hidden = value; component.setVisible(!hidden); this.#changed(); } },
              isHidden: () => hidden || removed,
              focus: () => { if (visible()) mount!.focus("custom-content"); },
              unfocus: settings => {
                if (!visible()) return;
                if (settings?.target) {
                  const target = [...this.#components].find(([, adapter]) => adapter.component === settings.target);
                  if (!target) throw new Error("Overlay focus target must be a mounted Pi component");
                  this.#command({ channel: "surface", command: { type: "unfocus", regionId: mount!.id, target: { type: "region", regionId: target[0] } } });
                } else {
                  this.#command({ channel: "surface", command: { type: "unfocus", regionId: mount!.id, target: settings?.target === null ? { type: "app" } : undefined } });
                }
              },
              isFocused: () => visible() && (state()?.focused ?? false),
              getBounds: () => visible() ? state()?.bounds ?? undefined : undefined,
            });
          }
        }).catch(error => finish(undefined, error));
      } catch (error) { finish(undefined, error); }
    });
  }
  #dialog(title: string, control: UiNode, hint: string, opts?: DialogOptions) {
    const [heading = "", ...description] = title.split("\n");
    const children: UiNode[] = [];
    if (description.length) children.push({ id: "description", type: "text", text: description.join("\n") });
    children.push(control, { id: "hint", type: "text", text: hint, tone: "muted" });
    return this.custom({ id: "dialog", type: "panel", title: heading, child: { id: "body", type: "column", gap: 1, children } }, { ...opts, placement: "editor" });
  }
  async select(title: string, options: string[], opts?: DialogOptions): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await this.#rpcDialog({ method: "select", title, options }, opts);
      return response?.type === "value" ? response.value : undefined;
    }
    const result = await this.#dialog(title, { type: "select", id: "value", options }, "↑↓ move · enter select · esc cancel", opts);
    return typeof result === "number" && Number.isInteger(result) ? options[result] : undefined;
  }
  async confirm(title: string, message: string, opts?: DialogOptions): Promise<boolean> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await this.#rpcDialog({ method: "confirm", title, message }, opts);
      return response?.type === "confirmed" && response.value;
    }
    return await this.select(`${title}\n${message}`, ["Yes", "No"], opts) === "Yes";
  }
  #rpcDialog(request: RpcDialogRequest, opts?: DialogOptions): Promise<RpcDialogResponse | undefined> {
    const native = this.#native;
    if (!native?.prepareRequest || !native.cancelRequest || opts?.signal?.aborted) return Promise.resolve(undefined);
    const hasTimeout = request.method === "editor" ? opts?.timeout !== undefined : !!opts?.timeout;
    const timeoutMs = hasTimeout ? rpcDialogTimeout(opts!.timeout!) : undefined;
    // Reserve synchronously: an abort can arrive before the native async method is polled.
    const id = native.prepareRequest();
    return new Promise((resolve, reject) => {
      let finished = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const finish = (answer?: RpcDialogResponse, error?: unknown) => {
        if (finished) return;
        finished = true;
        if (timer) clearTimeout(timer);
        opts?.signal?.removeEventListener("abort", cancel);
        this.#pending.delete(cancel);
        try { native.cancelRequest!(id); } catch (cleanupError) { error ??= cleanupError; }
        if (error) reject(error); else resolve(answer);
      };
      const cancel = () => finish();
      this.#pending.add(cancel);
      opts?.signal?.addEventListener("abort", cancel, { once: true });
      if (timeoutMs !== undefined) timer = setTimeout(cancel, timeoutMs);
      if (opts?.signal?.aborted) { cancel(); return; }
      try {
        native.request(JSON.stringify({ type: "uiDialog", request, ...(request.method !== "editor" ? { timeoutMs } : {}) }), id)
          .then(raw => { try { finish(rpcDialogResponse(JSON.parse(raw))); } catch (error) { finish(undefined, error); } }, error => finish(undefined, error));
      } catch (error) { finish(undefined, error); }
    });
  }
  async input(title: string, placeholder?: string, opts?: DialogOptions): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await this.#rpcDialog({ method: "input", title, placeholder }, opts);
      return response?.type === "value" ? response.value : undefined;
    }
    const result = await this.#dialog(title, { type: "input", id: "value", initialValue: "", placeholder: placeholder ?? "" }, "enter submit · esc cancel", opts);
    return typeof result === "string" ? result : undefined;
  }
  async editor(title: string, prefill?: string, opts?: DialogOptions): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await this.#rpcDialog({ method: "editor", title, prefill }, opts);
      return response?.type === "value" ? response.value : undefined;
    }
    const result = await this.#dialog(title, { type: "editor", id: "value", initialValue: prefill ?? "" }, "ctrl+enter submit · esc cancel", opts);
    return typeof result === "string" ? result : undefined;
  }
  async multiSelect(request: UiMultiSelectRequest, opts?: DialogOptions): Promise<UiMultiSelectResponse | undefined> {
    const result = await this.custom({ id: "multi-select", type: "multiSelect", request }, opts);
    const parsed = uiMultiSelectResponseSchema.safeParse(result);
    return parsed.success ? parsed.data : undefined;
  }
  #report(error: unknown) {
    if (!this.#retired) { try { this.notify(`Extension UI: ${String(error)}`, "error"); } catch {} }
  }
  #remove(id: string) {
    const state = this.#regions.get(id);
    if (!state) return;
    this.#regions.delete(id);
    this.#components.delete(id);
    try { this.run(() => state.cleanup()); } catch (error) { this.#report(error); }
    this.#changed();
  }
  #set(id: string, placement: Placement, content?: UiNode | string[] | SlotFactory | FooterFactory) {
    this.#assertActive();
    if (this.#isRpc() && (typeof content === "function" || placement === "header" || placement === "footer")) return;
    if (typeof content !== "function") {
      const node = Array.isArray(content) ? { id: "slot-content", type: "custom", lines: content } : content;
      const parsed = node === undefined ? undefined : uiNodeSchema.parse(node);
      this.#remove(id);
      if (parsed) this.mount(parsed, { id, placement }); else this.#changed();
      return;
    }
    const component = new PiComponentAdapter("slot-content");
    const footer = placement === "footer" ? new ExtensionFooter({
      cwd: () => {
        const cwd: unknown = this.#native ? JSON.parse(this.#native.query('{"type":"cwd"}')) : this.#cwd;
        return typeof cwd === "string" ? cwd : this.#cwd;
      },
      statuses: () => this.#statuses,
      providerCount: () => {
        const models: unknown = this.#native ? JSON.parse(this.#native.query('{"type":"availableModels"}')) : [];
        if (!Array.isArray(models)) return 0;
        return new Set(models.flatMap((model: unknown) => model && typeof model === "object" && "provider" in model && typeof model.provider === "string" ? [model.provider] : [])).size;
      },
      run: callback => this.run(callback), report: error => this.#report(error),
    }) : undefined;
    let disposed = false;
    const cleanup = () => {
      if (disposed) return;
      disposed = true;
      footer?.dispose();
      this.run(() => component.dispose());
    };
    const render = (snapshot: UiSnapshot) => {
      const width = snapshot.areas.find(area => area.placement === placement)?.width || snapshot.columns;
      const focused = snapshot.regions.find(region => region.owner === this.owner && region.regionId === id)?.focused ?? false;
      return { root: component.render(width, false, focused) };
    };
    try {
      const tui = component.tui(() => this.#query(), () => this.#changed());
      component.setComponent(this.run(() => footer ? (content as FooterFactory)(tui, this.theme, footer) : (content as SlotFactory)(tui, this.theme)));
      const initial = this.run(() => render(this.#query()));
      this.#remove(id);
      this.#mount(initial.root, { id, placement, onEvent: event => {
        if (event.event.type === "customInput") {
          try { component.handleInput(event.event.data); this.#changed(); }
          catch (error) { this.#remove(id); this.#report(error); }
        }
      } }, snapshot => {
        try { return render(snapshot); }
        catch (error) { this.#remove(id); this.#report(error); return undefined; }
      }, cleanup, error => { this.#remove(id); this.#report(error); });
      this.#components.set(id, component);
    } catch (error) {
      try { cleanup(); } catch (disposeError) { this.#report(disposeError); }
      throw error;
    }
  }
  setWidget(key: string, content?: UiNode | string[] | SlotFactory, options?: { placement?: "aboveEditor" | "belowEditor" }) {
    this.#assertActive();
    if (this.#isRpc()) {
      if (content === undefined || Array.isArray(content)) {
        this.#rpcNotification({ type: "widget", key, lines: content, placement: options?.placement });
      }
      return;
    }
    this.#set(`widget:${key}`, options?.placement ?? "aboveEditor", content);
  }
  setHeader(content?: UiNode | SlotFactory) { this.#set("header", "header", content); }
  setFooter(content?: UiNode | FooterFactory) { this.#set("footer", "footer", content); }
  getEditorComponent(): EditorFactory | undefined {
    this.#assertActive();
    if (this.#isRpc()) return undefined;
    return this.#editorFactory;
  }
  setEditorComponent(factory?: EditorFactory) {
    this.#assertActive();
    if (this.#isRpc()) return;
    const currentText = this.#editorSlot
      ? this.run(() => this.#editorSlot!.component.getExpandedText?.() ?? this.#editorSlot!.component.getText())
      : this.#query().editorText;
    if (!factory) {
      this.#editorFactory = undefined;
      this.#clearEditorSlot();
      if (currentText.length > 0) {
        this.#command({ channel: "product", command: { type: "editorText", text: currentText, append: false } });
      }
      this.#changed();
      return;
    }

    const adapter = new PiComponentAdapter("editor-content");
    let disposed = false;
    const disposeCandidate = () => {
      if (disposed) return;
      disposed = true;
      try { this.run(() => adapter.dispose()); } catch (error) { this.#report(error); }
    };

    try {
      const tui = adapter.tui(() => this.#query(), () => this.#changed());
      const editor = this.run(() => factory(tui, getEditorTheme(), this.#getKeybindings()));
      adapter.setComponent(editor);

      const updateBorderColor = (text: string) => {
        if (editor.borderColor !== undefined) {
          editor.borderColor = text.trimStart().startsWith("!")
            ? piTheme.getBashModeBorderColor()
            : (str: string) => piTheme.fg("borderMuted", str);
        }
      };

      if (typeof editor.setAutocompleteProvider === "function") {
        const provider = this.#buildAutocompleteProvider();
        this.run(() => editor.setAutocompleteProvider?.(provider));
      }

      const previousOnSubmit = editor.onSubmit;
      editor.onSubmit = (submitted: string) => {
        previousOnSubmit?.(submitted);
        const trimmed = submitted.trim();
        if (trimmed.length > 0) editor.addToHistory?.(trimmed);
        updateBorderColor(editor.getText());
        this.#lastExternalAction = undefined;
        this.#command({ channel: "product", command: { type: "submit", text: submitted } });
        this.#changed();
      };

      const previousOnChange = editor.onChange;
      editor.onChange = (text: string) => {
        previousOnChange?.(text);
        updateBorderColor(text);
      };

      const emitAction = (action: UiAppAction) => {
        if (action === "paste") this.#lastExternalAction = "paste";
        else if (action === "dequeue" || action === "interrupt") this.#lastExternalAction = "restore";
        this.#command({ channel: "product", command: { type: "appAction", action } });
      };

      const customEditor = editor as unknown as Record<string, unknown>;
      if ("actionHandlers" in customEditor && customEditor.actionHandlers instanceof Map) {
        const handlers = customEditor.actionHandlers as Map<string, () => void>;
        if (!customEditor.onEscape) customEditor.onEscape = () => emitAction("interrupt");
        if (!customEditor.onCtrlD) customEditor.onCtrlD = () => emitAction("exit");
        if (!customEditor.onPasteImage) customEditor.onPasteImage = () => emitAction("paste");
        if (!customEditor.onExtensionShortcut) customEditor.onExtensionShortcut = () => false;

        const defaultActions: Record<string, () => void> = {
          "app.clear": () => {
            if (editor.getText().length > 0) {
              editor.setText("");
              updateBorderColor("");
              this.#changed();
            } else {
              emitAction("clear");
            }
          },
          "app.interrupt": () => emitAction("interrupt"),
          "app.exit": () => emitAction("exit"),
          "app.suspend": () => {
            void this.hostOperation({ type: "suspend" }).catch((error) => this.#report(error));
          },
          "app.editor.external": () => {
            const draft = editor.getExpandedText?.() ?? editor.getText();
            void this.hostOperation({ type: "externalEditor", text: draft })
              .then((edited) => {
                if (edited !== undefined && this.#editorSlot?.component === editor) {
                  this.run(() => {
                    editor.setText(edited);
                    updateBorderColor(edited);
                  });
                  this.#changed();
                }
              })
              .catch((error) => this.#report(error));
          },
          "app.message.copy": () => emitAction("copy"),
          "app.message.followUp": () => {
            const draft = editor.getExpandedText?.() ?? editor.getText();
            if (draft.trim().length > 0) {
              editor.setText("");
              editor.addToHistory?.(draft.trim());
              updateBorderColor("");
              this.#command({ channel: "product", command: { type: "editorText", text: draft, append: false } });
              emitAction("followUp");
              this.#changed();
            }
          },
          "app.message.dequeue": () => emitAction("dequeue"),
          "app.session.new": () => emitAction("newSession"),
          "app.session.tree": () => emitAction("tree"),
          "app.session.fork": () => emitAction("fork"),
          "app.session.resume": () => emitAction("resume"),
          "app.model.select": () => emitAction("modelSelect"),
          "app.model.cycleForward": () => emitAction("modelCycleForward"),
          "app.model.cycleBackward": () => emitAction("modelCycleBackward"),
          "app.thinking.cycle": () => emitAction("thinkingCycle"),
          "app.thinking.toggle": () => emitAction("thinkingToggle"),
          "app.thinking.save": () => emitAction("thinkingSave"),
          "app.tools.expand": () => emitAction("toolsExpand"),
        };
        for (const [action, handler] of Object.entries(defaultActions)) {
          if (!handlers.has(action)) handlers.set(action, handler);
        }
      }

      this.run(() => {
        editor.setText(currentText);
        updateBorderColor(currentText);
      });

      const snapshot = this.#query();
      const width = snapshot.areas.find(area => area.placement === "editor")?.width || snapshot.columns;
      const initialRoot = this.run(() => adapter.render(width, true, !this.#hasEditorDialog()));

      const mounted: Mounted = {
        region: { id: EDITOR_REGION_ID, placement: "editor", root: initialRoot },
        nodes: nodeIdentities(initialRoot),
        onEvent: event => {
          if (event.event.type === "customInput") {
            try {
              adapter.handleInput(event.event.data);
              this.#changed();
            } catch (error) {
              this.#clearEditorSlot();
              this.#editorFactory = undefined;
              this.#report(error);
              this.#changed();
            }
          }
        },
        onError: error => {
          this.#clearEditorSlot();
          this.#editorFactory = undefined;
          this.#report(error);
          this.#changed();
        },
        cleanup: () => { disposeCandidate(); },
      };

      const hadNativeText = !this.#editorSlot && currentText.length > 0;
      this.#clearEditorSlot();
      this.#editorFactory = factory;
      this.#editorSlot = {
        component: editor,
        adapter,
        mounted,
        updateBorderColor,
        workingFrameIndex: 0,
        workingActive: false,
      };
      if (hadNativeText) {
        this.#pendingEditorClear = true;
        this.#command({ channel: "product", command: { type: "editorText", text: "", append: false } });
      }
      this.#syncEditorWorkingIndicator(snapshot.isRunning);
      this.#changed();
    } catch (error) {
      disposeCandidate();
      throw error;
    }
  }
  setStatus(key: string, text?: string) {
    this.#assertActive();
    if (this.#isRpc()) { this.#rpcNotification({ type: "status", key, text }); return; }
    if (text === undefined) this.#statuses.delete(key); else this.#statuses.set(key, text);
    this.#changed();
  }
  registerShortcut(key: string, handler: () => Promise<void>) { this.#assertActive(); this.#shortcuts.set(key, handler); this.#changed(); }
  notify(message: unknown, level?: "info" | "warning" | "error") {
    this.#assertActive();
    if (this.#isRpc()) { this.#rpcNotification({ type: "notify", message: String(message), level }); return; }
    this.#native?.notify(JSON.stringify({ type: "uiNotify", message: String(message), level: level ?? "info" }));
  }
  getAllThemes(): ThemeInfo[] {
    this.#assertActive();
    if (this.#isRpc()) return [];
    return discoverThemes(this.#themeDiscoveryOptions());
  }
  getTheme(name: string): PiTheme | undefined {
    this.#assertActive();
    if (this.#isRpc()) return undefined;
    return resolveThemeByName(name, this.#themeDiscoveryOptions());
  }
  setTheme(themeOrName: UiTheme | PiTheme): { success: boolean; error?: string } {
    this.#assertActive();
    if (this.#isRpc()) return { success: false, error: "Theme switching not supported in RPC mode" };
    if (themeOrName instanceof PiTheme) {
      this.#activeTheme = themeOrName;
      if (this.#components.size > 0 || this.#editorSlot) this.#changed();
      if (themeOrName.name) {
        this.#command({ channel: "product", command: { type: "theme", name: themeOrName.name } });
      }
      return { success: true };
    }
    const name = typeof themeOrName === "string" ? themeOrName.trim() : "";
    if (!name) return { success: false, error: `Unknown UI theme: ${String(themeOrName)}` };
    const options = this.#themeDiscoveryOptions();
    let resolved: PiTheme | undefined;
    if (name.includes("/")) {
      const [darkPart, lightPart, ...rest] = name.split("/");
      if (rest.length === 0 && darkPart && lightPart) {
        const darkTheme = resolveThemeByName(darkPart, options);
        const lightTheme = resolveThemeByName(lightPart, options);
        if (darkTheme && lightTheme) resolved = darkTheme;
      }
    } else {
      resolved = resolveThemeByName(name, options);
    }
    if (!resolved) {
      return { success: false, error: `Unknown UI theme: ${themeOrName}` };
    }
    this.#activeTheme = resolved;
    if (this.#components.size > 0 || this.#editorSlot) this.#changed();
    this.#command({ channel: "product", command: { type: "theme", name } });
    return { success: true };
  }
  addAutocompleteProvider(factory: AutocompleteProviderFactory) {
    this.#assertActive();
    if (this.#isRpc()) return;
    this.#autocompleteWrappers.push(factory);
    const slot = this.#editorSlot;
    if (slot && typeof slot.component.setAutocompleteProvider === "function") {
      try {
        const provider = this.#buildAutocompleteProvider();
        this.run(() => slot.component.setAutocompleteProvider?.(provider));
        this.#changed();
      } catch (error) {
        this.#report(error);
      }
    }
  }
  setProgress(active: boolean) { this.#assertActive(); this.#command({ channel: "product", command: { type: "progress", active } }); }
  setProgramStatus(status: { state: "working" | "error" | "success" | "clear"; text?: string; progress?: number }) {
    this.#assertActive(); this.#command({ channel: "product", command: { type: "programStatus", state: status.state, text: status.text ?? null, progress: status.progress ?? null } });
  }
  setTitle(title: string) {
    this.#assertActive();
    if (this.#isRpc()) { this.#rpcNotification({ type: "title", title }); return; }
    this.#command({ channel: "product", command: { type: "title", title } });
  }
  setEditorText(text: string) {
    this.#assertActive();
    if (this.#isRpc()) { this.#rpcNotification({ type: "editorText", text }); return; }
    if (this.#editorSlot) {
      const slot = this.#editorSlot;
      this.run(() => {
        slot.component.setText(text);
        slot.updateBorderColor(text);
      });
      this.#changed();
      return;
    }
    this.#command({ channel: "product", command: { type: "editorText", text, append: false } });
  }
  pasteToEditor(text: string) {
    this.#assertActive();
    if (this.#isRpc()) { this.setEditorText(text); return; }
    if (this.#editorSlot) {
      const slot = this.#editorSlot;
      this.run(() => {
        if (typeof slot.component.insertTextAtCursor === "function") {
          slot.component.insertTextAtCursor(text);
        } else {
          slot.component.setText(slot.component.getText() + text);
        }
        slot.updateBorderColor(slot.component.getText());
      });
      this.#changed();
      return;
    }
    this.#command({ channel: "product", command: { type: "editorText", text, append: true } });
  }
  getEditorText() {
    this.#assertActive();
    if (this.#editorSlot) {
      return this.run(() => this.#editorSlot!.component.getText());
    }
    return this.#query().editorText;
  }
  getToolsExpanded() { this.#assertActive(); return this.#query().toolsExpanded; }
  setToolsExpanded(expanded: boolean) { this.#assertActive(); this.#command({ channel: "product", command: { type: "toolsExpanded", expanded } }); }
  setWorkingMessage(message = "Working...") { this.#workingConfigured = true; this.#workingMessage = message; this.#syncEditorWorkingIndicator(this.#snapshot.isRunning); this.#changed(); }
  setWorkingVisible(visible: boolean) { this.#workingConfigured = true; this.#workingVisible = visible; this.#syncEditorWorkingIndicator(this.#snapshot.isRunning); this.#changed(); }
  setWorkingIndicator(options?: WorkingIndicatorOptions) {
    this.#assertActive();
    if (this.#isRpc()) return;
    this.#workingIndicator = options === undefined
      ? undefined
      : {
          ...(options.frames !== undefined ? { frames: [...options.frames] } : {}),
          ...(options.intervalMs !== undefined ? { intervalMs: options.intervalMs } : {}),
        };
    this.#workingConfigured = true;
    this.#workingRowFrameIndex = 0;
    this.#stopWorkingRowTimer();
    const slot = this.#editorSlot;
    if (slot?.workingTimer) {
      clearInterval(slot.workingTimer);
      slot.workingTimer = undefined;
      slot.workingActive = false;
    }
    this.#syncEditorWorkingIndicator(this.#snapshot.isRunning);
    this.#changed();
  }
  setHiddenThinkingLabel(label?: string) { this.transcript.setHiddenThinkingLabel(label); }
  hostOperation(operation: UiHostOperation): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) return Promise.resolve(undefined);
    if (!this.#native) return Promise.reject(new Error("Extension UI is unavailable"));
    return new Promise((resolve, reject) => {
      const id = ++this.#hostId;
      this.#hostRequests.set(id, { resolve, reject });
      this.#wake();
      try { this.#command({ channel: "host", command: { id, operation } }); } catch (error) { this.#hostRequests.delete(id); reject(error); }
    });
  }
  retire() {
    if (this.#retired) return;
    try { this.#command({ channel: "surface", command: { type: "close" } }); } catch {}
    this.#retired = true;
    for (const cancel of this.#pending) cancel();
    this.#pending.clear();
    for (const request of this.#hostRequests.values()) request.reject(new Error("Extension UI generation retired"));
    this.#hostRequests.clear();
    for (const id of [...this.#regions.keys()]) this.#remove(id);
    this.#stopWorkingRowTimer();
    this.#autocompleteWrappers.length = 0;
    this.#editorFactory = undefined;
    this.#clearEditorSlot();
    this.#components.clear();
    this.#statuses.clear();
    this.#shortcuts.clear();
    this.run(() => this.transcript.dispose());
  }
}
