import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

import {
  currentNativeTarget,
  nativeTargetForRustTarget,
  supportedNativeTargets,
  type NativeTarget,
} from "../../src/shared/native-target.js";
import {
  synchronizeWorkspaceCargoLock,
  validateReleaseConfiguration,
  workspaceVersion,
} from "./config.js";
import {
  maximumLinuxGlibcVersion,
  option,
  packageDirectory,
  releaseDirectory,
  requiredOption,
  resolveWorkspacePath,
  run,
  runCapture,
  workspaceDirectory,
  writeChecksum,
} from "./process.js";

export function cargoTargetDirectory(environment: NodeJS.ProcessEnv = process.env): string {
  // cargoBuild runs from the workspace, so relative environment paths use that cwd.
  return resolveWorkspacePath(environment.CARGO_TARGET_DIR, join(workspaceDirectory, "target"));
}

export function targetOutputDirectory(
  target: NativeTarget,
  profile: "debug" | "release",
  environment: NodeJS.ProcessEnv = process.env,
): string {
  return join(cargoTargetDirectory(environment), target.rustTarget, profile);
}

function nativeLibraryName(target: NativeTarget): string {
  if (target.platform === "win32") return "pi_napi.dll";
  if (target.platform === "darwin") return "libpi_napi.dylib";
  return "libpi_napi.so";
}

function standaloneBinaryName(target: NativeTarget): string {
  return target.platform === "win32" ? "pi.exe" : "pi";
}

function cargoBuild(
  target: NativeTarget,
  profile: "debug" | "release",
  packages: string[],
): void {
  synchronizeWorkspaceCargoLock(workspaceVersion());
  const arguments_ = ["build", "--locked", "--target", target.rustTarget];
  if (profile === "release") arguments_.push("--release");
  for (const packageName of packages) arguments_.push("-p", packageName);
  run("cargo", arguments_);
}

function assertNativeHost(target: NativeTarget): void {
  const host = currentNativeTarget();
  if (host.rustTarget !== target.rustTarget) {
    throw new Error(
      `Release artifacts must be built and tested natively: host is ${host.rustTarget}, requested ${target.rustTarget}`,
    );
  }
}

function stripArtifact(path: string, target: NativeTarget): void {
  if (target.platform === "win32") return;
  run("strip", target.platform === "darwin" ? ["-x", path] : [path]);
}

function signMacArtifact(path: string, target: NativeTarget): void {
  if (target.platform !== "darwin") return;
  run("codesign", ["--force", "--sign", "-", path]);
}

function compareVersions(left: string, right: string): number {
  const leftParts = left.split(".").map(Number);
  const rightParts = right.split(".").map(Number);
  const length = Math.max(leftParts.length, rightParts.length);
  for (let index = 0; index < length; index += 1) {
    const difference = (leftParts[index] ?? 0) - (rightParts[index] ?? 0);
    if (difference !== 0) return difference;
  }
  return 0;
}

export function glibcVersionsFromReadelf(output: string): string[] {
  return [...new Set([...output.matchAll(/\bGLIBC_(\d+(?:\.\d+)+)\b/g)].map((match) => match[1]))]
    .filter((version): version is string => version !== undefined)
    .sort(compareVersions);
}

export function assertCompatibleGlibcReferences(
  output: string,
  artifact: string,
  maximumVersion = maximumLinuxGlibcVersion,
): void {
  const versions = glibcVersionsFromReadelf(output);
  const highestVersion = versions.at(-1);
  if (!highestVersion) {
    throw new Error(`${artifact} has no readable GLIBC version requirements`);
  }
  if (compareVersions(highestVersion, maximumVersion) > 0) {
    throw new Error(
      `${artifact} requires GLIBC_${highestVersion}, newer than supported GLIBC_${maximumVersion}`,
    );
  }
}

function verifyLinuxGlibcArtifact(path: string, target: NativeTarget): void {
  if (target.platform !== "linux") return;
  const result = runCapture("readelf", ["--version-info", "--wide", path]);
  if (result.status !== 0) {
    throw new Error(`Cannot inspect GLIBC requirements for ${path}:\n${result.stderr}`);
  }
  assertCompatibleGlibcReferences(result.stdout, path);
}

function copyNativeArtifact(
  target: NativeTarget,
  profile: "debug" | "release",
  destination: string,
): void {
  const source = join(targetOutputDirectory(target, profile), nativeLibraryName(target));
  if (!existsSync(source)) throw new Error(`NAPI build output does not exist: ${source}`);
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(source, destination);
  if (profile === "release") stripArtifact(destination, target);
  // Copying a Mach-O changes the final path covered by its code signature.
  signMacArtifact(destination, target);
}

export function buildNative(arguments_: string[]): void {
  const release = arguments_.includes("--release");
  const requestedTarget = option(arguments_, "--target");
  const target = requestedTarget
    ? nativeTargetForRustTarget(requestedTarget)
    : currentNativeTarget();
  assertNativeHost(target);
  const profile = release ? "release" : "debug";
  cargoBuild(target, profile, ["pi-napi"]);
  const destination = join(packageDirectory, `pi-napi.${target.napiSuffix}.node`);
  copyNativeArtifact(target, profile, destination);
  process.stdout.write(`${destination}\n`);
}

