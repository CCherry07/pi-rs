import { spawnSync } from "node:child_process";
import { accessSync, constants, statSync } from "node:fs";
import { join } from "node:path";

import type { NativeBinding } from "../protocol/native-types.js";
import { ExtensionHost } from "../runtime/extension-host.js";
import { WORKSPACE_DIR } from "../shared/package-info.js";
import { loadNativeBinding } from "./native-binding.js";

export interface PiNodeHostOptions {
  arguments?: string[];
  extensionHost?: ExtensionHost;
  nativeBinding?: NativeBinding;
}

type NativeDaemonSubcommand = "daemon" | "attach" | "approve" | "reject";

const NATIVE_DAEMON_SUBCOMMANDS: ReadonlySet<string> = new Set<NativeDaemonSubcommand>([
  "daemon",
  "attach",
  "approve",
  "reject",
]);

const TOP_LEVEL_LONG_VALUE_OPTIONS: ReadonlySet<string> = new Set([
  "mode",
  "acp-permission-timeout",
  "cwd",
  "workspace",
  "add-dir",
  "session",
  "session-dir",
  "session-id",
  "name",
  "model",
  "thinking",
  "base-url",
  "api-key",
  "provider",
  "agent-dir",
  "plugin",
  "extension",
  "tools",
  "skill",
  "prompt-template",
]);

const TOP_LEVEL_SHORT_VALUE_OPTIONS: ReadonlySet<string> = new Set([
  "-n",
  "-e",
  "-t",
]);

export function detectNativeDaemonSubcommand(
  arguments_: readonly string[],
): NativeDaemonSubcommand | undefined {
  let consumesNext = false;
  for (let i = 0; i < arguments_.length; i += 1) {
    const arg = arguments_[i]!;
    if (consumesNext) {
      consumesNext = false;
      continue;
    }
    if (arg === "--" || arg === "-p" || arg === "--print" || arg === "--json" || arg === "--acp") {
      return undefined;
    }
    if (arg.startsWith("--")) {
      const eqIdx = arg.indexOf("=");
      const flagName = eqIdx === -1 ? arg.slice(2) : arg.slice(2, eqIdx);
      if (eqIdx === -1 && TOP_LEVEL_LONG_VALUE_OPTIONS.has(flagName)) {
        consumesNext = true;
      }
      continue;
    }
    if (TOP_LEVEL_SHORT_VALUE_OPTIONS.has(arg)) {
      consumesNext = true;
      continue;
    }
    if (arg.startsWith("-")) {
      continue;
    }
    if (!NATIVE_DAEMON_SUBCOMMANDS.has(arg)) return undefined;
    if (arg === "attach" && arguments_.slice(i + 1).includes("--takeover")) {
      return undefined;
    }
    return arg as NativeDaemonSubcommand;
  }
  return undefined;
}

