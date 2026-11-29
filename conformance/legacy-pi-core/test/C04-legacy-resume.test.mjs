import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, readdir, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { sha256File } from "../drivers/artifacts.mjs";
import { getProductDriverIdentity, runProductScenario } from "../drivers/product.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";

import {
  C04_04,
  prepareLegacyV1,
  prepareLegacyV2,
  prepareLegacyV3,
  projectLegacyResume,
} from "../scenarios/C04-04.mjs";

const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
let rustDriverPromise;

const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";

function cell(version, endpoint = "rust-standalone") {
  return {
    scenarioId: "C04-04",
    variantId: `legacy-v${version}-migration`,
    endpoint,
    platform,
    acceptanceKind: "dual",
  };
}

function records(result) {
  return result.stdout
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function response(output, id) {
  return output.find((record) => record.type === "response" && record.id === id);
}

async function rustDriver() {
  rustDriverPromise ??= (async () => {
    await execFileAsync("cargo", ["build", "--locked", "-p", "pi-cli"], {
      cwd: repositoryRoot,
    });
    const path = await realpath(join(repositoryRoot, "target", "debug", "pi"));
    return createRustStandaloneDriver({
      repositoryRoot,
      rustCli: { path, sha256: await sha256File(path) },
    });
  })();
  return rustDriverPromise;
}

async function runScenario(scenario, key) {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-product"),
    cellKey: key,
  });
  const registry = new ProcessRegistry();
  try {
    return {
      sandbox,
      result: await runProductScenario(await rustDriver(), scenario, sandbox, registry),
    };
  } catch (error) {
    await sandbox.dispose();
    throw error;
  } finally {
    await registry.closeAll("C04 product scenario complete").catch(() => {});
  }
}

async function runInteractiveScenario(scenario, key) {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-product"),
    cellKey: key,
  });
  const registry = new ProcessRegistry();
  try {
    const prepared = scenario.prepare === undefined
      ? {}
      : await scenario.prepare({ sandbox, registry });
    const input = prepared.stdin ?? scenario.stdin;
    const commands = input
      .toString("utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    const identity = getProductDriverIdentity(await rustDriver());
    const child = registry.spawn({
      command: identity.artifact.path,
      args: [
        "--mode",
        scenario.mode,
        ...(scenario.arguments ?? []),
        ...(prepared.arguments ?? []),
      ],
      cwd: sandbox.cwd,
      env: sandbox.env,
    });
    const stderr = [];
    child.stderr.on("data", (chunk) => stderr.push(Buffer.from(chunk)));
    const output = [];
    const lines = createInterface({ input: child.stdout });
    const iterator = lines[Symbol.asyncIterator]();
    for (const command of commands) {
      child.stdin.write(`${JSON.stringify(command)}\n`);
      while (true) {
        const next = await iterator.next();
        assert.equal(next.done, false, Buffer.concat(stderr).toString("utf8"));
        const record = JSON.parse(next.value);
        output.push(record);
        if (record.type === "response" && record.id === command.id) break;
      }
    }
    child.stdin.end();
    const [exitCode, signal] = await once(child, "close");
    assert.equal(exitCode, 0, Buffer.concat(stderr).toString("utf8"));
    assert.equal(signal, null);
    return { sandbox, output };
  } catch (error) {
    await sandbox.dispose();
    throw error;
  } finally {
    await registry.closeAll("C04 interactive product scenario complete").catch(() => {});
  }
}

