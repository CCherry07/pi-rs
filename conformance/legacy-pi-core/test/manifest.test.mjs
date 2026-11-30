import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import test from "node:test";
import { isDeepStrictEqual } from "node:util";
import { fileURLToPath } from "node:url";

import {
  LEGACY_ORACLE_COMMIT,
  expandRequiredCells,
  loadManifest,
  validateManifest,
} from "../drivers/manifest.mjs";

const testDirectory = dirname(fileURLToPath(import.meta.url));
const manifestPath = resolve(testDirectory, "../manifest.json");
const schemaPath = resolve(testDirectory, "../schemas/manifest.schema.json");

const expectedIdsC01ThroughC12 = [
  "C01-01",
  "C01-02",
  "C01-03",
  "C01-04",
  "C02-01",
  "C02-02",
  "C02-03",
  "C02-04",
  "C03-01",
  "C03-02",
  "C03-03",
  "C03-04",
  "C04-01",
  "C04-02",
  "C04-03",
  "C04-05",
  "C04-06",
  "C05-01",
  "C05-02",
  "C05-03",
  "C05-04",
  "C06-01",
  "C06-02",
  "C06-03",
  "C07-01",
  "C07-02",
  "C07-03",
  "C07-04",
  "C07-05",
  "C08-01",
  "C08-02",
  "C08-03",
  "C08-04",
  "C08-05",
  "C08-06",
  "C08-07",
  "C09-01",
  "C09-02",
  "C09-03",
  "C10-01",
  "C10-02",
  "C10-03",
  "C11-01",
  "C11-02",
  "C11-03",
  "C12-01",
  "C12-02",
];

