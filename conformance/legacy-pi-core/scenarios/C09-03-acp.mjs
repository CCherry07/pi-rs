import { spawn } from "node:child_process";
import { access, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";

import { writeModelsCatalog, writePrioritySettings } from "../fixtures/model-catalog.mjs";
import { McpHttpServer } from "../fixtures/mcp-servers.mjs";
import {
  ScriptedTurnServer,
  completionFrames,
  toolCallFrames,
} from "../fixtures/provider-script.mjs";

export const ACP_VARIANTS = Object.freeze([
  "acp-stable-v1-setup",
  "acp-transient-mcp",
  "acp-permission-prompt",
  "acp-cancellation",
  "acp-cleanup",
]);

export function assertAcpEvidenceKind({ endpoint, variantId, evidenceState }) {
  if (endpoint !== "rust-acp") {
    throw new Error(`ACP variant ${variantId} only supports rust-acp endpoint`);
  }
  if (!ACP_VARIANTS.includes(variantId)) {
    throw new Error(`Unknown ACP variant ${variantId}`);
  }
  if (evidenceState !== "P") {
    throw new Error(`ACP cell ${variantId} must record Rust-only P evidence, not ${evidenceState}`);
  }
}

export async function runAcpScenarioVariant({ cliPath, sandbox, variantId }) {
  assertAcpEvidenceKind({ endpoint: "rust-acp", variantId, evidenceState: "P" });

  const provider = await ScriptedTurnServer.start();
  let mcpServer = null;
  let child = null;

  try {
    await writeModelsCatalog(sandbox.agentDir, {
      fixture: {
        baseUrl: provider.baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [
          {
            id: "fixture-model",
            name: "Fixture Model",
            reasoning: false,
            contextWindow: 32_000,
            maxTokens: 1_024,
          },
        ],
      },
    });
    await writePrioritySettings(sandbox.agentDir, {
      defaultProvider: "fixture",
      defaultModel: "fixture-model",
    });

    if (variantId === "acp-permission-prompt") {
      await writeFile(join(sandbox.cwd, "sample.txt"), "ACP_PERMISSION_FILE_CONTENT\n", "utf8");
    }

    if (variantId === "acp-transient-mcp" || variantId === "acp-cleanup") {
      mcpServer = await McpHttpServer.start({ responseMode: "json", serverName: "acp-transient" });
    }

    const args = ["--acp", "--no-extensions", "--no-approve"];
    if (variantId === "acp-permission-prompt") {
      args.push("--acp-permissions");
    }

    child = spawn(cliPath, args, {
      cwd: sandbox.cwd,
      env: sandbox.env,
      stdio: ["pipe", "pipe", "pipe"],
    });

    let stderr = "";
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });

    const rl = createInterface({ input: child.stdout });
    const pending = new Map();
    let permissionRequested = false;

    const sendRaw = (obj) => {
      if (child.stdin && !child.stdin.destroyed) {
        child.stdin.write(`${JSON.stringify(obj)}\n`);
      }
    };

    const request = (id, method, params) =>
      new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`ACP request ${method} (${id}) timed out. stderr=${stderr}`));
        }, 15_000);
        timer.unref?.();
        pending.set(id, {
          resolve: (value) => {
            clearTimeout(timer);
            resolve(value);
          },
          reject: (error) => {
            clearTimeout(timer);
            reject(error);
          },
        });
        sendRaw({ jsonrpc: "2.0", id, method, params });
      });

    rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg;
      try {
        msg = JSON.parse(trimmed);
      } catch {
        return;
      }
      if (msg.method === "session/request_permission" && msg.id !== undefined) {
        permissionRequested = true;
        const options = Array.isArray(msg.params?.options) ? msg.params.options : [];
        const allow =
          options.find((opt) => opt.kind === "allow_once" || opt.kind === "allow_always") ??
          options[0];
        sendRaw({
          jsonrpc: "2.0",
          id: msg.id,
          result: {
            outcome: allow
              ? { outcome: "selected", optionId: allow.optionId }
              : { outcome: "cancelled" },
          },
        });
        return;
      }
      if (msg.id !== undefined && pending.has(msg.id)) {
        const entry = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) {
          entry.reject(new Error(`ACP error ${JSON.stringify(msg.error)}`));
        } else {
          entry.resolve(msg.result);
        }
      }
    });

    const initResult = await request("init", "initialize", {
      protocolVersion: 1,
      clientCapabilities: {},
    });
    const initialized = initResult?.protocolVersion === 1;

    const mcpServers = mcpServer
      ? [
          {
            type: "http",
            name: "acp-mcp",
            url: mcpServer.url,
            headers: [],
          },
        ]
      : [];

    const newResult = await request("new", "session/new", {
      cwd: sandbox.cwd,
      mcpServers,
    });
    const sessionId = newResult?.sessionId ?? null;

    let promptCompleted = false;
    let cancelledStopReason = false;

    if (variantId === "acp-stable-v1-setup" || variantId === "acp-cleanup") {
      provider.awaitRequest(0).then(
        () => provider.release(0, { frames: completionFrames(["acp-turn-ok"]) }),
        () => {},
      );
      const promptRes = await request("prompt-1", "session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: `Run ${variantId}.` }],
      });
      promptCompleted = promptRes?.stopReason === "end_turn";
    } else if (variantId === "acp-transient-mcp") {
      provider.awaitRequest(0).then(
        () => provider.release(0, { frames: completionFrames(["acp-mcp-ok"]) }),
        () => {},
      );
      const promptRes = await request("prompt-1", "session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "Check transient MCP." }],
      });
      promptCompleted = promptRes?.stopReason === "end_turn";
    } else if (variantId === "acp-permission-prompt") {
      provider.awaitRequest(0).then(
        () =>
          provider.release(0, {
            frames: toolCallFrames([
              { id: "acp-read-1", name: "read", arguments: { path: "sample.txt" } },
            ]),
          }),
        () => {},
      );
      provider.awaitRequest(1).then(
        () => provider.release(1, { frames: completionFrames(["acp-read-done"]) }),
        () => {},
      );
      const promptRes = await request("prompt-1", "session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "Read sample.txt." }],
      });
      promptCompleted = promptRes?.stopReason === "end_turn";
    } else if (variantId === "acp-cancellation") {
      const promptPromise = request("prompt-cancel", "session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "Hold for ACP cancellation." }],
      });
      await provider.awaitRequest(0);
      sendRaw({
        jsonrpc: "2.0",
        method: "session/cancel",
        params: { sessionId },
      });
      const promptRes = await promptPromise;
      cancelledStopReason = promptRes?.stopReason === "cancelled";
    }

    child.stdin.end();
    rl.close();
    const exitCode = await new Promise((resolve) => {
      const timer = setTimeout(() => {
        child.kill("SIGKILL");
        resolve(-1);
      }, 10_000);
      timer.unref?.();
      child.once("close", (code) => {
        clearTimeout(timer);
        resolve(code ?? -1);
      });
    });

    let diskMcpJsonCreated = false;
    try {
      await access(join(sandbox.agentDir, "mcp.json"));
      diskMcpJsonCreated = true;
    } catch {
      diskMcpJsonCreated = false;
    }

    return {
      evidenceState: "P",
      exitCode,
      stderr,
      initialized,
      sessionId,
      promptCompleted,
      permissionRequested,
      cancelledStopReason,
      transientMcpConnected: mcpServer ? mcpServer.requests().length > 0 : false,
      diskMcpJsonCreated,
      openStreamsAtExit: mcpServer ? mcpServer.openStreams() : 0,
    };
  } finally {
    if (child && child.exitCode === null) {
      child.kill("SIGKILL");
    }
    if (mcpServer) await mcpServer.close().catch(() => {});
    await provider.close().catch(() => {});
  }
}
