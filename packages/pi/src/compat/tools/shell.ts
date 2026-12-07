import { spawn } from "node:child_process";

import { Type, type Static } from "typebox";

import {
  DEFAULT_MAX_BYTES,
  DEFAULT_MAX_LINES,
  formatSize,
  truncateTail,
  type TruncationResult,
} from "../truncate.js";
import { getPowerShellConfig, getShellConfig, type ShellConfig } from "../ui-and-system.js";
import {
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const bashSchema = Type.Object({
  command: Type.String({ description: "Shell command to execute" }),
  timeout: Type.Optional(Type.Number({ description: "Timeout in seconds (optional, no default timeout)" })),
});

export type BashToolInput = Static<typeof bashSchema>;
export type PowerShellToolInput = BashToolInput;

export interface BashToolDetails {
  truncation?: TruncationResult;
  fullOutputPath?: string;
  fullOutputError?: string;
}

export type PowerShellToolDetails = BashToolDetails;

export interface BashOperations {
  exec: (
    command: string,
    cwd: string,
    options: {
      onData: (data: Buffer) => void;
      signal?: AbortSignal;
      timeout?: number;
      env?: NodeJS.ProcessEnv;
    },
  ) => Promise<{ exitCode: number | null }>;
}

export type PowerShellOperations = BashOperations;

export interface BashSpawnContext {
  command: string;
  cwd: string;
  env: NodeJS.ProcessEnv;
}

export type BashSpawnHook = (context: BashSpawnContext) => BashSpawnContext;
export type PowerShellSpawnContext = BashSpawnContext;
export type PowerShellSpawnHook = BashSpawnHook;

export interface BashToolOptions {
  operations?: BashOperations;
  commandPrefix?: string;
  spawnHook?: BashSpawnHook;
  shellPath?: string;
}

export type PowerShellToolOptions = BashToolOptions;

function createLocalShellOperations(resolveShell: () => ShellConfig): BashOperations {
  return {
    exec: (command, cwd, { onData, signal, timeout, env }) =>
      new Promise((resolvePromise, rejectPromise) => {
        if (signal?.aborted) {
          rejectPromise(new Error("aborted"));
          return;
        }
        const { shell, args } = resolveShell();
        const child = spawn(shell, [...args, command], {
          cwd,
          env: env ?? process.env,
          stdio: ["ignore", "pipe", "pipe"],
          windowsHide: true,
        });

        let settled = false;
        let timedOut = false;
        let timer: ReturnType<typeof setTimeout> | undefined;

        const cleanup = () => {
          if (timer) clearTimeout(timer);
          signal?.removeEventListener("abort", onAbort);
        };
        const onAbort = () => {
          child.kill("SIGTERM");
          if (!settled) {
            settled = true;
            cleanup();
            rejectPromise(new Error("aborted"));
          }
        };
        signal?.addEventListener("abort", onAbort, { once: true });

        if (timeout !== undefined && Number.isFinite(timeout) && timeout > 0) {
          timer = setTimeout(() => {
            timedOut = true;
            child.kill("SIGKILL");
          }, Math.min(timeout * 1000, 2_147_483_647));
        }

        child.stdout?.on("data", (chunk: Buffer) => onData(chunk));
        child.stderr?.on("data", (chunk: Buffer) => onData(chunk));

        child.on("error", (err) => {
          if (settled) return;
          settled = true;
          cleanup();
          rejectPromise(err);
        });

        child.on("close", (code, sig) => {
          if (settled) return;
          settled = true;
          cleanup();
          if (timedOut) {
            rejectPromise(new Error(`timeout:${timeout}`));
            return;
          }
          const exitCode = code !== null ? code : sig ? 128 : null;
          resolvePromise({ exitCode });
        });
      }),
  };
}

export function createLocalBashOperations(shellPath?: string): BashOperations {
  return createLocalShellOperations(() => getShellConfig(shellPath));
}

export function createLocalPowerShellOperations(shellPath?: string): PowerShellOperations {
  return createLocalShellOperations(() => getPowerShellConfig(shellPath));
}

function createShellToolDefinition(
  toolName: "bash" | "powershell",
  cwd: string,
  options: BashToolOptions | undefined,
  defaultOps: () => BashOperations,
): CompatToolDefinition<typeof bashSchema, BashToolDetails | undefined> {
  const ops = options?.operations ?? defaultOps();
  return {
    name: toolName,
    label: toolName,
    description: `Execute a ${toolName} command in the current working directory. Output is truncated to the last ${DEFAULT_MAX_LINES} lines or ${DEFAULT_MAX_BYTES / 1024}KB.`,
    promptSnippet: `Execute ${toolName} commands`,
    promptGuidelines: [],
    parameters: bashSchema,
    async execute(_toolCallId, { command, timeout }, signal, onUpdate, ctx) {
      let effectiveCommand = options?.commandPrefix ? `${options.commandPrefix}\n${command}` : command;
      let effectiveCwd = ctx?.cwd || cwd;
      let effectiveEnv: NodeJS.ProcessEnv = { ...process.env };
      if (options?.spawnHook) {
        const hooked = options.spawnHook({ command: effectiveCommand, cwd: effectiveCwd, env: effectiveEnv });
        effectiveCommand = hooked.command;
        effectiveCwd = hooked.cwd;
        effectiveEnv = hooked.env;
      }

      const chunks: Buffer[] = [];
      let totalBytes = 0;

      const onData = (chunk: Buffer) => {
        chunks.push(chunk);
        totalBytes += chunk.length;
        if (onUpdate) {
          const currentText = Buffer.concat(chunks, totalBytes).toString("utf-8");
          const preview = truncateTail(currentText);
          onUpdate({
            content: [{ type: "text", text: preview.content }],
            details: preview.truncated ? { truncation: preview } : undefined,
          });
        }
      };

      try {
        const { exitCode } = await ops.exec(effectiveCommand, effectiveCwd, {
          onData,
          signal,
          timeout,
          env: effectiveEnv,
        });
        const fullOutput = Buffer.concat(chunks, totalBytes).toString("utf-8");
        const truncation = truncateTail(fullOutput);
        let outputText = truncation.content || "(no output)";
        const details: BashToolDetails | undefined = truncation.truncated ? { truncation } : undefined;

        if (truncation.truncated) {
          outputText += `\n\n[Showing last ${truncation.outputLines} of ${truncation.totalLines} lines (${formatSize(truncation.outputBytes)} of ${formatSize(truncation.totalBytes)})]`;
        }
        if (exitCode !== 0 && exitCode !== null) {
          outputText += `\n\nCommand exited with code ${exitCode}`;
          throw new Error(outputText);
        }
        return {
          content: [{ type: "text", text: outputText }],
          details,
        };
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        if (message === "aborted") {
          const partial = Buffer.concat(chunks, totalBytes).toString("utf-8");
          throw new Error(partial ? `${partial}\n\nCommand aborted` : "Command aborted");
        }
        if (message.startsWith("timeout:")) {
          const partial = Buffer.concat(chunks, totalBytes).toString("utf-8");
          const secs = message.slice("timeout:".length);
          throw new Error(
            partial
              ? `${partial}\n\nCommand timed out after ${secs} seconds`
              : `Command timed out after ${secs} seconds`,
          );
        }
        throw err;
      }
    },
  };
}

export function createBashToolDefinition(
  cwd: string,
  options?: BashToolOptions,
): CompatToolDefinition<typeof bashSchema, BashToolDetails | undefined> {
  return createShellToolDefinition("bash", cwd, options, () => createLocalBashOperations(options?.shellPath));
}

export function createBashTool(
  cwd: string,
  options?: BashToolOptions,
): CompatAgentTool<typeof bashSchema, BashToolDetails | undefined> {
  return wrapToolDefinition(createBashToolDefinition(cwd, options));
}

export function createPowerShellToolDefinition(
  cwd: string,
  options?: PowerShellToolOptions,
): CompatToolDefinition<typeof bashSchema, PowerShellToolDetails | undefined> {
  return createShellToolDefinition("powershell", cwd, options, () =>
    createLocalPowerShellOperations(options?.shellPath),
  );
}

export function createPowerShellTool(
  cwd: string,
  options?: PowerShellToolOptions,
): CompatAgentTool<typeof bashSchema, PowerShellToolDetails | undefined> {
  return wrapToolDefinition(createPowerShellToolDefinition(cwd, options));
}