const expectedVariants = {
  "C01-01": ["clean-isolated-launch"],
  "C01-02": ["trusted-project-precedence", "remembered-trust"],
  "C01-03": ["rejected-project-isolation", "untrusted-project-isolation"],
  "C01-04": [
    "no-extensions",
    "no-mcp",
    "no-tools",
    "offline",
    "malformed-optional-config",
  ],
  "C02-01": ["text-stream", "terminal-metadata"],
  "C02-02": ["serial-tool-continuation", "parallel-tool-continuation"],
  "C02-03": ["transient-provider-failure", "permanent-provider-failure", "bounded-retry"],
  "C02-04": ["pre-header-cancellation", "mid-stream-cancellation", "context-overflow"],
  "C03-01": [
    "filesystem-mutation",
    "relative-path",
    "parent-relative-path",
    "home-relative-path",
    "absolute-path",
  ],
  "C03-02": ["search-ordering", "search-context", "search-truncation"],
  "C03-03": [
    "shell-stream",
    "shell-exit",
    "shell-timeout",
    "shell-cancel",
    "descendant-cleanup",
    "powershell",
  ],
  "C03-04": ["image-input", "tool-result-image-normalization"],
  "C04-01": ["lazy-materialization"],
  "C04-02": ["interrupted-assistant-repair", "interrupted-tool-pair-repair"],
  "C04-03": ["native-v4-reopen"],
  "C04-05": [
    "new-session",
    "resume-session",
    "fork-before-entry",
    "fork-at-entry",
    "tree-navigation",
    "labels",
    "session-naming",
  ],
  "C04-06": [
    "manual-compaction",
    "automatic-compaction",
    "branch-summary",
    "queue-ordering",
    "abort-retains-queued-work",
    "retry-recovery",
  ],
  "C05-01": ["explicit-request", "restorable-session", "catalog-default", "runtime-fallback"],
  "C05-02": ["models-json-custom-routing", "environment-fake-credentials", "stored-fake-credentials"],
  "C05-03": [
    "model-selection-persistence",
    "thinking-selection-persistence",
    "tool-selection-persistence",
  ],
  "C05-04": [
    "fake-oauth",
    "anthropic-messages",
    "openai-chat-completions",
    "openai-responses",
    "google-generate-content",
    "aws-bedrock-eventstream",
  ],
  "C06-01": ["default-prompt", "restricted-tool-prompt", "custom-prompt", "appended-prompt", "forced-prompt"],
  "C06-02": ["context-precedence", "multi-directory-context", "project-trust-context"],
  "C06-03": [
    "skill-discovery",
    "template-discovery",
    "collision-diagnostics",
    "invocation",
    "reload-rerendering",
  ],
  "C07-01": [
    "extension-load",
    "tool-hook",
    "command-hook",
    "agent-hook",
    "session-hook",
    "standalone-native-operation",
    "standalone-js-rejection",
  ],
  "C07-02": ["input-patch", "tool-result-patch", "custom-entry", "custom-message", "provider-registration"],
  "C07-03": ["node-hosted-ui-dialog", "node-hosted-ui-widget"],
  "C07-04": ["reload-success", "reload-rollback", "stale-context-retirement"],
  "C07-05": ["rpc-eof-callback-cleanup", "process-exit-callback-cleanup", "secret-safe-diagnostics"],
  "C08-01": ["configured-stdio", "configured-http-json", "configured-http-sse", "path-semantics", "caller-headers"],
  "C08-02": ["partial-startup", "exposure-policy", "schema-projection"],
  "C08-03": ["protocol-authority", "session-authority", "resume-authority", "cancellation-authority"],
  "C08-04": ["safe-resource-retry", "no-tool-replay"],
  "C08-05": ["expired-session-replacement", "lazy-reconnect", "explicit-reconnect", "shutdown-cleanup"],
  "C08-06": ["oauth-storage", "oauth-login", "oauth-logout", "oauth-refresh", "oauth-crash-interoperability"],
  "C08-07": ["dynamic-registration", "configured-precedence", "scope-isolation", "observer-retirement"],
  "C09-01": ["print-final-output", "print-error-output"],
  "C09-02": ["ndjson-ordering", "ndjson-terminal-fields"],
  "C09-03": [
    "rpc-command",
    "rpc-correlation",
    "rpc-queue",
    "rpc-dialog",
    "rpc-cancel",
    "rpc-eof",
    "rpc-signal",
    "rpc-backpressure",
    "acp-stable-v1-setup",
    "acp-transient-mcp",
    "acp-permission-prompt",
    "acp-cancellation",
    "acp-cleanup",
  ],
  "C10-01": ["fullscreen", "main-screen", "semantic-transcript-layout"],
  "C10-02": [
    "unicode-input",
    "ime-input",
    "history",
    "completion",
    "selectors",
    "queue-preview",
    "scroll",
    "selection",
    "copy",
  ],
  "C10-03": [
    "node-hosted-extension-ui",
    "standalone-native-ui",
    "standalone-js-rejection",
    "resize",
    "suspend",
    "signal",
    "terminal-restoration",
    "windows-non-pty-input-exit-restore",
  ],
  "C11-01": ["failed-preparation-rollback", "concurrent-transition-rollback"],
  "C11-02": ["manager-close", "slot-close", "tree-close", "in-flight-close", "activated-unpublished-candidate"],
  "C11-03": ["dynamic-mutation-interleaving", "complete-resource-cleanup"],
  "C12-01": ["standalone-host-selection", "node-host-selection", "stale-binding", "explicit-extension-behavior"],
  "C12-02": [
    "release-version-consistency",
    "release-artifact-consistency",
    "libc-consistency",
    "release-manifest-consistency",
    "offline-environment-restoration",
  ],
};

const LEGACY = "legacy-node";
const STANDALONE = "rust-standalone";
const NODE = "rust-node";
const ACP = "rust-acp";
const DUAL_ENDPOINTS = [LEGACY, STANDALONE, NODE];

function declaration(variantIds, endpoints, platforms, acceptanceKind = "dual") {
  return { variantIds, endpoints, platforms, acceptanceKind };
}

function allVariants(scenarioId) {
  return expectedVariants[scenarioId];
}

const expectedCoverage = Object.fromEntries(
  expectedIdsC01ThroughC12.map((scenarioId) => [
    scenarioId,
    [declaration(allVariants(scenarioId), DUAL_ENDPOINTS, ["linux"])],
  ]),
);

for (const scenarioId of ["C01-01", "C01-02", "C01-03", "C01-04", "C03-01", "C03-02", "C03-03", "C03-04", "C04-01", "C04-02", "C04-03", "C04-05", "C04-06"]) {
  expectedCoverage[scenarioId][0].platforms.push("macos");
}

