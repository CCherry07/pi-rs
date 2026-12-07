import { spawn } from "node:child_process";
import { realpath } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

import { writeModelsCatalog, writePrioritySettings } from "../fixtures/model-catalog.mjs";
import { ScriptedTurnServer, completionFrames } from "../fixtures/provider-script.mjs";
import { readReleaseMetadataFiles } from "../fixtures/release-artifacts.mjs";
import { runOfflineEnvironmentChecks } from "./C12-01.mjs";

export const C12_02_VARIANTS = Object.freeze([
  "release-version-consistency",
  "release-artifact-consistency",
  "libc-consistency",
  "release-manifest-consistency",
  "offline-environment-restoration",
]);

const VARIANTS = new Set(C12_02_VARIANTS);
const OFFLINE_TEXT = "C12_02_OFFLINE_TURN_OK";

function spawnCapture(file, args, options = {}) {
  return new Promise((resolvePromise) => {
    const child = spawn(file, args, {
      cwd: options.cwd,
      env: options.env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      resolvePromise({ exitCode: 124, stdout, stderr: `${stderr}\nTIMEOUT` });
    }, options.timeout ?? 30_000);
    timer.unref?.();
    child.once("error", (error) => {
      clearTimeout(timer);
      resolvePromise({ exitCode: 1, stdout, stderr: String(error?.message ?? error) });
    });
    child.once("close", (code) => {
      clearTimeout(timer);
      resolvePromise({ exitCode: code ?? 1, stdout, stderr });
    });
  });
}

async function runNpmReleaseScript(repositoryRoot, scriptName) {
  const npmBin = process.platform === "win32" ? "npm.cmd" : "npm";
  return spawnCapture(npmBin, ["run", "--silent", scriptName], {
    cwd: resolve(repositoryRoot, "packages", "pi"),
    env: { ...process.env },
  });
}

function checkCargoLockAligned(cargoLockRaw, version) {
  const sections = cargoLockRaw.split(/(?=^\[\[package\]\]\r?$)/m);
  for (const name of ["pi-cli", "pi-napi", "pi-coding", "pi-sdk"]) {
    const match = sections.find((section) => new RegExp(`^name = "${name}"\\r?$`, "m").test(section));
    if (!match) return false;
    if (!new RegExp(`^version = "${version.replaceAll(".", "\\.")}"\\r?$`, "m").test(match)) {
      return false;
    }
  }
  return true;
}

