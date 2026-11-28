import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  copyFile,
  mkdir,
  mkdtemp,
  readFile,
  readdir,
  rm,
  symlink,
  unlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  EVIDENCE_STATES,
  ReceiptError,
  ReceiptSecretError,
  finalizeRunIndex,
  readCellReceipt,
  scanReceiptSecrets,
  writeCellReceipt,
  writeRawArtifact,
} from "../drivers/receipt.mjs";

const ORACLE_COMMIT = "2126569de40d5595dd3f41f7af126001f04c1de0";
const RUST_COMMIT = "1234567890abcdef1234567890abcdef12345678";
const MANIFEST_HASH = "10".repeat(32);
const FIXTURE_HASH = "20".repeat(32);
const DRIVER_HASH = "30".repeat(32);
const RUST_CLI_HASH = "40".repeat(32);
const NODE_CLI_HASH = "50".repeat(32);
const NATIVE_BINDING_HASH = "60".repeat(32);

async function withTemporaryRun(callback) {
  const root = await mkdtemp(join(tmpdir(), "pi-core-receipt-"));
  const runDirectory = join(root, "run-current");
  try {
    return await callback({ root, runDirectory });
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function directoryEntries(path) {
  try {
    return (await readdir(path)).sort();
  } catch (error) {
    if (error?.code === "ENOENT") return [];
    throw error;
  }
}

async function fileExists(path) {
  try {
    await readFile(path);
    return true;
  } catch (error) {
    if (error?.code === "ENOENT") return false;
    throw error;
  }
}

function sha256(value) {
  return createHash("sha256").update(value).digest("hex");
}

function dualCell(overrides = {}) {
  return {
    scenarioId: "C02-01",
    variantId: "text-stream",
    endpoint: "rust-standalone",
    platform: "linux",
    acceptanceKind: "dual",
    ...overrides,
  };
}

function productDivergenceCell(overrides = {}) {
  return dualCell({
    scenarioId: "C09-03",
    variantId: "acp-stable-v1",
    endpoint: "rust-acp",
    acceptanceKind: "product-divergence",
    ...overrides,
  });
}

function artifactSet(root, overrides = {}) {
  const repositoryRoot = join(root, "pi-rs");
  const legacyDir = join(root, "legacy-pi");
  return {
    repositoryRoot,
    legacyDir,
    rustCli: { path: join(repositoryRoot, "target", "debug", "pi"), sha256: RUST_CLI_HASH },
    nodeCli: {
      path: join(repositoryRoot, "packages", "pi", "dist", "bin", "pi.js"),
      sha256: NODE_CLI_HASH,
    },
    nativeBinding: {
      path: join(repositoryRoot, "target", "debug", "pi_napi.node"),
      sha256: NATIVE_BINDING_HASH,
    },
    rust: { commit: RUST_COMMIT, dirty: false },
    legacy: {
      commit: ORACLE_COMMIT,
      dirty: false,
      expectedCommit: ORACLE_COMMIT,
      matchesExpectedCommit: true,
    },
    ...overrides,
  };
}

function receiptDraft({ cell = dualCell(), state = "R", disposition, ...overrides } = {}) {
  const defaultDispositions = {
    S: { kind: "source-reviewed", sourceReference: "docs/source-map.md" },
    O: { kind: "oracle-executed" },
    R: { kind: "rust-regression", regressionReference: "test/focused-regression" },
    D: { kind: "dual-product" },
    P: { kind: "product-divergence", divergenceReference: "DIV-C09-ACP-001" },
    Blocked: {
      kind: "blocked",
      reason: "required host unavailable",
      unblockAction: "run the declared platform shard",
    },
    Failed: { kind: "failed", reason: "semantic output differs" },
  };
  return {
    runId: "run-2026-11-28-001",
    mode: "baseline",
    cell,
    scenarioGroup: cell.scenarioId.slice(0, 3),
    manifestSha256: MANIFEST_HASH,
    fixtureHashes: [{ name: "fixtures/provider.mjs", sha256: FIXTURE_HASH }],
    driverHashes: [{ name: "drivers/product.mjs", sha256: DRIVER_HASH }],
    evidence: { raw: [], semantic: [] },
    state,
    disposition: disposition ?? defaultDispositions[state],
    ...overrides,
  };
}

async function writeSemanticEvidence(runDirectory, path, value) {
  const absolute = join(runDirectory, ...path.split("/"));
  await mkdir(join(absolute, ".."), { recursive: true });
  const bytes = Buffer.from(`${JSON.stringify(value)}\n`);
  await writeFile(absolute, bytes);
  return { path, bytes };
}

async function evidenceForCell(runDirectory, cell, suffix = "result") {
  const raw = await writeRawArtifact({
    runDirectory,
    path: `raw/${cell.endpoint}-${suffix}.bin`,
    data: Buffer.from(`raw:${cell.endpoint}:${suffix}`),
  });
  const semantic = await writeSemanticEvidence(
    runDirectory,
    `semantic/${cell.endpoint}-${suffix}.json`,
    { endpoint: cell.endpoint, suffix },
  );
  return {
    raw: [{ endpoint: cell.endpoint, ...raw }],
    semantic: [{
      endpoint: cell.endpoint,
      path: semantic.path,
      sha256: "ff".repeat(32),
      bytes: 1,
    }],
  };
}

function formalCellSet() {
  const shared = {
    scenarioId: "C02-01",
    variantId: "text-stream",
    platform: "linux",
  };
  return [
    dualCell({ ...shared, endpoint: "legacy-node" }),
    dualCell({ ...shared, endpoint: "rust-standalone" }),
    dualCell({ ...shared, endpoint: "rust-node" }),
    productDivergenceCell({ ...shared, endpoint: "rust-acp" }),
  ];
}

async function evidenceForEndpoints(runDirectory, cells, suffix = "formal") {
  const raw = [];
  const semantic = [];
  for (const cell of cells) {
    const evidence = await evidenceForCell(runDirectory, cell, suffix);
    raw.push(...evidence.raw);
    semantic.push(...evidence.semantic);
  }
  return { raw, semantic };
}

async function publishReceipt({
  root,
  runDirectory,
  requiredCells,
  cell,
  state = "R",
  suffix = cell.endpoint,
  receiptOverrides = {},
  artifactOverrides = {},
}) {
  const evidence = await evidenceForCell(runDirectory, cell, suffix);
  return writeCellReceipt({
    runDirectory,
    requiredCells,
    artifacts: artifactSet(root, artifactOverrides),
    receipt: receiptDraft({ cell, state, evidence, ...receiptOverrides }),
  });
}

function emptyStateCounts(overrides = {}) {
  return { S: 0, O: 0, R: 0, D: 0, P: 0, Blocked: 0, Failed: 0, ...overrides };
}

function containsPercentageKey(value) {
  if (Array.isArray(value)) return value.some(containsPercentageKey);
  if (value === null || typeof value !== "object") return false;
  return Object.entries(value).some(
    ([key, child]) => key.toLowerCase().includes("percentage") || containsPercentageKey(child),
  );
}

function schemaPointer(root, reference) {
  assert.match(reference, /^#\//);
  return reference
    .slice(2)
    .split("/")
    .map((segment) => segment.replaceAll("~1", "/").replaceAll("~0", "~"))
    .reduce((value, segment) => value[segment], root);
}

function schemaAccepts(root, schema, value) {
  if (schema === true) return true;
  if (schema === false) return false;
  if (schema.$ref !== undefined) return schemaAccepts(root, schemaPointer(root, schema.$ref), value);
  if (schema.oneOf !== undefined) {
    if (schema.oneOf.filter((candidate) => schemaAccepts(root, candidate, value)).length !== 1) {
      return false;
    }
  }
  if (schema.allOf !== undefined && !schema.allOf.every((candidate) => schemaAccepts(root, candidate, value))) {
    return false;
  }
  if (
    schema.if !== undefined &&
    schemaAccepts(root, schema.if, value) &&
    schema.then !== undefined &&
    !schemaAccepts(root, schema.then, value)
  ) {
    return false;
  }
  if (schema.const !== undefined && JSON.stringify(value) !== JSON.stringify(schema.const)) return false;
  if (schema.enum !== undefined && !schema.enum.some((entry) => JSON.stringify(entry) === JSON.stringify(value))) {
    return false;
  }
  if (schema.type === "object") {
    if (value === null || typeof value !== "object" || Array.isArray(value)) return false;
  } else if (schema.type === "array") {
    if (!Array.isArray(value)) return false;
  } else if (schema.type === "string") {
    if (typeof value !== "string") return false;
  } else if (schema.type === "integer") {
    if (!Number.isInteger(value)) return false;
  } else if (schema.type === "boolean" && typeof value !== "boolean") {
    return false;
  }
  if (typeof value === "string") {
    if (schema.minLength !== undefined && value.length < schema.minLength) return false;
    if (schema.pattern !== undefined && !new RegExp(schema.pattern).test(value)) return false;
  }
  if (typeof value === "number" && schema.minimum !== undefined && value < schema.minimum) return false;
  if (Array.isArray(value)) {
    if (schema.minItems !== undefined && value.length < schema.minItems) return false;
    if (schema.items !== undefined && !value.every((entry) => schemaAccepts(root, schema.items, entry))) {
      return false;
    }
  }
  if (value !== null && typeof value === "object" && !Array.isArray(value)) {
    if (schema.required !== undefined && schema.required.some((property) => !Object.hasOwn(value, property))) {
      return false;
    }
    const properties = schema.properties ?? {};
    for (const [property, propertySchema] of Object.entries(properties)) {
      if (Object.hasOwn(value, property) && !schemaAccepts(root, propertySchema, value[property])) {
        return false;
      }
    }
    for (const [property, child] of Object.entries(value)) {
      if (Object.hasOwn(properties, property)) continue;
      if (schema.additionalProperties === false) return false;
      if (
        schema.additionalProperties !== undefined &&
        typeof schema.additionalProperties === "object" &&
        !schemaAccepts(root, schema.additionalProperties, child)
      ) {
        return false;
      }
    }
    if (
      schema.propertyNames !== undefined &&
      !Object.keys(value).every((property) => schemaAccepts(root, schema.propertyNames, property))
    ) {
      return false;
    }
  }
  return true;
}

test("concurrent raw writes publish one complete immutable winner", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    const payloads = [Buffer.alloc(128 * 1024, 0x31), Buffer.alloc(128 * 1024, 0x32)];
    const writes = payloads.map((data) =>
      writeRawArtifact({ runDirectory, path: "raw/concurrent.bin", data }),
    );

    const results = await Promise.allSettled(writes);
    const winnerIndex = results.findIndex(({ status }) => status === "fulfilled");
    const rejected = results.filter(({ status }) => status === "rejected");

    assert.notEqual(winnerIndex, -1);
    assert.equal(results.filter(({ status }) => status === "fulfilled").length, 1);
    assert.equal(rejected.length, 1);
    assert.ok(rejected[0].reason instanceof ReceiptError);
    assert.equal(rejected[0].reason.code, "ERR_RECEIPT_EXISTS");
    assert.deepEqual(
      await readFile(join(runDirectory, "raw", "concurrent.bin")),
      payloads[winnerIndex],
    );
    assert.deepEqual(await directoryEntries(join(runDirectory, "raw")), ["concurrent.bin"]);
  });
});