expectedCoverage["C03-01"].push(declaration(allVariants("C03-01"), DUAL_ENDPOINTS, ["windows"]));
expectedCoverage["C03-03"] = [
  declaration(
    allVariants("C03-03").filter((variantId) => variantId !== "powershell"),
    DUAL_ENDPOINTS,
    ["linux", "macos"],
  ),
  declaration(["powershell"], DUAL_ENDPOINTS, ["windows"]),
];
expectedCoverage["C05-02"].push(declaration(allVariants("C05-02"), DUAL_ENDPOINTS, ["macos", "windows"]));
expectedCoverage["C05-04"].push(declaration(["fake-oauth"], DUAL_ENDPOINTS, ["macos"]));
expectedCoverage["C06-02"].push(declaration(allVariants("C06-02"), DUAL_ENDPOINTS, ["macos"]));
expectedCoverage["C06-03"].push(declaration(allVariants("C06-03"), DUAL_ENDPOINTS, ["macos"]));

for (const scenarioId of ["C07-01", "C07-02", "C07-03", "C07-04", "C07-05"]) {
  expectedCoverage[scenarioId] = [
    declaration(
      allVariants(scenarioId).filter((variantId) => !variantId.startsWith("standalone-")),
      [LEGACY, NODE],
      ["linux", "macos"],
    ),
  ];
}
expectedCoverage["C07-01"].push(
  declaration(
    ["standalone-native-operation"],
    [STANDALONE],
    ["linux", "macos"],
    "product-divergence",
  ),
  declaration(["standalone-js-rejection"], [STANDALONE], ["linux", "macos", "windows"], "product-divergence"),
  declaration(["extension-load"], [LEGACY, NODE], ["windows"]),
);
expectedCoverage["C07-05"].push(declaration(["process-exit-callback-cleanup"], [LEGACY, NODE], ["windows"]));

expectedCoverage["C08-07"] = [declaration(allVariants("C08-07"), [LEGACY, NODE], ["linux"])];
expectedCoverage["C08-01"].push(
  declaration(["configured-stdio"], DUAL_ENDPOINTS, ["macos"]),
  declaration(["configured-stdio", "path-semantics", "caller-headers"], DUAL_ENDPOINTS, ["windows"]),
);
expectedCoverage["C08-02"].push(declaration(["partial-startup"], DUAL_ENDPOINTS, ["macos"]));
expectedCoverage["C08-05"].push(declaration(["shutdown-cleanup"], DUAL_ENDPOINTS, ["macos"]));

const acpVariants = expectedVariants["C09-03"].filter((variantId) => variantId.startsWith("acp-"));
const rpcVariants = expectedVariants["C09-03"].filter((variantId) => variantId.startsWith("rpc-"));
expectedCoverage["C09-03"] = [
  declaration(rpcVariants, DUAL_ENDPOINTS, ["linux"]),
  declaration(acpVariants, [ACP], ["linux"], "product-divergence"),
  declaration(["rpc-signal", "rpc-backpressure"], DUAL_ENDPOINTS, ["macos"]),
  declaration(["rpc-cancel", "rpc-eof"], DUAL_ENDPOINTS, ["windows"]),
];

expectedCoverage["C10-01"] = [declaration(allVariants("C10-01"), DUAL_ENDPOINTS, ["linux", "macos"])];
expectedCoverage["C10-02"] = [declaration(allVariants("C10-02"), DUAL_ENDPOINTS, ["linux", "macos"])];
expectedCoverage["C10-03"] = [
  declaration(["node-hosted-extension-ui"], [LEGACY, NODE], ["linux", "macos"]),
  declaration(["standalone-native-ui"], [STANDALONE], ["linux", "macos"], "product-divergence"),
  declaration(["standalone-js-rejection"], [STANDALONE], ["linux", "macos", "windows"], "product-divergence"),
  declaration(["resize", "suspend", "signal", "terminal-restoration"], DUAL_ENDPOINTS, ["linux", "macos"]),
  declaration(["windows-non-pty-input-exit-restore"], DUAL_ENDPOINTS, ["windows"]),
];

