import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";

import { z } from "zod";

import type { NativeBinding, NativeExtensionContext } from "../protocol/native-types.js";
import {
  currentNativeTarget,
  nativePackageName,
  type NativeTarget,
} from "../shared/native-target.js";
import { PACKAGE_DIR, PACKAGE_VERSION, WORKSPACE_DIR } from "../shared/package-info.js";

export type { NativeBinding, NativeExtensionContext };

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

function developmentLibraryName(): string {
  if (process.platform === "win32") return "pi_napi.dll";
  if (process.platform === "darwin") return "libpi_napi.dylib";
  return "libpi_napi.so";
}

function candidatePaths(platformArtifact: string): string[] {
  return [
    join(PACKAGE_DIR, platformArtifact),
    join(WORKSPACE_DIR, "bindings/pi-napi", platformArtifact),
    join(WORKSPACE_DIR, "target/release", developmentLibraryName()),
    join(WORKSPACE_DIR, "target/debug", developmentLibraryName()),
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
    `"npm run build:native" or set PI_RS_NATIVE_BINDING. Checked:\n` +
    `${candidates.join("\n")}\n${platformPackage}: ${resolutionMessage}`
  );
}

export function loadNativeBinding(): NativeBinding {
  process.env.PI_DOCUMENTATION_ROOT ??= PACKAGE_DIR;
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
      missingNativeBindingMessage(target, platformPackage, PACKAGE_VERSION, candidates, message),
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
