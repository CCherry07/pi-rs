import { writeFile } from "node:fs/promises";
import { basename, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);
const inventoryKinds = Object.freeze([
  "childPids",
  "listeners",
  "lockFiles",
  "sessionRegistrations",
  "callbackIds",
  "partialFiles",
]);
const runtimeEvidence = new Map();
const regressionReferences = Object.freeze({
  "failed-preparation-rollback":
    "crates/pi-session/src/management/replacement/tests.rs#prepared_resume_validation_failure_aborts_before_publication",
  "concurrent-transition-rollback":
    "domains/coding/tests/integration/mcp_lifecycle.rs#reload_reuses_transport_but_new_same_path_resume_and_fork_replace_it",
});

function key(cell) {
  return `${cell.variantId}\0${cell.endpoint}\0${cell.platform}`;
}

function platformName() {
  return process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux";
}

function commandId(variant, operation) {
  return `c11-01:${variant}:${operation}`;
}

function responseStep(command, success = true) {
  return {
    send: command,
    waitFor: {
      type: "response",
      id: command.id,
      command: command.type,
      success,
    },
  };
}

function waitResponseStep(command, success = true) {
  return {
    waitFor: {
      type: "response",
      id: command.id,
      command: command.type,
      success,
    },
  };
}

function stateStep(variant, operation) {
  return responseStep({
    type: "get_state",
    id: commandId(variant, operation),
  });
}

function outputRecords(result) {
  return result.stdout
    .trim()
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function response(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

function findVariant(records) {
  const record = records.find(
    (candidate) => typeof candidate?.id === "string" && candidate.id.startsWith("c11-01:"),
  );
  return record?.id.split(":", 3)[1] ?? null;
}

function emptyObservedInventory(inventory) {
  return inventoryKinds.every((kind) => (inventory[kind] ?? []).length === 0);
}

function remainingInventory(final) {
  return Object.fromEntries(inventoryKinds.map((kind) => [kind, Object.entries(final ?? {}).flatMap(
    ([generationId, snapshot]) => ["registered", "closing"].flatMap((state) =>
      (snapshot?.[state]?.[kind] ?? []).map((value) => ({ generationId, state, value })),
    ),
  )]));
}

async function writeProductConfiguration(sandbox) {
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl: "http://127.0.0.1:1/v1",
        api: "openai-completions",
        apiKey: "c11-fixture-key",
        models: [{
          id: "fixture-model",
          name: "Fixture Model",
          contextWindow: 128,
          maxTokens: 16,
        }],
      },
    },
  }));
}

async function transitionExtension(sandbox, generationIds) {
  const controlSource = resolve(
    process.cwd(),
    "conformance/legacy-pi-core/fixtures/lifecycle-control.mjs",
  );
  const path = join(sandbox.cwd, "c11-transition-extension.ts");
  const counter = join(sandbox.cwd, "c11-transition-extension.count");
  await writeFile(path, `
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { connectLifecycleControl } from ${JSON.stringify(pathToFileURL(controlSource).href)};

const generationIds = ${JSON.stringify(generationIds)};

export default async function c11TransitionExtension(pi) {
  const count = existsSync(${JSON.stringify(counter)})
    ? Number.parseInt(readFileSync(${JSON.stringify(counter)}, "utf8"), 10)
    : 0;
  const generationId = generationIds[count];
  writeFileSync(${JSON.stringify(counter)}, String(count + 1));
  if (!generationId) return;
  const control = await connectLifecycleControl(
    process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL,
    { clientId: process.pid + ":" + generationId, generationId },
  );
  pi.registerCommand("lifecycle-reload", {
    description: "Hold a complete session reload at the lifecycle barrier",
    async handler(_arguments, context) {
      await context.reload();
    },
  });
  pi.on("session_shutdown", async () => {
    await control.barrier("cleanupStarted");
    await control.close();
  });
  pi.on("session_start", async () => {
    await control.barrier("candidateActivated");
    await control.barrier("beforePublish");
  });
  await control.barrier("candidatePrepared");
}
`);
  return path;
}

