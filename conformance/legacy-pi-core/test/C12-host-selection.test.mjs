import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { access, mkdir, realpath, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { resolveArtifacts, sha256File } from "../drivers/artifacts.mjs";
import { createLegacyDriver } from "../drivers/legacy.mjs";
import { createRustNodeDriver } from "../drivers/rust-node.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import {
  C12_01,
  C12_01_VARIANTS,
  inspectHostSelection,
  prepareHostSelection,
  projectHostSelection,
  runOfflineEnvironmentChecks,
  runStaleBindingChecks,
} from "../scenarios/C12-01.mjs";

const execFileAsync = promisify(execFile);
const repositoryRoot = resolve(fileURLToPath(new URL("../../..", import.meta.url)));

function currentPlatformNapiSuffix() {
  if (process.platform === "darwin" && process.arch === "arm64") return "darwin-arm64";
  if (process.platform === "darwin" && process.arch === "x64") return "darwin-x64";
  if (process.platform === "linux" && process.arch === "arm64") return "linux-arm64-gnu";
  if (process.platform === "linux" && process.arch === "x64") return "linux-x64-gnu";
  if (process.platform === "win32" && process.arch === "arm64") return "win32-arm64-msvc";
  if (process.platform === "win32" && process.arch === "x64") return "win32-x64-msvc";
  throw new Error(`Unsupported platform ${process.platform}-${process.arch}`);
}

async function resolveLocalPaths() {
  const rustCliName = process.platform === "win32" ? "pi.exe" : "pi";
  const rustCliPath = join(repositoryRoot, "target", "debug", rustCliName);
  try {
    await access(rustCliPath);
  } catch {
    await execFileAsync("cargo", ["build", "--locked", "-p", "pi-cli"], { cwd: repositoryRoot });
  }
  const nodeCliPath = join(repositoryRoot, "packages", "pi", "dist", "bin", "pi.js");
  const nativeBindingPath = join(
    repositoryRoot,
    "packages",
    "pi",
    `pi-napi.${currentPlatformNapiSuffix()}.node`,
  );
  await access(nodeCliPath);
  await access(nativeBindingPath);
  return {
    rustCli: await realpath(rustCliPath),
    nodeCli: await realpath(nodeCliPath),
    nativeBinding: await realpath(nativeBindingPath),
  };
}

async function hasLegacyCheckout() {
  const legacyDir = join(repositoryRoot, "legacy", "pi");
  try {
    await access(join(legacyDir, "packages", "coding-agent", "dist", "cli.js"));
    return await realpath(legacyDir);
  } catch {
    return null;
  }
}

test("C12-01 declares all 4 required variants and createScenario contract", () => {
  assert.deepEqual([...C12_01_VARIANTS], [
    "standalone-host-selection",
    "node-host-selection",
    "stale-binding",
    "explicit-extension-behavior",
  ]);
  for (const variantId of C12_01_VARIANTS) {
    const endpoint =
      variantId === "standalone-host-selection" ? "rust-standalone" : "rust-node";
    const created = C12_01.createScenario({
      cell: {
        scenarioId: "C12-01",
        variantId,
        endpoint,
        platform: process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux",
        acceptanceKind: variantId === "explicit-extension-behavior" ? "dual" : "product-divergence",
      },
    });
    assert.equal(created.prepareExport, "prepareHostSelection");
    assert.equal(created.projectorExport, "projectHostSelection");
  }
});

test("C12-01 standalone-host-selection selects native CLI and rejects JS extensions with Node-host guidance", async () => {
  const paths = await resolveLocalPaths();
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c12-01"),
    cellKey: "standalone-host-selection",
  });
  try {
    const record = await inspectHostSelection({
      variantId: "standalone-host-selection",
      endpoint: "rust-standalone",
      repositoryRoot,
      rustCli: paths.rustCli,
      nodeCli: paths.nodeCli,
      nativeBinding: paths.nativeBinding,
      sandbox,
    });
    assert.equal(record.requestedEntryPoint, "rust-standalone");
    assert.equal(record.resolvedCli.canonicalPath, paths.rustCli);
    assert.equal(record.resolvedCli.sha256, await sha256File(paths.rustCli));
    assert.equal(record.sourceRoot, await realpath(repositoryRoot));
    assert.equal(record.extensionCapability, "native-only");
    assert.equal(record.jsExtensionRejected, true);
    assert.equal(record.actionableNodeGuidance, true);
    assert.equal(record.scrubbedEnvIndependent, true);
    assert.notEqual(record.exitCode, 0);
  } finally {
    await sandbox.dispose();
  }
});

