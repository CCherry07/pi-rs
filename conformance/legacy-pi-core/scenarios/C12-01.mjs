import { spawn } from "node:child_process";
import { realpath, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

import { sha256File } from "../drivers/artifacts.mjs";
import { writeModelsCatalog, writePrioritySettings } from "../fixtures/model-catalog.mjs";
import {
  ScriptedTurnServer,
  completionFrames,
  toolCallFrames,
} from "../fixtures/provider-script.mjs";
import {
  assertBindingContainedInRoot,
  currentPlatformNapiSuffix,
  writeHostProbeExtension,
} from "../fixtures/release-artifacts.mjs";

export const C12_01_VARIANTS = Object.freeze([
  "standalone-host-selection",
  "node-host-selection",
  "stale-binding",
  "explicit-extension-behavior",
]);

const VARIANTS = new Set(C12_01_VARIANTS);
const FINAL_TEXT = "C12_01_EXTENSION_DONE";

function execFileCapture(file, args, options = {}) {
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

async function setupProviderAndCatalog(sandbox, provider) {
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
}

export async function runStaleBindingChecks({
  repositoryRoot,
  nodeCli,
  nativeBinding,
  sandbox,
}) {
  const canonicalBinding = await realpath(nativeBinding);
  const bindingSha256 = await sha256File(canonicalBinding);

  // 1. Absent PI_RS_NATIVE_BINDING path fails fast.
  const missingPath = join(sandbox.tempDir, "does-not-exist.node");
  const missingRun = await execFileCapture(process.execPath, [nodeCli, "--version"], {
    cwd: sandbox.cwd,
    env: {
      ...sandbox.env,
      PI_RS_NATIVE_BINDING: missingPath,
    },
  });
  const missingOutput = `${missingRun.stdout}\n${missingRun.stderr}`;
  const missingOverrideRejected =
    missingRun.exitCode !== 0 && /PI_RS_NATIVE_BINDING does not exist/i.test(missingOutput);

  // 2. Wrong-target / corrupt native binding file fails before launch.
  const wrongTargetPath = join(sandbox.tempDir, "pi-napi.wrong-target.node");
  await writeFile(wrongTargetPath, "NOT_A_VALID_NATIVE_BINARY\n", "utf8");
  const wrongTargetRun = await execFileCapture(process.execPath, [nodeCli, "--version"], {
    cwd: sandbox.cwd,
    env: {
      ...sandbox.env,
      PI_RS_NATIVE_BINDING: wrongTargetPath,
    },
  });
  const wrongTargetOverrideRejected = wrongTargetRun.exitCode !== 0;

  // 3. External binding outside repositoryRoot is rejected by strict validation mode.
  let externalBindingRejectedInStrictMode = false;
  try {
    await assertBindingContainedInRoot(repositoryRoot, wrongTargetPath);
  } catch (error) {
    externalBindingRejectedInStrictMode = /escapes repository root/i.test(String(error?.message));
  }

  // 4. Explicit local binding succeeds cleanly under scrubbed PATH/HOME.
  const explicitRun = await execFileCapture(process.execPath, [nodeCli, "--version"], {
    cwd: sandbox.cwd,
    env: {
      ...sandbox.env,
      PI_RS_NATIVE_BINDING: canonicalBinding,
    },
  });

  return {
    missingOverrideRejected,
    wrongTargetOverrideRejected,
    externalBindingRejectedInStrictMode,
    explicitLocalBindingSucceeded: explicitRun.exitCode === 0 && explicitRun.stdout.trim().length > 0,
    selectedBindingSha256: bindingSha256,
    versionOutput: explicitRun.stdout.trim(),
  };
}

export async function runOfflineEnvironmentChecks({ repositoryRoot }) {
  const indexModuleUrl = pathToFileURL(
    resolve(repositoryRoot, "packages", "pi", "dist", "src", "index.js"),
  ).href;
  const { PiNodeHost } = await import(indexModuleUrl);

  const prevOffline = process.env.PI_OFFLINE;
  const prevSkip = process.env.PI_SKIP_VERSION_CHECK;
  try {
    delete process.env.PI_OFFLINE;
    delete process.env.PI_SKIP_VERSION_CHECK;

    // 1. Offline env restored after success.
    let seenOfflineDuringSuccess = false;
    const successHost = new PiNodeHost({
      arguments: ["--offline", "--version"],
      nativeBinding: {
        async runPi() {
          seenOfflineDuringSuccess =
            process.env.PI_OFFLINE === "1" && process.env.PI_SKIP_VERSION_CHECK === "1";
          return 0;
        },
        async runPiEval() {},
      },
    });
    await successHost.run();
    const restoredAfterSuccess =
      seenOfflineDuringSuccess &&
      process.env.PI_OFFLINE === undefined &&
      process.env.PI_SKIP_VERSION_CHECK === undefined;

    // 2. Offline env restored after failure.
    process.env.PI_OFFLINE = "custom-prior";
    let failedAsExpected = false;
    const failHost = new PiNodeHost({
      arguments: ["--offline", "--version"],
      nativeBinding: {
        async runPi() {
          throw new Error("simulated native failure");
        },
        async runPiEval() {},
      },
    });
    try {
      await failHost.run();
    } catch {
      failedAsExpected = true;
    }
    const restoredAfterFailure =
      failedAsExpected &&
      process.env.PI_OFFLINE === "custom-prior" &&
      process.env.PI_SKIP_VERSION_CHECK === undefined;
    delete process.env.PI_OFFLINE;

    // 3. Offline/other overlap is rejected while online/online concurrent runs succeed.
    let releaseOffline;
    const offlineGate = new Promise((r) => {
      releaseOffline = r;
    });
    let offlineEntered;
    const offlineStarted = new Promise((r) => {
      offlineEntered = r;
    });
    const activeOfflineHost = new PiNodeHost({
      arguments: ["--offline"],
      nativeBinding: {
        async runPi() {
          offlineEntered();
          await offlineGate;
          return 0;
        },
        async runPiEval() {},
      },
    });
    const offlinePromise = activeOfflineHost.run();
    await offlineStarted;

    let offlineOverlapRejected = false;
    const overlappingOnlineHost = new PiNodeHost({
      arguments: ["--version"],
      nativeBinding: {
        async runPi() {
          return 0;
        },
        async runPiEval() {},
      },
    });
    try {
      await overlappingOnlineHost.run();
    } catch (error) {
      offlineOverlapRejected = /cannot overlap offline/i.test(String(error?.message));
    }
    releaseOffline();
    await offlinePromise;

    // 4. Concurrent online + online runs are allowed.
    let activeOnline = 0;
    let peakOnline = 0;
    let releaseBoth;
    const bothGate = new Promise((r) => {
      releaseBoth = r;
    });
    let bothReady;
    const bothEntered = new Promise((r) => {
      bothReady = r;
    });
    const makeOnlineHost = () =>
      new PiNodeHost({
        arguments: ["--version"],
        nativeBinding: {
          async runPi() {
            activeOnline += 1;
            peakOnline = Math.max(peakOnline, activeOnline);
            if (activeOnline === 2) bothReady();
            await bothGate;
            activeOnline -= 1;
            return 0;
          },
          async runPiEval() {},
        },
      });
    const p1 = makeOnlineHost().run();
    const p2 = makeOnlineHost().run();
    await bothEntered;
    releaseBoth();
    await Promise.all([p1, p2]);
    const onlineConcurrencyAllowed = peakOnline === 2;

    return {
      restoredAfterSuccess,
      restoredAfterFailure,
      offlineOverlapRejected,
      onlineConcurrencyAllowed,
    };
  } finally {
    if (prevOffline === undefined) delete process.env.PI_OFFLINE;
    else process.env.PI_OFFLINE = prevOffline;
    if (prevSkip === undefined) delete process.env.PI_SKIP_VERSION_CHECK;
    else process.env.PI_SKIP_VERSION_CHECK = prevSkip;
  }
}

export async function inspectHostSelection({
  variantId,
  endpoint,
  repositoryRoot,
  legacyDir,
  rustCli,
  nodeCli,
  nativeBinding,
  sandbox,
}) {
  if (!VARIANTS.has(variantId)) {
    throw new Error(`Unsupported C12-01 variant ${variantId}`);
  }
  const canonicalRoot = await realpath(repositoryRoot);
  const canonicalRustCli = await realpath(rustCli);
  const canonicalNodeCli = await realpath(nodeCli);
  const canonicalBinding = await realpath(nativeBinding);

  if (variantId === "standalone-host-selection") {
    const extPath = await writeHostProbeExtension(sandbox.cwd);
    const versionRun = await execFileCapture(canonicalRustCli, ["--version"], {
      cwd: sandbox.cwd,
      env: sandbox.env,
    });
    const extRun = await execFileCapture(
      canonicalRustCli,
      ["--print", "--no-session", "--no-approve", "-e", extPath, "Run probe."],
      { cwd: sandbox.cwd, env: sandbox.env },
    );
    const combined = `${extRun.stdout}\n${extRun.stderr}`;
    return {
      requestedEntryPoint: "rust-standalone",
      resolvedCli: {
        canonicalPath: canonicalRustCli,
        sha256: await sha256File(canonicalRustCli),
      },
      sourceRoot: canonicalRoot,
      environmentOverride: null,
      extensionCapability: "native-only",
      scrubbedEnvIndependent: versionRun.exitCode === 0,
      jsExtensionRejected: extRun.exitCode !== 0,
      actionableNodeGuidance: /@pi-rs\/cli|node/i.test(combined),
      exitCode: extRun.exitCode,
      stderr: extRun.stderr.trim(),
    };
  }

  if (variantId === "node-host-selection") {
    const versionRun = await execFileCapture(process.execPath, [canonicalNodeCli, "--version"], {
      cwd: sandbox.cwd,
      env: {
        ...sandbox.env,
        PI_RS_NATIVE_BINDING: canonicalBinding,
      },
    });
    return {
      requestedEntryPoint: "rust-node",
      resolvedCli: {
        canonicalPath: canonicalNodeCli,
        sha256: await sha256File(canonicalNodeCli),
      },
      resolvedBinding: {
        canonicalPath: canonicalBinding,
        sha256: await sha256File(canonicalBinding),
        target: currentPlatformNapiSuffix(),
      },
      sourceRoot: canonicalRoot,
      environmentOverride: canonicalBinding,
      extensionCapability: "javascript-and-native",
      scrubbedEnvIndependent: versionRun.exitCode === 0,
      exitCode: versionRun.exitCode,
      versionOutput: versionRun.stdout.trim(),
    };
  }

  if (variantId === "stale-binding") {
    const stale = await runStaleBindingChecks({
      repositoryRoot: canonicalRoot,
      nodeCli: canonicalNodeCli,
      nativeBinding: canonicalBinding,
      sandbox,
    });
    const offline = await runOfflineEnvironmentChecks({ repositoryRoot: canonicalRoot });
    return {
      requestedEntryPoint: "rust-node",
      resolvedCli: {
        canonicalPath: canonicalNodeCli,
        sha256: await sha256File(canonicalNodeCli),
      },
      resolvedBinding: {
        canonicalPath: canonicalBinding,
        sha256: stale.selectedBindingSha256,
        target: currentPlatformNapiSuffix(),
      },
      sourceRoot: canonicalRoot,
      extensionCapability: "javascript-and-native",
      ...stale,
      ...offline,
      exitCode:
        stale.missingOverrideRejected &&
        stale.wrongTargetOverrideRejected &&
        stale.externalBindingRejectedInStrictMode &&
        stale.explicitLocalBindingSucceeded
          ? 0
          : 1,
    };
  }

  // explicit-extension-behavior (dual: rust-node & legacy-node)
  const provider = await ScriptedTurnServer.start();
  try {
    await setupProviderAndCatalog(sandbox, provider);
    const extPath = await writeHostProbeExtension(sandbox.cwd);

    provider.awaitRequest(0).then(
      () =>
        provider.release(0, {
          frames: toolCallFrames([{ id: "c12-probe-1", name: "c12_host_probe", arguments: {} }]),
        }),
      () => {},
    );
    provider.awaitRequest(1).then(
      () => provider.release(1, { frames: completionFrames([FINAL_TEXT]) }),
      () => {},
    );

    const cliScript =
      endpoint === "legacy-node"
        ? await realpath(join(legacyDir, "packages", "coding-agent", "dist", "cli.js"))
        : canonicalNodeCli;
    const args = [cliScript, "--print", "--no-session", "-e", extPath];
    if (endpoint === "legacy-node") {
      args.push("--agent-dir", sandbox.agentDir);
    } else {
      args.push("--no-approve", "--no-mcp");
    }
    args.push("Call c12_host_probe.");

    const env =
      endpoint === "rust-node"
        ? { ...sandbox.env, PI_RS_NATIVE_BINDING: canonicalBinding }
        : { ...sandbox.env };

    const runResult = await execFileCapture(process.execPath, args, {
      cwd: sandbox.cwd,
      env,
    });
    const secondReq = provider.history()[1];
    const reqBody = secondReq ? JSON.stringify(secondReq.body) : "";
    const toolExecuted = reqBody.includes("C12_HOST_EXTENSION_OK");
    return {
      requestedEntryPoint: endpoint,
      exitCode: runResult.exitCode,
      extensionLoaded: toolExecuted,
      toolExecuted,
      finalTextMatched: runResult.stdout.trim() === FINAL_TEXT,
      stdout: runResult.stdout.trim(),
      stderr: runResult.stderr.trim(),
    };
  } finally {
    await provider.close().catch(() => {});
  }
}

export async function prepareHostSelection({ sandbox, registry, cell }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C12-01 variant ${cell.variantId}`);
  }
  const extPath = await writeHostProbeExtension(sandbox.cwd);

  if (cell.variantId === "standalone-host-selection") {
    return {
      arguments: ["--no-session", "--no-approve", "-e", extPath, "Run probe."],
    };
  }

  const provider = await ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  await setupProviderAndCatalog(sandbox, provider);

  if (cell.variantId === "node-host-selection" || cell.variantId === "stale-binding") {
    provider.awaitRequest(0).then(
      () => provider.release(0, { frames: completionFrames([FINAL_TEXT]) }),
      () => {},
    );
    return {
      arguments: ["--no-session", "--no-approve", "--no-mcp", "Confirm host selection."],
    };
  }

  provider.awaitRequest(0).then(
    () =>
      provider.release(0, {
        frames: toolCallFrames([{ id: "c12-probe-1", name: "c12_host_probe", arguments: {} }]),
      }),
    () => {},
  );
  provider.awaitRequest(1).then(
    () => provider.release(1, { frames: completionFrames([FINAL_TEXT]) }),
    () => {},
  );

  const args = ["--no-session", "-e", extPath];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  } else {
    args.push("--no-approve", "--no-mcp");
  }
  args.push("Call c12_host_probe.");
  return { arguments: args };
}

export async function projectHostSelection(result, context = {}) {
  const variantId = context?.cell?.variantId ?? "explicit-extension-behavior";
  const stdout = String(result.stdout ?? "").trim();
  const stderr = String(result.stderr ?? "").trim();
  const combined = `${stdout}\n${stderr}`;
  if (variantId === "standalone-host-selection") {
    return {
      jsExtensionRejected: result.outcome?.exitCode !== 0,
      actionableNodeGuidance: /@pi-rs\/cli|node/i.test(combined),
    };
  }
  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    exitCode: result.outcome?.exitCode ?? null,
    finalTextMatched: stdout === FINAL_TEXT,
  };
}

export const C12_01 = {
  id: "C12-01",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C12-01 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "print",
      normalizers: ["temp-paths", "timestamps"],
      projectorExport: "projectHostSelection",
      prepareExport: "prepareHostSelection",
      arguments: [],
    };
  },
};
