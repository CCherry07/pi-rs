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

async function waitGate(name: string, signal?: AbortSignal): Promise<unknown> {
  const url = process.env.PI_CONFORMANCE_CONTROL_URL;
  if (!url) return { released: true };
  const res = await fetch(`${url}/gate/${encodeURIComponent(name)}`, { signal });
  return res.json();
}

export default function lifecycleExtension(pi: any): void {
  const generationTag = process.env.PI_C07_GEN_TAG ?? "gen-v1";

  pi.registerTool({
    name: "c07_lifecycle_tool",
    label: "C07 Lifecycle Tool",
    description: `Lifecycle tool (${generationTag}).`,
    parameters: {
      type: "object",
      properties: {
        gate: { type: "string", description: "Optional barrier gate name" },
      },
    },
    async execute(_toolCallId: string, params: { gate?: string }, signal?: AbortSignal) {
      await emitControl("c07_lifecycle_tool", "enter", { generationTag, gate: params?.gate ?? null });
      if (params?.gate) {
        try {
          await waitGate(params.gate, signal);
        } catch (error) {
          await emitControl("c07_lifecycle_tool", "aborted", {
            generationTag,
            aborted: Boolean(signal?.aborted),
          });
          throw error;
        }
      }
      await emitControl("c07_lifecycle_tool", "exit", { generationTag });
      return {
        content: [{ type: "text", text: `C07_LIFECYCLE:${generationTag}` }],
        details: { generationTag },
      };
    },
  });

  pi.registerCommand("c07_lifecycle_cmd", {
    description: `Lifecycle command (${generationTag}).`,
    async handler() {
      await emitControl("c07_lifecycle_cmd", "execute", { generationTag });
    },
  });

  pi.on("session_start", async () => {
    await emitControl("session_start", "hook", { generationTag });
  });

  pi.on("session_shutdown", async () => {
    await emitControl("session_shutdown", "hook", { generationTag });
  });
}