async function prepareConcurrent({ sandbox, registry, cell, lifecycle, history }) {
  if (typeof history?.materializeSessionHistory !== "function") {
    throw new Error("C11-01 concurrent transition requires current-format session history");
  }
  const source = join(sandbox.cwd, "concurrent-source.jsonl");
  await history.materializeSessionHistory({
    endpoint: cell.endpoint,
    scenarioId: "C04-05",
    variant: "resume-session",
    cwd: sandbox.cwd,
    path: source,
  });
  await writeProductConfiguration(sandbox);

  const generationId = `c11-01-${cell.variantId}-${cell.endpoint}`;
  const usesExtension = cell.endpoint !== "rust-standalone";
  const legacyLifecycle = cell.endpoint === "legacy-node";
  const generationIds = usesExtension
    ? ["startup", "reload", "new", "resume", "fork"].map((phase) => `${generationId}:${phase}`)
    : [generationId];
  const control = await lifecycle.createLifecycleControl({
    registry,
    roots: generationIds.map((id) => ({ generationId: id, path: sandbox.cwd })),
  });
  const generations = Object.fromEntries(generationIds.map((id) => [id, control.generation(id)]));
  const evidence = {
    control,
    generationId,
    generationIds,
    usesExtension,
    source,
    final: undefined,
  };
  runtimeEvidence.set(key(cell), evidence);

  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--provider",
    "fixture",
    "--model",
    "fixture-model",
  ];
  if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  if (usesExtension) {
    arguments_.push("--extension", await transitionExtension(sandbox, generationIds));
  } else {
    arguments_.push("--no-extensions");
  }

  const newCommand = { type: "new_session", id: commandId(cell.variantId, "new") };
  const resumeCommand = {
    type: "switch_session",
    id: commandId(cell.variantId, "resume"),
    sessionPath: source,
  };
  const forkCommand = {
    type: "fork",
    id: commandId(cell.variantId, "fork"),
    entryId: "root-user",
  };
  const transitions = [
    {
      phase: "reload",
      command: {
        type: "prompt",
        id: commandId(cell.variantId, "reload"),
        message: "/lifecycle-reload",
      },
    },
    { phase: "new", command: newCommand },
    { phase: "resume", command: resumeCommand },
    { phase: "fork", command: forkCommand },
  ];
  const steps = [{
    async control(child) {
      control.trackProcess(generationIds[0], child);
      if (!usesExtension) return;
      const startup = generations[generationIds[0]];
      await startup.candidatePrepared;
      await startup.release("candidatePrepared");
      await startup.candidateActivated;
      await startup.release("candidateActivated");
      await startup.beforePublish;
      await startup.release("beforePublish");
    },
  }, stateStep(cell.variantId, "before")];

  if (!usesExtension) {
    for (const { phase, command } of transitions.slice(1)) {
      steps.push(responseStep(command), stateStep(cell.variantId, `${phase}-after`));
    }
  } else if (legacyLifecycle) {
    for (const [index, { phase, command }] of transitions.entries()) {
      const previous = generations[generationIds[index]];
      const candidate = generations[generationIds[index + 1]];
      steps.push(
        {
          control(child) {
            child.stdin.write(`${JSON.stringify(command)}\n`);
          },
        },
        {
          async control() {
            await previous.cleanupStarted;
          },
        },
        stateStep(cell.variantId, `${phase}-cleanup`),
        {
          async control() {
            await previous.release("cleanupStarted");
            await candidate.candidatePrepared;
          },
        },
        stateStep(cell.variantId, `${phase}-prepared`),
        {
          async control() {
            await candidate.release("candidatePrepared");
            await candidate.candidateActivated;
          },
        },
        stateStep(cell.variantId, `${phase}-activated`),
        {
          async control() {
            await candidate.release("candidateActivated");
            await candidate.beforePublish;
          },
        },
        stateStep(cell.variantId, `${phase}-before-publish`),
        {
          async control() {
            await candidate.release("beforePublish");
          },
        },
        waitResponseStep(command),
        stateStep(cell.variantId, `${phase}-after`),
      );
    }
  } else {
    steps.push({
      control(child) {
        child.stdin.write(`${JSON.stringify(transitions[0].command)}\n`);
      },
    });
    for (const [index, { phase, command }] of transitions.entries()) {
      const previous = generations[generationIds[index]];
      const candidate = generations[generationIds[index + 1]];
      const next = transitions[index + 1]?.command;
      steps.push(
        {
          async control() {
            await candidate.candidatePrepared;
          },
        },
        stateStep(cell.variantId, `${phase}-prepared`),
      );
      if (next !== undefined) {
        steps.push({
          control(child) {
            child.stdin.write(`${JSON.stringify(next)}\n`);
          },
        });
      }
      steps.push(
        {
          async control() {
            await candidate.release("candidatePrepared");
            await previous.cleanupStarted;
          },
        },
        stateStep(cell.variantId, `${phase}-cleanup`),
        {
          async control() {
            await previous.release("cleanupStarted");
            await candidate.candidateActivated;
          },
        },
        stateStep(cell.variantId, `${phase}-activated`),
        {
          async control() {
            await candidate.release("candidateActivated");
            await candidate.beforePublish;
          },
        },
        stateStep(cell.variantId, `${phase}-before-publish`),
        {
          async control() {
            await candidate.release("beforePublish");
          },
        },
        waitResponseStep(command),
        stateStep(cell.variantId, `${phase}-after`),
      );
    }
  }

  steps.push({
    async control(child) {
      child.stdin.end();
      if (!usesExtension) return;
      const active = generations[generationIds[4]];
      await active.cleanupStarted;
      await active.release("cleanupStarted");
    },
  });
  return {
    arguments: arguments_,
    environment: usesExtension ? control.environment(generationIds[0]) : {},
    rpcSteps: steps,
  };
}

