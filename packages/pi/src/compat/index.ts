import { join } from "node:path";

import { type TUnsafe, Type } from "typebox";

import { PACKAGE_DIR, PACKAGE_VERSION } from "../shared/package-info.js";

/** Runtime exports commonly imported by Pi extensions. Type-only imports are
 * erased by jiti; this shim contains only runtime-neutral helpers. */
export const CONFIG_DIR_NAME = ".pi";
export const VERSION = PACKAGE_VERSION;
export function getPackageDir(): string {
  return PACKAGE_DIR;
}
export function getReadmePath(): string {
  return join(PACKAGE_DIR, "README.md");
}
export function getDocsPath(): string {
  return join(PACKAGE_DIR, "docs");
}
export function getExamplesPath(): string {
  return join(PACKAGE_DIR, "examples");
}
export { getAgentDir } from "../shared/agent-dir.js";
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

export function isPowerShellToolResult(event: { toolName?: string } | null | undefined): boolean {
  return event?.toolName === "powershell";
}

export * from "./truncate.js";
export * from "./diff-and-text.js";
export * from "./messages-and-ai.js";
export * from "./ui-and-system.js";
export * from "./extension-components.js";
export * from "./agent-session.js";
export * from "./tools/index.js";
export * from "../ui/themes.js";

export type { AutocompleteProviderFactory, WorkingIndicatorOptions } from "../protocol/ui-types.js";
export type {
  UiNode,
  UiTone,
  UiInteraction,
  UiComponentEvent,
  UiMultiSelectAction,
  UiMultiSelectOption,
  UiMultiSelectRequest,
  UiMultiSelectResponse,
} from "../protocol/ui-frame.js";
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
} from "../protocol/presentation.js";
export {
  PiTheme as Theme,
  piTheme as theme,
  getEditorTheme,
  getSelectListTheme,
  getSettingsListTheme,
  getMarkdownTheme,
} from "../ui/component-adapter.js";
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
} from "../ui/custom-editor.js";