expectedCoverage["C11-01"] = [
  declaration(["failed-preparation-rollback"], DUAL_ENDPOINTS, ["linux"]),
  declaration(["concurrent-transition-rollback"], [LEGACY, NODE], ["linux"]),
  declaration(["concurrent-transition-rollback"], [STANDALONE], ["linux"], "product-divergence"),
];
expectedCoverage["C11-02"] = [
  declaration(["manager-close"], DUAL_ENDPOINTS, ["linux", "macos"]),
  declaration(
    ["slot-close", "tree-close", "in-flight-close", "activated-unpublished-candidate"],
    [STANDALONE, NODE],
    ["linux", "macos"],
    "product-divergence",
  ),
];
expectedCoverage["C11-03"] = [
  declaration(allVariants("C11-03"), [LEGACY, NODE], ["linux"]),
  declaration(allVariants("C11-03"), [STANDALONE], ["linux"], "product-divergence"),
  declaration(["complete-resource-cleanup"], [LEGACY, NODE], ["macos"]),
  declaration(["complete-resource-cleanup"], [STANDALONE], ["macos"], "product-divergence"),
];

expectedCoverage["C12-01"] = [
  declaration(["standalone-host-selection"], [STANDALONE], ["linux", "macos", "windows"], "product-divergence"),
  declaration(["node-host-selection", "stale-binding"], [NODE], ["linux", "macos", "windows"], "product-divergence"),
  declaration(["explicit-extension-behavior"], [LEGACY, NODE], ["linux", "macos", "windows"]),
];
expectedCoverage["C12-02"] = [
  declaration(
    ["release-version-consistency", "release-artifact-consistency", "libc-consistency", "release-manifest-consistency"],
    [STANDALONE, NODE],
    ["linux", "macos", "windows"],
    "product-divergence",
  ),
  declaration(["offline-environment-restoration"], [LEGACY, NODE], ["linux", "macos", "windows"]),
];

function cellKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform].join("/");
}

function expandExpectedCoverage() {
  const cells = [];
  for (const scenarioId of expectedIdsC01ThroughC12) {
    for (const cellDeclaration of expectedCoverage[scenarioId]) {
      for (const variantId of cellDeclaration.variantIds) {
        for (const endpoint of cellDeclaration.endpoints) {
          for (const platform of cellDeclaration.platforms) {
            cells.push({
              scenarioId,
              variantId,
              endpoint,
              platform,
              acceptanceKind: cellDeclaration.acceptanceKind,
            });
          }
        }
      }
    }
  }
  return cells;
}

function clone(value) {
  return structuredClone(value);
}

function standardSchemaAssertsMatrix(schema, manifest) {
  const scenarioArraySchema = schema.properties.scenarios;
  if (scenarioArraySchema.items !== false) return false;
  if (!Array.isArray(scenarioArraySchema.prefixItems)) return false;
  if (scenarioArraySchema.prefixItems.length !== manifest.scenarios.length) return false;
  if (scenarioArraySchema.minItems !== manifest.scenarios.length) return false;
  if (scenarioArraySchema.maxItems !== manifest.scenarios.length) return false;

  return scenarioArraySchema.prefixItems.every((scenarioSchema, scenarioIndex) => {
    const scenario = manifest.scenarios[scenarioIndex];
    const properties = scenarioSchema.properties;
    const variantSchema = properties?.variants;

    if (properties?.id?.const !== scenario.id) return false;
    if (properties?.group?.const !== scenario.group) return false;
    if (properties?.contract?.const !== scenario.contract) return false;
    if (!isDeepStrictEqual(properties?.cells?.const, scenario.cells)) return false;
    if (variantSchema?.items !== false) return false;
    if (!Array.isArray(variantSchema?.prefixItems)) return false;
    if (variantSchema.prefixItems.length !== scenario.variants.length) return false;
    if (variantSchema.minItems !== scenario.variants.length) return false;
    if (variantSchema.maxItems !== scenario.variants.length) return false;

    return variantSchema.prefixItems.every(
      (itemSchema, variantIndex) =>
        itemSchema.properties?.id?.const === scenario.variants[variantIndex].id,
    );
  });
}

async function loadedManifest() {
  return loadManifest(manifestPath);
}