export async function inspectReleaseConsistency({
  variantId,
  endpoint = "rust-node",
  repositoryRoot,
  legacyDir,
  nodeCli,
  nativeBinding,
  sandbox,
}) {
  if (!VARIANTS.has(variantId)) {
    throw new Error(`Unsupported C12-02 variant ${variantId}`);
  }
  const meta = await readReleaseMetadataFiles(repositoryRoot);

  if (variantId === "release-version-consistency") {
    const compatUrl = pathToFileURL(
      resolve(repositoryRoot, "packages", "pi", "dist", "src", "compat", "index.js"),
    ).href;
    const { VERSION: runtimeVersion } = await import(compatUrl);
    const canonicalVersion = meta.releasePleaseManifest["."];
    const cargoWorkspaceVersion = meta.cargoVersion;
    const npmPackageVersion = meta.packageJson.version;
    const npmLockVersion = meta.packageLock.version;
    const npmLockRootPackageVersion = meta.packageLock.packages?.[""]?.version ?? null;
    const cargoLockAligned =
      typeof canonicalVersion === "string" && checkCargoLockAligned(meta.cargoLockRaw, canonicalVersion);
    const releaseCheck = await runNpmReleaseScript(repositoryRoot, "release:check");
    const allVersionsMatch =
      typeof canonicalVersion === "string" &&
      canonicalVersion.length > 0 &&
      cargoWorkspaceVersion === canonicalVersion &&
      npmPackageVersion === canonicalVersion &&
      npmLockVersion === canonicalVersion &&
      npmLockRootPackageVersion === canonicalVersion &&
      runtimeVersion === canonicalVersion &&
      cargoLockAligned &&
      releaseCheck.exitCode === 0;

    return {
      canonicalVersion,
      cargoWorkspaceVersion,
      npmPackageVersion,
      npmLockVersion,
      npmLockRootPackageVersion,
      runtimeVersion,
      expectedTag: canonicalVersion ? `v${canonicalVersion}` : null,
      cargoLockAligned,
      releaseCheckExitCode: releaseCheck.exitCode,
      allVersionsMatch,
    };
  }

  if (variantId === "release-artifact-consistency") {
    const matrixRun = await runNpmReleaseScript(repositoryRoot, "release:matrix");
    if (matrixRun.exitCode !== 0) {
      throw new Error(`release:matrix failed: ${matrixRun.stderr}`);
    }
    const matrix = JSON.parse(matrixRun.stdout);
    const entries = Array.isArray(matrix.include) ? matrix.include : [];
    const targets = new Set(entries.map((entry) => entry.target));
    const suffixes = new Set(entries.map((entry) => entry.napiSuffix));
    const everyTargetHasRunner =
      entries.length > 0 && entries.every((entry) => typeof entry.runner === "string" && entry.runner.length > 0);
    const rootPackageExcludesNapiBinaries =
      Array.isArray(meta.packageJson.files) &&
      !meta.packageJson.files.some((entry) => String(entry).includes("pi-napi"));

    return {
      targetCount: entries.length,
      uniqueTargets: targets.size === entries.length && entries.length > 0,
      uniqueNapiSuffixes: suffixes.size === entries.length && entries.length > 0,
      everyTargetHasRunner,
      rootPackageExcludesNapiBinaries,
      targets: [...targets].sort(),
    };
  }

  if (variantId === "libc-consistency") {
    const matrixRun = await runNpmReleaseScript(repositoryRoot, "release:matrix");
    if (matrixRun.exitCode !== 0) {
      throw new Error(`release:matrix failed: ${matrixRun.stderr}`);
    }
    const matrix = JSON.parse(matrixRun.stdout);
    const entries = Array.isArray(matrix.include) ? matrix.include : [];
    const linuxEntries = entries.filter((entry) => String(entry.target).endsWith("unknown-linux-gnu"));
    const allLinuxTargetsUseBookwormContainer =
      linuxEntries.length > 0 &&
      linuxEntries.every((entry) => typeof entry.container === "string" && /bookworm/i.test(entry.container));
    const releaseWorkflowHonorsMatrixContainer =
      /container:\s*\$\{\{\s*matrix\.container\s*\|\|\s*''\s*\}\}/.test(meta.releaseWorkflowRaw);

    return {
      maximumLinuxGlibcVersion: "2.36",
      linuxTargetCount: linuxEntries.length,
      allLinuxTargetsUseBookwormContainer,
      releaseWorkflowHonorsMatrixContainer,
      linuxContainers: linuxEntries.map((entry) => ({
        target: entry.target,
        container: entry.container,
      })),
    };
  }

  if (variantId === "release-manifest-consistency") {
    const extraFiles = meta.releasePleaseConfig?.packages?.["."]?.["extra-files"] ?? [];
    const extraPaths = new Set(extraFiles.map((entry) => entry.path));
    const releasePleaseManagesExtraFiles =
      extraPaths.has("Cargo.toml") &&
      extraPaths.has("packages/pi/package.json") &&
      extraPaths.has("packages/pi/package-lock.json");
    const releasePleaseDispatchesReleaseWorkflow =
      /gh workflow run release\.yml/.test(meta.releasePleaseWorkflowRaw);
    const usesTrustedPublishingOidc =
      /id-token:\s*write/.test(meta.releaseWorkflowRaw) &&
      /environment:\s*npm-publish/.test(meta.releaseWorkflowRaw);
    const avoidsLongLivedNpmToken =
      !/NPM_TOKEN|NODE_AUTH_TOKEN/i.test(meta.releaseWorkflowRaw) &&
      !/NPM_TOKEN|NODE_AUTH_TOKEN/i.test(meta.releasePleaseWorkflowRaw);

    return {
      releasePleaseManagesExtraFiles,
      releasePleaseDispatchesReleaseWorkflow,
      usesTrustedPublishingOidc,
      avoidsLongLivedNpmToken,
    };
  }

  // offline-environment-restoration (dual: rust-node & legacy-node)
  const provider = await ScriptedTurnServer.start();
  try {
    await writeModelsCatalog(sandbox.agentDir, {
      fixture: {
        baseUrl: provider.baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [
          {
            id: "fixture-model",
            name: "Fixture Model",
            reasoning: false,
            contextWindow: 32_000,
            maxTokens: 1_024,
          },
        ],
      },
    });
    await writePrioritySettings(sandbox.agentDir, {
      defaultProvider: "fixture",
      defaultModel: "fixture-model",
    });

    provider.awaitRequest(0).then(
      () => provider.release(0, { frames: completionFrames([OFFLINE_TEXT]) }),
      () => {},
    );

    const cliScript =
      endpoint === "legacy-node"
        ? await realpath(join(legacyDir, "packages", "coding-agent", "dist", "cli.js"))
        : await realpath(nodeCli);
    const args = [cliScript, "--print", "--no-session", "--no-extensions", "--offline"];
    if (endpoint === "legacy-node") {
      args.push("--agent-dir", sandbox.agentDir);
    } else {
      args.push("--no-approve", "--no-mcp");
    }
    args.push("Confirm offline run.");

    const env =
      endpoint === "rust-node"
        ? { ...sandbox.env, PI_RS_NATIVE_BINDING: await realpath(nativeBinding) }
        : { ...sandbox.env };

    const runResult = await spawnCapture(process.execPath, args, {
      cwd: sandbox.cwd,
      env,
    });

    let hostEnvironmentRestored = true;
    if (endpoint === "rust-node") {
      const checks = await runOfflineEnvironmentChecks({ repositoryRoot });
      hostEnvironmentRestored =
        checks.restoredAfterSuccess &&
        checks.restoredAfterFailure &&
        checks.offlineOverlapRejected &&
        checks.onlineConcurrencyAllowed;
    }

    return {
      endpoint,
      exitCode: runResult.exitCode,
      offlineTurnCompleted: runResult.stdout.trim() === OFFLINE_TEXT,
      hostEnvironmentRestored,
      stdout: runResult.stdout.trim(),
      stderr: runResult.stderr.trim(),
    };
  } finally {
    await provider.close().catch(() => {});
  }
}