test("a failed streaming write leaves no final or partial artifact", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    async function* brokenSource() {
      yield Buffer.from("complete-prefix");
      throw new Error("fixture stream failed");
    }

    await assert.rejects(
      writeRawArtifact({
        runDirectory,
        path: "raw/incomplete.bin",
        data: brokenSource(),
      }),
      /fixture stream failed/,
    );

    assert.deepEqual(await directoryEntries(join(runDirectory, "raw")), []);
  });
});

test("failed publication does not delete a replacement writer lock", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    const lockPath = join(runDirectory, "raw", "owned-lock.bin.lock");
    async function* replacedLockSource() {
      yield Buffer.from("prefix");
      await unlink(lockPath);
      await writeFile(lockPath, "other-writer-reservation", { flag: "wx" });
      throw new Error("fixture fails after replacing the lock");
    }

    await assert.rejects(
      writeRawArtifact({
        runDirectory,
        path: "raw/owned-lock.bin",
        data: replacedLockSource(),
      }),
      /fixture fails after replacing the lock/,
    );
    assert.equal(await readFile(lockPath, "utf8"), "other-writer-reservation");
    assert.equal(await fileExists(join(runDirectory, "raw", "owned-lock.bin")), false);
    assert.deepEqual(await directoryEntries(join(runDirectory, "raw")), ["owned-lock.bin.lock"]);
  });
});