test("v1 manifest pins the oracle and exactly 47 definitions", async () => {
  const manifest = await loadedManifest();
  assert.equal(LEGACY_ORACLE_COMMIT, "2126569de40d5595dd3f41f7af126001f04c1de0");
  assert.equal(manifest.legacy.commit, "2126569de40d5595dd3f41f7af126001f04c1de0");
  assert.deepEqual(manifest.normalizers, [
    "temp-paths",
    "generated-uuids",
    "timestamps",
    "loopback-ports",
  ]);
  assert.equal(manifest.scenarios.length, 47);
  assert.deepEqual(manifest.scenarios.map(({ id }) => id), expectedIdsC01ThroughC12);
});

test("v1 manifest transcribes every mandatory named variant", async () => {
  const manifest = await loadedManifest();
  assert.deepEqual(
    Object.fromEntries(
      manifest.scenarios.map((scenario) => [
        scenario.id,
        scenario.variants.map(({ id }) => id),
      ]),
    ),
    expectedVariants,
  );
});

test("every named variant expands to all declared endpoint and platform cells", async () => {
  const cells = expandRequiredCells(await loadedManifest());
  const expectedCells = expandExpectedCoverage();

  assert.equal(new Set(cells.map(cellKey)).size, cells.length);
  assert.ok(cells.every((cell) => cell.variantId && cell.endpoint && cell.platform));
  assert.ok(
    cells.every(
      (cell) =>
        Object.keys(cell).sort().join(",") ===
        "acceptanceKind,endpoint,platform,scenarioId,variantId",
    ),
  );
  assert.deepEqual(cells, expectedCells);
});

test("PowerShell cells are required only on Windows", async () => {
  const powershellCells = expandRequiredCells(await loadedManifest()).filter(
    ({ scenarioId, variantId }) => scenarioId === "C03-03" && variantId === "powershell",
  );

  assert.equal(powershellCells.length, 3);
  assert.deepEqual([...new Set(powershellCells.map(({ platform }) => platform))], ["windows"]);
});

test("runtime validation rejects noncanonical cell declarations", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios.find(({ id }) => id === "C08-01").cells.reverse();

  assert.throws(() => validateManifest(manifest), /cells must use the canonical binding declarations/);
});

test("committed JSON Schema describes the same public manifest contract", async () => {
  const schema = JSON.parse(await readFile(schemaPath, "utf8"));
  assert.equal(schema.$schema, "https://json-schema.org/draft/2020-12/schema");
  assert.equal(schema.properties.schemaVersion.const, 1);
  assert.equal(schema.$defs.legacy.properties.commit.const, LEGACY_ORACLE_COMMIT);
  assert.deepEqual(schema.properties.normalizers.const, [
    "temp-paths",
    "generated-uuids",
    "timestamps",
    "loopback-ports",
  ]);
  assert.deepEqual(schema.required, ["schemaVersion", "legacy", "normalizers", "scenarios"]);
  assert.deepEqual(schema.$defs.cellDeclaration.properties.acceptanceKind.enum, ["dual", "product-divergence"]);
  assert.deepEqual(schema.$defs.cellDeclaration.properties.evidenceState.enum, ["S", "O", "R", "D", "P", "Blocked", "Failed"]);
  assert.ok(
    schema.$defs.cellDeclaration.allOf.some(
      (rule) =>
        rule.if?.properties?.endpoints?.contains?.const === ACP &&
        rule.then?.properties?.acceptanceKind?.const === "product-divergence" &&
        rule.then?.properties?.evidenceState?.const === "P",
    ),
  );
  assert.deepEqual(schema.$defs.scenarioDefinition.properties.normalizers.items.enum, [
    "temp-paths",
    "generated-uuids",
    "timestamps",
    "loopback-ports",
  ]);
  assert.equal(schema.properties.scenarios.items, false);
  assert.equal(schema.properties.scenarios.prefixItems.length, 47);
  assert.equal(standardSchemaAssertsMatrix(schema, await loadedManifest()), true);
  assert.equal(schema["x-requiredScenarioMatrix"].length, 47);
});

