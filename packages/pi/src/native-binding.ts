import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { z } from "zod";

import { VERSION } from "./compat-api.js";
import {
  currentNativeTarget,
  nativePackageName,
  type NativeTarget,
} from "./native-target.js";

export interface NativeExtensionContext {
  query(operation: string): string;
  notify(operation: string): void;
  request(operation: string, requestId?: string): Promise<string>;
  prepareRequest?(): string;
  cancelRequest?(requestId: string): void;
  update?(result: string): void;
  bashData?(data: Uint8Array): void;
  providerStreamEvent?(eventJson: string): void;
  providerStreamError?(message: string): void;
}

export interface NativeBinding {
  runPi(
    arguments_: string[],
    dispatch: (
      operation: string,
      context?: NativeExtensionContext,
    ) => Promise<string>,
  ): Promise<number | void>;
  runPiEval(
    arguments_: string[],
    dispatch: (
      operation: string,
      context?: NativeExtensionContext,
    ) => Promise<string>,
  ): Promise<void>;
}

const nativeBindingSchema = z.looseObject({
  runPi: z.custom<NativeBinding["runPi"]>(
    (value) => typeof value === "function",
    "runPi must be a function",
  ),
  runPiEval: z.custom<NativeBinding["runPiEval"]>(
    (value) => typeof value === "function",
    "runPiEval must be a function",
  ),
});

const require = createRequire(import.meta.url);
function packageRoot(): string {
  const moduleDirectory = dirname(fileURLToPath(import.meta.url));
  for (const candidate of [resolve(moduleDirectory, ".."), resolve(moduleDirectory, "../..")]) {
    if (existsSync(join(candidate, "package.json"))) return candidate;
  }
  throw new Error(`Cannot locate @pi-rs/cli package root from ${moduleDirectory}`);
}

const packageDirectory = packageRoot();
const workspaceDirectory = resolve(packageDirectory, "../..");

function developmentLibraryName(): string {
  if (process.platform === "win32") return "pi_napi.dll";
  if (process.platform === "darwin") return "libpi_napi.dylib";
  return "libpi_napi.so";
}

function candidatePaths(platformArtifact: string): string[] {
  return [
    join(packageDirectory, platformArtifact),
    join(workspaceDirectory, "bindings/pi-napi", platformArtifact),
    join(workspaceDirectory, "target/release", developmentLibraryName()),
    join(workspaceDirectory, "target/debug", developmentLibraryName()),
  ].filter((candidate): candidate is string => Boolean(candidate));
}

function parseNativeBinding(value: unknown, path: string): NativeBinding {
  const result = nativeBindingSchema.safeParse(value);
  if (!result.success) {
    throw new Error(`Native binding has an invalid shape (${path}): ${z.prettifyError(result.error)}`, {
      cause: result.error,
    });
  }
  return result.data;
}

function loadDynamicLibrary(path: string): NativeBinding {
  let loaded: unknown;
  if (path.endsWith(".node")) {
    loaded = require(path) as unknown;
  } else {
    const nativeModule: { exports: unknown } = { exports: {} };
    process.dlopen(nativeModule, path);
    loaded = nativeModule.exports;
  }
  return parseNativeBinding(loaded, path);
}

export function missingNativeBindingMessage(
  target: NativeTarget,
  platformPackage: string,
  version: string,
  candidates: string[],
  resolutionMessage: string,
): string {
  const repairCommand =
    `npm install --global @pi-rs/cli@${version} ${platformPackage}@${version} ` +
    "--registry=https://registry.npmjs.org " +
    "--@pi-rs:registry=https://registry.npmjs.org";
  const npxCommand =
    `npx --yes --package=@pi-rs/cli@${version} --package=${platformPackage}@${version} ` +
    "--registry=https://registry.npmjs.org " +
    "--@pi-rs:registry=https://registry.npmjs.org -- pi";
  return (
    `The native component for ${target.rustTarget} was not installed.\n\n` +
    `Using npx, rerun with:\n  ${npxCommand}\n\n` +
    `For a global installation, repair it with:\n  ${repairCommand}\n\n` +
    "npm may have skipped the optional component, or a configured registry mirror may not " +
    `contain ${platformPackage}@${version}. If your organization requires a private registry, ` +
    "ask its administrator to mirror that package. For a source checkout, run " +
    `\"npm run build:native\" or set PI_RS_NATIVE_BINDING. Checked:\n` +
    `${candidates.join("\n")}\n${platformPackage}: ${resolutionMessage}`
  );
}

export function loadNativeBinding(): NativeBinding {
  process.env.PI_DOCUMENTATION_ROOT ??= packageDirectory;
  const override = process.env.PI_RS_NATIVE_BINDING;
  if (override) {
    if (!existsSync(override)) {
      throw new Error(`PI_RS_NATIVE_BINDING does not exist: ${override}`);
    }
    return loadDynamicLibrary(override);
  }

  const target = currentNativeTarget();
  const platformArtifact = `pi-napi.${target.napiSuffix}.node`;
  const candidates = candidatePaths(platformArtifact);
  for (const candidate of candidates) {
    if (existsSync(candidate)) return loadDynamicLibrary(candidate);
  }

  const platformPackage = nativePackageName("@pi-rs/cli", target);
  let resolvedPackage: string;
  try {
    resolvedPackage = require.resolve(platformPackage);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    throw new Error(
      missingNativeBindingMessage(target, platformPackage, VERSION, candidates, message),
      { cause: error },
    );
  }

  try {
    return parseNativeBinding(require(platformPackage) as unknown, resolvedPackage);
  } catch (error) {
    throw new Error(`Cannot load the native package ${platformPackage} (${resolvedPackage})`, {
      cause: error,
    });
  }
}
