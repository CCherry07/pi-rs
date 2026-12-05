import { readFileSync } from "node:fs";
import { join } from "node:path";

import {
  Editor,
  KeybindingsManager,
  TUI_KEYBINDINGS,
  getKeybindings,
  setKeybindings,
  visibleWidth,
  type Component,
  type EditorOptions,
  type EditorTheme,
  type Keybinding,
  type KeybindingDefinitions,
  type KeybindingsConfig,
  type KeyId,
  type TUI,
} from "@earendil-works/pi-tui";

import { piTheme } from "./pi-component-adapter.js";

function useWindowsKeybindings(
  platform: NodeJS.Platform = process.platform,
  env: NodeJS.ProcessEnv = process.env,
): boolean {
  return platform === "win32" || Boolean(env.WSL_DISTRO_NAME || env.WSL_INTEROP);
}

const windowsKeybindings = useWindowsKeybindings();

/** App-level keybinding definitions matching legacy Pi and apps/pi-cli/src/tui/keybindings.rs. */
export const APP_KEYBINDINGS: KeybindingDefinitions = {
  "app.interrupt": { defaultKeys: "escape", description: "Cancel or abort" },
  "app.clear": { defaultKeys: "ctrl+c", description: "Clear editor" },
  "app.exit": { defaultKeys: "ctrl+d", description: "Exit when editor is empty" },
  "app.suspend": {
    defaultKeys: process.platform === "win32" ? [] : "ctrl+z",
    description: "Suspend to background",
  },
  "app.thinking.cycle": {
    defaultKeys: "shift+tab",
    description: "Cycle thinking level",
  },
  "app.thinking.save": {
    defaultKeys: "ctrl+s",
    description: "Save thinking level",
  },
  "app.model.cycleForward": {
    defaultKeys: "ctrl+p",
    description: "Cycle to next model",
  },
  "app.model.cycleBackward": {
    defaultKeys: windowsKeybindings ? "alt+p" : "shift+ctrl+p",
    description: "Cycle to previous model",
  },
  "app.model.select": { defaultKeys: "ctrl+l", description: "Open model selector" },
  "app.tools.expand": { defaultKeys: "ctrl+o", description: "Toggle tool output" },
  "app.thinking.toggle": {
    defaultKeys: "ctrl+t",
    description: "Toggle thinking blocks",
  },
  "app.session.toggleNamedFilter": {
    defaultKeys: "ctrl+n",
    description: "Toggle named session filter",
  },
  "app.editor.external": {
    defaultKeys: "ctrl+g",
    description: "Open external editor",
  },
  "app.message.copy": {
    defaultKeys: "ctrl+x",
    description: "Copy selection or last assistant message",
  },
  "app.message.followUp": {
    defaultKeys: windowsKeybindings ? "ctrl+q" : "alt+enter",
    description: "Queue follow-up message",
  },
  "app.message.dequeue": {
    defaultKeys: windowsKeybindings ? "alt+q" : "alt+up",
    description: "Restore queued messages",
  },
  "app.clipboard.pasteImage": {
    defaultKeys: windowsKeybindings ? ["alt+v", "ctrl+v"] : "ctrl+v",
    description: "Paste files on macOS, images, or text from clipboard",
  },
  "app.session.new": { defaultKeys: [], description: "Start a new session" },
  "app.session.tree": { defaultKeys: [], description: "Open session tree" },
  "app.session.fork": { defaultKeys: [], description: "Fork current session" },
  "app.session.resume": { defaultKeys: [], description: "Resume a session" },
};

const ALL_KEYBINDINGS: KeybindingDefinitions = {
  ...TUI_KEYBINDINGS,
  ...APP_KEYBINDINGS,
};

function loadUserKeybindings(agentDir?: string): KeybindingsConfig {
  if (!agentDir) return {};
  try {
    const raw = readFileSync(join(agentDir, "keybindings.json"), "utf8").replace(/^\uFEFF/, "");
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const config: KeybindingsConfig = {};
    for (const [id, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof value === "string") {
        config[id] = value as KeyId;
      } else if (Array.isArray(value) && value.every((entry): entry is string => typeof entry === "string")) {
        config[id] = value as KeyId[];
      }
    }
    return config;
  } catch {
    return {};
  }
}