test("a second raw write fails without changing existing bytes", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    const original = Buffer.from("first-complete-value");
    await writeRawArtifact({ runDirectory, path: "raw/create-only.txt", data: original });

    await assert.rejects(
      writeRawArtifact({
        runDirectory,
        path: "raw/create-only.txt",
        data: Buffer.from("replacement-value"),
      }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_EXISTS",
    );

    assert.deepEqual(await readFile(join(runDirectory, "raw", "create-only.txt")), original);
    assert.deepEqual(await directoryEntries(join(runDirectory, "raw")), ["create-only.txt"]);
  });
});

test("a cell receipt binds canonical provenance and freshly hashed evidence", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell);
    evidence.raw[0].sha256 = "00".repeat(32);
    evidence.raw[0].bytes = 0;

    const result = await writeCellReceipt({
      runDirectory,
      requiredCells: [cell],
      artifacts: artifactSet(root),
      receipt: receiptDraft({
        cell,
        evidence,
        fixtureHashes: [
          { name: "fixtures/z-last.mjs", sha256: "21".repeat(32) },
          { name: "fixtures/a-first.mjs", sha256: FIXTURE_HASH },
        ],
      }),
    });
    const persisted = await readCellReceipt({ runDirectory, path: result.path });
    const serialized = await readFile(join(runDirectory, ...result.path.split("/")), "utf8");

    assert.match(result.path, /^receipts\/.+\.json$/);
    assert.equal(result.sha256, sha256(serialized));
    assert.equal(result.bytes, Buffer.byteLength(serialized));
    assert.deepEqual(persisted.fixtureHashes.map(({ name }) => name), [
      "fixtures/a-first.mjs",
      "fixtures/z-last.mjs",
    ]);
    assert.deepEqual(persisted.provenance, {
      sources: {
        rust: { commit: RUST_COMMIT, dirty: false },
        legacy: {
          commit: ORACLE_COMMIT,
          dirty: false,
          expectedCommit: ORACLE_COMMIT,
          matchesExpectedCommit: true,
        },
      },
      artifacts: {
        rustCli: { path: "target/debug/pi", sha256: RUST_CLI_HASH },
        nodeCli: { path: "packages/pi/dist/bin/pi.js", sha256: NODE_CLI_HASH },
        nativeBinding: { path: "target/debug/pi_napi.node", sha256: NATIVE_BINDING_HASH },
      },
    });
    assert.equal(persisted.evidence.raw[0].sha256, sha256("raw:rust-standalone:result"));
    assert.equal(persisted.evidence.raw[0].bytes, Buffer.byteLength("raw:rust-standalone:result"));
    assert.equal(
      persisted.evidence.semantic[0].sha256,
      sha256(await readFile(join(runDirectory, "semantic", "rust-standalone-result.json"))),
    );
    assert.ok(!serialized.includes(root));
    assert.ok(!serialized.includes("repositoryRoot"));
    assert.ok(!serialized.includes("legacyDir"));
  });
});

test("receipt state validation preserves all seven states and their dispositions", async (t) => {
  assert.deepEqual(EVIDENCE_STATES, ["S", "O", "R", "D", "P", "Blocked", "Failed"]);

  for (const state of ["S", "O", "R", "P", "Blocked", "Failed"]) {
    await t.test(state, async () => {
      await withTemporaryRun(async ({ root, runDirectory }) => {
        const cell = state === "P" ? productDivergenceCell() : dualCell();
        const evidence = await evidenceForCell(runDirectory, cell, state);
        const result = await writeCellReceipt({
          runDirectory,
          requiredCells: [cell],
          artifacts: artifactSet(root),
          receipt: receiptDraft({
            cell,
            state,
            mode: state === "P" ? "formal" : "baseline",
            evidence,
          }),
        });
        assert.equal((await readCellReceipt({ runDirectory, path: result.path })).state, state);
      });
    });
  }
});

