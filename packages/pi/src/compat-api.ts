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