test("C12-01 node-host-selection selects explicit local NAPI binding under scrubbed PATH and HOME", async () => {
  const paths = await resolveLocalPaths();
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c12-01"),
    cellKey: "node-host-selection",
  });
  try {
    const record = await inspectHostSelection({
      variantId: "node-host-selection",
      endpoint: "rust-node",
      repositoryRoot,
      rustCli: paths.rustCli,
      nodeCli: paths.nodeCli,
      nativeBinding: paths.nativeBinding,
      sandbox,
    });
    assert.equal(record.requestedEntryPoint, "rust-node");
    assert.equal(record.resolvedCli.canonicalPath, paths.nodeCli);
    assert.equal(record.resolvedCli.sha256, await sha256File(paths.nodeCli));
    assert.equal(record.resolvedBinding.canonicalPath, paths.nativeBinding);
    assert.equal(record.resolvedBinding.sha256, await sha256File(paths.nativeBinding));
    assert.equal(record.resolvedBinding.target, currentPlatformNapiSuffix());
    assert.equal(record.extensionCapability, "javascript-and-native");
    assert.equal(record.scrubbedEnvIndependent, true);
    assert.equal(record.exitCode, 0);
  } finally {
    await sandbox.dispose();
  }
});

test("C12-01 stale-binding rejects absent, wrong-target, and external bindings while verifying offline env restoration", async () => {
  const paths = await resolveLocalPaths();
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c12-01"),
    cellKey: "stale-binding",
  });
  try {
    const staleResult = await runStaleBindingChecks({
      repositoryRoot,
      nodeCli: paths.nodeCli,
      nativeBinding: paths.nativeBinding,
      sandbox,
    });
    assert.equal(staleResult.missingOverrideRejected, true);
    assert.equal(staleResult.wrongTargetOverrideRejected, true);
    assert.equal(staleResult.externalBindingRejectedInStrictMode, true);
    assert.equal(staleResult.explicitLocalBindingSucceeded, true);
    assert.equal(staleResult.selectedBindingSha256, await sha256File(paths.nativeBinding));

    const offlineResult = await runOfflineEnvironmentChecks({ repositoryRoot });
    assert.equal(offlineResult.restoredAfterSuccess, true);
    assert.equal(offlineResult.restoredAfterFailure, true);
    assert.equal(offlineResult.offlineOverlapRejected, true);
    assert.equal(offlineResult.onlineConcurrencyAllowed, true);
  } finally {
    await sandbox.dispose();
  }
});

test("C12-01 explicit-extension-behavior runs JS extension in Node host and matches pinned Legacy when present", async () => {
  const paths = await resolveLocalPaths();
  const legacyDir = await hasLegacyCheckout();
  const rustSandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c12-01"),
    cellKey: "explicit-extension-rust-node",
  });
  try {
    const rustRecord = await inspectHostSelection({
      variantId: "explicit-extension-behavior",
      endpoint: "rust-node",
      repositoryRoot,
      rustCli: paths.rustCli,
      nodeCli: paths.nodeCli,
      nativeBinding: paths.nativeBinding,
      sandbox: rustSandbox,
    });
    assert.equal(rustRecord.exitCode, 0, JSON.stringify(rustRecord, null, 2));
    assert.equal(rustRecord.extensionLoaded, true);
    assert.equal(rustRecord.toolExecuted, true);
    assert.equal(rustRecord.finalTextMatched, true);

    if (legacyDir) {
      const legacySandbox = await createScenarioSandbox({
        root: join(tmpdir(), "pi-c12-01"),
        cellKey: "explicit-extension-legacy-node",
      });
      try {
        const legacyRecord = await inspectHostSelection({
          variantId: "explicit-extension-behavior",
          endpoint: "legacy-node",
          repositoryRoot,
          legacyDir,
          rustCli: paths.rustCli,
          nodeCli: paths.nodeCli,
          nativeBinding: paths.nativeBinding,
          sandbox: legacySandbox,
        });
        assert.equal(legacyRecord.exitCode, 0, JSON.stringify(legacyRecord, null, 2));
        assert.equal(legacyRecord.extensionLoaded, true);
        assert.equal(legacyRecord.toolExecuted, true);
        assert.equal(legacyRecord.finalTextMatched, true);
        assert.deepEqual(
          {
            exitCode: rustRecord.exitCode,
            extensionLoaded: rustRecord.extensionLoaded,
            toolExecuted: rustRecord.toolExecuted,
            finalTextMatched: rustRecord.finalTextMatched,
          },
          {
            exitCode: legacyRecord.exitCode,
            extensionLoaded: legacyRecord.extensionLoaded,
            toolExecuted: legacyRecord.toolExecuted,
            finalTextMatched: legacyRecord.finalTextMatched,
          },
        );
      } finally {
        await legacySandbox.dispose();
      }
    }
  } finally {
    await rustSandbox.dispose();
  }
});