test("unknown states and malformed state dispositions fail before publication", async (t) => {
  const invalidReceipts = [
    {
      name: "unknown state",
      mutate: (draft) => ({ ...draft, state: "Passed", disposition: { kind: "dual-product" } }),
    },
    {
      name: "blocked without unblock action",
      mutate: (draft) => ({
        ...draft,
        state: "Blocked",
        disposition: { kind: "blocked", reason: "host unavailable" },
      }),
    },
    {
      name: "failed with a dual disposition",
      mutate: (draft) => ({ ...draft, state: "Failed", disposition: { kind: "dual-product" } }),
    },
    {
      name: "P without an exact divergence reference",
      cell: productDivergenceCell(),
      mutate: (draft) => ({
        ...draft,
        mode: "formal",
        state: "P",
        disposition: { kind: "product-divergence", divergenceReference: "" },
      }),
    },
  ];

  for (const invalid of invalidReceipts) {
    await t.test(invalid.name, async () => {
      await withTemporaryRun(async ({ root, runDirectory }) => {
        const cell = invalid.cell ?? dualCell();
        const evidence = await evidenceForCell(runDirectory, cell, invalid.name.replaceAll(" ", "-"));
        await assert.rejects(
          writeCellReceipt({
            runDirectory,
            requiredCells: [cell],
            artifacts: artifactSet(root),
            receipt: invalid.mutate(receiptDraft({ cell, evidence })),
          }),
          (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_VALIDATION",
        );
        assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), []);
      });
    });
  }
});

test("P is accepted only for product-divergence cells", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell, "invalid-p");
    await assert.rejects(
      writeCellReceipt({
        runDirectory,
        requiredCells: [cell],
        artifacts: artifactSet(root),
        receipt: receiptDraft({ cell, state: "P", mode: "formal", evidence }),
      }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_STATE",
    );
    assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), []);
  });
});

test("raw and evidence references reject absolute, parent-relative, and symlink paths", async (t) => {
  await t.test("raw writer path syntax", async () => {
    await withTemporaryRun(async ({ runDirectory }) => {
      for (const path of ["/tmp/absolute", "../older/raw.bin", "raw/../escape", "raw\\escape.bin"]) {
        await assert.rejects(
          writeRawArtifact({ runDirectory, path, data: Buffer.from("x") }),
          (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_PATH",
        );
      }
    });
  });

  await t.test("receipt evidence path syntax", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const cell = dualCell();
      const draft = receiptDraft({
        cell,
        evidence: {
          raw: [{ endpoint: cell.endpoint, path: "../run-older/raw/result.bin" }],
          semantic: [],
        },
      });
      await assert.rejects(
        writeCellReceipt({
          runDirectory,
          requiredCells: [cell],
          artifacts: artifactSet(root),
          receipt: draft,
        }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_PATH",
      );
    });
  });

  await t.test("receipt evidence symlink escape", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const cell = dualCell();
      const outside = join(root, "outside-secret.bin");
      await writeFile(outside, "outside");
      await mkdir(join(runDirectory, "raw"), { recursive: true });
      await symlink(outside, join(runDirectory, "raw", "escape.bin"));
      await assert.rejects(
        writeCellReceipt({
          runDirectory,
          requiredCells: [cell],
          artifacts: artifactSet(root),
          receipt: receiptDraft({
            cell,
            evidence: {
              raw: [{ endpoint: cell.endpoint, path: "raw/escape.bin" }],
              semantic: [],
            },
          }),
        }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_PATH",
      );
      assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), []);
    });
  });
});

test("baseline and product-divergence cells can never publish D evidence", async (t) => {
  await t.test("baseline mode", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const requiredCells = formalCellSet();
      const cell = requiredCells[1];
      const evidence = await evidenceForEndpoints(runDirectory, requiredCells.slice(0, 3), "baseline-d");
      await assert.rejects(
        writeCellReceipt({
          runDirectory,
          requiredCells,
          artifacts: artifactSet(root),
          receipt: receiptDraft({ cell, state: "D", mode: "baseline", evidence }),
        }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_STATE",
      );
    });
  });

  await t.test("ACP product divergence", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const cell = productDivergenceCell();
      const evidence = await evidenceForCell(runDirectory, cell, "acp-d");
      await assert.rejects(
        writeCellReceipt({
          runDirectory,
          requiredCells: [cell],
          artifacts: artifactSet(root),
          receipt: receiptDraft({ cell, state: "D", mode: "formal", evidence }),
        }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_STATE",
      );
    });
  });
});