function isExecutableFile(candidate: string): boolean {
  try {
    if (!statSync(candidate).isFile()) return false;
    if (process.platform !== "win32") {
      accessSync(candidate, constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

function resolveNativePiBinary(hasExplicitBinding: boolean): string | undefined {
  const envOverride = process.env.PI_RS_NATIVE_BIN;
  if (envOverride !== undefined) {
    const trimmed = envOverride.trim();
    if (trimmed.length === 0) return undefined;
    if (!isExecutableFile(trimmed)) {
      throw new Error(`PI_RS_NATIVE_BIN does not exist or is not executable: ${trimmed}`);
    }
    return trimmed;
  }

  if (hasExplicitBinding) {
    return undefined;
  }

  const binaryName = process.platform === "win32" ? "pi.exe" : "pi";
  const candidates = [
    join(WORKSPACE_DIR, "target", "release", binaryName),
    join(WORKSPACE_DIR, "target", "debug", binaryName),
  ];
  for (const candidate of candidates) {
    if (isExecutableFile(candidate)) return candidate;
  }
  return undefined;
}

let activeNodeHostRuns = 0;
let offlineNodeHostRunActive = false;

function offlineMode(arguments_: string[]): boolean {
  return arguments_.includes("--offline") || /^(1|true|yes)$/i.test(process.env.PI_OFFLINE ?? "");
}

function beginNodeHostRun(offline: boolean): () => void {
  if ((offline && activeNodeHostRuns > 0) || (!offline && offlineNodeHostRunActive)) {
    throw new Error(
      "PiNodeHost cannot overlap offline and other runs because PI_OFFLINE and " +
        "PI_SKIP_VERSION_CHECK are process-wide",
    );
  }
  activeNodeHostRuns += 1;
  if (offline) offlineNodeHostRunActive = true;

  let active = true;
  return () => {
    if (!active) return;
    active = false;
    activeNodeHostRuns -= 1;
    if (offline) offlineNodeHostRunActive = false;
  };
}

async function withNodeHostEnvironment<T>(
  arguments_: string[],
  run: () => Promise<T>,
): Promise<T> {
  const offline = offlineMode(arguments_);
  const finish = beginNodeHostRun(offline);
  const previousOffline = process.env.PI_OFFLINE;
  const previousSkipVersionCheck = process.env.PI_SKIP_VERSION_CHECK;
  try {
    if (offline) {
      process.env.PI_OFFLINE = "1";
      process.env.PI_SKIP_VERSION_CHECK = "1";
    }
    return await run();
  } finally {
    if (offline) {
      if (previousOffline === undefined) delete process.env.PI_OFFLINE;
      else process.env.PI_OFFLINE = previousOffline;
      if (previousSkipVersionCheck === undefined) delete process.env.PI_SKIP_VERSION_CHECK;
      else process.env.PI_SKIP_VERSION_CHECK = previousSkipVersionCheck;
    }
    finish();
  }
}

export class PiNodeHost {
  readonly arguments: string[];
  readonly nativeBinding?: NativeBinding;
  private _extensionHost?: ExtensionHost;

  constructor(options: PiNodeHostOptions = {}) {
    this.arguments = options.arguments ?? process.argv.slice(2);
    this._extensionHost = options.extensionHost;
    this.nativeBinding = options.nativeBinding;
  }

  get extensionHost(): ExtensionHost {
    this._extensionHost ??= new ExtensionHost();
    return this._extensionHost;
  }

  async run(): Promise<void> {
    const code = await this.runWithExitCode();
    if (code !== 0) throw new Error(`Pi command exited with status ${code}`);
  }

  async runWithExitCode(): Promise<number> {
    return withNodeHostEnvironment(this.arguments, async () => {
      const nativeSubcommand = detectNativeDaemonSubcommand(this.arguments);
      if (nativeSubcommand !== undefined) {
        const binary = resolveNativePiBinary(this.nativeBinding !== undefined);
        if (binary !== undefined) {
          const spawned = spawnSync(binary, this.arguments, {
            stdio: "inherit",
            env: process.env,
          });
          if (spawned.error) throw spawned.error;
          return spawned.status ?? 1;
        }

        const previousEntrypoint = process.env.PI_CLI_SCRIPT_ENTRYPOINT;
        if (process.argv[1]) {
          process.env.PI_CLI_SCRIPT_ENTRYPOINT = process.argv[1];
        }
        try {
          const binding = this.nativeBinding ?? loadNativeBinding();
          const code = await binding.runPi(
            this.arguments,
            nativeSubcommand === "attach"
              ? (operation, context) => this.extensionHost.dispatch(operation, context)
              : async () => {
                  throw new Error(
                    `JavaScript ExtensionHost is disabled for native subcommand '${nativeSubcommand}'`,
                  );
                },
          );
          return code ?? 0;
        } finally {
          if (previousEntrypoint === undefined) delete process.env.PI_CLI_SCRIPT_ENTRYPOINT;
          else process.env.PI_CLI_SCRIPT_ENTRYPOINT = previousEntrypoint;
        }
      }

      const rpc = this.arguments.some(
        (argument, index) =>
          argument === "--mode=rpc" || (argument === "--mode" && this.arguments[index + 1] === "rpc"),
      );
      // Replace Node's default terminating handlers before Rust installs its chained
      // signal handlers. RpcSignals owns graceful disposal and repeated-signal exit.
      const deferToNative = (): void => {};
      const signals: NodeJS.Signals[] =
        rpc && process.platform !== "win32" ? ["SIGTERM", "SIGHUP"] : [];
      for (const signal of signals) process.on(signal, deferToNative);
      const originalWrite = process.stdout.write;
      const diagnosticsWrite = process.stderr.write.bind(process.stderr);
      // Rust owns the protocol descriptor. Extension logging follows Pi's stderr policy.
      if (rpc) process.stdout.write = diagnosticsWrite;
      try {
        const binding = this.nativeBinding ?? loadNativeBinding();
        const code = await binding.runPi(this.arguments, (operation, context) =>
          this.extensionHost.dispatch(operation, context),
        );
        return code ?? 0;
      } finally {
        for (const signal of signals) process.off(signal, deferToNative);
        if (rpc && process.stdout.write === diagnosticsWrite) process.stdout.write = originalWrite;
      }
    });
  }
}
