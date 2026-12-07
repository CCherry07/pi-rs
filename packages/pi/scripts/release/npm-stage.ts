import {
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  currentNativeTarget,
  nativePackageName,
  supportedNativeTargets,
  type NativeTarget,
} from "../../src/shared/native-target.js";
import { validateReleaseConfiguration, type ReleaseConfiguration } from "./config.js";
import { releaseFileNames } from "./native-build.js";
import {
  npmDirectory,
  npmRegistry,
  option,
  packageDirectory,
  readFileNames,
  releaseDirectory,
  resolveWorkspacePath,
  run,
  runCapture,
  safeResetDirectory,
  stringArrayEquals,
  writeChecksumManifest,
  writeJson,
} from "./process.js";

function stagePlatformPackage(
  target: NativeTarget,
  configuration: ReleaseConfiguration,
  artifactsDirectory: string,
  destinationRoot: string,
): string {
  const destination = join(destinationRoot, target.napiSuffix);
  mkdirSync(destination, { recursive: true });
  const artifactName = `pi-napi.${target.napiSuffix}.node`;
  const sourceArtifact = join(artifactsDirectory, artifactName);
  if (!existsSync(sourceArtifact)) {
    throw new Error(`Missing NAPI release artifact for ${target.rustTarget}: ${sourceArtifact}`);
  }
  copyFileSync(sourceArtifact, join(destination, artifactName));

  const manifest: Record<string, unknown> = {
    name: nativePackageName(configuration.packageManifest.name, target),
    version: configuration.version,
    description: `Native binding for ${configuration.packageManifest.name} on ${target.napiSuffix}`,
    license: configuration.packageManifest.license ?? "MIT",
    repository: configuration.packageManifest.repository,
    os: [target.platform],
    cpu: [target.arch],
    main: `./${artifactName}`,
    files: [artifactName, "README.md"],
    publishConfig: { access: "public", registry: npmRegistry },
  };
  if (target.libc) manifest.libc = [target.libc];
  writeJson(join(destination, "package.json"), manifest);
  writeFileSync(
    join(destination, "README.md"),
    `# ${String(manifest.name)}\n\nPlatform binding for ${configuration.packageManifest.name}. ` +
      "Install the root package instead of depending on this package directly.\n",
  );
  return destination;
}

function stageRootPackage(
  configuration: ReleaseConfiguration,
  destinationRoot: string,
): string {
  const destination = join(destinationRoot, "root");
  mkdirSync(join(destination, "dist"), { recursive: true });
  const builtDirectory = join(packageDirectory, "dist");
  for (const child of ["bin", "src"] as const) {
    const source = join(builtDirectory, child);
    if (!existsSync(source)) throw new Error(`TypeScript build output does not exist: ${source}`);
    cpSync(source, join(destination, "dist", child), { recursive: true });
  }
  copyFileSync(join(packageDirectory, "README.md"), join(destination, "README.md"));
  for (const child of ["docs", "examples"]) {
    cpSync(join(packageDirectory, child), join(destination, child), { recursive: true });
  }

  const optionalDependencies = Object.fromEntries(
    supportedNativeTargets.map((target) => [
      nativePackageName(configuration.packageManifest.name, target),
      configuration.version,
    ]),
  );
  const manifest = {
    name: configuration.packageManifest.name,
    version: configuration.version,
    description: configuration.packageManifest.description,
    license: configuration.packageManifest.license ?? "MIT",
    repository: configuration.packageManifest.repository,
    type: configuration.packageManifest.type,
    bin: configuration.packageManifest.bin,
    files: ["dist/bin", "dist/src", "README.md", "docs", "examples"],
    exports: configuration.packageManifest.exports,
    dependencies: configuration.packageManifest.dependencies,
    optionalDependencies,
    engines: configuration.packageManifest.engines,
    publishConfig: { access: "public", registry: npmRegistry },
  };
  writeJson(join(destination, "package.json"), manifest);
  return destination;
}

function packStagedPackage(directory: string, tarballDirectory: string): void {
  run(
    "npm",
    ["pack", "--ignore-scripts", "--pack-destination", tarballDirectory],
    { cwd: directory },
  );
}

export function npmTarballName(name: string, version: string): string {
  const normalized = (name.startsWith("@") ? name.slice(1) : name).replaceAll("/", "-");
  return `${normalized}-${version}.tgz`;
}

export function npmTarballPath(directory: string, name: string, version: string): string {
  return join(directory, "packages", npmTarballName(name, version));
}