test("formal D requires run-local raw evidence for Legacy and every applicable Rust endpoint", async (t) => {
  for (const omittedEndpoint of ["legacy-node", "rust-node"]) {
    await t.test(`missing ${omittedEndpoint}`, async () => {
      await withTemporaryRun(async ({ root, runDirectory }) => {
        const requiredCells = formalCellSet();
        const cell = requiredCells[1];
        const evidencedCells = requiredCells
          .slice(0, 3)
          .filter(({ endpoint }) => endpoint !== omittedEndpoint);
        const evidence = await evidenceForEndpoints(
          runDirectory,
          evidencedCells,
          `missing-${omittedEndpoint}`,
        );
        await assert.rejects(
          writeCellReceipt({
            runDirectory,
            requiredCells,
            artifacts: artifactSet(root),
            receipt: receiptDraft({ cell, state: "D", mode: "formal", evidence }),
          }),
          (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_STATE",
        );
        assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), []);
      });
    });
  }

  await t.test("complete endpoint set", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const requiredCells = formalCellSet();
      const cell = requiredCells[1];
      const evidence = await evidenceForEndpoints(runDirectory, requiredCells.slice(0, 3));
      const result = await writeCellReceipt({
        runDirectory,
        requiredCells,
        artifacts: artifactSet(root),
        receipt: receiptDraft({ cell, state: "D", mode: "formal", evidence }),
      });
      assert.equal((await readCellReceipt({ runDirectory, path: result.path })).state, "D");
    });
  });

  await t.test("required cells cannot assert a Legacy-only dual run", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const cell = dualCell({ endpoint: "legacy-node" });
      const evidence = await evidenceForCell(runDirectory, cell, "legacy-only");
      await assert.rejects(
        writeCellReceipt({
          runDirectory,
          requiredCells: [cell],
          artifacts: artifactSet(root),
          receipt: receiptDraft({ cell, state: "D", mode: "formal", evidence }),
        }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_STATE",
      );
    });
  });
});

test("formal D rejects raw evidence references from an older run", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const requiredCells = formalCellSet();
    const cell = requiredCells[1];
    const evidence = await evidenceForEndpoints(runDirectory, requiredCells.slice(1, 3), "cross-run");
    evidence.raw.unshift({ endpoint: "legacy-node", path: "../run-older/raw/legacy.bin" });
    await assert.rejects(
      writeCellReceipt({
        runDirectory,
        requiredCells,
        artifacts: artifactSet(root),
        receipt: receiptDraft({ cell, state: "D", mode: "formal", evidence }),
      }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_PATH",
    );
  });
});

test("formal D requires the exact clean pinned source identities", async (t) => {
  const invalidProvenance = [
    {
      name: "dirty Legacy",
      overrides: {
        legacy: {
          commit: ORACLE_COMMIT,
          dirty: true,
          expectedCommit: ORACLE_COMMIT,
          matchesExpectedCommit: true,
        },
      },
    },
    {
      name: "different Legacy pin",
      overrides: {
        legacy: {
          commit: "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
          dirty: false,
          expectedCommit: "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
          matchesExpectedCommit: true,
        },
      },
    },
    {
      name: "dirty Rust",
      overrides: { rust: { commit: RUST_COMMIT, dirty: true } },
    },
  ];

  for (const invalid of invalidProvenance) {
    await t.test(invalid.name, async () => {
      await withTemporaryRun(async ({ root, runDirectory }) => {
        const requiredCells = formalCellSet();
        const cell = requiredCells[1];
        const evidence = await evidenceForEndpoints(
          runDirectory,
          requiredCells.slice(0, 3),
          invalid.name.replaceAll(" ", "-"),
        );
        await assert.rejects(
          writeCellReceipt({
            runDirectory,
            requiredCells,
            artifacts: artifactSet(root, invalid.overrides),
            receipt: receiptDraft({ cell, state: "D", mode: "formal", evidence }),
          }),
          (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_STATE",
        );
      });
    });
  }
});

test("a second cell receipt write fails without changing complete JSON bytes", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell, "receipt-create-only");
    const first = await writeCellReceipt({
      runDirectory,
      requiredCells: [cell],
      artifacts: artifactSet(root),
      receipt: receiptDraft({ cell, evidence }),
    });
    const receiptPath = join(runDirectory, ...first.path.split("/"));
    const original = await readFile(receiptPath);

    await assert.rejects(
      writeCellReceipt({
        runDirectory,
        requiredCells: [cell],
        artifacts: artifactSet(root),
        receipt: receiptDraft({
          cell,
          evidence,
          state: "Failed",
          disposition: { kind: "failed", reason: "replacement must not win" },
        }),
      }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_EXISTS",
    );
    assert.deepEqual(await readFile(receiptPath), original);
    assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), [first.path.slice("receipts/".length)]);
  });
});

test("finalization publishes exact receipt hashes and zero-inclusive state and group counts", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const requiredCells = [
      dualCell(),
      dualCell({
        scenarioId: "C03-01",
        variantId: "filesystem-mutation",
        endpoint: "rust-node",
      }),
    ];
    const first = await publishReceipt({
      root,
      runDirectory,
      requiredCells,
      cell: requiredCells[0],
      suffix: "index-r",
    });
    const second = await publishReceipt({
      root,
      runDirectory,
      requiredCells,
      cell: requiredCells[1],
      state: "Blocked",
      suffix: "index-blocked",
      receiptOverrides: {
        disposition: {
          kind: "blocked",
          reason: "Windows host unavailable",
          unblockAction: "run the Windows platform shard",
        },
      },
    });

    const index = await finalizeRunIndex({ runDirectory, requiredCells });
    const indexPath = join(runDirectory, "index.json");
    const persisted = JSON.parse(await readFile(indexPath, "utf8"));

    assert.deepEqual(index, persisted);
    assert.deepEqual(index.counts.byState, emptyStateCounts({ R: 1, Blocked: 1 }));
    assert.deepEqual(index.counts.byScenarioGroup, {
      C02: { total: 1, byState: emptyStateCounts({ R: 1 }) },
      C03: { total: 1, byState: emptyStateCounts({ Blocked: 1 }) },
    });
    assert.equal(containsPercentageKey(index), false);
    assert.deepEqual(index.receipts.map(({ path }) => path), [first.path, second.path]);
    for (const receipt of index.receipts) {
      const bytes = await readFile(join(runDirectory, ...receipt.path.split("/")));
      assert.equal(receipt.sha256, sha256(bytes));
      assert.equal(receipt.bytes, bytes.length);
    }

    const original = await readFile(indexPath);
    await assert.rejects(
      finalizeRunIndex({ runDirectory, requiredCells }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_EXISTS",
    );
    assert.deepEqual(await readFile(indexPath), original);
  });
});

