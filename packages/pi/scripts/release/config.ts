import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { z } from "zod";

import { supportedNativeTargets } from "../../src/shared/native-target.js";
import { runCapture, sourcePackagePath, workspaceDirectory } from "./process.js";

const linuxBuildContainer = "rust:1.98.0-bookworm";

export const packageManifestSchema = z.looseObject({
  name: z.string().min(1),
  version: z.string().regex(/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/),
  private: z.literal(true),
  description: z.string().optional(),
  type: z.string().optional(),
  bin: z.record(z.string(), z.string()),
  files: z.array(z.string()),
  exports: z.unknown(),
  dependencies: z.record(z.string(), z.string()),
  engines: z.record(z.string(), z.string()),
  license: z.string().optional(),
  repository: z.unknown().optional(),
});

const publishIdentitySchema = z.looseObject({
  name: z.string().min(1),
  version: z.string().min(1),
});

export const stagedPackageSchema = publishIdentitySchema.extend({
  os: z.array(z.string()).optional(),
  cpu: z.array(z.string()).optional(),
  libc: z.array(z.string()).optional(),
  optionalDependencies: z.record(z.string(), z.string()).optional(),
});

export const publishedPackageSchema = stagedPackageSchema.extend({
  dist: z.looseObject({
    integrity: z.string().min(1),
    tarball: z.string().url(),
  }),
});

export const npmPublishResultSchema = z.looseObject({
  id: z.string().min(1),
  name: z.string().min(1),
  version: z.string().min(1),
  integrity: z.string().min(1),
});

const cargoMetadataSchema = z.object({
  packages: z.array(
    z.object({
      name: z.string().min(1),
      manifest_path: z.string().min(1),
    }),
  ),
});

export type PackageManifest = z.infer<typeof packageManifestSchema>;

const runnerByTarget = {
  "aarch64-apple-darwin": "macos-15",
  "x86_64-apple-darwin": "macos-15-intel",
  "aarch64-unknown-linux-gnu": "ubuntu-24.04-arm",
  "x86_64-unknown-linux-gnu": "ubuntu-24.04",
  "aarch64-pc-windows-msvc": "windows-11-arm",
  "x86_64-pc-windows-msvc": "windows-2025",
} as const satisfies Record<(typeof supportedNativeTargets)[number]["rustTarget"], string>;

const containerByTarget = {
  "aarch64-apple-darwin": "",
  "x86_64-apple-darwin": "",
  "aarch64-unknown-linux-gnu": linuxBuildContainer,
  "x86_64-unknown-linux-gnu": linuxBuildContainer,
  "aarch64-pc-windows-msvc": "",
  "x86_64-pc-windows-msvc": "",
} as const satisfies Record<(typeof supportedNativeTargets)[number]["rustTarget"], string>;

export interface ReleaseConfiguration {
  version: string;
  packageManifest: PackageManifest;
}

export interface ReleaseMatrixEntry {
  target: string;
  napiSuffix: string;
  runner: string;
  container: string;
}

function parsePackageManifest(path: string): PackageManifest {
  const value = JSON.parse(readFileSync(path, "utf8")) as unknown;
  const parsed = packageManifestSchema.safeParse(value);
  if (!parsed.success) {
    throw new Error(`Invalid package manifest ${path}: ${z.prettifyError(parsed.error)}`, {
      cause: parsed.error,
    });
  }
  return parsed.data;
}

export function workspaceVersion(): string {
  const cargoManifest = readFileSync(join(workspaceDirectory, "Cargo.toml"), "utf8");
  const workspacePackage = cargoManifest.match(
    /\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m,
  );
  const version = workspacePackage?.[1];
  if (!version) throw new Error("Cargo.toml [workspace.package] must define the product version");
  return version;
}

function assertWorkspaceVersion(packagePath: string): void {
  const contents = readFileSync(packagePath, "utf8");
  if (!/^version\.workspace\s*=\s*true$/m.test(contents)) {
    throw new Error(`${packagePath} must inherit version.workspace`);
  }
}

