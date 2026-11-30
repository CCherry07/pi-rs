import { writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);
const runtimeEvidence = new Map();
const regressionReferences = Object.freeze({
  "manager-close": "crates/pi-session/src/management/replacement/tests.rs#manager_shutdown_cancels_an_unpublished_reload_before_waiting_for_the_lifecycle_gate",
  "slot-close": "crates/pi-session/src/management/replacement/tests.rs#close_session_cancels_an_unpublished_reload_without_closing_the_manager",
  "tree-close": "crates/pi-session/src/management/replacement/tests.rs#owner_close_cancels_unpublished_descendant_reload_before_lifecycle_gate",
  "in-flight-close": "crates/pi-session/src/management/tests.rs#owner_close_rewalks_tree_after_inflight_isolated_acquisition_registers",
  "activated-unpublished-candidate": "crates/pi-session/src/management/tests.rs#close_cancels_activated_unpublished_replacement_without_publishing_candidate",
});

function key(cell) {
  return `${cell.variantId}\0${cell.endpoint}\0${cell.platform}`;
}

function platformName() {
  return process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux";
}

function commandId(variant, operation) {
  return `c11-02:${variant}:${operation}`;
}

function outputRecords(result) {
  return result.stdout
    .trim()
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function emptyObservedInventory(inventory) {
  return ["childPids", "lockFiles", "partialFiles"]
    .every((kind) => (inventory[kind] ?? []).length === 0);
}

async function lifecycleExtension(sandbox) {
  const source = resolve(process.cwd(), "conformance/legacy-pi-core/fixtures/lifecycle-extension.ts");
  const path = join(sandbox.cwd, "c11-lifecycle-extension.ts");
  await writeFile(path, `export { default } from ${JSON.stringify(pathToFileURL(source).href)};\n`);
  return path;
}

export async function prepareClose({ sandbox, registry, cell, fixtures }) {
  const lifecycle = fixtures?.["lifecycle-barriers"] ?? fixtures?.["lifecycle-control"];
  if (typeof lifecycle?.createLifecycleControl !== "function") {
    throw new Error("C11-02 requires the lifecycle control fixture");
  }
  const generationId = `c11-02-${cell.variantId}-${cell.endpoint}`;
  const control = await lifecycle.createLifecycleControl({
    registry,
    roots: [{ generationId, path: sandbox.cwd }],
  });
  const generation = control.generation(generationId);
  const usesExtension = cell.endpoint !== "rust-standalone";
  const evidence = {
    control,
    generationId,
    usesExtension,
    sequence: [],
    closing: undefined,
    final: undefined,
  };
  runtimeEvidence.set(key(cell), evidence);
  const arguments_ = ["--session-dir", sandbox.sessionDir];
  if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  if (usesExtension) arguments_.push("--extension", await lifecycleExtension(sandbox));

  return {
    arguments: arguments_,
    environment: usesExtension ? control.environment(generationId) : {},
    rpcSteps: [
      {
        async control(child) {
          control.trackProcess(generationId, child);
          evidence.sequence.push("active");
          if (!usesExtension) return;
          await generation.candidatePrepared;
          await generation.release("candidatePrepared");
          await generation.candidateActivated;
          await generation.release("candidateActivated");
          await generation.beforePublish;
          await generation.release("beforePublish");
        },
      },
      {
        send: { type: "get_state", id: commandId(cell.variantId, "active") },
        waitFor: {
          type: "response",
          id: commandId(cell.variantId, "active"),
          command: "get_state",
          success: true,
        },
      },
      {
        async control(child) {
          evidence.sequence.push("cleanup-started");
          child.stdin.end();
          if (!usesExtension) return;
          await generation.cleanupStarted;
          evidence.closing = await control.snapshot(generationId);
          await generation.release("cleanupStarted");
        },
      },
    ],
  };
}

export async function projectClose(result) {
  const records = outputRecords(result);
  const active = records.find(
    (record) => record.type === "response" && typeof record.id === "string" && record.id.startsWith("c11-02:"),
  );
  const variant = active?.id.split(":", 3)[1] ?? null;
  const evidence = variant === null
    ? undefined
    : runtimeEvidence.get(`${variant}\0${result.endpoint}\0${platformName()}`);
  if (evidence !== undefined) {
    evidence.sequence.push("closed");
    evidence.final = await evidence.control.snapshot(evidence.generationId);
  }
  const terminal = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const cleanupComplete = evidence?.final !== undefined &&
    emptyObservedInventory(evidence.final.registered) &&
    emptyObservedInventory(evidence.final.closing);
  return {
    variant,
    succeeded: terminal && active?.success === true && cleanupComplete,
    close: {
      scope: variant,
      sequence: evidence?.sequence ?? [],
      regressionReference: variant === null ? null : regressionReferences[variant],
    },
    cleanup: {
      complete: cleanupComplete,
      observedKinds: ["childPids", "lockFiles", "partialFiles"],
      registered: evidence?.final?.registered ?? {},
      closing: evidence?.final?.closing ?? {},
    },
  };
}

export const C11_02 = {
  createScenario({ cell }) {
    const regressionReference = regressionReferences[cell.variantId];
    if (regressionReference === undefined) {
      throw new Error(`Unsupported C11-02 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "manager and isolated session ownership close once after in-flight work is cancelled",
      },
      regressionReference,
      prepareExport: "prepareClose",
      projectorExport: "projectClose",
    };
  },
};