export function createAppKeybindings(agentDir?: string): KeybindingsManager {
  return new KeybindingsManager(ALL_KEYBINDINGS, loadUserKeybindings(agentDir));
}

// Seed the global pi-tui keybindings registry with app.* defaults so keyText()
// and CustomEditor subclasses work even before an interactive UI attaches.
setKeybindings(createAppKeybindings());

export interface KeyTextFormatOptions {
  capitalize?: boolean;
}

function formatKeyPart(part: string, options: KeyTextFormatOptions): string {
  const displayPart = process.platform === "darwin" && part.toLowerCase() === "alt" ? "option" : part;
  return options.capitalize ? displayPart.charAt(0).toUpperCase() + displayPart.slice(1) : displayPart;
}

export function formatKeyText(key: string, options: KeyTextFormatOptions = {}): string {
  return key
    .split("/")
    .map((entry) =>
      entry
        .split("+")
        .map((part) => formatKeyPart(part, options))
        .join("+"),
    )
    .join("/");
}

function formatKeys(keys: KeyId[], options: KeyTextFormatOptions = {}): string {
  if (keys.length === 0) return "";
  return formatKeyText(keys.join("/"), options);
}

export function keyText(keybinding: Keybinding | string): string {
  return formatKeys(getKeybindings().getKeys(keybinding as Keybinding));
}

export function keyDisplayText(keybinding: Keybinding | string): string {
  return formatKeys(getKeybindings().getKeys(keybinding as Keybinding), { capitalize: true });
}

export function keyHint(keybinding: Keybinding | string, description: string): string {
  return piTheme.fg("dim", keyText(keybinding)) + piTheme.fg("muted", ` ${description}`);
}

export function rawKeyHint(key: string, description: string): string {
  return piTheme.fg("dim", formatKeyText(key)) + piTheme.fg("muted", ` ${description}`);
}

export interface WorkingStatusIndicator {
  readonly kind?: string;
  renderInBorder?(width: number): string;
  renderSpinnerInBorder?(width: number): string;
}

export type CustomEditorOptions = EditorOptions & {
  /** Render working, compaction, summarization, and retry status in the editor's top border. */
  embedWorkingStatus?: boolean;
};

/**
 * Custom editor base class compatible with Pi coding-agent extensions.
 * Matches legacy/pi/packages/coding-agent/src/modes/interactive/components/custom-editor.ts.
 */
export class CustomEditor extends Editor {
  private readonly keybindings: KeybindingsManager;
  private workingStatusIndicator: WorkingStatusIndicator | undefined;
  public readonly embedWorkingStatus: boolean;
  public actionHandlers: Map<string, () => void> = new Map();

  public onEscape?: () => void;
  public onCtrlD?: () => void;
  public onPasteImage?: () => void;
  public onExtensionShortcut?: (data: string) => boolean;

  constructor(tui: TUI, theme: EditorTheme, keybindings: KeybindingsManager, options?: CustomEditorOptions) {
    super(tui, theme, options);
    this.keybindings = keybindings;
    this.embedWorkingStatus = options?.embedWorkingStatus ?? false;
  }

  setWorkingStatusIndicator(indicator: WorkingStatusIndicator | undefined): void {
    this.workingStatusIndicator = indicator;
  }

