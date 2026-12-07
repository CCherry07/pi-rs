import { spawn } from "node:child_process";

import type { z } from "zod";

import { NativeBridgeClient, type NativeOperation } from "../protocol/native-client.js";
import type { NativeExtensionContext } from "../protocol/native-types.js";

export interface ExecOptions {
  signal?: AbortSignal;
  timeout?: number;
  cwd?: string;
}

export interface ExecResult {
  stdout: string;
  stderr: string;
  code: number;
  killed: boolean;
}

/**
 * Generation-local adapter for Pi facilities owned by the Rust session.
 * The native handle is rebound on every callback so retained extension API
 * closures follow session replacement while still expiring with generation.
 */
export class ExtensionRuntime {
  readonly #cwd: string;
  readonly #assertActive: () => void;
  readonly #client: NativeBridgeClient;

  constructor(cwd: string, assertActive: () => void) {
    this.#cwd = cwd;
    this.#assertActive = assertActive;
    this.#client = new NativeBridgeClient(undefined, {
      label: "native extension runtime",
      missingNativeMessage: (operationType) => `${operationType} requires an active native Pi session`,
      assertActive,
    });
  }

  bind(nativeContext: NativeExtensionContext | undefined): void {
    this.#client.bind(nativeContext);
  }

  retire(): void {
    this.#client.clear();
  }

  query<T>(operation: NativeOperation, schema: z.ZodType<T>, fallback: () => T): T {
    return this.#client.query(operation, schema, fallback);
  }

  notify(operation: NativeOperation): void {
    this.#client.notify(operation, { requireNative: true });
  }

  request<T>(operation: NativeOperation, schema: z.ZodType<T>): Promise<T> {
    return this.#client.request(operation, schema);
  }

  exec(command: string, args: string[], options?: ExecOptions): Promise<ExecResult> {
    this.#assertActive();
    return execCommand(command, args, options?.cwd ?? this.#cwd, options);
  }
}

export function execCommand(
  command: string,
  args: string[],
  cwd: string,
  options?: ExecOptions,
): Promise<ExecResult> {
  return new Promise((resolve) => {
    const child = spawn(command, args, {
      cwd,
      shell: false,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    let killed = false;
    let settled = false;
    let timeout: NodeJS.Timeout | undefined;
    let forceKill: NodeJS.Timeout | undefined;

    const finish = (code: number): void => {
      if (settled) return;
      settled = true;
      if (timeout) clearTimeout(timeout);
      if (forceKill) clearTimeout(forceKill);
      options?.signal?.removeEventListener("abort", kill);
      resolve({ stdout, stderr, code, killed });
    };
    const kill = (): void => {
      if (killed || settled) return;
      killed = true;
      child.kill("SIGTERM");
      forceKill = setTimeout(() => child.kill("SIGKILL"), 5_000);
      forceKill.unref();
    };

    child.stdout?.on("data", (chunk) => { stdout += String(chunk); });
    child.stderr?.on("data", (chunk) => { stderr += String(chunk); });
    child.once("close", (code) => finish(code ?? 0));
    child.once("error", (error) => {
      if (!stderr) stderr = error.message;
      finish(1);
    });

    if (options?.signal?.aborted) kill();
    else options?.signal?.addEventListener("abort", kill, { once: true });
    if (options?.timeout !== undefined && options.timeout > 0) {
      timeout = setTimeout(kill, options.timeout);
      timeout.unref();
    }
  });
}
