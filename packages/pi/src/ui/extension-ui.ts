import { randomUUID } from "node:crypto";
import { setKeybindings, type KeybindingsManager } from "@earendil-works/pi-tui";

import type { PiExtensionUI } from "../protocol/api.js";
import type { NativeExtensionContext } from "../protocol/native-types.js";
import {
  uiCommandSchema,
  uiEventSchema,
  uiMultiSelectResponseSchema,
  uiNodeSchema,
  uiSnapshotSchema,
  type Placement,
  type UiCommand,
  type UiEvent,
  type UiHostOperation,
  type UiMouseResult,
  type UiMultiSelectRequest,
  type UiMultiSelectResponse,
  type UiNode,
  type UiRegion,
  type UiSnapshot,
} from "../protocol/ui-frame.js";
import type {
  AutocompleteProviderFactory,
  CustomEditorComponent,
  CustomFactory,
  CustomOptions,
  DialogOptions,
  EditorFactory,
  FooterFactory,
  MountOptions,
  PiThemeContract,
  SlotFactory,
  ThemeInfo,
  UiMount,
  UiTheme,
  WorkingIndicatorOptions,
} from "../protocol/ui-types.js";
import { getAgentDir, withAgentDir } from "../shared/agent-dir.js";
import { PiComponentAdapter, PiTheme, customLayout, piTheme } from "./component-adapter.js";
import { createAppKeybindings } from "./custom-editor.js";
import { EDITOR_REGION_ID, EditorSlotController } from "./editor-slot.js";
import { ExtensionFooter } from "./footer.js";
import { nodeIdentities, type MountedRegion } from "./region-state.js";
import { requestRpcDialog, rpcInactiveUI, sendRpcNotification } from "./rpc-ui.js";
import { discoverThemes, resolveThemeByName, type ThemeDiscoveryOptions } from "./themes.js";
import { ExtensionTranscript } from "./transcript.js";
import { WorkingIndicatorController } from "./working-indicator.js";

export type {
  AutocompleteProviderFactory,
  CustomEditorComponent,
  DialogOptions,
  EditorFactory,
  FooterFactory,
  MountOptions,
  SlotFactory,
  UiMount,
  UiTheme,
  WorkingIndicatorOptions,
};

interface SurfaceFrame {
  owner: string;
  revision: number;
  regions: UiRegion[];
  hideWorking: boolean;
  renderTranscript: boolean;
  transcript: ReturnType<ExtensionTranscript["render"]>;
  shortcuts: { key: string }[];
}

export interface ExtensionUIOptions {
  agentDir?: string;
  cwd?: string;
  projectTrusted?: boolean;
  extraThemePaths?: readonly string[];
  themeName?: string;
  outputPad?: 0 | 1;
  showImages?: boolean;
}

/** Generation-owned mounts and transport. Rust owns regions; Pi components own their local state. */
export class ExtensionUI implements PiExtensionUI {
  readonly owner = randomUUID();
  readonly transcript: ExtensionTranscript;
  readonly #regions = new Map<string, MountedRegion>();
  readonly #components = new Map<string, PiComponentAdapter>();
  readonly #shortcuts = new Map<string, () => Promise<void>>();
  readonly #statuses = new Map<string, string>();
  readonly #pending = new Set<() => void>();
  readonly #hostRequests = new Map<number, { resolve(value: string | undefined): void; reject(error: Error): void }>();
  readonly #agentDir: string;
  readonly #cwd: string;
  readonly #projectTrusted: boolean;
  readonly #working: WorkingIndicatorController;
  readonly #editor: EditorSlotController;
  #extraThemePaths: string[];
  #activeTheme: PiTheme;
  #native?: NativeExtensionContext;
  #rpcMode?: boolean;
  #running = false;
  #handlingEvent = false;
  #retired = false;
  #revision = 0;
  #lastDocument = "";
  #lastExchangePayload?: string;
  #hostId = 0;
  #dirty = true;
  #dirtyAll = true;
  readonly #dirtyRegions = new Set<string>();
  #snapshotFresh = false;
  #lastFrame?: SurfaceFrame;
  #lastTranscript: ReturnType<ExtensionTranscript["render"]> = [];
  #snapshot: UiSnapshot = uiSnapshotSchema.parse({ columns: 80, rows: 24, editorText: "", toolsExpanded: false });
  #keybindings?: KeybindingsManager;

