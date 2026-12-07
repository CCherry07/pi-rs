import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  releaseMatrix,
  synchronizeCargoLockWorkspaceVersions,
  synchronizeWorkspaceCargoLock,
  validateReleaseConfiguration,
  workspaceVersionPackageNames,
  type ReleaseConfiguration,
  type ReleaseMatrixEntry,
} from "./release/config.js";
import {
  assertCompatibleGlibcReferences,
  buildDistribution,
  buildNative,
  cargoTargetDirectory,
  glibcVersionsFromReadelf,
  targetOutputDirectory,
} from "./release/native-build.js";
import {
  assertNpmPublishResultMatches,
  assertPublishedPackageMatches,
  isNpmAlreadyPublishedError,
  npmCommandArguments,
  parseNpmPublishOutput,
  parseSingleNpmViewOutput,
  publishNpm,
  verifyPublishedNpmRelease,
} from "./release/npm-publish.js";
import { assembleNpm, publishPackageDirectories, verifyNpmStaging } from "./release/npm-stage.js";
import {
  maximumLinuxGlibcVersion,
  npmDirectory,
  option,
  resolveWorkspacePath,
} from "./release/process.js";

export {
  assertCompatibleGlibcReferences,
  assertNpmPublishResultMatches,
  assertPublishedPackageMatches,
  cargoTargetDirectory,
  glibcVersionsFromReadelf,
  isNpmAlreadyPublishedError,
  maximumLinuxGlibcVersion,
  npmCommandArguments,
  parseNpmPublishOutput,
  parseSingleNpmViewOutput,
  publishPackageDirectories,
  releaseMatrix,
  synchronizeCargoLockWorkspaceVersions,
  synchronizeWorkspaceCargoLock,
  targetOutputDirectory,
  validateReleaseConfiguration,
  verifyNpmStaging,
  verifyPublishedNpmRelease,
  workspaceVersionPackageNames,
  type ReleaseConfiguration,
  type ReleaseMatrixEntry,
};

function usage(): string {
  return [
    "Usage: tsx scripts/release.ts <command> [options]",
    "",
    "Commands:",
    "  check [--tag vX.Y.Z]",
    "  sync-lock",
    "  matrix",
    "  native [--release] [--target RUST_TARGET]",
    "  dist --target RUST_TARGET [--tag vX.Y.Z]",
    "  assemble [--artifacts PATH] [--output PATH] [--tag vX.Y.Z]",
    "  verify [--npm-dir PATH]",
    "  publish [--npm-dir PATH] [--dry-run]",
    "  verify-published [--npm-dir PATH]",
    "",
  ].join("\n");
}

export function main(arguments_ = process.argv.slice(2)): void {
  const [command, ...rest] = arguments_;
  switch (command) {
    case "check": {
      const configuration = validateReleaseConfiguration(option(rest, "--tag"));
      process.stdout.write(`Release configuration is valid for v${configuration.version}\n`);
      break;
    }
    case "sync-lock": {
      const configuration = validateReleaseConfiguration();
      synchronizeWorkspaceCargoLock(configuration.version);
      process.stdout.write(
        `Cargo.lock workspace packages are synchronized to ${configuration.version}\n`,
      );
      break;
    }
    case "matrix":
      process.stdout.write(`${JSON.stringify(releaseMatrix())}\n`);
      break;
    case "native":
      buildNative(rest);
      break;
    case "dist":
      buildDistribution(rest);
      break;
    case "assemble":
      assembleNpm(rest);
      break;
    case "verify":
      verifyNpmStaging(resolveWorkspacePath(option(rest, "--npm-dir"), npmDirectory));
      process.stdout.write("Npm release staging is valid\n");
      break;
    case "publish":
      publishNpm(rest);
      break;
    case "verify-published":
      verifyPublishedNpmRelease(
        resolveWorkspacePath(option(rest, "--npm-dir"), npmDirectory),
      );
      break;
    case "help":
    case "--help":
    case "-h":
      process.stdout.write(usage());
      break;
    default:
      throw new Error(command ? `Unknown release command ${command}\n${usage()}` : usage());
  }
}

const entry = process.argv[1];
if (entry && resolve(entry) === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    process.stderr.write(`release: ${message}\n`);
    process.exitCode = 1;
  }
}
