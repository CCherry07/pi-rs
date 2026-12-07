import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { basename, isAbsolute, join, relative, resolve } from "node:path";

import { PACKAGE_DIR, WORKSPACE_DIR } from "../../src/shared/package-info.js";

export const packageDirectory = PACKAGE_DIR;
export const workspaceDirectory = WORKSPACE_DIR;
export const sourcePackagePath = join(packageDirectory, "package.json");
export const releaseDirectory = join(workspaceDirectory, "dist", "release");
export const npmDirectory = join(workspaceDirectory, "dist", "npm");
export const npmRegistry = "https://registry.npmjs.org";
export const maximumLinuxGlibcVersion = "2.36";

function executableName(command: string): string {
  return process.platform === "win32" && command === "npm" ? "npm.cmd" : command;
}

export interface CommandResult {
  status: number;
  stdout: string;
  stderr: string;
}

export function runCapture(
  command: string,
  arguments_: string[],
  options: { cwd?: string; env?: NodeJS.ProcessEnv } = {},
): CommandResult {
  const result = spawnSync(executableName(command), arguments_, {
    cwd: options.cwd ?? workspaceDirectory,
    env: options.env ?? process.env,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (result.error) throw result.error;
  return {
    status: result.status ?? 1,
    stdout: result.stdout ?? "",
    stderr: result.stderr ?? "",
  };
}

export function run(
  command: string,
  arguments_: string[],
  options: { cwd?: string; env?: NodeJS.ProcessEnv } = {},
): void {
  process.stdout.write(`$ ${command} ${arguments_.join(" ")}\n`);
  const result = spawnSync(executableName(command), arguments_, {
    cwd: options.cwd ?? workspaceDirectory,
    env: options.env ?? process.env,
    stdio: "inherit",
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} exited with status ${result.status ?? "unknown"}`);
  }
}

export function option(arguments_: string[], name: string): string | undefined {
  const index = arguments_.indexOf(name);
  if (index === -1) return undefined;
  const value = arguments_[index + 1];
  if (!value || value.startsWith("--")) throw new Error(`${name} requires a value`);
  return value;
}

export function requiredOption(arguments_: string[], name: string): string {
  const value = option(arguments_, name);
  if (!value) throw new Error(`${name} is required`);
  return value;
}

export function resolveWorkspacePath(value: string | undefined, fallback: string): string {
  if (!value) return fallback;
  return isAbsolute(value) ? value : resolve(workspaceDirectory, value);
}

export function safeResetDirectory(path: string): void {
  const relativePath = relative(workspaceDirectory, path);
  if (!relativePath || relativePath.startsWith("..") || isAbsolute(relativePath)) {
    throw new Error(`Refusing to reset release directory outside the workspace: ${path}`);
  }
  if (relativePath !== "dist/npm" && !relativePath.startsWith("dist/npm/")) {
    throw new Error(`Refusing to reset non-npm release directory: ${path}`);
  }
  rmSync(path, { recursive: true, force: true });
  mkdirSync(path, { recursive: true });
}

export function writeJson(path: string, value: unknown): void {
  writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);
}

export function sha256(path: string): string {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

export function sha512Integrity(path: string): string {
  const digest = createHash("sha512").update(readFileSync(path)).digest("base64");
  return `sha512-${digest}`;
}

export function writeChecksum(path: string): void {
  writeFileSync(`${path}.sha256`, `${sha256(path)}  ${basename(path)}\n`);
}

export function writeChecksumManifest(directory: string, names: string[]): void {
  const lines = [...names]
    .sort()
    .map((name) => {
      const path = join(directory, name);
      if (!existsSync(path)) throw new Error(`Missing release artifact: ${path}`);
      return `${sha256(path)}  ${name}`;
    });
  writeFileSync(join(directory, "SHA256SUMS"), `${lines.join("\n")}\n`);
}

export function readFileNames(directory: string): string[] {
  return existsSync(directory) ? readdirSync(directory) : [];
}

export function stringArrayEquals(value: unknown, expected: string[]): boolean {
  return (
    Array.isArray(value) &&
    value.length === expected.length &&
    value.every((entry, index) => entry === expected[index])
  );
}

export function stringRecordEquals(
  value: Record<string, string> | undefined,
  expected: Record<string, string> | undefined,
): boolean {
  if (value === undefined || expected === undefined) return value === expected;
  const valueEntries = Object.entries(value);
  const expectedEntries = Object.entries(expected);
  return (
    valueEntries.length === expectedEntries.length &&
    expectedEntries.every(([key, expectedValue]) => value[key] === expectedValue)
  );
}
