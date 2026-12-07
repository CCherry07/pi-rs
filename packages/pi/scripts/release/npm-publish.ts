import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

import { z } from "zod";

import {
  npmPublishResultSchema,
  publishedPackageSchema,
  stagedPackageSchema,
} from "./config.js";
import { npmTarballPath, publishPackageDirectories, verifyNpmStaging } from "./npm-stage.js";
import {
  npmDirectory,
  npmRegistry,
  option,
  resolveWorkspacePath,
  runCapture,
  sha512Integrity,
  stringArrayEquals,
  stringRecordEquals,
} from "./process.js";

export function npmCommandArguments(packageSpec: string, dryRun = false): string[] {
  const arguments_ = [
    "publish",
    packageSpec,
    "--json",
    "--access",
    "public",
    "--ignore-scripts",
    `--registry=${npmRegistry}`,
  ];
  if (dryRun) arguments_.push("--dry-run");
  return arguments_;
}

export function parseSingleNpmViewOutput(stdout: string, identity: string): unknown {
  let value: unknown;
  try {
    value = JSON.parse(stdout) as unknown;
  } catch (error) {
    throw new Error(`Cannot parse npm metadata for ${identity}: ${stdout}`, {
      cause: error,
    });
  }
  if (!Array.isArray(value)) return value;
  if (value.length !== 1) {
    throw new Error(
      `Expected exactly one npm metadata result for ${identity}, received ${value.length}`,
    );
  }
  return value[0];
}

function publishedPackage(name: string, version: string): z.infer<typeof publishedPackageSchema> {
  const result = runCapture("npm", [
    "view",
    `${name}@${version}`,
    "--json",
    `--registry=${npmRegistry}`,
  ]);
  if (result.status !== 0) {
    throw new Error(`Cannot query published package ${name}@${version}:\n${result.stderr}`);
  }

  const value = parseSingleNpmViewOutput(result.stdout, `${name}@${version}`);
  const parsed = publishedPackageSchema.safeParse(value);
  if (!parsed.success) {
    throw new Error(
      `Invalid npm metadata for ${name}@${version}: ${z.prettifyError(parsed.error)}`,
      { cause: parsed.error },
    );
  }
  return parsed.data;
}

export function assertPublishedPackageMatches(
  stagedValue: unknown,
  publishedValue: unknown,
  expectedIntegrity: string,
): void {
  const staged = stagedPackageSchema.parse(stagedValue);
  const published = publishedPackageSchema.parse(publishedValue);
  const identity = `${staged.name}@${staged.version}`;
  if (published.name !== staged.name || published.version !== staged.version) {
    throw new Error(`npm registry returned the wrong identity for ${identity}`);
  }
  for (const selector of ["os", "cpu", "libc"] as const) {
    const stagedSelector = staged[selector];
    const publishedSelector = published[selector];
    if (
      stagedSelector === undefined
        ? publishedSelector !== undefined
        : !stringArrayEquals(publishedSelector, stagedSelector)
    ) {
      throw new Error(`npm registry ${selector} selector differs for ${identity}`);
    }
  }
  if (!stringRecordEquals(published.optionalDependencies, staged.optionalDependencies)) {
    throw new Error(`npm registry optionalDependencies differ for ${identity}`);
  }
  if (published.dist.integrity !== expectedIntegrity) {
    throw new Error(`npm registry tarball integrity differs for ${identity}`);
  }
}

export function parseNpmPublishOutput(
  stdout: string,
  name: string,
  version: string,
): z.infer<typeof npmPublishResultSchema> {
  const identity = `${name}@${version}`;
  let value: unknown;
  try {
    value = JSON.parse(stdout) as unknown;
  } catch (error) {
    throw new Error(`Cannot parse npm publish result for ${identity}: ${stdout}`, {
      cause: error,
    });
  }

  if (Array.isArray(value)) {
    if (value.length !== 1) {
      throw new Error(
        `Expected exactly one npm publish result for ${identity}, received ${value.length}`,
      );
    }
    value = value[0];
  } else if (typeof value === "object" && value !== null && Object.hasOwn(value, name)) {
    value = (value as Record<string, unknown>)[name];
  }

  const parsed = npmPublishResultSchema.safeParse(value);
  if (!parsed.success) {
    throw new Error(
      `Invalid npm publish result for ${identity}: ${z.prettifyError(parsed.error)}`,
      { cause: parsed.error },
    );
  }
  return parsed.data;
}