test("C04-04 declares each reviewed legacy migration variant", () => {
  for (const version of [1, 2, 3]) {
    const scenario = C04_04.createScenario({ cell: cell(version) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, `prepareLegacyV${version}`);
    assert.equal(scenario.projectorExport, "projectLegacyResume");
    assert.equal(scenario.regressionReference, "crates/pi-rpc/tests/commands.rs");
    assert.deepEqual(scenario.normalizers, [
      "temp-paths",
      "generated-uuids",
      "timestamps",
    ]);
  }
});

test("C04-04 prepares byte-stable v1 v2 and v3 sources and a real RPC resume command", async () => {
  const directory = await mkdtemp(join(tmpdir(), "pi-c04-legacy-resume-"));
  try {
    for (const [version, prepare] of [
      [1, prepareLegacyV1],
      [2, prepareLegacyV2],
      [3, prepareLegacyV3],
    ]) {
      const prepared = await prepare({
        sandbox: { cwd: directory, sessionDir: directory, env: {} },
      });
      const [command, state] = prepared.stdin
        .toString("utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line));
      assert.equal(command.type, "switch_session");
      assert.equal(command.id, `legacy-v${version}`);
      assert.equal(state.type, "get_state");
      assert.equal(state.id, `state-v${version}`);
      const before = await readFile(command.sessionPath);
      const header = JSON.parse(before.toString("utf8").split("\n", 1)[0]);
      assert.equal(header.type, "session");
      assert.equal(header.version ?? 1, version);
      assert.deepEqual(await readFile(command.sessionPath), before);
    }
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("C04-04 resumes v1 v2 and v3 through the Rust standalone product", async () => {
  for (const [version, prepare] of [
    [1, prepareLegacyV1],
    [2, prepareLegacyV2],
    [3, prepareLegacyV3],
  ]) {
    let source;
    let sourceBytes;
    const scenario = {
      ...C04_04.createScenario({ cell: cell(version) }),
      prepare: async (context) => {
        const prepared = await prepare(context);
        const [command] = prepared.stdin.toString("utf8").trim().split("\n");
        source = JSON.parse(command).sessionPath;
        sourceBytes = await readFile(source);
        return prepared;
      },
    };
    const { sandbox, output } = await runInteractiveScenario(scenario, `legacy-v${version}`);
    try {
      const switched = response(output, `legacy-v${version}`);
      assert.equal(switched.success, true);
      assert.equal(switched.data.cancelled, false);
      const state = response(output, `state-v${version}`);
      assert.equal(state.success, true);
      const destination = resolve(state.data.sessionFile);
      assert.equal(dirname(destination), sandbox.sessionDir);
      assert.notEqual(destination, source);
      const header = JSON.parse((await readFile(destination, "utf8")).split("\n", 1)[0]);
      assert.equal(header.version, 4);
      assert.equal(header.id, state.data.sessionId);
      assert.equal(header.metadata.piCodingAgentImport.sourceVersion, version);
      assert.equal(header.metadata.piCodingAgentImport.sourceHeader.version ?? 1, version);
      assert.deepEqual(await readFile(source), sourceBytes);
      const notices = output.filter(
        (record) => record.type === "extension_ui_request" && record.method === "notify",
      );
      assert.equal(notices.length, 1);
      assert.equal(notices[0].notifyType, "info");
      assert.match(notices[0].message, new RegExp(`Legacy Pi v${version}`, "u"));
      assert.equal(notices[0].message.includes(source), true);
      assert.equal(notices[0].message.includes(destination), true);
    } finally {
      await sandbox.dispose();
    }
  }
});

test("C04-04 resumes native v4 directly without a migration notice", async () => {
  let source;
  const legacyScenario = {
    ...C04_04.createScenario({ cell: cell(3) }),
    prepare: async (context) => prepareLegacyV3(context),
  };
  const first = await runInteractiveScenario(legacyScenario, "native-v4-source");
  try {
    const migrated = response(first.output, "state-v3").data.sessionFile;
    source = resolve(migrated);
    const sourceBytes = await readFile(source);
    const scenario = {
      cell: cell(3),
      mode: "rpc",
      arguments: ["--session-dir", first.sandbox.sessionDir],
      environment: {},
      timeoutMs: 5_000,
      maxOutputBytes: 256 * 1024,
      stdin: [
        JSON.stringify({ type: "switch_session", id: "native-v4", sessionPath: source }),
        JSON.stringify({ type: "get_state", id: "native-state" }),
        "",
      ].join("\n"),
    };
    const resumed = await runInteractiveScenario(scenario, "native-v4-direct");
    try {
      const output = resumed.output;
      assert.equal(response(output, "native-v4").success, true);
      assert.equal(resolve(response(output, "native-state").data.sessionFile), source);
      assert.equal(
        output.some(
          (record) => record.type === "extension_ui_request" &&
            record.method === "notify" &&
            record.message.includes("Resumed Legacy Pi"),
        ),
        false,
      );
      assert.deepEqual(await readFile(source), sourceBytes);
    } finally {
      await resumed.sandbox.dispose();
    }
  } finally {
    await first.sandbox.dispose();
  }
});

test("C04-04 keeps the active product session when a legacy source is malformed", async () => {
  let source;
  let sourceBytes;
  let beforePaths;
  const scenario = {
    cell: cell(3),
    mode: "rpc",
    arguments: [],
    environment: {},
    timeoutMs: 5_000,
    maxOutputBytes: 256 * 1024,
    prepare: async ({ sandbox }) => {
      source = join(sandbox.cwd, "malformed-legacy.jsonl");
      sourceBytes = Buffer.from([
        JSON.stringify({
          type: "session",
          version: 3,
          id: "malformed-legacy",
          timestamp: "2025-01-01T00:00:00Z",
          cwd: sandbox.cwd,
        }),
        "{malformed",
        "",
      ].join("\n"));
      await writeFile(source, sourceBytes);
      beforePaths = await readdir(sandbox.sessionDir);
      return {
        arguments: ["--session-dir", sandbox.sessionDir],
        stdin: [
          JSON.stringify({ type: "get_state", id: "before" }),
          JSON.stringify({ type: "switch_session", id: "malformed", sessionPath: source }),
          JSON.stringify({ type: "get_state", id: "after" }),
          "",
        ].join("\n"),
      };
    },
  };
  const { sandbox, result } = await runScenario(scenario, "malformed-legacy");
  try {
    const output = records(result);
    assert.equal(response(output, "malformed").success, false);
    assert.equal(response(output, "after").success, true);
    assert.equal(response(output, "after").data.sessionId, response(output, "before").data.sessionId);
    assert.equal(response(output, "after").data.sessionFile, response(output, "before").data.sessionFile);
    assert.deepEqual(await readdir(sandbox.sessionDir), beforePaths);
    assert.deepEqual(await readFile(source), sourceBytes);
  } finally {
    await sandbox.dispose();
  }
});

test("C04-04 projects the RPC response and migration notice", () => {
  const projected = projectLegacyResume({
    outcome: { status: "exited", exitCode: 0 },
    stdout: [
      JSON.stringify({
        type: "extension_ui_request",
        id: "generated",
        method: "notify",
        message: "Resumed Legacy Pi v3 session from /source. The source remains unchanged; the active v4 copy is /managed/generated.jsonl.",
        notifyType: "info",
      }),
      JSON.stringify({
        type: "response",
        id: "legacy-v3",
        command: "switch_session",
        success: true,
        data: { cancelled: false },
      }),
      "",
    ].join("\n"),
  });

  assert.deepEqual(projected, {
    exited: true,
    resumed: true,
    notice: {
      level: "info",
      message: "Resumed Legacy Pi v3 session from /source. The source remains unchanged; the active v4 copy is /managed/generated.jsonl.",
    },
  });
});
