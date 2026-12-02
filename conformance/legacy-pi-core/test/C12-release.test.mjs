import assert from "node:assert/strict";
import { access, realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import {
  C12_02,
  C12_02_VARIANTS,
  inspectReleaseConsistency,
  prepareReleaseConsistency,
  projectReleaseConsistency,
} from "../scenarios/C12-02.mjs";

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

async function hasLegacyCheckout() {
  const legacyDir = join(repositoryRoot, "legacy", "pi");
  try {
    await access(join(legacyDir, "packages", "coding-agent", "dist", "cli.js"));
    return await realpath(legacyDir);
  } catch {
    return null;
  }
}

test("C12-02 declares all 5 required variants and createScenario contract", () => {
  assert.deepEqual([...C12_02_VARIANTS], [
    "release-version-consistency",
    "release-artifact-consistency",
    "libc-consistency",
    "release-manifest-consistency",
    "offline-environment-restoration",
  ]);
  for (const variantId of C12_02_VARIANTS) {
    const created = C12_02.createScenario({
      cell: {
        scenarioId: "C12-02",
        variantId,
        endpoint: "rust-node",
        platform: process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux",
        acceptanceKind: variantId === "offline-environment-restoration" ? "dual" : "product-divergence",
      },
    });
    assert.equal(created.prepareExport, "prepareReleaseConsistency");
    assert.equal(created.projectorExport, "projectReleaseConsistency");
  }
});

test("C12-02 release-version-consistency verifies unified canonical version across all owners", async () => {
  const result = await inspectReleaseConsistency({
    variantId: "release-version-consistency",
    repositoryRoot,
  });
  assert.equal(result.allVersionsMatch, true, JSON.stringify(result, null, 2));
  assert.equal(result.canonicalVersion, "2.0.0");
  assert.equal(result.cargoWorkspaceVersion, "2.0.0");
  assert.equal(result.npmPackageVersion, "2.0.0");
  assert.equal(result.npmLockVersion, "2.0.0");
  assert.equal(result.npmLockRootPackageVersion, "2.0.0");
  assert.equal(result.runtimeVersion, "2.0.0");
  assert.equal(result.expectedTag, "v2.0.0");
  assert.equal(result.cargoLockAligned, true);
});

test("C12-02 release-artifact-consistency verifies unique targets, runners, NAPI suffixes, and clean root package", async () => {
  const result = await inspectReleaseConsistency({
    variantId: "release-artifact-consistency",
    repositoryRoot,
  });
  assert.equal(result.uniqueTargets, true);
  assert.equal(result.uniqueNapiSuffixes, true);
  assert.equal(result.everyTargetHasRunner, true);
  assert.equal(result.rootPackageExcludesNapiBinaries, true);
  assert.equal(result.targetCount, 6);
});

test("C12-02 libc-consistency verifies Linux artifacts use glibc 2.36 Bookworm container", async () => {
  const result = await inspectReleaseConsistency({
    variantId: "libc-consistency",
    repositoryRoot,
  });
  assert.equal(result.maximumLinuxGlibcVersion, "2.36");
  assert.equal(result.allLinuxTargetsUseBookwormContainer, true);
  assert.equal(result.releaseWorkflowHonorsMatrixContainer, true);
  assert.equal(result.linuxTargetCount, 2);
});

test("C12-02 release-manifest-consistency verifies Release Please ownership and trusted publishing without long-lived npm token", async () => {
  const result = await inspectReleaseConsistency({
    variantId: "release-manifest-consistency",
    repositoryRoot,
  });
  assert.equal(result.releasePleaseManagesExtraFiles, true);
  assert.equal(result.releasePleaseDispatchesReleaseWorkflow, true);
  assert.equal(result.usesTrustedPublishingOidc, true);
  assert.equal(result.avoidsLongLivedNpmToken, true);
});

test("C12-02 offline-environment-restoration runs cleanly under --offline on rust-node and pinned legacy-node", async () => {
  const nodeCli = await realpath(join(repositoryRoot, "packages", "pi", "dist", "bin", "pi.js"));
  const nativeBinding = await realpath(
    join(repositoryRoot, "packages", "pi", `pi-napi.${currentPlatformNapiSuffix()}.node`),
  );
  const legacyDir = await hasLegacyCheckout();

  const rustSandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c12-02"),
    cellKey: "offline-env-rust-node",
  });
  try {
    const rustResult = await inspectReleaseConsistency({
      variantId: "offline-environment-restoration",
      endpoint: "rust-node",
      repositoryRoot,
      nodeCli,
      nativeBinding,
      sandbox: rustSandbox,
    });
    assert.equal(rustResult.exitCode, 0, JSON.stringify(rustResult, null, 2));
    assert.equal(rustResult.offlineTurnCompleted, true);
    assert.equal(rustResult.hostEnvironmentRestored, true);

    if (legacyDir) {
      const legacySandbox = await createScenarioSandbox({
        root: join(tmpdir(), "pi-c12-02"),
        cellKey: "offline-env-legacy-node",
      });
      try {
        const legacyResult = await inspectReleaseConsistency({
          variantId: "offline-environment-restoration",
          endpoint: "legacy-node",
          repositoryRoot,
          legacyDir,
          nodeCli,
          nativeBinding,
          sandbox: legacySandbox,
        });
        assert.equal(legacyResult.exitCode, 0, JSON.stringify(legacyResult, null, 2));
        assert.equal(legacyResult.offlineTurnCompleted, true);
        assert.equal(legacyResult.hostEnvironmentRestored, true);
        assert.deepEqual(
          {
            exitCode: rustResult.exitCode,
            offlineTurnCompleted: rustResult.offlineTurnCompleted,
            hostEnvironmentRestored: rustResult.hostEnvironmentRestored,
          },
          {
            exitCode: legacyResult.exitCode,
            offlineTurnCompleted: legacyResult.offlineTurnCompleted,
            hostEnvironmentRestored: legacyResult.hostEnvironmentRestored,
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