function smokeInstalledNpmPackage(
  configuration: ReleaseConfiguration,
  tarballDirectory: string,
): void {
  const target = currentNativeTarget();
  const rootTarball = join(
    tarballDirectory,
    npmTarballName(configuration.packageManifest.name, configuration.version),
  );
  const nativeTarball = join(
    tarballDirectory,
    npmTarballName(
      nativePackageName(configuration.packageManifest.name, target),
      configuration.version,
    ),
  );
  const installation = mkdtempSync(join(tmpdir(), `pi-npm-smoke-${target.napiSuffix}-`));
  try {
    run("npm", [
      "install",
      "--prefix",
      installation,
      "--ignore-scripts",
      "--no-package-lock",
      "--no-save",
      "--omit=optional",
      rootTarball,
      nativeTarball,
      `--registry=${npmRegistry}`,
    ]);
    const smoke = runCapture(
      "node",
      [
        "--input-type=module",
        "-e",
        'const { PiNodeHost } = await import("@pi-rs/cli"); await new PiNodeHost({ arguments: ["--version"] }).run();',
      ],
      { cwd: installation },
    );
    if (smoke.status !== 0 || !smoke.stdout.includes(configuration.version)) {
      throw new Error(`Installed npm package smoke failed:\n${smoke.stdout}${smoke.stderr}`);
    }
  } finally {
    rmSync(installation, { recursive: true, force: true });
  }
}

export function publishPackageDirectories(directory = npmDirectory): string[] {
  return [
    ...supportedNativeTargets.map((target) => join(directory, target.napiSuffix)),
    join(directory, "root"),
  ];
}

export function verifyNpmStaging(directory = npmDirectory): void {
  const configuration = validateReleaseConfiguration();
  const expectedPackages = new Map(
    supportedNativeTargets.map((target) => [
      nativePackageName(configuration.packageManifest.name, target),
      target,
    ]),
  );

  for (const target of supportedNativeTargets) {
    const packagePath = join(directory, target.napiSuffix, "package.json");
    const manifest = JSON.parse(readFileSync(packagePath, "utf8")) as Record<string, unknown>;
    if (manifest.name !== nativePackageName(configuration.packageManifest.name, target)) {
      throw new Error(`Unexpected platform package name in ${packagePath}`);
    }
    if (manifest.version !== configuration.version) {
      throw new Error(`Unexpected platform package version in ${packagePath}`);
    }
    if (!stringArrayEquals(manifest.os, [target.platform])) {
      throw new Error(`Unexpected npm os selector in ${packagePath}`);
    }
    if (!stringArrayEquals(manifest.cpu, [target.arch])) {
      throw new Error(`Unexpected npm cpu selector in ${packagePath}`);
    }
    const expectedLibc = "libc" in target ? [target.libc] : undefined;
    if (
      expectedLibc
        ? !stringArrayEquals(manifest.libc, expectedLibc)
        : manifest.libc !== undefined
    ) {
      throw new Error(`Unexpected npm libc selector in ${packagePath}`);
    }
    const artifact = join(directory, target.napiSuffix, `pi-napi.${target.napiSuffix}.node`);
    if (!existsSync(artifact)) throw new Error(`Platform package is missing ${artifact}`);
  }

  const rootPath = join(directory, "root", "package.json");
  const root = JSON.parse(readFileSync(rootPath, "utf8")) as Record<string, unknown>;
  const optionalDependencies = root.optionalDependencies;
  if (
    typeof optionalDependencies !== "object" ||
    optionalDependencies === null ||
    Array.isArray(optionalDependencies)
  ) {
    throw new Error(`Root package ${rootPath} has no optionalDependencies`);
  }
  const entries = Object.entries(optionalDependencies);
  if (entries.length !== expectedPackages.size) {
    throw new Error(`Root package ${rootPath} does not list every platform package`);
  }
  for (const [name, version] of entries) {
    if (!expectedPackages.has(name) || version !== configuration.version) {
      throw new Error(`Unexpected optional dependency ${name}@${String(version)}`);
    }
  }
}

export function assembleNpm(arguments_: string[]): void {
  const configuration = validateReleaseConfiguration(option(arguments_, "--tag"));
  const artifactsDirectory = resolveWorkspacePath(
    option(arguments_, "--artifacts"),
    releaseDirectory,
  );
  const destination = resolveWorkspacePath(option(arguments_, "--output"), npmDirectory);
  safeResetDirectory(destination);

  run("npm", ["run", "build"], { cwd: packageDirectory });
  for (const target of supportedNativeTargets) {
    stagePlatformPackage(target, configuration, artifactsDirectory, destination);
  }
  stageRootPackage(configuration, destination);
  verifyNpmStaging(destination);

  const tarballDirectory = join(destination, "packages");
  mkdirSync(tarballDirectory, { recursive: true });
  for (const packagePath of publishPackageDirectories(destination)) {
    packStagedPackage(packagePath, tarballDirectory);
  }
  const tarballs = readFileNames(tarballDirectory).filter((name) => name.endsWith(".tgz"));
  if (tarballs.length !== supportedNativeTargets.length + 1) {
    throw new Error(
      `Expected ${supportedNativeTargets.length + 1} npm tarballs, found ${tarballs.length}`,
    );
  }
  writeChecksumManifest(tarballDirectory, tarballs);
  writeChecksumManifest(artifactsDirectory, releaseFileNames(configuration.version));
  smokeInstalledNpmPackage(configuration, tarballDirectory);
  process.stdout.write(`Assembled npm release packages in ${destination}\n`);
}
