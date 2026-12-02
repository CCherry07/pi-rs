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

export default function patchesExtension(pi: any): void {
  pi.on("input", async (event: any) => {
    const text = typeof event?.text === "string" ? event.text : "";
    if (text.includes("PATCH_ME")) {
      const patched = text.replaceAll("PATCH_ME", "PATCHED_INPUT_MARKER");
      await emitControl("input", "transform", { patched });
      return { action: "transform", text: patched };
    }
    return { action: "continue" };
  });

  pi.on("tool_result", async (event: any) => {
    if (event?.toolName === "c07_echo_tool") {
      const existing = Array.isArray(event?.content) ? event.content : [];
      await emitControl("tool_result", "patch", { toolName: event.toolName });
      return {
        content: [
          ...existing,
          { type: "text", text: "PATCHED_TOOL_RESULT_MARKER" },
        ],
      };
    }
    return undefined;
  });

  pi.on("before_provider_request", async (event: any) => {
    await emitControl("before_provider_request", "observe", {
      hasPayload: event?.payload !== undefined,
    });
    return undefined;
  });

  pi.registerCommand("c07_record_custom", {
    description: "Append custom entry and send custom message.",
    async handler(args: string) {
      const mode = (args ?? "").trim();
      if (mode === "entry" || mode === "both" || mode === "") {
        pi.appendEntry("c07-custom-entry", { marker: "C07_CUSTOM_ENTRY_VALUE" });
        await emitControl("c07_record_custom", "entry", { ok: true });
      }
      if (mode === "message" || mode === "both") {
        pi.sendMessage(
          {
            customType: "c07-custom-msg",
            content: "C07_CUSTOM_MESSAGE_CONTENT",
            display: true,
          },
          { deliverAs: "nextTurn" },
        );
        await emitControl("c07_record_custom", "message", { ok: true });
      }
    },
  });
}
