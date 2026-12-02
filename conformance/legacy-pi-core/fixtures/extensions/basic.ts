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

export default function basicExtension(pi: any): void {
  pi.registerTool({
    name: "c07_echo_tool",
    label: "C07 Echo Tool",
    description: "Deterministic conformance echo tool.",
    parameters: {
      type: "object",
      properties: {
        message: { type: "string", description: "Message to echo" },
      },
      required: ["message"],
    },
    async execute(_toolCallId: string, params: { message?: string }) {
      const text = `C07_ECHO:${params?.message ?? ""}`;
      await emitControl("c07_echo_tool", "execute", { text });
      return {
        content: [{ type: "text", text }],
        details: { echoed: params?.message ?? "" },
      };
    },
  });

  pi.registerCommand("c07_cmd", {
    description: "Deterministic conformance command.",
    async handler(args: string) {
      await emitControl("c07_cmd", "execute", { args: args ?? "" });
    },
  });

  pi.on("session_start", async () => {
    await emitControl("session_start", "hook", {});
  });

  pi.on("before_agent_start", async (event: any) => {
    await emitControl("before_agent_start", "hook", { prompt: event?.prompt ?? "" });
  });

  pi.on("agent_start", async () => {
    await emitControl("agent_start", "hook", {});
  });

  pi.on("agent_end", async () => {
    await emitControl("agent_end", "hook", {});
  });

  pi.on("session_shutdown", async () => {
    await emitControl("session_shutdown", "hook", {});
  });
}