  constructor(options: ExtensionUIOptions = {}) {
    this.#agentDir = options.agentDir ?? getAgentDir();
    this.#cwd = options.cwd ?? process.cwd();
    this.#projectTrusted = options.projectTrusted ?? false;
    this.#extraThemePaths = [...(options.extraThemePaths ?? [])];
    this.#activeTheme =
      (options.themeName ? resolveThemeByName(options.themeName, this.#themeDiscoveryOptions()) : undefined)
      ?? piTheme;
    this.transcript = new ExtensionTranscript(() => this.#wake(), options.outputPad ?? 1, options.showImages ?? true);

    this.#working = new WorkingIndicatorController({
      isRetired: () => this.#retired,
      isRunning: () => this.#snapshot.isRunning,
      getEditorComponent: () => this.#editor.component,
      run: (callback) => this.run(callback),
      changed: () => this.#changed(),
      markDirty: () => {
        this.#dirty = true;
        this.#dirtyAll = true;
      },
      report: (error) => this.#report(error),
    });

    this.#editor = new EditorSlotController({
      owner: this.owner,
      cwd: this.#cwd,
      getNative: () => this.#native,
      query: () => this.#query(),
      getKeybindings: () => this.#getKeybindings(),
      hasEditorDialog: () => this.#hasEditorDialog(),
      run: (callback) => this.run(callback),
      changed: () => this.#changed(),
      markRegionDirty: (regionId) => this.#markRegionDirty(regionId),
      markDirty: () => {
        this.#dirty = true;
        this.#dirtyRegions.add(EDITOR_REGION_ID);
      },
      report: (error) => this.#report(error),
      command: (command) => this.#command(command),
      hostOperation: (operation) => this.hostOperation(operation),
      setComponentAdapter: (regionId, adapter) => {
        if (adapter) this.#components.set(regionId, adapter);
        else this.#components.delete(regionId);
      },
      syncWorkingIndicator: (isRunning) => this.#working.sync(isRunning),
      clearWorkingIndicator: (component) => this.#working.clearEditorIndicator(component),
    });
  }

  run<T>(callback: () => T): T {
    return withAgentDir(this.#agentDir, callback);
  }

  get nativeContext(): NativeExtensionContext | undefined {
    return this.#native;
  }

  get theme(): PiTheme {
    return this.#activeTheme;
  }

  setExtraThemePaths(paths: readonly string[]): void {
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

  #lookupMounted(regionId: string): MountedRegion | undefined {
    const direct = this.#regions.get(regionId);
    if (direct) return direct;
    if (regionId === EDITOR_REGION_ID && this.#editor.mounted && !this.#hasEditorDialog()) {
      return this.#editor.mounted;
    }
    return undefined;
  }

  bind(native: NativeExtensionContext): void {
    this.#assertActive();
    if (this.#native !== native) {
      this.#native = native;
      this.#rpcMode = undefined;
      this.#snapshotFresh = false;
    }
  }

  activate(): void {
    if (this.#shortcuts.size || this.transcript.active || this.#regions.size || this.#editor.active) {
      this.#wake();
    }
  }

  #assertActive(): void {
    if (this.#retired) throw new Error("Extension UI generation retired");
  }

  forContext(signal: AbortSignal): PiExtensionUI {
    return new Proxy(this, {
      get: (target, property) => {
        target.#assertActive();
        const value = target.#isRpc() && Object.hasOwn(rpcInactiveUI, property)
          ? Reflect.get(rpcInactiveUI, property)
          : Reflect.get(target, property, target);
        if (typeof value !== "function") return value;
        return (...args: unknown[]) => {
          target.#assertActive();
          const index =
            property === "custom" || property === "multiSelect"
              ? 1
              : ["select", "confirm", "input", "editor"].includes(String(property))
                ? 2
                : -1;
          if (index >= 0) {
            const opts = args[index] as DialogOptions | undefined;
            args[index] = { ...opts, signal: opts?.signal ? AbortSignal.any([signal, opts.signal]) : signal };
          }
          return target.run(() => Reflect.apply(value, target, args));
        };
      },
    });
  }

  #query(): UiSnapshot {
    if (this.#native && !this.#isRpc()) {
      this.#snapshot = parseUiSnapshotFast(JSON.parse(this.#native.query('{"type":"uiSnapshot"}')));
    }
    return this.#snapshot;
  }

  #isRpc(): boolean {
    if (!this.#native) return false;
    if (this.#rpcMode === undefined) {
      this.#rpcMode = JSON.parse(this.#native.query('{"type":"mode"}')) === "rpc";
    }
    return this.#rpcMode;
  }

  #command(command: UiCommand): void {
    if (!this.#retired && !this.#isRpc()) {
      if (command.channel === "product") {
        this.#snapshotFresh = false;
      }
      const validated = command.channel === "surface" ? command : uiCommandSchema.parse(command);
      this.#native?.notify(JSON.stringify({ type: "uiCommand", owner: this.owner, command: validated }));
    }
  }

  #wake(): void {
    if (this.#retired || !this.#native || this.#isRpc()) return;
    this.#dirty = true;
    if (this.#running) {
      if (!this.#handlingEvent) {
        this.#command({ channel: "surface", command: { type: "wake" } });
      }
    } else {
      this.#running = true;
      void this.#pump();
    }
  }

  #changed(): void {
    this.#dirtyAll = true;
    this.#wake();
  }

  #markRegionDirty(regionId: string): void {
    this.#dirtyRegions.add(regionId);
    this.#wake();
  }

  #diffSnapshotDirty(prev: UiSnapshot, next: UiSnapshot): void {
    if (
      prev.columns !== next.columns
      || prev.rows !== next.rows
      || prev.isRunning !== next.isRunning
      || prev.toolsExpanded !== next.toolsExpanded
      || prev.transcriptWidth !== next.transcriptWidth
      || !samePresentationPreferences(prev.presentationPreferences, next.presentationPreferences)
      || !sameTranscript(prev.transcript, next.transcript)
    ) {
      this.#dirty = true;
      this.#dirtyAll = true;
      return;
    }

    const changedPlacements = diffAreaPlacements(prev.areas, next.areas);
    if (changedPlacements.size > 0) {
      this.#dirty = true;
      for (const [id, state] of this.#regions) {
        if (changedPlacements.has(state.region.placement)) {
          this.#dirtyRegions.add(id);
        }
      }
      if (changedPlacements.has("editor")) {
        this.#dirtyRegions.add(EDITOR_REGION_ID);
      }
    }

    const changedRegions = diffOwnerRegions(prev.regions, next.regions, this.owner);
    if (changedRegions.size > 0) {
      this.#dirty = true;
      for (const id of changedRegions) {
        this.#dirtyRegions.add(id);
      }
    }
  }

  #frame(): { frame: SurfaceFrame; payload: string } {
    if (!this.#dirty && this.#lastFrame && this.#lastExchangePayload) {
      return { frame: this.#lastFrame, payload: this.#lastExchangePayload };
    }
    const dirtyAll = this.#dirtyAll || !this.#lastFrame;
    const dirtyRegions = new Set(this.#dirtyRegions);
    this.#dirty = false;
    this.#dirtyAll = false;
    this.#dirtyRegions.clear();
    const snapshot = this.#snapshotFresh ? this.#snapshot : this.#query();
    this.#snapshotFresh = false;
    for (const [id, state] of this.#regions) {
      if (!state.render) continue;
      if (!dirtyAll && !dirtyRegions.has(id)) continue;
      const rendered = this.run(() => state.render!(snapshot));
      if (!rendered || this.#regions.get(id) !== state) continue;
      const root = state.trustedRoot ? rendered.root : uiNodeSchema.parse(rendered.root);
      state.region = { ...state.region, root, overlay: rendered.overlay };
      state.nodes = nodeIdentities(root, state.nodes);
    }
    const transcript = dirtyAll ? (this.#lastTranscript = this.run(() => this.transcript.render(snapshot))) : this.#lastTranscript;
    const regions = [...this.#regions.values()].map(({ region }) => region);
    let hideWorking = this.#working.configured;
    const { embedWorkingStatus } = this.#editor.renderIntoFrame(
      snapshot,
      regions,
      dirtyAll || dirtyRegions.has(EDITOR_REGION_ID),
    );
    if (embedWorkingStatus) hideWorking = true;
    if (this.#statuses.size && !this.#regions.has("footer")) {
      const sorted = [...this.#statuses.entries()].sort(([a], [b]) => a.localeCompare(b)).map(([, v]) => v).join(" ");
      regions.push({ id: "_statuses", placement: "footer", root: { id: "statuses", type: "text", text: sorted, tone: "muted" } });
    }
    const workingRegion = this.#working.buildWorkingRegion(snapshot);
    if (workingRegion) regions.push(workingRegion);
    const document = {
      regions,
      hideWorking,
      renderTranscript: this.transcript.active,
      transcript,
      shortcuts: [...this.#shortcuts.keys()].map((key) => ({ key })),
    };
    const signature = JSON.stringify(document);
    if (signature !== this.#lastDocument || !this.#lastFrame || !this.#lastExchangePayload) {
      if (signature !== this.#lastDocument) {
        this.#lastDocument = signature;
        this.#revision++;
      }
      this.#lastFrame = { owner: this.owner, revision: this.#revision, ...document };
      this.#lastExchangePayload = `{"type":"uiExchange","frame":{"owner":${JSON.stringify(this.owner)},"revision":${this.#revision},${signature.slice(1)}}`;
    }
    return { frame: this.#lastFrame, payload: this.#lastExchangePayload };
  }

  async #pump(): Promise<void> {
    try {
      while (!this.#retired && this.#native) {
        const { frame, payload } = this.#frame();
        const sentRegions = new Map([...this.#regions].map(([id, mounted]) => [id, { mounted, nodes: mounted.nodes }]));
        if (this.#editor.mounted && !this.#hasEditorDialog()) {
          sentRegions.set(EDITOR_REGION_ID, { mounted: this.#editor.mounted, nodes: this.#editor.mounted.nodes });
        }
        const sentShortcuts = new Map(this.#shortcuts);
        const event = parseUiEventFast(
          JSON.parse(await this.#native.request(payload)),
        );
        if (event.type === "closed") {
          this.retire();
          break;
        }
        const prevSnapshot = this.#snapshot;
        this.#snapshot = event.snapshot;
        this.#snapshotFresh = true;
        this.#handlingEvent = true;
        try {
          this.#editor.syncExternalText(event.snapshot);
          this.#working.sync(event.snapshot.isRunning);
          if (event.type === "refresh") {
            this.#diffSnapshotDirty(prevSnapshot, event.snapshot);
            if (!this.#dirty) {
              this.#dirty = true;
              this.#dirtyAll = true;
            }
          } else if (event.type === "hostResult") {
            this.#dirty = true;
            this.#dirtyAll = true;
            const request = this.#hostRequests.get(event.id);
            this.#hostRequests.delete(event.id);
            if (event.error) request?.reject(new Error(event.error));
            else request?.resolve(event.result ?? undefined);
          } else if (event.type === "interaction") {
            this.#diffSnapshotDirty(prevSnapshot, event.snapshot);
            if (event.event.type === "customMouse") {
              const request = event.event;
              let result: UiMouseResult = { handled: false, capture: false, focus: false, cancelled: true };
              const mounted = this.#lookupMounted(event.regionId);
              const sent = sentRegions.get(event.regionId);
              const adapter = this.#components.get(event.regionId);
              const identity = mounted?.nodes.get(event.nodeId);
              try {
                if (
                  event.revision === frame.revision
                  && mounted
                  && mounted === sent?.mounted
                  && identity
                  && identity === sent.nodes.get(event.nodeId)
                  && !mounted.region.overlay?.hidden
                  && adapter
                  && adapter.instanceId === request.instanceId
                ) {
                  const { wheelDelta, clickCount, ...mouse } = request.event;
                  result = this.run(() =>
                    adapter.handleMouse(
                      {
                        ...mouse,
                        ...(wheelDelta == null ? {} : { wheelDelta }),
                        ...(clickCount == null ? {} : { clickCount }),
                      },
                      request.target,
                    ),
                  );
                  if (result.render) {
                    this.#dirty = true;
                    this.#dirtyRegions.add(event.regionId);
                  }
                }
              } catch (error) {
                if (mounted?.onError) mounted.onError(error);
                else this.#report(error);
              } finally {
                this.#command({ channel: "surface", command: { type: "mouseResult", id: request.id, result } });
              }
            } else if (event.revision === frame.revision) {
              if (event.event.type === "shortcut") {
                this.#dirty = true;
                this.#dirtyAll = true;
                const handler = this.#shortcuts.get(event.event.key);
                if (handler && handler === sentShortcuts.get(event.event.key)) {
                  void this.run(handler).catch((error) => this.notify(String(error), "error"));
                }
              } else {
                const mounted = this.#lookupMounted(event.regionId);
                const sent = sentRegions.get(event.regionId);
                const identity = mounted?.nodes.get(event.nodeId);
                if (mounted && mounted === sent?.mounted && identity && identity === sent.nodes.get(event.nodeId)) {
                  this.run(() => mounted.onEvent?.(event));
                  this.#dirty = true;
                  this.#dirtyRegions.add(event.regionId);
                }
              }
            }
          }
        } finally {
          this.#handlingEvent = false;
        }
      }
    } catch (error) {
      if (!this.#retired) {
        try { this.notify(`Extension UI: ${String(error)}`, "error"); } catch {}
        this.retire();
      }
    } finally {
      this.#running = false;
    }
  }

  mount(node: UiNode, options: MountOptions = {}): UiMount {
    return this.#mount(node, options);
  }

  #mount(
    node: UiNode,
    options: MountOptions,
    render?: MountedRegion["render"],
    onUnmount?: () => void,
    onError?: MountedRegion["onError"],
    trustedRoot = false,
  ): UiMount {
    this.#assertActive();
    const id = options.id ?? randomUUID();
    const parsed = trustedRoot ? node : uiNodeSchema.parse(node);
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
    const state: MountedRegion = {
      region: { id, placement: options.placement ?? "aboveEditor", root: parsed, ...(options.overlay ? { overlay: options.overlay } : {}) },
      nodes: nodeIdentities(parsed),
      render,
      trustedRoot,
      onError,
      onEvent: options.onEvent,
      cleanup: () => {
        clearTimeout(timer);
        options.signal?.removeEventListener("abort", unmount);
        onUnmount?.();
      },
    };
    if (!options.signal?.aborted) {
      this.#regions.set(id, state);
      options.signal?.addEventListener("abort", unmount, { once: true });
      if (options.timeout !== undefined) timer = setTimeout(unmount, options.timeout);
      this.#changed();
    } else active = false;
    return Object.freeze({
      id,
      update: (value: UiNode) => {
        this.#assertActive();
        if (!active || this.#regions.get(id) !== state) throw new Error("UI region unmounted");
        const root = uiNodeSchema.parse(value);
        state.region = { ...state.region, root };
        state.nodes = nodeIdentities(root, state.nodes);
        this.#markRegionDirty(id);
      },
      focus: (nodeId: string) => {
        this.#assertActive();
        if (active && this.#regions.get(id) === state) {
          this.#command({ channel: "surface", command: { type: "focus", regionId: id, nodeId } });
        }
      },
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
        if (error !== undefined) reject(error);
        else resolve(value);
      };
      const cancel = () => finish();
      this.#pending.add(cancel);
      options.signal?.addEventListener("abort", cancel, { once: true });
      if (options.timeout !== undefined) timer = setTimeout(cancel, options.timeout);
      const show = (
        root: UiNode,
        settings: MountOptions,
        render?: MountedRegion["render"],
        trustedRoot = false,
      ) => {
        if (settled) return;
        mount = this.#mount(
          root,
          {
            ...settings,
            signal: undefined,
            timeout: undefined,
            placement: settings.placement ?? "overlay",
            onEvent: (event) => {
              if (settled || removed || hidden || (mount && this.#regions.get(mount.id)?.region.overlay?.hidden)) return;
              try {
                settings.onEvent?.(event);
                if (event.event.type === "cancel") finish();
                else if (event.event.type === "submit") finish(event.event.value);
                else if (event.event.type === "activate") finish(event.nodeId);
                else if (event.event.type === "customInput" && adapter) {
                  adapter.handleInput(event.event.data);
                  if (!settled && mount) this.#markRegionDirty(mount.id);
                }
              } catch (error) {
                finish(undefined, error);
              }
            },
          },
          render,
          () => {
            if (!removed) cancel();
          },
          (error) => finish(undefined, error),
          trustedRoot,
        );
        if (settled) {
          mount.unmount();
          return;
        }
        if (adapter) this.#components.set(mount.id, adapter);
      };
      try {
        if (typeof node !== "function") {
          show(node, options as MountOptions);
          return;
        }
        const component = adapter!;
        const markCustomDirty = () => {
          if (mount) this.#markRegionDirty(mount.id);
          else this.#changed();
        };
        const created = this.run(() =>
          node(component.tui(() => this.#query(), markCustomDirty), this.theme, this.#getKeybindings(), (value) => finish(value)),
        );
        const attach = (value: unknown) => {
          this.run(() => component.setComponent(value));
          if (settled) return;
          let layout: ReturnType<typeof customLayout>;
          let root: UiNode = { id: "custom-content", type: "custom", lines: [], interactive: true };
          const render: NonNullable<MountedRegion["render"]> = (snapshot) => {
            if (settled) return;
            try {
              const width = component.component && Reflect.get(component.component, "width");
              layout = customLayout(snapshot, options as CustomOptions, typeof width === "number" ? width : undefined);
              if (layout.overlay) layout.overlay.hidden ||= hidden || removed;
              const regionId = mount?.id;
              const state = snapshot.regions.find((region) => region.owner === this.owner && region.regionId === regionId);
              const focused = !layout.overlay?.hidden && (state?.focused ?? !layout.overlay?.nonCapturing);
              component.setVisible(!layout.overlay?.hidden);
              component.setFocused(focused);
              if (!layout.overlay?.hidden) root = component.render(layout.width, true, focused);
              return { root, overlay: layout.overlay };
            } catch (error) {
              finish(undefined, error);
              return;
            }
          };
          const snapshot = this.#snapshotFresh ? this.#snapshot : this.#query();
          const initial = this.run(() => render(snapshot));
          if (!initial) return;
          show(initial.root, layout!, render, true);
          if ((options as CustomOptions).overlay && mount && !settled) {
            const active = () => !settled && !removed;
            const visible = () => active() && !hidden && !this.#regions.get(mount!.id)?.region.overlay?.hidden;
            const state = () => this.#query().regions.find((region) => region.owner === this.owner && region.regionId === mount!.id);
            (options as CustomOptions).onHandle?.({
              hide: () => {
                if (!active()) return;
                removed = true;
                component.setVisible(false);
                component.setFocused(false);
                this.#components.delete(mount!.id);
                mount!.unmount();
              },
              setHidden: (hiddenValue) => {
                if (active() && hiddenValue !== hidden) {
                  hidden = hiddenValue;
                  component.setVisible(!hidden);
                  markCustomDirty();
                }
              },
              isHidden: () => hidden || removed,
              focus: () => { if (visible()) mount!.focus("custom-content"); },
              unfocus: (settings) => {
                if (!visible()) return;
                if (settings?.target) {
                  const target = [...this.#components].find(([, entry]) => entry.component === settings.target);
                  if (!target) throw new Error("Overlay focus target must be a mounted Pi component");
                  this.#command({
                    channel: "surface",
                    command: { type: "unfocus", regionId: mount!.id, target: { type: "region", regionId: target[0] } },
                  });
                } else {
                  this.#command({
                    channel: "surface",
                    command: { type: "unfocus", regionId: mount!.id, target: settings?.target === null ? { type: "app" } : undefined },
                  });
                }
              },
              isFocused: () => visible() && (state()?.focused ?? false),
              getBounds: () => (visible() ? state()?.bounds ?? undefined : undefined),
            });
          }
        };
        const isThenable =
          created !== null
          && (typeof created === "object" || typeof created === "function")
          && typeof Reflect.get(created, "then") === "function";
        if (isThenable) {
          void Promise.resolve(created)
            .then(attach)
            .catch((error) => finish(undefined, error));
        } else {
          attach(created);
        }
      } catch (error) {
        finish(undefined, error);
      }
    });
  }

  #dialog(title: string, control: UiNode, hint: string, opts?: DialogOptions) {
    const [heading = "", ...description] = title.split("\n");
    const children: UiNode[] = [];
    if (description.length) children.push({ id: "description", type: "text", text: description.join("\n") });
    children.push(control, { id: "hint", type: "text", text: hint, tone: "muted" });
    return this.custom(
      { id: "dialog", type: "panel", title: heading, child: { id: "body", type: "column", gap: 1, children } },
      { ...opts, placement: "editor" },
    );
  }

  async select(title: string, options: string[], opts?: DialogOptions): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await requestRpcDialog(this.#native, this.#pending, { method: "select", title, options }, opts);
      return response?.type === "value" ? response.value : undefined;
    }
    const result = await this.#dialog(title, { type: "select", id: "value", options }, "↑↓ move · enter select · esc cancel", opts);
    return typeof result === "number" && Number.isInteger(result) ? options[result] : undefined;
  }

  async confirm(title: string, message: string, opts?: DialogOptions): Promise<boolean> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await requestRpcDialog(this.#native, this.#pending, { method: "confirm", title, message }, opts);
      return response?.type === "confirmed" && response.value;
    }
    return (await this.select(`${title}\n${message}`, ["Yes", "No"], opts)) === "Yes";
  }

  async input(title: string, placeholder?: string, opts?: DialogOptions): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await requestRpcDialog(this.#native, this.#pending, { method: "input", title, placeholder }, opts);
      return response?.type === "value" ? response.value : undefined;
    }
    const result = await this.#dialog(
      title,
      { type: "input", id: "value", initialValue: "", placeholder: placeholder ?? "" },
      "enter submit · esc cancel",
      opts,
    );
    return typeof result === "string" ? result : undefined;
  }

  async editor(title: string, prefill?: string, opts?: DialogOptions): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) {
      const response = await requestRpcDialog(this.#native, this.#pending, { method: "editor", title, prefill }, opts);
      return response?.type === "value" ? response.value : undefined;
    }
    const result = await this.#dialog(
      title,
      { type: "editor", id: "value", initialValue: prefill ?? "" },
      "ctrl+enter submit · esc cancel",
      opts,
    );
    return typeof result === "string" ? result : undefined;
  }

  async multiSelect(request: UiMultiSelectRequest, opts?: DialogOptions): Promise<UiMultiSelectResponse | undefined> {
    const result = await this.custom({ id: "multi-select", type: "multiSelect", request }, opts);
    const parsed = uiMultiSelectResponseSchema.safeParse(result);
    return parsed.success ? parsed.data : undefined;
  }

  #report(error: unknown): void {
    if (!this.#retired) {
      try { this.notify(`Extension UI: ${String(error)}`, "error"); } catch {}
    }
  }

  #remove(id: string): void {
    const state = this.#regions.get(id);
    if (!state) return;
    this.#regions.delete(id);
    this.#components.delete(id);
    try { this.run(() => state.cleanup()); } catch (error) { this.#report(error); }
    this.#changed();
  }

  #set(id: string, placement: Placement, content?: UiNode | string[] | SlotFactory | FooterFactory): void {
    this.#assertActive();
    if (this.#isRpc() && (typeof content === "function" || placement === "header" || placement === "footer")) return;
    if (typeof content !== "function") {
      const node = Array.isArray(content) ? { id: "slot-content", type: "custom", lines: content } : content;
      const parsed = node === undefined ? undefined : uiNodeSchema.parse(node);
      this.#remove(id);
      if (parsed) this.mount(parsed, { id, placement });
      else this.#changed();
      return;
    }
    const component = new PiComponentAdapter("slot-content");
    const footer = placement === "footer"
      ? new ExtensionFooter({
          cwd: () => {
            const cwd: unknown = this.#native ? JSON.parse(this.#native.query('{"type":"cwd"}')) : this.#cwd;
            return typeof cwd === "string" ? cwd : this.#cwd;
          },
          statuses: () => this.#statuses,
          providerCount: () => {
            const models: unknown = this.#native ? JSON.parse(this.#native.query('{"type":"availableModels"}')) : [];
            if (!Array.isArray(models)) return 0;
            return new Set(
              models.flatMap((model: unknown) =>
                model && typeof model === "object" && "provider" in model && typeof model.provider === "string"
                  ? [model.provider]
                  : [],
              ),
            ).size;
          },
          run: (callback) => this.run(callback),
          report: (error) => this.#report(error),
        })
      : undefined;
    let disposed = false;
    const cleanup = () => {
      if (disposed) return;
      disposed = true;
      footer?.dispose();
      this.run(() => component.dispose());
    };
    const render = (snapshot: UiSnapshot) => {
      const width = snapshot.areas.find((area) => area.placement === placement)?.width || snapshot.columns;
      const focused = snapshot.regions.find((region) => region.owner === this.owner && region.regionId === id)?.focused ?? false;
      return { root: component.render(width, false, focused) };
    };
    try {
      const tui = component.tui(() => this.#query(), () => this.#markRegionDirty(id));
      component.setComponent(
        this.run(() => (footer ? (content as FooterFactory)(tui, this.theme, footer) : (content as SlotFactory)(tui, this.theme))),
      );
      const initial = this.run(() => render(this.#query()));
      this.#remove(id);
      this.#mount(
        initial.root,
        {
          id,
          placement,
          onEvent: (event) => {
            if (event.event.type === "customInput") {
              try {
                component.handleInput(event.event.data);
                this.#markRegionDirty(id);
              } catch (error) {
                this.#remove(id);
                this.#report(error);
              }
            }
          },
        },
        (snapshot) => {
          try {
            return render(snapshot);
          } catch (error) {
            this.#remove(id);
            this.#report(error);
            return undefined;
          }
        },
        cleanup,
        (error) => {
          this.#remove(id);
          this.#report(error);
        },
        true,
      );
      this.#components.set(id, component);
    } catch (error) {
      try { cleanup(); } catch (disposeError) { this.#report(disposeError); }
      throw error;
    }
  }

  setWidget(key: string, content?: UiNode | string[] | SlotFactory, options?: { placement?: "aboveEditor" | "belowEditor" }): void {
    this.#assertActive();
    if (this.#isRpc()) {
      if (content === undefined || Array.isArray(content)) {
        sendRpcNotification(this.#native, { type: "widget", key, lines: content, placement: options?.placement });
      }
      return;
    }
    this.#set(`widget:${key}`, options?.placement ?? "aboveEditor", content);
  }

  setHeader(content?: UiNode | SlotFactory): void {
    this.#set("header", "header", content);
  }

  setFooter(content?: UiNode | FooterFactory): void {
    this.#set("footer", "footer", content);
  }

  getEditorComponent(): EditorFactory | undefined {
    this.#assertActive();
    if (this.#isRpc()) return undefined;
    return this.#editor.getFactory();
  }

  setEditorComponent(factory?: EditorFactory): void {
    this.#assertActive();
    if (this.#isRpc()) return;
    this.#editor.setFactory(factory);
  }

  setStatus(key: string, text?: string): void {
    this.#assertActive();
    if (this.#isRpc()) {
      sendRpcNotification(this.#native, { type: "status", key, text });
      return;
    }
    if (text === undefined) this.#statuses.delete(key);
    else this.#statuses.set(key, text);
    this.#changed();
  }

  registerShortcut(key: string, handler: () => Promise<void>): void {
    this.#assertActive();
    this.#shortcuts.set(key, handler);
    this.#changed();
  }

  notify(message: unknown, level?: "info" | "warning" | "error"): void {
    this.#assertActive();
    if (this.#isRpc()) {
      sendRpcNotification(this.#native, { type: "notify", message: String(message), level });
      return;
    }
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

  setTheme(themeOrName: UiTheme | PiThemeContract): { success: boolean; error?: string } {
    this.#assertActive();
    if (this.#isRpc()) return { success: false, error: "Theme switching not supported in RPC mode" };
    if (themeOrName instanceof PiTheme) {
      this.#activeTheme = themeOrName;
      if (this.#components.size > 0 || this.#editor.active) this.#changed();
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
    if (this.#components.size > 0 || this.#editor.active) this.#changed();
    this.#command({ channel: "product", command: { type: "theme", name } });
    return { success: true };
  }

  addAutocompleteProvider(factory: AutocompleteProviderFactory): void {
    this.#assertActive();
    if (this.#isRpc()) return;
    this.#editor.addAutocompleteProvider(factory);
  }

  setProgress(active: boolean): void {
    this.#assertActive();
    this.#command({ channel: "product", command: { type: "progress", active } });
  }

  setProgramStatus(status: { state: "working" | "error" | "success" | "clear"; text?: string; progress?: number }): void {
    this.#assertActive();
    this.#command({
      channel: "product",
      command: { type: "programStatus", state: status.state, text: status.text ?? null, progress: status.progress ?? null },
    });
  }

  setTitle(title: string): void {
    this.#assertActive();
    if (this.#isRpc()) {
      sendRpcNotification(this.#native, { type: "title", title });
      return;
    }
    this.#command({ channel: "product", command: { type: "title", title } });
  }

  setEditorText(text: string): void {
    this.#assertActive();
    if (this.#isRpc()) {
      sendRpcNotification(this.#native, { type: "editorText", text });
      return;
    }
    if (this.#editor.setText(text)) return;
    this.#command({ channel: "product", command: { type: "editorText", text, append: false } });
  }

  pasteToEditor(text: string): void {
    this.#assertActive();
    if (this.#isRpc()) {
      this.setEditorText(text);
      return;
    }
    if (this.#editor.pasteText(text)) return;
    this.#command({ channel: "product", command: { type: "editorText", text, append: true } });
  }

  getEditorText(): string {
    this.#assertActive();
    return this.#editor.getText() ?? this.#query().editorText;
  }

  getToolsExpanded(): boolean {
    this.#assertActive();
    return this.#query().toolsExpanded;
  }

  setToolsExpanded(expanded: boolean): void {
    this.#assertActive();
    this.#command({ channel: "product", command: { type: "toolsExpanded", expanded } });
  }

  setWorkingMessage(message = "Working..."): void {
    this.#working.setWorkingMessage(message);
  }

  setWorkingVisible(visible: boolean): void {
    this.#working.setWorkingVisible(visible);
  }

  setWorkingIndicator(options?: WorkingIndicatorOptions): void {
    this.#assertActive();
    if (this.#isRpc()) return;
    this.#working.setWorkingIndicator(options);
  }

  setHiddenThinkingLabel(label?: string): void {
    this.transcript.setHiddenThinkingLabel(label);
  }

  hostOperation(operation: UiHostOperation): Promise<string | undefined> {
    this.#assertActive();
    if (this.#isRpc()) return Promise.resolve(undefined);
    if (!this.#native) return Promise.reject(new Error("Extension UI is unavailable"));
    return new Promise((resolve, reject) => {
      const id = ++this.#hostId;
      this.#hostRequests.set(id, { resolve, reject });
      this.#wake();
      try {
        this.#command({ channel: "host", command: { id, operation } });
      } catch (error) {
        this.#hostRequests.delete(id);
        reject(error);
      }
    });
  }

  retire(): void {
    if (this.#retired) return;
    try { this.#command({ channel: "surface", command: { type: "close" } }); } catch {}
    this.#retired = true;
    for (const cancel of this.#pending) cancel();
    this.#pending.clear();
    for (const request of this.#hostRequests.values()) request.reject(new Error("Extension UI generation retired"));
    this.#hostRequests.clear();
    for (const id of [...this.#regions.keys()]) this.#remove(id);
    this.#working.retire();
    this.#editor.retire();
    this.#components.clear();
    this.#statuses.clear();
    this.#shortcuts.clear();
    this.run(() => this.transcript.dispose());
  }
}

function parseUiSnapshotFast(raw: unknown): UiSnapshot {
  if (raw !== null && typeof raw === "object") {
    const obj = raw as Record<string, unknown>;
    if (
      typeof obj.columns === "number"
      && typeof obj.rows === "number"
      && typeof obj.editorText === "string"
      && typeof obj.toolsExpanded === "boolean"
      && (obj.isRunning === undefined || typeof obj.isRunning === "boolean")
      && (obj.transcript === undefined || Array.isArray(obj.transcript))
      && (obj.transcriptWidth === undefined || typeof obj.transcriptWidth === "number")
      && (obj.areas === undefined || Array.isArray(obj.areas))
      && (obj.regions === undefined || Array.isArray(obj.regions))
    ) {
      return {
        columns: obj.columns,
        rows: obj.rows,
        editorText: obj.editorText,
        toolsExpanded: obj.toolsExpanded,
        isRunning: (obj.isRunning as boolean | undefined) ?? false,
        transcript: (obj.transcript as UiSnapshot["transcript"] | undefined) ?? [],
        transcriptWidth: (obj.transcriptWidth as number | undefined) ?? 0,
        areas: (obj.areas as UiSnapshot["areas"] | undefined) ?? [],
        regions: (obj.regions as UiSnapshot["regions"] | undefined) ?? [],
        ...(obj.presentationPreferences !== undefined
          ? { presentationPreferences: obj.presentationPreferences as UiSnapshot["presentationPreferences"] }
          : {}),
      };
    }
  }
  return uiSnapshotSchema.parse(raw);
}

function parseUiEventFast(raw: unknown): UiEvent {
  if (raw !== null && typeof raw === "object") {
    const obj = raw as Record<string, unknown>;
    if (obj.type === "closed") {
      return { type: "closed" };
    }
    if (obj.type === "refresh" && obj.snapshot !== null && typeof obj.snapshot === "object") {
      return { type: "refresh", snapshot: parseUiSnapshotFast(obj.snapshot) };
    }
    if (
      obj.type === "interaction"
      && typeof obj.regionId === "string"
      && typeof obj.nodeId === "string"
      && typeof obj.revision === "number"
      && obj.event !== null
      && typeof obj.event === "object"
      && obj.snapshot !== null
      && typeof obj.snapshot === "object"
    ) {
      const inner = obj.event as Record<string, unknown>;
      if (
        (inner.type === "customInput" && typeof inner.data === "string")
        || (inner.type === "customMouse"
          && typeof inner.id === "number"
          && typeof inner.instanceId === "string"
          && inner.event !== null
          && typeof inner.event === "object")
      ) {
        return {
          type: "interaction",
          regionId: obj.regionId,
          nodeId: obj.nodeId,
          revision: obj.revision,
          event: inner as Extract<UiEvent, { type: "interaction" }>["event"],
          snapshot: parseUiSnapshotFast(obj.snapshot),
        };
      }
    }
  }
  return uiEventSchema.parse(raw);
}

function samePresentationPreferences(
  a: UiSnapshot["presentationPreferences"],
  b: UiSnapshot["presentationPreferences"],
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.density === b.density && a.iconSet === b.iconSet;
}

function sameTranscript(a: UiSnapshot["transcript"], b: UiSnapshot["transcript"]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i]!.index !== b[i]!.index || a[i]!.fingerprint !== b[i]!.fingerprint) {
      return false;
    }
  }
  return true;
}

function diffAreaPlacements(prev: UiSnapshot["areas"], next: UiSnapshot["areas"]): Set<Placement> {
  const changed = new Set<Placement>();
  if (prev === next) return changed;
  const prevByPlacement = new Map<Placement, UiSnapshot["areas"][number]>();
  for (const area of prev) prevByPlacement.set(area.placement, area);
  const seen = new Set<Placement>();
  for (const area of next) {
    seen.add(area.placement);
    const old = prevByPlacement.get(area.placement);
    if (
      !old
      || old.row !== area.row
      || old.column !== area.column
      || old.width !== area.width
      || old.height !== area.height
    ) {
      changed.add(area.placement);
    }
  }
  for (const placement of prevByPlacement.keys()) {
    if (!seen.has(placement)) changed.add(placement);
  }
  return changed;
}

function sameBounds(
  a: UiSnapshot["regions"][number]["bounds"],
  b: UiSnapshot["regions"][number]["bounds"],
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.row === b.row && a.col === b.col && a.width === b.width && a.height === b.height;
}

function diffOwnerRegions(
  prev: UiSnapshot["regions"],
  next: UiSnapshot["regions"],
  owner: string,
): Set<string> {
  const changed = new Set<string>();
  if (prev === next) return changed;
  const prevById = new Map<string, UiSnapshot["regions"][number]>();
  for (const region of prev) {
    if (region.owner === owner) prevById.set(region.regionId, region);
  }
  const seen = new Set<string>();
  for (const region of next) {
    if (region.owner !== owner) continue;
    seen.add(region.regionId);
    const old = prevById.get(region.regionId);
    if (!old || old.focused !== region.focused || !sameBounds(old.bounds, region.bounds)) {
      changed.add(region.regionId);
    }
  }
  for (const id of prevById.keys()) {
    if (!seen.has(id)) changed.add(id);
  }
  return changed;
}