export function assertNpmPublishResultMatches(
  stagedValue: unknown,
  publishedValue: unknown,
  expectedIntegrity: string,
): void {
  const staged = stagedPackageSchema.parse(stagedValue);
  const published = npmPublishResultSchema.parse(publishedValue);
  const identity = `${staged.name}@${staged.version}`;
  if (
    published.id !== identity ||
    published.name !== staged.name ||
    published.version !== staged.version
  ) {
    throw new Error(`npm publish returned the wrong identity for ${identity}`);
  }
  if (published.integrity !== expectedIntegrity) {
    throw new Error(`npm publish tarball integrity differs for ${identity}`);
  }
}

export function isNpmAlreadyPublishedError(output: string): boolean {
  return (
    /\bEPUBLISHCONFLICT\b/i.test(output) ||
    /cannot publish over (?:the )?previously published versions?/i.test(output)
  );
}

function verifyPublishedPackagePath(directory: string, packagePath: string): void {
  const manifest = stagedPackageSchema.parse(
    JSON.parse(readFileSync(join(packagePath, "package.json"), "utf8")) as unknown,
  );
  const tarball = npmTarballPath(directory, manifest.name, manifest.version);
  if (!existsSync(tarball)) throw new Error(`Publish tarball does not exist: ${tarball}`);
  assertPublishedPackageMatches(
    manifest,
    publishedPackage(manifest.name, manifest.version),
    sha512Integrity(tarball),
  );
  process.stdout.write(`Verified published ${manifest.name}@${manifest.version}\n`);
}

export function verifyPublishedNpmRelease(directory = npmDirectory): void {
  verifyNpmStaging(directory);
  for (const packagePath of publishPackageDirectories(directory)) {
    verifyPublishedPackagePath(directory, packagePath);
  }
}

export function publishNpm(arguments_: string[]): void {
  const directory = resolveWorkspacePath(option(arguments_, "--npm-dir"), npmDirectory);
  const dryRun = arguments_.includes("--dry-run");
  verifyNpmStaging(directory);

  for (const packagePath of publishPackageDirectories(directory)) {
    const packagePathname = join(packagePath, "package.json");
    const manifest = stagedPackageSchema.parse(
      JSON.parse(readFileSync(packagePathname, "utf8")) as unknown,
    );
    const tarball = npmTarballPath(directory, manifest.name, manifest.version);
    if (!existsSync(tarball)) throw new Error(`Publish tarball does not exist: ${tarball}`);
    const argumentsForNpm = npmCommandArguments(tarball, dryRun);
    process.stdout.write(`$ npm ${argumentsForNpm.join(" ")}\n`);
    const result = runCapture("npm", argumentsForNpm);
    const output = `${result.stdout}\n${result.stderr}`.trim();

    if (result.status !== 0) {
      if (!dryRun && isNpmAlreadyPublishedError(output)) {
        verifyPublishedPackagePath(directory, packagePath);
        process.stdout.write(
          `Accepted already-published ${manifest.name}@${manifest.version} after exact verification\n`,
        );
        continue;
      }
      throw new Error(
        `npm publish failed for ${manifest.name}@${manifest.version} ` +
          `(status ${result.status}):\n${output}`,
      );
    }

    const expectedIntegrity = sha512Integrity(tarball);
    const publishResult = parseNpmPublishOutput(
      result.stdout,
      manifest.name,
      manifest.version,
    );
    assertNpmPublishResultMatches(manifest, publishResult, expectedIntegrity);
    process.stdout.write(
      `${dryRun ? "Validated npm publish dry run" : "Published"} ` +
        `${manifest.name}@${manifest.version}\n`,
    );
  }
}
