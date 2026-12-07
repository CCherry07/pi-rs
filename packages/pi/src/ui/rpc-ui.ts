import type { NativeExtensionContext } from "../protocol/native-types.js";
import type { DialogOptions } from "../protocol/ui-types.js";

// These are RPC facade defaults, not terminal capabilities. In particular, an
// arbitrary theme name/object must return Pi's failure result before TUI validation.
export const rpcInactiveUI = {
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

export type RpcDialogRequest =
  | { method: "confirm"; title: string; message: string }
  | { method: "select"; title: string; options: string[] }
  | { method: "input"; title: string; placeholder?: string }
  | { method: "editor"; title: string; prefill?: string };

export type RpcDialogResponse =
  | { type: "confirmed"; value: boolean }
  | { type: "value"; value: string }
  | { type: "cancelled" };

export type RpcUiNotification =
  | { type: "notify"; message: string; level?: "info" | "warning" | "error" }
  | { type: "status"; key: string; text?: string }
  | { type: "widget"; key: string; lines?: string[]; placement?: "aboveEditor" | "belowEditor" }
  | { type: "title"; title: string }
  | { type: "editorText"; text: string };

export function rpcDialogResponse(value: unknown): RpcDialogResponse | undefined {
  if (typeof value !== "object" || value === null || !("type" in value)) return;
  if (value.type === "cancelled") return { type: "cancelled" };
  if (!("value" in value)) return;
  if (value.type === "confirmed" && typeof value.value === "boolean") {
    return { type: "confirmed", value: value.value };
  }
  if (value.type === "value" && typeof value.value === "string") {
    return { type: "value", value: value.value };
  }
}

export function rpcDialogTimeout(timeout: number): number {
  // Match Node timers before crossing the integer native boundary, including fractional/overflow inputs.
  return timeout >= 1 && timeout <= 2_147_483_647 ? Math.trunc(timeout) : 1;
}

export function sendRpcNotification(
  native: NativeExtensionContext | undefined,
  notification: RpcUiNotification,
): void {
  native?.notify(JSON.stringify({ type: "uiNotification", notification }));
}

export function requestRpcDialog(
  native: NativeExtensionContext | undefined,
  pending: Set<() => void>,
  request: RpcDialogRequest,
  opts?: DialogOptions,
): Promise<RpcDialogResponse | undefined> {
  if (!native?.prepareRequest || !native.cancelRequest || opts?.signal?.aborted) {
    return Promise.resolve(undefined);
  }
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
      pending.delete(cancel);
      try {
        native.cancelRequest!(id);
      } catch (cleanupError) {
        error ??= cleanupError;
      }
      if (error) reject(error);
      else resolve(answer);
    };
    const cancel = () => finish();
    pending.add(cancel);
    opts?.signal?.addEventListener("abort", cancel, { once: true });
    if (timeoutMs !== undefined) timer = setTimeout(cancel, timeoutMs);
    if (opts?.signal?.aborted) {
      cancel();
      return;
    }
    try {
      native
        .request(
          JSON.stringify({ type: "uiDialog", request, ...(request.method !== "editor" ? { timeoutMs } : {}) }),
          id,
        )
        .then(
          (raw) => {
            try {
              finish(rpcDialogResponse(JSON.parse(raw)));
            } catch (error) {
              finish(undefined, error);
            }
          },
          (error) => finish(undefined, error),
        );
    } catch (error) {
      finish(undefined, error);
    }
  });
}