function smokeStandalone(binary: string, version: string, stageDirectory: string): void {
  const versionResult = runCapture(binary, ["--version"]);
  if (versionResult.status !== 0 || !versionResult.stdout.includes(version)) {
    throw new Error(
      `Packaged binary version smoke failed:\n${versionResult.stdout}${versionResult.stderr}`,
    );
  }

  const agentDirectory = join(stageDirectory, "agent");
  const shellResult = runCapture(
    binary,
    [
      "--agent-dir",
      agentDirectory,
      "--no-approve",
      "--print",
      "!echo pi-release-smoke",
    ],
    { cwd: workspaceDirectory },
  );
  if (shellResult.status !== 0 || !shellResult.stdout.includes("pi-release-smoke")) {
    throw new Error(
      `Packaged binary shell smoke failed:\n${shellResult.stdout}${shellResult.stderr}`,
    );
  }
}

function archiveStandalone(
  target: NativeTarget,
  version: string,
  builtBinary: string,
): string {
  mkdirSync(releaseDirectory, { recursive: true });
  const temporaryRoot = mkdtempSync(join(tmpdir(), `pi-release-${target.napiSuffix}-`));
  const packageName = `pi-${version}-${target.rustTarget}`;
  const stageDirectory = join(temporaryRoot, packageName);
  mkdirSync(stageDirectory, { recursive: true });
  const stagedBinary = join(stageDirectory, standaloneBinaryName(target));

  try {
    copyFileSync(builtBinary, stagedBinary);
    const documentationRoot = join(stageDirectory, "share", "pi-rs");
    mkdirSync(documentationRoot, { recursive: true });
    copyFileSync(join(packageDirectory, "README.md"), join(documentationRoot, "README.md"));
    for (const child of ["docs", "examples"]) {
      cpSync(join(packageDirectory, child), join(documentationRoot, child), { recursive: true });
    }
    if (target.platform !== "win32") chmodSync(stagedBinary, 0o755);
    stripArtifact(stagedBinary, target);
    signMacArtifact(stagedBinary, target);
    smokeStandalone(stagedBinary, version, stageDirectory);
    writeFileSync(
      join(stageDirectory, "README.txt"),
      [
        `pi ${version} for ${target.rustTarget}`,
        "",
        "This standalone Rust build supports TUI, print, NDJSON, and native plugins.",
        "Pi-compatible JavaScript/TypeScript extensions require the @pi-rs/cli npm package.",
        "",
        `Run ./${standaloneBinaryName(target)} --help for command usage.`,
        "",
      ].join("\n"),
    );

    const archive = join(
      releaseDirectory,
      target.platform === "win32" ? `${packageName}.zip` : `${packageName}.tar.gz`,
    );
    if (existsSync(archive)) rmSync(archive);
    if (target.platform === "win32") {
      run("tar", ["-a", "-cf", archive, "-C", temporaryRoot, packageName]);
    } else {
      run("tar", ["-czf", archive, "-C", temporaryRoot, packageName], {
        env:
          target.platform === "darwin"
            ? { ...process.env, COPYFILE_DISABLE: "1" }
            : process.env,
      });
    }
    writeChecksum(archive);
    return archive;
  } finally {
    rmSync(temporaryRoot, { recursive: true, force: true });
  }
}

export function buildDistribution(arguments_: string[]): void {
  const { version } = validateReleaseConfiguration(option(arguments_, "--tag"));
  const target = nativeTargetForRustTarget(requiredOption(arguments_, "--target"));
  assertNativeHost(target);
  cargoBuild(target, "release", ["pi-cli", "pi-napi"]);

  mkdirSync(releaseDirectory, { recursive: true });
  const napiArtifact = join(releaseDirectory, `pi-napi.${target.napiSuffix}.node`);
  copyNativeArtifact(target, "release", napiArtifact);
  verifyLinuxGlibcArtifact(napiArtifact, target);
  writeChecksum(napiArtifact);

  const builtBinary = join(
    targetOutputDirectory(target, "release"),
    standaloneBinaryName(target),
  );
  if (!existsSync(builtBinary)) throw new Error(`CLI build output does not exist: ${builtBinary}`);
  verifyLinuxGlibcArtifact(builtBinary, target);
  const archive = archiveStandalone(target, version, builtBinary);
  process.stdout.write(`Created ${archive}\nCreated ${napiArtifact}\n`);
}

export function releaseFileNames(version: string): string[] {
  return supportedNativeTargets.flatMap((target) => [
    target.platform === "win32"
      ? `pi-${version}-${target.rustTarget}.zip`
      : `pi-${version}-${target.rustTarget}.tar.gz`,
    `pi-napi.${target.napiSuffix}.node`,
  ]);
}
