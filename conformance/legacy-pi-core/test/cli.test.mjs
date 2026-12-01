import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const cliPath = join(repositoryRoot, "scripts", "check-legacy-pi-core.mjs");

async function runCli(args) {
  try {
    const result = await execFileAsync(process.execPath, [cliPath, ...args], {
      cwd: repositoryRoot,
      encoding: "utf8",
    });
    return { code: 0, stdout: result.stdout, stderr: result.stderr };
  } catch (error) {
    return {
      code: typeof error.code === "number" ? error.code : 1,
      stdout: error.stdout ?? "",
      stderr: error.stderr ?? "",
    };
  }
}

test("validate succeeds on the canonical manifest without Legacy installed", async () => {
  const result = await runCli(["validate"]);
  assert.equal(result.code, 0, result.stderr);
  const summary = JSON.parse(result.stdout);
  assert.equal(summary.valid, true);
  assert.equal(summary.definitions, 47);
  assert.ok(summary.requiredCells > 0);
});

test("validate rejects a deliberately incomplete manifest fixture", async () => {
  const dir = await mkdtemp(join(tmpdir(), "pi-cli-validate-"));
  try {
    const manifest = JSON.parse(
      await readFile(join(repositoryRoot, "conformance/legacy-pi-core/manifest.json"), "utf8"),
    );
    manifest.scenarios.pop();
    const broken = join(dir, "broken-manifest.json");
    await writeFile(broken, JSON.stringify(manifest));
    const result = await runCli(["validate", "--manifest", broken]);
    assert.notEqual(result.code, 0);
    assert.match(result.stderr, /manifest|missing|definition/iu);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("check-legacy-pi-core rejects unknown subcommands, unknown groups, and missing artifacts", async () => {
  const unknownCmd = await runCli(["unknown-mode"]);
  assert.notEqual(unknownCmd.code, 0);

  const unknownGroup = await runCli([
    "formal",
    "--group",
    "C99",
    "--receipt-dir",
    join(tmpdir(), "pi-cli-unknown-group"),
  ]);
  assert.notEqual(unknownGroup.code, 0);
  assert.match(unknownGroup.stderr, /unknown group/iu);

  const missingArtifacts = await runCli([
    "formal",
    "--scenario",
    "C04-03",
    "--receipt-dir",
    join(tmpdir(), "pi-cli-missing-artifacts"),
  ]);
  assert.equal(missingArtifacts.code, 2);
  const blocked = JSON.parse(missingArtifacts.stdout);
  assert.equal(blocked.state, "Blocked");
});