export async function prepareReleaseConsistency({ sandbox, registry, cell }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C12-02 variant ${cell.variantId}`);
  }
  const provider = await ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  await writeModelsCatalog(sandbox.agentDir, {
    fixture: {
      baseUrl: provider.baseUrl,
      api: "openai-completions",
      apiKey: "fixture-key",
      models: [
        {
          id: "fixture-model",
          name: "Fixture Model",
          reasoning: false,
          contextWindow: 32_000,
          maxTokens: 1_024,
        },
      ],
    },
  });
  await writePrioritySettings(sandbox.agentDir, {
    defaultProvider: "fixture",
    defaultModel: "fixture-model",
  });
  provider.awaitRequest(0).then(
    () => provider.release(0, { frames: completionFrames([OFFLINE_TEXT]) }),
    () => {},
  );

  const args = ["--no-session", "--no-extensions", "--offline"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  } else {
    args.push("--no-approve", "--no-mcp");
  }
  args.push(`Run C12-02 ${cell.variantId}.`);
  return { arguments: args };
}

export async function projectReleaseConsistency(result) {
  const stdout = String(result.stdout ?? "").trim();
  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    exitCode: result.outcome?.exitCode ?? null,
    offlineTurnCompleted: stdout === OFFLINE_TEXT,
  };
}

export const C12_02 = {
  id: "C12-02",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C12-02 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "print",
      normalizers: ["temp-paths", "timestamps"],
      projectorExport: "projectReleaseConsistency",
      prepareExport: "prepareReleaseConsistency",
      arguments: [],
    };
  },
};