export function workspaceVersionPackageNames(): string[] {
  const result = runCapture("cargo", [
    "metadata",
    "--locked",
    "--no-deps",
    "--format-version",
    "1",
  ]);
  if (result.status !== 0) {
    throw new Error(`Cannot inspect Cargo workspace metadata:\n${result.stderr}`);
  }

  let value: unknown;
  try {
    value = JSON.parse(result.stdout) as unknown;
  } catch (error) {
    throw new Error(`Cannot parse Cargo workspace metadata: ${result.stdout}`, {
      cause: error,
    });
  }
  const parsed = cargoMetadataSchema.safeParse(value);
  if (!parsed.success) {
    throw new Error(`Invalid Cargo workspace metadata: ${z.prettifyError(parsed.error)}`, {
      cause: parsed.error,
    });
  }

  return parsed.data.packages
    .filter(({ manifest_path: manifestPath }) => {
      const contents = readFileSync(manifestPath, "utf8");
      return /^version\.workspace\s*=\s*true$/m.test(contents);
    })
    .map(({ name }) => name)
    .sort();
}

export function synchronizeCargoLockWorkspaceVersions(
  contents: string,
  version: string,
  packageNames = workspaceVersionPackageNames(),
): string {
  const sections = contents.split(/(?=^\[\[package\]\]\r?$)/m);
  for (const packageName of packageNames) {
    const matches = sections.filter((section) =>
      new RegExp(`^name = "${packageName}"\\r?$`, "m").test(section),
    );
    if (matches.length !== 1) {
      throw new Error(
        `Cargo.lock must contain exactly one ${packageName} package, found ${matches.length}`,
      );
    }
    const section = matches[0];
    if (!section) throw new Error(`Cargo.lock package ${packageName} disappeared`);
    const updated = section.replace(
      /^version = "[^"]+"(\r?)$/m,
      `version = "${version}"$1`,
    );
    if (updated === section && !new RegExp(`^version = "${version}"\\r?$`, "m").test(section)) {
      throw new Error(`Cargo.lock package ${packageName} has no version`);
    }
    sections[sections.indexOf(section)] = updated;
  }
  return sections.join("");
}

export function synchronizeWorkspaceCargoLock(version: string): void {
  const lockPath = join(workspaceDirectory, "Cargo.lock");
  const contents = readFileSync(lockPath, "utf8");
  const synchronized = synchronizeCargoLockWorkspaceVersions(contents, version);
  if (synchronized !== contents) writeFileSync(lockPath, synchronized);
}

export function validateReleaseConfiguration(tag?: string): ReleaseConfiguration {
  const version = workspaceVersion();
  const packageManifest = parsePackageManifest(sourcePackagePath);
  if (packageManifest.version !== version) {
    throw new Error(
      `Product version mismatch: Cargo workspace is ${version}, ${sourcePackagePath} is ${packageManifest.version}`,
    );
  }
  assertWorkspaceVersion(join(workspaceDirectory, "apps", "pi-cli", "Cargo.toml"));
  assertWorkspaceVersion(join(workspaceDirectory, "bindings", "pi-napi", "Cargo.toml"));

  if (tag && tag !== `v${version}`) {
    throw new Error(`Release tag ${tag} does not match product version v${version}`);
  }
  if (packageManifest.files.some((entry) => entry.includes("pi-napi"))) {
    throw new Error("The root npm source package must not embed platform NAPI artifacts");
  }

  const rustTargets = new Set(supportedNativeTargets.map((target) => target.rustTarget));
  const napiSuffixes = new Set(supportedNativeTargets.map((target) => target.napiSuffix));
  if (
    rustTargets.size !== supportedNativeTargets.length ||
    napiSuffixes.size !== supportedNativeTargets.length
  ) {
    throw new Error("Release targets must have unique Rust triples and NAPI suffixes");
  }
  for (const target of supportedNativeTargets) {
    if (!runnerByTarget[target.rustTarget]) {
      throw new Error(`Release target ${target.rustTarget} has no CI runner`);
    }
  }

  return { version, packageManifest };
}

export function releaseMatrix(): { include: ReleaseMatrixEntry[] } {
  validateReleaseConfiguration();
  return {
    include: supportedNativeTargets.map((target) => ({
      target: target.rustTarget,
      napiSuffix: target.napiSuffix,
      runner: runnerByTarget[target.rustTarget],
      container: containerByTarget[target.rustTarget],
    })),
  };
}
