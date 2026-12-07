import {
  CombinedAutocompleteProvider,
  type AutocompleteProvider,
  type KeybindingsManager,
  type SlashCommand,
} from "@earendil-works/pi-tui";

import type { NativeExtensionContext } from "../protocol/native-types.js";
import type {
  UiAppAction,
  UiCommand,
  UiHostOperation,
  UiRegion,
  UiSnapshot,
} from "../protocol/ui-frame.js";
import type {
  AutocompleteProviderFactory,
  CustomEditorComponent,
  EditorFactory,
} from "../protocol/ui-types.js";
import { PiComponentAdapter, getEditorTheme, piTheme } from "./component-adapter.js";
import { nodeIdentities, type MountedRegion } from "./region-state.js";

export const EDITOR_REGION_ID = "editor";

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

interface EditorSlot {
  component: CustomEditorComponent;
  adapter: PiComponentAdapter;
  mounted: MountedRegion;
  updateBorderColor: (text: string) => void;
  lastWidth: number;
  lastFocused: boolean;
  wasHiddenByDialog: boolean;
}

export interface EditorSlotHost {
  readonly owner: string;
  readonly cwd: string;
  getNative(): NativeExtensionContext | undefined;
  query(): UiSnapshot;
  getKeybindings(): KeybindingsManager;
  hasEditorDialog(): boolean;
  run<T>(callback: () => T): T;
  changed(): void;
  markRegionDirty(regionId: string): void;
  markDirty(): void;
  report(error: unknown): void;
  command(command: UiCommand): void;
  hostOperation(operation: UiHostOperation): Promise<string | undefined>;
  setComponentAdapter(regionId: string, adapter: PiComponentAdapter | undefined): void;
  syncWorkingIndicator(isRunning: boolean): void;
  clearWorkingIndicator(component: CustomEditorComponent): void;
}

/**
 * Manages the optional extension-replaced custom editor slot, its autocomplete
 * provider chain, external editor text synchronization, and action routing.
 */
export class EditorSlotController {
  readonly #host: EditorSlotHost;
  readonly #autocompleteWrappers: AutocompleteProviderFactory[] = [];
  #editorFactory?: EditorFactory;
  #editorSlot?: EditorSlot;
  #lastSnapshotEditorText = "";
  #pendingEditorClear = false;
  #lastExternalAction?: "paste" | "restore";

  constructor(host: EditorSlotHost) {
    this.#host = host;
  }

  get active(): boolean {
    return this.#editorSlot !== undefined;
  }

  get component(): CustomEditorComponent | undefined {
    return this.#editorSlot?.component;
  }

  get mounted(): MountedRegion | undefined {
    return this.#editorSlot?.mounted;
  }

  getFactory(): EditorFactory | undefined {
    return this.#editorFactory;
  }

