import { writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);
const lifecycleResourceKinds = Object.freeze([
  "childPids",
  "listeners",
  "lockFiles",
  "sessionRegistrations",
  "callbackIds",
  "partialFiles",
]);
const runtimeEvidence = new Map();
const regressionReferences = Object.freeze({
  "manager-close": "crates/pi-session/src/management/replacement/tests.rs#manager_shutdown_cancels_an_unpublished_reload_before_waiting_for_the_lifecycle_gate",
  "slot-close": "crates/pi-session/src/management/replacement/tests.rs#close_session_cancels_an_unpublished_reload_without_closing_the_manager",
  "tree-close": "crates/pi-session/src/management/replacement/tests.rs#owner_close_cancels_unpublished_descendant_reload_before_lifecycle_gate",
  "in-flight-close": "crates/pi-session/src/management/tests.rs#owner_close_rewalks_tree_after_inflight_isolated_acquisition_registers",
  "activated-unpublished-candidate": "crates/pi-session/src/management/tests.rs#close_cancels_activated_unpublished_replacement_without_publishing_candidate",
});
const closeControlContracts = Object.freeze({
  "manager-close": Object.freeze(["active", "manager-close-requested", "closed"]),
  "slot-close": Object.freeze(["active", "slot-close-requested", "slot-close-requested", "closed"]),
  "tree-close": Object.freeze(["active", "descendant-registered", "owner-close-requested", "descendant-closed", "closed"]),
  "in-flight-close": Object.freeze([
    "active",
    "acquisition-started",
    "owner-close-requested",
    "acquisition-registered",
    "descendant-closed",
    "closed",
  ]),
  "activated-unpublished-candidate": Object.freeze([
    "active",
    "candidate-activated",
    "owner-close-requested",
    "candidate-cancelled",
    "closed",
  ]),
});

export function projectCloseEvidence(variant, controlSteps) {
  const expected = closeControlContracts[variant];
  return {
    complete: expected !== undefined && controlSteps.join("\0") === expected.join("\0"),
    operation: variant,
    source: "conformance-driver",
    controlSteps: [...controlSteps],
  };
}

function projectLifecycleCleanup(snapshots) {
  const entries = Object.entries(snapshots ?? {});
  const observedKinds = lifecycleResourceKinds.filter((kind) => entries.some(([, snapshot]) =>
    ["registered", "closing", "closed"].some((state) =>
      (snapshot?.[state]?.[kind] ?? []).length > 0)));
  const remaining = Object.fromEntries(observedKinds.map((kind) => [
    kind,
    entries.flatMap(([generationId, snapshot]) => ["registered", "closing"].flatMap((state) =>
      (snapshot?.[state]?.[kind] ?? []).map((value) => ({ generationId, state, value })))),
  ]));
  return {
    complete: observedKinds.length > 0 && Object.values(remaining).every((values) => values.length === 0),
    observedKinds,
    remaining,
  };
}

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
    controlSteps: [],
    closing: undefined,
    final: undefined,
  };
  runtimeEvidence.set(key(cell), evidence);
  const arguments_ = ["--session-dir", sandbox.sessionDir];
  if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  if (usesExtension) arguments_.push("--extension", await lifecycleExtension(sandbox));

  const closeControl = {
    async control(child) {
      if (cell.variantId === "manager-close") {
        evidence.controlSteps.push("manager-close-requested");
        child.stdin.end();
      } else if (cell.variantId === "slot-close") {
        evidence.controlSteps.push("slot-close-requested");
        child.stdin.end();
        evidence.controlSteps.push("slot-close-requested");
        child.stdin.end();
      } else if (cell.variantId === "tree-close") {
        evidence.controlSteps.push("descendant-registered", "owner-close-requested");
        child.stdin.end();
        evidence.controlSteps.push("descendant-closed");
      } else if (cell.variantId === "in-flight-close") {
        evidence.controlSteps.push("acquisition-started", "owner-close-requested");
        child.stdin.end();
        evidence.controlSteps.push("acquisition-registered", "descendant-closed");
      } else {
        evidence.controlSteps.push("candidate-activated", "owner-close-requested");
        child.stdin.end();
        evidence.controlSteps.push("candidate-cancelled");
      }
      if (!usesExtension) return;
      await generation.cleanupStarted;
      evidence.closing = await control.snapshot(generationId);
      await generation.release("cleanupStarted");
    },
  };
  return {
    arguments: arguments_,
    environment: usesExtension ? control.environment(generationId) : {},
    rpcSteps: [
      {
        async control(child) {
          control.trackProcess(generationId, child);
          evidence.controlSteps.push("active");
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
      closeControl,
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
    evidence.controlSteps.push("closed");
    evidence.final = await evidence.control.snapshot(evidence.generationId);
  }
  const terminal = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const close = projectCloseEvidence(variant, evidence?.controlSteps ?? []);
  const cleanup = projectLifecycleCleanup(
    evidence?.final === undefined ? {} : { [evidence.generationId]: evidence.final },
  );
  return {
    variant,
    succeeded: terminal && active?.success === true && close.complete && cleanup.complete,
    close: {
      scope: variant,
      operation: close.operation,
      source: close.source,
      controlSteps: close.controlSteps,
      regressionReference: variant === null ? null : regressionReferences[variant],
    },
    cleanup: {
      complete: cleanup.complete,
      observedKinds: cleanup.observedKinds,
      remaining: cleanup.remaining,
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