export async function prepareRollback({ sandbox, registry, cell, fixtures }) {
  const lifecycle = fixtures?.["lifecycle-control"];
  if (typeof lifecycle?.createLifecycleControl !== "function") {
    throw new Error("C11-01 requires the lifecycle control fixture");
  }
  if (cell.variantId === "concurrent-transition-rollback") {
    return prepareConcurrent({
      sandbox,
      registry,
      cell,
      lifecycle,
      history: fixtures?.["session-history"],
    });
  }

  const generationId = `c11-01-${cell.variantId}-${cell.endpoint}`;
  const control = await lifecycle.createLifecycleControl({
    registry,
    roots: [{ generationId, path: sandbox.cwd }],
  });
  const evidence = {
    control,
    generationId,
    generationIds: [generationId],
    usesExtension: false,
    final: undefined,
  };
  runtimeEvidence.set(key(cell), evidence);

  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl: "http://127.0.0.1:1/v1",
        api: "openai-completions",
        apiKey: "c11-fixture-key",
        models: [{
          id: "fixture-model",
          name: "Fixture Model",
          contextWindow: 128,
          maxTokens: 16,
        }],
      },
    },
  }));
  const invalidPath = join(sandbox.cwd, "invalid-current-session.jsonl");
  await writeFile(invalidPath, "{not-current-jsonl\n");
  const arguments_ = ["--session-dir", sandbox.sessionDir, "--no-extensions"];
  if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  return {
    arguments: arguments_,
    rpcSteps: [
      {
        control(child) {
          control.trackProcess(generationId, child);
        },
      },
      responseStep({ type: "get_state", id: commandId(cell.variantId, "before") }),
      responseStep({
        type: "switch_session",
        id: commandId(cell.variantId, "transition"),
        sessionPath: invalidPath,
      }, false),
      responseStep({
        type: "set_session_name",
        id: commandId(cell.variantId, "usable"),
        name: "c11-old-generation-usable",
      }),
      responseStep({ type: "get_state", id: commandId(cell.variantId, "after") }),
    ],
  };
}