test("standard schema assertions and runtime reject the same matrix mutations", async () => {
  const schema = JSON.parse(await readFile(schemaPath, "utf8"));
  const mutations = [
    {
      name: "duplicate scenario ID",
      mutate(manifest) {
        manifest.scenarios[1].id = manifest.scenarios[0].id;
      },
    },
    {
      name: "missing mandatory variant",
      mutate(manifest) {
        manifest.scenarios.find(({ id }) => id === "C02-01").variants.pop();
      },
    },
    {
      name: "missing canonical cell declaration",
      mutate(manifest) {
        manifest.scenarios.find(({ id }) => id === "C08-01").cells.pop();
      },
    },
  ];

  for (const mutation of mutations) {
    const manifest = clone(await loadedManifest());
    mutation.mutate(manifest);

    assert.equal(standardSchemaAssertsMatrix(schema, manifest), false, mutation.name);
    assert.throws(() => validateManifest(manifest), TypeError, mutation.name);
  }
});

test("validation rejects a missing definition", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios.pop();
  assert.throws(() => validateManifest(manifest), /missing scenario definition C12-02/);
});

test("validation rejects an empty variant list", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios[0].variants = [];
  assert.throws(() => validateManifest(manifest), /variants must be a non-empty array/);
});

test("validation rejects a missing named variant", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios.find(({ id }) => id === "C02-01").variants.pop();
  assert.throws(() => validateManifest(manifest), /missing variant terminal-metadata/);
});

test("validation rejects missing endpoint coverage", async () => {
  const manifest = clone(await loadedManifest());
  const declaration = manifest.scenarios.find(({ id }) => id === "C02-01").cells[0];
  declaration.endpoints = declaration.endpoints.filter((endpoint) => endpoint !== LEGACY);
  assert.throws(() => validateManifest(manifest), /missing required cell C02-01\/text-stream\/legacy-node\/linux/);
});

test("validation rejects missing variant cell coverage", async () => {
  const manifest = clone(await loadedManifest());
  const declaration = manifest.scenarios.find(({ id }) => id === "C02-01").cells[0];
  declaration.variants = declaration.variants.filter((variantId) => variantId !== "terminal-metadata");
  assert.throws(
    () => validateManifest(manifest),
    /missing required cell C02-01\/terminal-metadata\/legacy-node\/linux/,
  );
});

test("validation rejects missing platform coverage", async () => {
  const manifest = clone(await loadedManifest());
  const declaration = manifest.scenarios.find(({ id }) => id === "C10-01").cells[0];
  declaration.platforms = declaration.platforms.filter((platform) => platform !== "macos");
  assert.throws(() => validateManifest(manifest), /missing required cell C10-01\/fullscreen\/legacy-node\/macos/);
});

test("validation rejects an undeclared skip", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios[0].cells[0].skip = "unsupported";
  assert.throws(() => validateManifest(manifest), /undeclared skip/);
});

test("validation rejects an optional required cell", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios[0].cells[0].optional = true;
  assert.throws(() => validateManifest(manifest), /undeclared skip/);
});

test("validation rejects ACP cells marked dual", async () => {
  const manifest = clone(await loadedManifest());
  const declaration = manifest.scenarios
    .find(({ id }) => id === "C09-03")
    .cells.find(({ endpoints }) => endpoints.includes(ACP));
  declaration.acceptanceKind = "dual";
  declaration.evidenceState = "D";
  assert.throws(() => validateManifest(manifest), /ACP cells must use product-divergence/);
});

test("validation rejects duplicate cell keys", async () => {
  const manifest = clone(await loadedManifest());
  const scenario = manifest.scenarios.find(({ id }) => id === "C02-01");
  scenario.cells.push(clone(scenario.cells[0]));
  assert.throws(() => validateManifest(manifest), /duplicate required cell/);
});

test("validation rejects an unknown evidence state", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios[0].cells[0].evidenceState = "Unknown";
  assert.throws(() => validateManifest(manifest), /unknown evidence state Unknown/);
});

test("validation rejects a normalizer absent from the registry declaration", async () => {
  const manifest = clone(await loadedManifest());
  manifest.scenarios[0].normalizers.push("not-declared");
  assert.throws(() => validateManifest(manifest), /normalizer not-declared is not declared/);
});