test("concurrent index finalizers publish one complete winner", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    await publishReceipt({ root, runDirectory, requiredCells: [cell], cell, suffix: "index-race" });

    const results = await Promise.allSettled([
      finalizeRunIndex({ runDirectory, requiredCells: [cell] }),
      finalizeRunIndex({ runDirectory, requiredCells: [cell] }),
    ]);
    assert.equal(results.filter(({ status }) => status === "fulfilled").length, 1);
    const rejected = results.filter(({ status }) => status === "rejected");
    assert.equal(rejected.length, 1);
    assert.ok(rejected[0].reason instanceof ReceiptError);
    assert.equal(rejected[0].reason.code, "ERR_RECEIPT_EXISTS");
    const index = JSON.parse(await readFile(join(runDirectory, "index.json"), "utf8"));
    assert.equal(index.kind, "run-index");
    assert.equal(index.receipts.length, 1);
    assert.deepEqual(await directoryEntries(runDirectory), ["index.json", "raw", "receipts", "semantic"]);
  });
});

test("finalization rejects mixed required-cell platforms before publication", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    const requiredCells = [dualCell(), dualCell({ platform: "macos", endpoint: "rust-node" })];
    await assert.rejects(
      finalizeRunIndex({ runDirectory, requiredCells }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_SHARD",
    );
    assert.equal(await fileExists(join(runDirectory, "index.json")), false);
  });
});

test("finalization rejects missing, extra, and duplicate cells before publication", async (t) => {
  const first = dualCell();
  const second = dualCell({
    scenarioId: "C03-01",
    variantId: "filesystem-mutation",
    endpoint: "rust-node",
  });

  await t.test("missing", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      await publishReceipt({ root, runDirectory, requiredCells: [first, second], cell: first });
      await assert.rejects(
        finalizeRunIndex({ runDirectory, requiredCells: [first, second] }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_COVERAGE",
      );
      assert.equal(await fileExists(join(runDirectory, "index.json")), false);
    });
  });

  await t.test("extra", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      await publishReceipt({ root, runDirectory, requiredCells: [first, second], cell: first });
      await publishReceipt({ root, runDirectory, requiredCells: [first, second], cell: second });
      await assert.rejects(
        finalizeRunIndex({ runDirectory, requiredCells: [first] }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_COVERAGE",
      );
      assert.equal(await fileExists(join(runDirectory, "index.json")), false);
    });
  });

  await t.test("duplicate", async () => {
    await withTemporaryRun(async ({ root, runDirectory }) => {
      const receipt = await publishReceipt({
        root,
        runDirectory,
        requiredCells: [first],
        cell: first,
      });
      await copyFile(
        join(runDirectory, ...receipt.path.split("/")),
        join(runDirectory, "receipts", "duplicate.json"),
      );
      await assert.rejects(
        finalizeRunIndex({ runDirectory, requiredCells: [first] }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_COVERAGE",
      );
      assert.equal(await fileExists(join(runDirectory, "index.json")), false);
    });
  });
});

test("finalization rejects mixed receipt platforms before publication", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const requiredCells = [
      dualCell(),
      dualCell({
        scenarioId: "C03-01",
        variantId: "filesystem-mutation",
        endpoint: "rust-node",
      }),
    ];
    await publishReceipt({ root, runDirectory, requiredCells, cell: requiredCells[0] });
    const mixed = await publishReceipt({
      root,
      runDirectory,
      requiredCells,
      cell: requiredCells[1],
    });
    const mixedPath = join(runDirectory, ...mixed.path.split("/"));
    const value = JSON.parse(await readFile(mixedPath, "utf8"));
    value.platform = "macos";
    value.cell.platform = "macos";
    await writeFile(mixedPath, `${JSON.stringify(value, null, 2)}\n`);

    await assert.rejects(
      finalizeRunIndex({ runDirectory, requiredCells }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_SHARD",
    );
    assert.equal(await fileExists(join(runDirectory, "index.json")), false);
  });
});

