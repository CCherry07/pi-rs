import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  C04_04,
  prepareLegacyV1,
  prepareLegacyV2,
  prepareLegacyV3,
  projectLegacyResume,
} from "../scenarios/C04-04.mjs";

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
      const prepared = await prepare({ sandbox: { cwd: directory, env: {} } });
      const command = JSON.parse(prepared.stdin.toString("utf8").trim());
      assert.equal(command.type, "switch_session");
      assert.equal(command.id, `legacy-v${version}`);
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