  #slashCommands(): SlashCommand[] {
    const commands = new Map<string, SlashCommand>();
    for (const builtin of BUILTIN_SLASH_COMMANDS) {
      commands.set(builtin.name, builtin);
    }
    const native = this.#host.getNative();
    if (native) {
      try {
        const raw: unknown = JSON.parse(native.query('{"type":"commands"}'));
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

  #buildAutocompleteProvider(): AutocompleteProvider {
    let provider: AutocompleteProvider = new CombinedAutocompleteProvider(this.#slashCommands(), this.#host.cwd);
    for (const wrapper of this.#autocompleteWrappers) {
      provider = wrapper(provider);
    }
    return provider;
  }

  clear(): void {
    const slot = this.#editorSlot;
    if (!slot) return;
    this.#editorSlot = undefined;
    this.#host.setComponentAdapter(EDITOR_REGION_ID, undefined);
    this.#pendingEditorClear = false;
    this.#lastExternalAction = undefined;
    this.#host.clearWorkingIndicator(slot.component);
    try {
      this.#host.run(() => slot.adapter.dispose());
    } catch (error) {
      this.#host.report(error);
    }
  }

  setFactory(factory?: EditorFactory): void {
    const currentText = this.#editorSlot
      ? this.#host.run(() => this.#editorSlot!.component.getExpandedText?.() ?? this.#editorSlot!.component.getText())
      : this.#host.query().editorText;
    if (!factory) {
      this.#editorFactory = undefined;
      this.clear();
      if (currentText.length > 0) {
        this.#host.command({ channel: "product", command: { type: "editorText", text: currentText, append: false } });
      }
      this.#host.changed();
      return;
    }

    const adapter = new PiComponentAdapter("editor-content");
    let disposed = false;
    const disposeCandidate = () => {
      if (disposed) return;
      disposed = true;
      try {
        this.#host.run(() => adapter.dispose());
      } catch (error) {
        this.#host.report(error);
      }
    };

    try {
      const tui = adapter.tui(
        () => this.#host.query(),
        () => this.#host.markRegionDirty(EDITOR_REGION_ID),
      );
      const editor = this.#host.run(() => factory(tui, getEditorTheme(), this.#host.getKeybindings()));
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
        this.#host.run(() => editor.setAutocompleteProvider?.(provider));
      }

      const previousOnSubmit = editor.onSubmit;
      editor.onSubmit = (submitted: string) => {
        previousOnSubmit?.(submitted);
        const trimmed = submitted.trim();
        if (trimmed.length > 0) editor.addToHistory?.(trimmed);
        updateBorderColor(editor.getText());
        this.#lastExternalAction = undefined;
        this.#host.command({ channel: "product", command: { type: "submit", text: submitted } });
        this.#host.changed();
      };

      const previousOnChange = editor.onChange;
      editor.onChange = (text: string) => {
        previousOnChange?.(text);
        updateBorderColor(text);
      };

      const emitAction = (action: UiAppAction) => {
        if (action === "paste") this.#lastExternalAction = "paste";
        else if (action === "dequeue" || action === "interrupt") this.#lastExternalAction = "restore";
        this.#host.command({ channel: "product", command: { type: "appAction", action } });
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
              this.#host.markRegionDirty(EDITOR_REGION_ID);
            } else {
              emitAction("clear");
            }
          },
          "app.interrupt": () => emitAction("interrupt"),
          "app.exit": () => emitAction("exit"),
          "app.suspend": () => {
            void this.#host.hostOperation({ type: "suspend" }).catch((error) => this.#host.report(error));
          },
          "app.editor.external": () => {
            const draft = editor.getExpandedText?.() ?? editor.getText();
            void this.#host
              .hostOperation({ type: "externalEditor", text: draft })
              .then((edited) => {
                if (edited !== undefined && this.#editorSlot?.component === editor) {
                  this.#host.run(() => {
                    editor.setText(edited);
                    updateBorderColor(edited);
                  });
                  this.#host.changed();
                }
              })
              .catch((error) => this.#host.report(error));
          },
          "app.message.copy": () => emitAction("copy"),
          "app.message.followUp": () => {
            const draft = editor.getExpandedText?.() ?? editor.getText();
            if (draft.trim().length > 0) {
              editor.setText("");
              editor.addToHistory?.(draft.trim());
              updateBorderColor("");
              this.#host.command({ channel: "product", command: { type: "editorText", text: draft, append: false } });
              emitAction("followUp");
              this.#host.changed();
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

      this.#host.run(() => {
        editor.setText(currentText);
        updateBorderColor(currentText);
      });

      const snapshot = this.#host.query();
      const width = snapshot.areas.find((area) => area.placement === "editor")?.width || snapshot.columns;
      const initialFocused = !this.#host.hasEditorDialog();
      const initialRoot = this.#host.run(() => adapter.render(width, true, initialFocused));

      const mounted: MountedRegion = {
        region: { id: EDITOR_REGION_ID, placement: "editor", root: initialRoot },
        nodes: nodeIdentities(initialRoot),
        onEvent: (event) => {
          if (event.event.type === "customInput") {
            try {
              adapter.handleInput(event.event.data);
              this.#host.markRegionDirty(EDITOR_REGION_ID);
            } catch (error) {
              this.clear();
              this.#editorFactory = undefined;
              this.#host.report(error);
              this.#host.changed();
            }
          }
        },
        onError: (error) => {
          this.clear();
          this.#editorFactory = undefined;
          this.#host.report(error);
          this.#host.changed();
        },
        cleanup: () => {
          disposeCandidate();
        },
      };

      const hadNativeText = !this.#editorSlot && currentText.length > 0;
      this.clear();
      this.#editorFactory = factory;
      this.#editorSlot = {
        component: editor,
        adapter,
        mounted,
        updateBorderColor,
        lastWidth: width,
        lastFocused: initialFocused,
        wasHiddenByDialog: false,
      };
      if (hadNativeText) {
        this.#pendingEditorClear = true;
        this.#host.command({ channel: "product", command: { type: "editorText", text: "", append: false } });
      }
      this.#host.syncWorkingIndicator(snapshot.isRunning);
      this.#host.changed();
    } catch (error) {
      disposeCandidate();
      throw error;
    }
  }

  addAutocompleteProvider(factory: AutocompleteProviderFactory): void {
    this.#autocompleteWrappers.push(factory);
    const slot = this.#editorSlot;
    if (slot && typeof slot.component.setAutocompleteProvider === "function") {
      try {
        const provider = this.#buildAutocompleteProvider();
        this.#host.run(() => slot.component.setAutocompleteProvider?.(provider));
        this.#host.changed();
      } catch (error) {
        this.#host.report(error);
      }
    }
  }

  setText(text: string): boolean {
    if (!this.#editorSlot) return false;
    const slot = this.#editorSlot;
    this.#host.run(() => {
      slot.component.setText(text);
      slot.updateBorderColor(text);
    });
    this.#host.markRegionDirty(EDITOR_REGION_ID);
    return true;
  }

  pasteText(text: string): boolean {
    if (!this.#editorSlot) return false;
    const slot = this.#editorSlot;
    this.#host.run(() => {
      if (typeof slot.component.insertTextAtCursor === "function") {
        slot.component.insertTextAtCursor(text);
      } else {
        slot.component.setText(slot.component.getText() + text);
      }
      slot.updateBorderColor(slot.component.getText());
    });
    this.#host.markRegionDirty(EDITOR_REGION_ID);
    return true;
  }

  getText(): string | undefined {
    if (!this.#editorSlot) return undefined;
    return this.#host.run(() => this.#editorSlot!.component.getText());
  }

  syncExternalText(snapshot: UiSnapshot): void {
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
      this.#host.run(() => {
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
      this.#host.command({ channel: "product", command: { type: "editorText", text: "", append: false } });
      this.#host.markDirty();
    } catch (error) {
      this.#host.report(error);
    }
  }

  renderIntoFrame(snapshot: UiSnapshot, regions: UiRegion[], dirty = true): { embedWorkingStatus: boolean } {
    const editorSlot = this.#editorSlot;
    if (!editorSlot) return { embedWorkingStatus: false };
    if (this.#host.hasEditorDialog()) {
      editorSlot.wasHiddenByDialog = true;
      editorSlot.adapter.setVisible(false);
      editorSlot.adapter.setFocused(false);
      this.#host.setComponentAdapter(EDITOR_REGION_ID, undefined);
      return { embedWorkingStatus: false };
    }
    try {
      const width = snapshot.areas.find((area) => area.placement === "editor")?.width || snapshot.columns;
      const state = snapshot.regions.find(
        (region) => region.owner === this.#host.owner && region.regionId === EDITOR_REGION_ID,
      );
      const focused =
        state?.focused
        ?? !regions.some((region) => region.placement === "overlay" && !region.overlay?.hidden && !region.overlay?.nonCapturing);
      const mustRender =
        dirty
        || editorSlot.wasHiddenByDialog
        || editorSlot.lastWidth !== width
        || editorSlot.lastFocused !== focused;
      if (mustRender) {
        editorSlot.wasHiddenByDialog = false;
        editorSlot.lastWidth = width;
        editorSlot.lastFocused = focused;
        editorSlot.adapter.setVisible(true);
        editorSlot.adapter.setFocused(focused);
        const root = this.#host.run(() => editorSlot.adapter.render(width, true, focused));
        editorSlot.mounted.region = { id: EDITOR_REGION_ID, placement: "editor", root };
        editorSlot.mounted.nodes = nodeIdentities(root, editorSlot.mounted.nodes);
      }
      this.#host.setComponentAdapter(EDITOR_REGION_ID, editorSlot.adapter);
      regions.push(editorSlot.mounted.region);
      return { embedWorkingStatus: editorSlot.component.embedWorkingStatus === true };
    } catch (error) {
      this.clear();
      this.#editorFactory = undefined;
      this.#host.report(error);
      return { embedWorkingStatus: false };
    }
  }

  retire(): void {
    this.#autocompleteWrappers.length = 0;
    this.#editorFactory = undefined;
    this.clear();
  }
}