export async function projectRollback(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const before = variant === null ? undefined : response(records, variant, "before")?.data;
  const after = variant === null ? undefined : response(records, variant, "after")?.data;
  const evidence = variant === null
    ? undefined
    : runtimeEvidence.get(`${variant}\0${result.endpoint}\0${platformName()}`);
  if (evidence !== undefined) {
    evidence.final = Object.fromEntries(await Promise.all(evidence.generationIds.map(async (generationId) => [
      generationId,
      await evidence.control.snapshot(generationId),
    ])));
  }
  const terminal = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const failedTransition = variant === null ? undefined : response(records, variant, "transition");
  const usable = variant === null ? undefined : response(records, variant, "usable");
  const reload = variant === null ? undefined : response(records, variant, "reload");
  const fresh = variant === null ? undefined : response(records, variant, "new");
  const resume = variant === null ? undefined : response(records, variant, "resume");
  const fork = variant === null ? undefined : response(records, variant, "fork");
  const remaining = remainingInventory(evidence?.final);
  const completeSnapshotSet = evidence !== undefined &&
    evidence.generationIds.length > 0 &&
    evidence.generationIds.every((generationId) => evidence.final?.[generationId] !== undefined) &&
    Object.keys(evidence.final ?? {}).length === evidence.generationIds.length;
  const cleanupComplete = completeSnapshotSet && Object.values(evidence.final).every(
    (snapshot) => emptyObservedInventory(snapshot.registered) && emptyObservedInventory(snapshot.closing),
  );

  let rollbackHeld;
  let order;
  let final;
  if (variant === "failed-preparation-rollback") {
    rollbackHeld = failedTransition?.success === false &&
      usable?.success === true &&
      before?.sessionId === after?.sessionId &&
      before?.sessionFile === after?.sessionFile &&
      after?.sessionName === "c11-old-generation-usable";
    order = ["prepare", "reject", "reuse-current"];
    final = "current-generation";
  } else if (evidence?.usesExtension) {
    const phases = ["reload", "new", "resume", "fork"];
    const heldStages = ["cleanup", "prepared", "activated", "before-publish"];
    const phaseAfter = Object.fromEntries(phases.map((phase) => [
      phase,
      response(records, variant, `${phase}-after`)?.data,
    ]));
    const publishedBefore = [
      before,
      phaseAfter.reload,
      phaseAfter.new,
      phaseAfter.resume,
    ];
    const heldStateVisible = phases.every((phase, index) => heldStages.every((stage) => {
      const visibleFile = response(records, variant, `${phase}-${stage}`)?.data?.sessionFile;
      // Legacy installs the replacement session before session_start handlers return.
      // Rust keeps the previous session published through those same handlers.
      const expectedFile = result.endpoint === "legacy-node" &&
        (stage === "activated" || stage === "before-publish")
        ? phaseAfter[phase]?.sessionFile
        : publishedBefore[index]?.sessionFile;
      return visibleFile === expectedFile;
    }));
    const responseOrder = records
      .filter((record) => record.type === "response" && [reload?.id, fresh?.id, resume?.id, fork?.id].includes(record.id))
      .map((record) => record.command);
    rollbackHeld = reload?.success === true &&
      fresh?.success === true &&
      resume?.success === true &&
      fork?.success === true &&
      responseOrder.join("\0") === ["prompt", "new_session", "switch_session", "fork"].join("\0") &&
      heldStateVisible &&
      phaseAfter.reload?.sessionFile === before?.sessionFile &&
      phaseAfter.new?.sessionFile !== phaseAfter.reload?.sessionFile &&
      basename(phaseAfter.resume?.sessionFile ?? "") === basename(evidence.source) &&
      phaseAfter.fork?.sessionFile !== phaseAfter.resume?.sessionFile;
    order = ["reload", "new", "resume", "fork"];
    final = "forked-resume-source";
  } else {
    const newAfter = response(records, variant, "new-after")?.data;
    const resumeAfter = response(records, variant, "resume-after")?.data;
    const forkAfter = response(records, variant, "fork-after")?.data;
    const responseOrder = records
      .filter((record) => record.type === "response" && [fresh?.id, resume?.id, fork?.id].includes(record.id))
      .map((record) => record.command);
    rollbackHeld = fresh?.success === true &&
      resume?.success === true &&
      fork?.success === true &&
      responseOrder.join("\0") === ["new_session", "switch_session", "fork"].join("\0") &&
      newAfter?.sessionFile !== before?.sessionFile &&
      basename(resumeAfter?.sessionFile ?? "") === basename(evidence.source) &&
      forkAfter?.sessionFile !== resumeAfter?.sessionFile;
    order = ["new", "resume", "fork"];
    final = "covered-by-rust-regression";
  }

  return {
    variant,
    succeeded: terminal && rollbackHeld && cleanupComplete,
    rollback: {
      oldGenerationUsable: rollbackHeld,
      partialPublication: rollbackHeld ? false : null,
    },
    transition: { order, final },
    cleanup: {
      complete: cleanupComplete,
      observedKinds: [
        ...inventoryKinds,
      ],
      remaining,
    },
  };
}

export const C11_01 = {
  createScenario({ cell }) {
    const regressionReference = regressionReferences[cell.variantId];
    if (regressionReference === undefined) {
      throw new Error(`Unsupported C11-01 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 30_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "failed candidates retain the current generation and concurrent transitions publish in one order",
      },
      regressionReference,
      prepareExport: "prepareRollback",
      projectorExport: "projectRollback",
    };
  },
};
