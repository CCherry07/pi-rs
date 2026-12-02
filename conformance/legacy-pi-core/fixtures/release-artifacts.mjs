import { readFile, realpath, writeFile } from "node:fs/promises";
import { isAbsolute, join, relative, resolve, sep } from "node:path";

export function currentPlatformNapiSuffix() {
  if (process.platform === "darwin" && process.arch === "arm64") return "darwin-arm64";
  if (process.platform === "darwin" && process.arch === "x64") return "darwin-x64";
  if (process.platform === "linux" && process.arch === "arm64") return "linux-arm64-gnu";
  if (process.platform === "linux" && process.arch === "x64") return "linux-x64-gnu";
  if (process.platform === "win32" && process.arch === "arm64") return "win32-arm64-msvc";
  if (process.platform === "win32" && process.arch === "x64") return "win32-x64-msvc";
  throw new Error(`Unsupported platform ${process.platform}-${process.arch}`);
}

export function isPathContained(root, candidate) {
  const rel = relative(root, candidate);
  return rel === "" || (!isAbsolute(rel) && rel !== ".." && !rel.startsWith(`..${sep}`));
}

export async function assertBindingContainedInRoot(repositoryRoot, bindingPath) {
  const canonicalRoot = await realpath(repositoryRoot);
  const canonicalBinding = await realpath(bindingPath);
  if (!isPathContained(canonicalRoot, canonicalBinding)) {
    throw new Error(
      `Native binding ${canonicalBinding} escapes repository root ${canonicalRoot}`,
    );
  }
  return { canonicalRoot, canonicalBinding };
}

export async function writeHostProbeExtension(directory) {
  const filePath = join(directory, "c12-host-probe.ts");
  const source = [
    "export default function register(pi: any) {",
    "  pi.registerTool({",
    '    name: "c12_host_probe",',
    '    label: "C12 Host Probe",',
    '    description: "Deterministic host-selection probe tool",',
    '    parameters: { type: "object", properties: {} },',
    "    async execute() {",
    '      return { content: [{ type: "text", text: "C12_HOST_EXTENSION_OK" }], details: {} };',
    "    },",
    "  });",
    "}",
    "",
  ].join("\n");
  await writeFile(filePath, source, "utf8");
  return filePath;
}

export async function readReleaseMetadataFiles(repositoryRoot) {
  const root = resolve(repositoryRoot);
  const [
    releasePleaseManifestRaw,
    releasePleaseConfigRaw,
    cargoTomlRaw,
    cargoLockRaw,
    packageJsonRaw,
    packageLockRaw,
    releaseWorkflowRaw,
    releasePleaseWorkflowRaw,
  ] = await Promise.all([
    readFile(join(root, ".release-please-manifest.json"), "utf8"),
    readFile(join(root, "release-please-config.json"), "utf8"),
    readFile(join(root, "Cargo.toml"), "utf8"),
    readFile(join(root, "Cargo.lock"), "utf8"),
    readFile(join(root, "packages", "pi", "package.json"), "utf8"),
    readFile(join(root, "packages", "pi", "package-lock.json"), "utf8"),
    readFile(join(root, ".github", "workflows", "release.yml"), "utf8"),
    readFile(join(root, ".github", "workflows", "release-please.yml"), "utf8"),
  ]);

  const releasePleaseManifest = JSON.parse(releasePleaseManifestRaw);
  const releasePleaseConfig = JSON.parse(releasePleaseConfigRaw);
  const packageJson = JSON.parse(packageJsonRaw);
  const packageLock = JSON.parse(packageLockRaw);
  const cargoVersionMatch = cargoTomlRaw.match(
    /\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m,
  );

  return {
    root,
    releasePleaseManifest,
    releasePleaseConfig,
    cargoVersion: cargoVersionMatch?.[1] ?? null,
    cargoTomlRaw,
    cargoLockRaw,
    packageJson,
    packageLock,
    releaseWorkflowRaw,
    releasePleaseWorkflowRaw,
  };
}