  protected override renderTopBorder(width: number, hiddenLineCount: number): string {
    if (!this.embedWorkingStatus || !this.workingStatusIndicator || width <= 0) {
      return super.renderTopBorder(width, hiddenLineCount);
    }

    let status = this.workingStatusIndicator.renderInBorder?.(Math.max(1, width - 5)) ?? "";
    let statusWidth = visibleWidth(status);
    if (statusWidth === 0) return super.renderTopBorder(width, hiddenLineCount);

    const overflowLabel = hiddenLineCount > 0 ? ` ↑ ${hiddenLineCount} more ` : undefined;
    const overflowLabelWidth = overflowLabel ? visibleWidth(overflowLabel) : 0;
    const overflowStart = Math.floor((width - overflowLabelWidth) / 2);
    const canFitOverflow = () =>
      overflowLabel !== undefined
      && overflowLabelWidth + 2 <= width
      && overflowStart - (3 + statusWidth + 1) >= 1;

    if (overflowLabel && !canFitOverflow()) {
      status = this.workingStatusIndicator.renderSpinnerInBorder?.(width) ?? "";
      statusWidth = visibleWidth(status);
    }

    if (canFitOverflow()) {
      const leftBlockWidth = 3 + statusWidth + 1;
      return (
        this.borderColor("── ")
        + status
        + this.borderColor(
          ` ${"─".repeat(overflowStart - leftBlockWidth)}${overflowLabel}${"─".repeat(width - overflowStart - overflowLabelWidth)}`,
        )
      );
    }

    if (width >= statusWidth + 5) {
      return this.borderColor("── ") + status + this.borderColor(` ${"─".repeat(width - statusWidth - 4)}`);
    }

    status = this.workingStatusIndicator.renderSpinnerInBorder?.(width) ?? "";
    statusWidth = visibleWidth(status);
    const prefixWidth = Math.min(3, Math.max(0, width - statusWidth));
    return (
      this.borderColor("─".repeat(prefixWidth))
      + status
      + this.borderColor("─".repeat(Math.max(0, width - prefixWidth - statusWidth)))
    );
  }

  onAction(action: string, handler: () => void): void {
    this.actionHandlers.set(action, handler);
  }

  override handleInput(data: string): void {
    if (this.onExtensionShortcut?.(data)) {
      return;
    }

    if (
      this.isShowingAutocomplete()
      && (this.keybindings.matches(data, "tui.select.pageUp")
        || this.keybindings.matches(data, "tui.select.pageDown"))
    ) {
      super.handleInput(data);
      return;
    }

    if (this.keybindings.matches(data, "app.clipboard.pasteImage" as Keybinding)) {
      this.onPasteImage?.();
      return;
    }

    if (this.keybindings.matches(data, "app.interrupt" as Keybinding)) {
      if (!this.isShowingAutocomplete()) {
        const handler = this.onEscape ?? this.actionHandlers.get("app.interrupt");
        if (handler) {
          handler();
          return;
        }
      }
      super.handleInput(data);
      return;
    }

    if (this.keybindings.matches(data, "app.exit" as Keybinding)) {
      if (this.getText().length === 0) {
        const handler = this.onCtrlD ?? this.actionHandlers.get("app.exit");
        if (handler) handler();
        return;
      }
    }

    if (
      this.keybindings.matches(data, "tui.editor.historyPrevious")
      || this.keybindings.matches(data, "tui.editor.historyNext")
    ) {
      super.handleInput(data);
      return;
    }

    const followUpHandler = this.actionHandlers.get("app.message.followUp");
    if (followUpHandler && this.keybindings.matches(data, "app.message.followUp" as Keybinding)) {
      const confirm = (this as { confirmAutocomplete?: () => string }).confirmAutocomplete;
      if (typeof confirm === "function" && confirm.call(this) === "applied") {
        return;
      }
      followUpHandler();
      return;
    }

    for (const [action, handler] of this.actionHandlers) {
      if (
        action !== "app.interrupt"
        && action !== "app.exit"
        && action !== "app.message.followUp"
        && this.keybindings.matches(data, action as Keybinding)
      ) {
        handler();
        return;
      }
    }

    super.handleInput(data);
  }
}

/**
 * Compatibility stubs for upstream selector components.
 * In pi-rs, model and settings selectors are rendered natively by Rust Ratatui;
 * exporting inert stubs prevents unguarded prototype patches in third-party
 * extensions from throwing at runtime.
 */
export class ModelSelectorComponent implements Component {
  render(_width: number): string[] {
    return [];
  }
  invalidate(): void {}
}

export class SettingsSelectorComponent implements Component {
  render(_width: number): string[] {
    return [];
  }
  invalidate(): void {}
}
