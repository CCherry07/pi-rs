import type { PiExtensionUI } from "../protocol/api.js";
import { piTheme } from "./component-adapter.js";

/**
 * Fallback UI facade returned when `ctx.hasUI` is false (print / JSON / inactive contexts).
 * Typed explicitly against `PiExtensionUI` so new UI methods cannot be silently omitted.
 */
export function createInactiveExtensionUI(
  publishNotice: (message: string, level: "info" | "warning" | "error") => void,
): PiExtensionUI {
  const noOp = (): void => {};
  const inactive: PiExtensionUI = {
    select: async () => undefined,
    confirm: async () => false,
    input: async () => undefined,
    editor: async () => undefined,
    multiSelect: async () => undefined,
    custom: (async () => undefined) as PiExtensionUI["custom"],
    hostOperation: async () => {
      throw new Error("Extension UI is unavailable");
    },
    mount: () => Object.freeze({ id: "", update: noOp, focus: noOp, unmount: noOp }),
    notify: (message: unknown, level?: unknown) =>
      publishNotice(
        typeof message === "string" ? message : String(message),
        level === "warning" || level === "error" ? level : "info",
      ),
    setStatus: noOp,
    setWorkingMessage: noOp,
    setWorkingVisible: noOp,
    setWorkingIndicator: noOp,
    setHiddenThinkingLabel: noOp,
    setWidget: noOp,
    setFooter: noOp,
    setHeader: noOp,
    setEditorComponent: noOp,
    getEditorComponent: () => undefined,
    addAutocompleteProvider: noOp,
    setTitle: noOp,
    theme: piTheme,
    getAllThemes: () => [],
    getTheme: () => undefined,
    setTheme: () => ({ success: false, error: "Theme switching is unavailable without UI" }),
    setProgress: noOp,
    setProgramStatus: noOp,
    pasteToEditor: noOp,
    setEditorText: noOp,
    getEditorText: () => "",
    getToolsExpanded: () => false,
    setToolsExpanded: noOp,
  };
  return Object.freeze(inactive);
}
