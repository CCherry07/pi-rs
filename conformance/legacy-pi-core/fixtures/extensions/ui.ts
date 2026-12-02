import { createHash } from "node:crypto";

function hashValue(value: unknown): string {
  return createHash("sha256")
    .update(JSON.stringify(value ?? null))
    .digest("hex")
    .slice(0, 16);
}

async function emitControl(callback: string, phase: string, payload?: unknown): Promise<void> {
  const url = process.env.PI_CONFORMANCE_CONTROL_URL;
  if (!url) return;
  try {
    await fetch(`${url}/event`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        generation: process.env.PI_C07_GEN_TAG ?? "gen-default",
        callback,
        phase,
        payloadHash: hashValue(payload),
        payload: payload ?? null,
      }),
    });
  } catch {
    // Control channel closed during teardown.
  }
}

export default function uiExtension(pi: any): void {
  pi.registerCommand("c07_dialog", {
    description: "Request confirm, select, and input dialogs.",
    async handler(_args: string, ctx: any) {
      const confirmed = await ctx.ui.confirm("C07 Confirm", "Proceed with conformance dialog?");
      const selected = await ctx.ui.select("C07 Select", ["alpha", "beta"]);
      const entered = await ctx.ui.input("C07 Input", "placeholder");
      await emitControl("c07_dialog", "completed", { confirmed, selected, entered });
    },
  });

  pi.registerCommand("c07_widget", {
    description: "Set a status widget and emit a notification.",
    async handler(_args: string, ctx: any) {
      ctx.ui.setWidget("c07-widget", ["C07_WIDGET_LINE_1", "C07_WIDGET_LINE_2"]);
      ctx.ui.notify("C07_WIDGET_READY", "info");
      await emitControl("c07_widget", "completed", { widgetKey: "c07-widget" });
    },
  });
}
