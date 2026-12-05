import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { type TUnsafe, Type } from "typebox";

function packageVersion(): string {
  let directory = dirname(fileURLToPath(import.meta.url));
  for (;;) {
    const parent = dirname(directory);
    const manifestPath = join(directory, "package.json");
    try {
      const manifest = JSON.parse(readFileSync(manifestPath, "utf8")) as {
        name?: unknown;
        version?: unknown;
      };
      if (manifest.name === "@pi-rs/cli" && typeof manifest.version === "string") {
        return manifest.version;
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    if (parent === directory) return "0.0.0";
    directory = parent;
  }
}

/** Runtime exports commonly imported by Pi extensions. Type-only imports are
 * erased by jiti; this shim contains only runtime-neutral helpers. */
export const CONFIG_DIR_NAME = ".pi";
export const VERSION = packageVersion();
export { getAgentDir } from "./extension-ui-paths.js";
export { Type };

export function StringEnum<T extends readonly string[]>(
  values: T,
  options?: { description?: string; default?: T[number] },
): TUnsafe<T[number]> {
  return Type.Unsafe<T[number]>({
    type: "string",
    enum: values,
    ...(options?.description ? { description: options.description } : {}),
    ...(options?.default ? { default: options.default } : {}),
  });
}

export function defineTool<T>(tool: T): T {
  return tool;
}

export function isToolCallEventType(
  toolName: string,
  event: { toolName?: string } | null | undefined,
): boolean {
  return event?.toolName === toolName;
}

export function isBashToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "bash";
}

export function isReadToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "read";
}

export function isEditToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "edit";
}

export function isWriteToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "write";
}

export function isGrepToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "grep";
}

export function isFindToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "find";
}

export function isLsToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "ls";
}

export type {
  UiNode, UiTone, UiInteraction, UiComponentEvent, UiMultiSelectAction, UiMultiSelectOption,
  UiMultiSelectRequest, UiMultiSelectResponse,
} from "./extension-ui-frame.js";
export type {
  FrameStyle,
  MessagePresentationContext,
  MessagePresentFn,
  MessagePresenter,
  Presentation,
  PresentationDensity,
  PresentationIconSet,
  PresentationPreferences,
  SemanticColor,
  StatusIcon,
  StyleColor,
  StyleModifiers,
  ToolPresentationContext,
  ToolPresentFn,
  ToolPresenter,
  TreeNode,
  ViewBlock,
  ViewLine,
  ViewSpan,
  ViewStyle,
} from "./presentation.js";
export { PiTheme as Theme, piTheme as theme, getEditorTheme, getSelectListTheme, getSettingsListTheme, getMarkdownTheme } from "./pi-component-adapter.js";
export {
  CustomEditor,
  ModelSelectorComponent,
  SettingsSelectorComponent,
  formatKeyText,
  keyDisplayText,
  keyHint,
  keyText,
  rawKeyHint,
  type CustomEditorOptions,
  type WorkingStatusIndicator,
} from "./custom-editor.js";

const EXTENDED_THINKING_LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;

export function getSupportedThinkingLevels(model?: {
  reasoning?: boolean;
  thinkingLevelMap?: Record<string, string | null | undefined>;
} | null): string[] {
  if (!model?.reasoning) return ["off"];
  return EXTENDED_THINKING_LEVELS.filter(level => {
    const mapped = model.thinkingLevelMap?.[level];
    if (mapped === null) return false;
    if (level === "xhigh" || level === "max") return mapped !== undefined;
    return true;
  });
}

export function clampThinkingLevel(
  model: {
    reasoning?: boolean;
    thinkingLevelMap?: Record<string, string | null | undefined>;
  } | null | undefined,
  level: string,
): string {
  const availableLevels = getSupportedThinkingLevels(model);
  if (availableLevels.includes(level)) return level;
  const requestedIndex = EXTENDED_THINKING_LEVELS.indexOf(level as (typeof EXTENDED_THINKING_LEVELS)[number]);
  if (requestedIndex === -1) return availableLevels[0] ?? "off";
  for (let index = requestedIndex; index < EXTENDED_THINKING_LEVELS.length; index += 1) {
    const candidate = EXTENDED_THINKING_LEVELS[index];
    if (candidate !== undefined && availableLevels.includes(candidate)) return candidate;
  }
  for (let index = requestedIndex - 1; index >= 0; index -= 1) {
    const candidate = EXTENDED_THINKING_LEVELS[index];
    if (candidate !== undefined && availableLevels.includes(candidate)) return candidate;
  }
  return availableLevels[0] ?? "off";
}

export interface AgentSessionBridge {
  getContextUsage(): { tokens: number | null; contextWindow: number; percent: number | null } | undefined;
  getAvailableThinkingLevels(): string[];
  getThinkingLevel(): string | undefined;
  setThinkingLevel(level: string): void;
  getPendingMessages(): { steering: string[]; followUp: string[] };
  prompt?(text: string): Promise<void>;
}

/**
 * Compatibility session facade for Pi extensions that inspect or prototype-wrap
 * `AgentSession` methods (such as `getContextUsage`, thinking levels, or message queues).
 */
export class AgentSession {
  readonly #bridge: AgentSessionBridge;

  constructor(bridge: AgentSessionBridge) {
    this.#bridge = bridge;
  }

  get thinkingLevel(): string {
    return this.#bridge.getThinkingLevel() ?? "off";
  }

  get pendingMessageCount(): number {
    const pending = this.#bridge.getPendingMessages();
    return pending.steering.length + pending.followUp.length;
  }

  getContextUsage(): { tokens: number | null; contextWindow: number; percent: number | null } | undefined {
    return this.#bridge.getContextUsage();
  }

  getAvailableThinkingLevels(): string[] {
    return this.#bridge.getAvailableThinkingLevels();
  }

  setThinkingLevel(level: string): void {
    this.#bridge.setThinkingLevel(level);
  }

  getSteeringMessages(): readonly string[] {
    return this.#bridge.getPendingMessages().steering;
  }

  getFollowUpMessages(): readonly string[] {
    return this.#bridge.getPendingMessages().followUp;
  }

  async prompt(text: string): Promise<void> {
    await this.#bridge.prompt?.(text);
  }
}