test("finalization rejects every mixed run identity before index publication", async (t) => {
  const mutations = [
    { name: "run IDs", receiptOverrides: { runId: "run-2026-11-28-002" } },
    { name: "modes", receiptOverrides: { mode: "capture" } },
    { name: "manifest hashes", receiptOverrides: { manifestSha256: "11".repeat(32) } },
    {
      name: "fixture hash sets",
      receiptOverrides: {
        fixtureHashes: [{ name: "fixtures/provider.mjs", sha256: "22".repeat(32) }],
      },
    },
    {
      name: "driver hash sets",
      receiptOverrides: {
        driverHashes: [{ name: "drivers/product.mjs", sha256: "33".repeat(32) }],
      },
    },
    { name: "Rust source commits", artifactOverrides: { rust: { commit: "a1".repeat(20), dirty: false } } },
    {
      name: "Legacy source commits",
      artifactOverrides: {
        legacy: {
          commit: "b2".repeat(20),
          dirty: false,
          expectedCommit: ORACLE_COMMIT,
          matchesExpectedCommit: false,
        },
      },
    },
    {
      name: "artifact hashes",
      artifactOverrides: {
        rustCli: {
          path: undefined,
          sha256: "44".repeat(32),
        },
      },
      repairArtifacts(root, overrides) {
        const base = artifactSet(root);
        return { ...base, rustCli: { ...base.rustCli, sha256: overrides.rustCli.sha256 } };
      },
    },
  ];

  for (const mutation of mutations) {
    await t.test(mutation.name, async () => {
      await withTemporaryRun(async ({ root, runDirectory }) => {
        const requiredCells = [
          dualCell(),
          dualCell({
            scenarioId: "C03-01",
            variantId: "filesystem-mutation",
            endpoint: "rust-node",
          }),
        ];
        await publishReceipt({
          root,
          runDirectory,
          requiredCells,
          cell: requiredCells[0],
          suffix: `mixed-${mutation.name}-first`,
        });
        const evidence = await evidenceForCell(
          runDirectory,
          requiredCells[1],
          `mixed-${mutation.name}-second`,
        );
        const artifacts = mutation.repairArtifacts
          ? mutation.repairArtifacts(root, mutation.artifactOverrides)
          : artifactSet(root, mutation.artifactOverrides);
        await writeCellReceipt({
          runDirectory,
          requiredCells,
          artifacts,
          receipt: receiptDraft({
            cell: requiredCells[1],
            evidence,
            ...mutation.receiptOverrides,
          }),
        });

        await assert.rejects(
          finalizeRunIndex({ runDirectory, requiredCells }),
          (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_MIXED_IDENTITY",
        );
        assert.equal(await fileExists(join(runDirectory, "index.json")), false);
      });
    });
  }
});

test("finalization rehashes raw and semantic evidence after receipt publication", async (t) => {
  for (const kind of ["raw", "semantic"]) {
    await t.test(kind, async () => {
      await withTemporaryRun(async ({ root, runDirectory }) => {
        const cell = dualCell();
        const evidence = await evidenceForCell(runDirectory, cell, `tamper-${kind}`);
        await writeCellReceipt({
          runDirectory,
          requiredCells: [cell],
          artifacts: artifactSet(root),
          receipt: receiptDraft({ cell, evidence }),
        });
        await writeFile(
          join(runDirectory, ...evidence[kind][0].path.split("/")),
          "tampered bytes",
        );

        await assert.rejects(
          finalizeRunIndex({ runDirectory, requiredCells: [cell] }),
          (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_INTEGRITY",
        );
        assert.equal(await fileExists(join(runDirectory, "index.json")), false);
      });
    });
  }
});

test("finalization rejects a symlink substituted after receipt publication", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell, "symlink-tamper");
    await writeCellReceipt({
      runDirectory,
      requiredCells: [cell],
      artifacts: artifactSet(root),
      receipt: receiptDraft({ cell, evidence }),
    });
    const rawPath = join(runDirectory, ...evidence.raw[0].path.split("/"));
    const outside = join(root, "outside-after-receipt.bin");
    await writeFile(outside, "raw:rust-standalone:symlink-tamper");
    await unlink(rawPath);
    await symlink(outside, rawPath);

    await assert.rejects(
      finalizeRunIndex({ runDirectory, requiredCells: [cell] }),
      (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_PATH",
    );
    assert.equal(await fileExists(join(runDirectory, "index.json")), false);
  });
});

test("secret scanning streams raw and semantic bytes and returns safe counts", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    const rawBytes = Buffer.from("ordinary raw output");
    const semanticBytes = Buffer.from('{"result":"ordinary semantic output"}\n');
    await writeRawArtifact({ runDirectory, path: "raw/nested/output.bin", data: rawBytes });
    await mkdir(join(runDirectory, "semantic", "nested"), { recursive: true });
    await writeFile(join(runDirectory, "semantic", "nested", "output.json"), semanticBytes);

    const result = await scanReceiptSecrets({
      runDirectory,
      markers: ["secret-marker", "fixture-password"],
      chunkSize: 7,
    });

    assert.deepEqual(result, {
      filesScanned: 2,
      bytesScanned: rawBytes.length + semanticBytes.length,
      markersScanned: 2,
    });
    assert.deepEqual(Object.keys(result).sort(), ["bytesScanned", "filesScanned", "markersScanned"]);
  });
});

test("a marker in raw or semantic output fails without disclosing marker or path", async (t) => {
  for (const directory of ["raw", "semantic"]) {
    await t.test(directory, async () => {
      await withTemporaryRun(async ({ runDirectory }) => {
        const marker = `secret-marker-${directory}-opaque-9173`;
        const secretBearingName = `capture-${marker}.bin`;
        const path = `${directory}/${secretBearingName}`;
        if (directory === "raw") {
          await writeRawArtifact({ runDirectory, path, data: `prefix ${marker} suffix` });
        } else {
          await mkdir(join(runDirectory, directory), { recursive: true });
          await writeFile(join(runDirectory, directory, secretBearingName), `prefix ${marker} suffix`);
        }

        let failure;
        try {
          await scanReceiptSecrets({ runDirectory, markers: [marker], chunkSize: 5 });
        } catch (error) {
          failure = error;
        }
        assert.ok(failure instanceof ReceiptSecretError);
        assert.equal(failure.code, "ERR_RECEIPT_SECRET");
        const exposed = [
          failure.name,
          failure.code,
          failure.message,
          JSON.stringify(failure),
        ].join("\n");
        assert.ok(!exposed.includes(marker));
        assert.ok(!exposed.includes(secretBearingName));
        assert.ok(!exposed.includes(path));
        assert.equal(Object.hasOwn(failure, "cause"), false);
      });
    });
  }
});

