import { writeFile } from "node:fs/promises";
import { join } from "node:path";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
]);

function legacyFixture(version, cwd) {
  const header = {
    type: "session",
    ...(version === 1 ? {} : { version }),
    id: `legacy-resume-v${version}`,
    timestamp: "2025-01-01T00:00:00Z",
    cwd,
  };
  const message = version === 1
    ? {
        type: "message",
        timestamp: "2025-01-01T00:00:01Z",
        message: { role: "user", content: `legacy v${version}`, timestamp: 1 },
      }
    : {
        type: "message",
        id: "legacy-message",
        parentId: null,
        timestamp: "2025-01-01T00:00:01Z",
        message: { role: "user", content: `legacy v${version}`, timestamp: 1 },
      };
  return `${JSON.stringify(header)}\n${JSON.stringify(message)}\n`;
}

function prepareLegacy(version) {
  return async ({ sandbox }) => {
    const source = join(sandbox.cwd, `legacy-v${version}.jsonl`);
    await writeFile(source, legacyFixture(version, sandbox.cwd));
    return {
      arguments: ["--session-dir", sandbox.sessionDir],
      stdin: Buffer.from([
        JSON.stringify({
          type: "switch_session",
          id: `legacy-v${version}`,
          sessionPath: source,
        }),
        JSON.stringify({
          type: "get_state",
          id: `state-v${version}`,
        }),
        "",
      ].join("\n")),
    };
  };
}

export const prepareLegacyV1 = prepareLegacy(1);
export const prepareLegacyV2 = prepareLegacy(2);
export const prepareLegacyV3 = prepareLegacy(3);

export function projectLegacyResume(result) {
  const records = String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
  const response = records.find(
    (record) => record.type === "response" && record.command === "switch_session",
  );
  const notice = records.find(
    (record) => record.type === "extension_ui_request" && record.method === "notify",
  );
  return {
    exited: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    resumed: response?.success === true && response?.data?.cancelled === false,
    notice: notice === undefined
      ? null
      : {
          level: notice.notifyType,
          message: notice.message,
        },
  };
}

const versions = Object.freeze({
  "legacy-v1-migration": 1,
  "legacy-v2-migration": 2,
  "legacy-v3-migration": 3,
});

export const C04_04 = {
  createScenario({ cell }) {
    const version = versions[cell.variantId];
    if (version === undefined) {
      throw new Error(`Unsupported C04-04 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 5_000,
      maxOutputBytes: 256 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "legacy resume response, migration notice, and clean process exit",
      },
      regressionReference: "crates/pi-rpc/tests/commands.rs",
      prepareExport: `prepareLegacyV${version}`,
      projectorExport: "projectLegacyResume",
    };
  },
};