test("secret scanning detects a marker split across stream chunks", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    const marker = "secret-marker-cross-chunk-314159";
    const chunkSize = 16;
    const prefix = Buffer.alloc(chunkSize - 3, 0x78);
    await writeRawArtifact({
      runDirectory,
      path: "raw/chunk-boundary.bin",
      data: Buffer.concat([prefix, Buffer.from(marker), Buffer.from("tail")]),
    });

    await assert.rejects(
      scanReceiptSecrets({ runDirectory, markers: [marker], chunkSize }),
      (error) => error instanceof ReceiptSecretError && error.code === "ERR_RECEIPT_SECRET",
    );
  });
});

test("secret scanning validates nonempty markers", async () => {
  await withTemporaryRun(async ({ runDirectory }) => {
    for (const markers of [[], [""], ["valid", ""]]) {
      await assert.rejects(
        scanReceiptSecrets({ runDirectory, markers }),
        (error) => error instanceof ReceiptError && error.code === "ERR_RECEIPT_VALIDATION",
      );
    }
  });
});

test("secret scanning rejects symbolic-link evidence without exposing its path", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const secretBearingName = "secret-bearing-evidence-name";
    const outside = join(root, secretBearingName);
    await writeFile(outside, "ordinary bytes");
    await mkdir(join(runDirectory, "raw"), { recursive: true });
    await symlink(outside, join(runDirectory, "raw", secretBearingName));

    let failure;
    try {
      await scanReceiptSecrets({ runDirectory, markers: ["secret-marker"] });
    } catch (error) {
      failure = error;
    }
    assert.ok(failure instanceof ReceiptError);
    assert.equal(failure.code, "ERR_RECEIPT_EVIDENCE_TYPE");
    assert.ok(!failure.message.includes(secretBearingName));
    assert.ok(!JSON.stringify(failure).includes(secretBearingName));
  });
});

test("concurrent cell receipt writers publish one complete winner", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell, "receipt-race");
    const attempts = ["R", "Failed"].map((state) =>
      writeCellReceipt({
        runDirectory,
        requiredCells: [cell],
        artifacts: artifactSet(root),
        receipt: receiptDraft({
          cell,
          evidence,
          state,
          disposition:
            state === "R"
              ? { kind: "rust-regression", regressionReference: "test/race" }
              : { kind: "failed", reason: "race loser" },
        }),
      }),
    );
    const results = await Promise.allSettled(attempts);
    assert.equal(results.filter(({ status }) => status === "fulfilled").length, 1);
    assert.equal(results.filter(({ status }) => status === "rejected").length, 1);
    const winner = results.find(({ status }) => status === "fulfilled").value;
    const receipt = await readCellReceipt({ runDirectory, path: winner.path });
    assert.ok(["R", "Failed"].includes(receipt.state));
    assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), [winner.path.slice(9)]);
  });
});

test("non-serializable receipt input leaves no final or partial receipt", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell, "serialization-failure");
    const receipt = receiptDraft({ cell, evidence });
    Object.defineProperty(receipt, "scenarioGroup", {
      enumerable: true,
      get() {
        throw new Error("receipt serialization fixture failed");
      },
    });

    await assert.rejects(
      writeCellReceipt({
        runDirectory,
        requiredCells: [cell],
        artifacts: artifactSet(root),
        receipt,
      }),
      /receipt serialization fixture failed/,
    );
    assert.deepEqual(await directoryEntries(join(runDirectory, "receipts")), []);
  });
});

test("Draft 2020-12 schema and runtime enforce matching closed receipt shapes and state rules", async () => {
  await withTemporaryRun(async ({ root, runDirectory }) => {
    const schema = JSON.parse(
      await readFile(new URL("../schemas/receipt.schema.json", import.meta.url), "utf8"),
    );
    assert.equal(schema.$schema, "https://json-schema.org/draft/2020-12/schema");
    assert.deepEqual(schema.$defs.evidenceState.enum, EVIDENCE_STATES);

    const cell = dualCell();
    const evidence = await evidenceForCell(runDirectory, cell, "schema-parity");
    const written = await writeCellReceipt({
      runDirectory,
      requiredCells: [cell],
      artifacts: artifactSet(root),
      receipt: receiptDraft({ cell, evidence }),
    });
    const receiptPath = join(runDirectory, ...written.path.split("/"));
    const validReceipt = JSON.parse(await readFile(receiptPath, "utf8"));
    assert.equal(schemaAccepts(schema, schema, validReceipt), true);

    const index = await finalizeRunIndex({ runDirectory, requiredCells: [cell] });
    assert.equal(schemaAccepts(schema, schema, index), true);
    assert.equal(schemaAccepts(schema, schema, { ...index, percentage: 100 }), false);

    const invalidReceipts = [
      { ...validReceipt, state: "Passed" },
      {
        ...validReceipt,
        state: "Blocked",
        disposition: { kind: "blocked", reason: "host unavailable" },
      },
      {
        ...validReceipt,
        state: "D",
        disposition: { kind: "dual-product" },
        mode: "baseline",
      },
      {
        ...validReceipt,
        state: "P",
        disposition: { kind: "product-divergence", divergenceReference: "DIV-INVALID" },
      },
      { ...validReceipt, unexpected: true },
    ];

    for (const invalid of invalidReceipts) {
      assert.equal(schemaAccepts(schema, schema, invalid), false);
      await writeFile(receiptPath, `${JSON.stringify(invalid, null, 2)}\n`);
      await assert.rejects(
        readCellReceipt({ runDirectory, path: written.path }),
        (error) => error instanceof ReceiptError,
      );
    }
  });
});
