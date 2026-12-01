import { readFile, writeFile } from "node:fs/promises";
import { basename, join, resolve } from "node:path";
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
  "failed-preparation-rollback":
    "crates/pi-session/src/management/replacement/tests.rs#prepared_resume_validation_failure_aborts_before_publication",
  "concurrent-transition-rollback":
    "domains/coding/tests/integration/mcp_lifecycle.rs#reload_reuses_transport_but_new_same_path_resume_and_fork_replace_it",
});
const concurrentPhases = Object.freeze(["restart", "reload", "new", "resume", "fork"]);
const heldPublicationStages = Object.freeze(["cleanup", "prepared", "activated", "before-publish"]);

export function projectConcurrentPublication({ endpoint, phases }) {
  const order = phases.map(({ phase }) => phase);
  const complete = phases.length > 0 && phases.every(({ phase, held }) => phase === "restart"
    ? typeof held?.prepared === "string"
    : heldPublicationStages.every((stage) => typeof held?.[stage] === "string"));
  const exposed = phases.flatMap(({ phase, publishedBefore, held }) => {
    if (phase === "restart") return [];
    return heldPublicationStages.flatMap((stage) => {
      const sessionFile = held?.[stage];
      return sessionFile !== undefined && sessionFile !== publishedBefore
        ? [{ phase, stage, sessionFile }]
        : [];
    });
  });
  return {
    endpoint,
    order,
    complete,
    coversRequiredOrder: order.join("\0") === concurrentPhases.join("\0"),
    partialPublication: exposed.length > 0,
    exposed,
  };
}

export function projectFailedPreparation({ events, failedTransition, currentUsable, sameSession }) {
  const prepared = events.indexOf("candidate-prepared");
  const rejected = events.indexOf("transition-rejected");
  const reused = events.indexOf("current-reused");
  return {
    complete: failedTransition === true &&
      currentUsable === true &&
      sameSession === true &&
      prepared >= 0 &&
      rejected > prepared &&
      reused > rejected,
    events: [...events],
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

function parseOutputRecords(stdout) {
  return stdout
    .trim()
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function outputRecords(result) {
  const stdout = Array.isArray(result.executions)
    ? result.executions.at(-1)?.stdout ?? ""
    : result.stdout;
  return parseOutputRecords(stdout);
}

function executionOutputRecords(result, index) {
  return parseOutputRecords(result.executions?.[index]?.stdout ?? "");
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

async function failedPreparationExtension(sandbox, generationIds, markerPath) {
  const controlSource = resolve(
    process.cwd(),
    "conformance/legacy-pi-core/fixtures/lifecycle-control.mjs",
  );
  const path = join(sandbox.cwd, "c11-failed-preparation-extension.ts");
  const counter = join(sandbox.cwd, "c11-failed-preparation-extension.count");
  await writeFile(path, `
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { connectLifecycleControl } from ${JSON.stringify(pathToFileURL(controlSource).href)};

const generationIds = ${JSON.stringify(generationIds)};
const markerPath = ${JSON.stringify(markerPath)};

export default async function c11FailedPreparationExtension(pi) {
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
  if (count > 0) {
    await control.barrier("candidatePrepared");
    await control.close();
    throw new Error("C11 candidate preparation failed after the preparation barrier");
  }
  pi.registerCommand("lifecycle-fail-preparation", {
    description: "Reload a candidate that rejects after preparation",
    async handler(_arguments, context) {
      await context.reload();
    },
  });
  pi.registerCommand("lifecycle-current-generation", {
    description: "Record the extension generation that remains active",
    async handler() {
      writeFileSync(markerPath, generationId);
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
  const restartSource = join(sandbox.cwd, "concurrent-restart-source.jsonl");
  const source = join(sandbox.cwd, "concurrent-resume-source.jsonl");
  await history.materializeSessionHistory({
    endpoint: cell.endpoint,
    scenarioId: "C04-05",
    variant: "resume-session",
    cwd: sandbox.cwd,
    path: restartSource,
  });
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
    ? ["startup", ...concurrentPhases].map((phase) => `${generationId}:${phase}`)
    : ["startup", "restart"].map((phase) => `${generationId}:${phase}`);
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
    restartSource,
    source,
    restartPrepared: false,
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
    "--session",
    restartSource,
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
  const startupSteps = [{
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
  }, stateStep(cell.variantId, "restart-before"), {
    async control(child) {
      child.stdin.end();
      if (!usesExtension) return;
      const startup = generations[generationIds[0]];
      await startup.cleanupStarted;
      await startup.release("cleanupStarted");
    },
  }];
  const steps = [{
    async control(child) {
      control.trackProcess(generationIds[1], child);
      if (!usesExtension) return;
      const restart = generations[generationIds[1]];
      await restart.candidatePrepared;
      evidence.restartPrepared = true;
      await restart.release("candidatePrepared");
      await restart.candidateActivated;
      await restart.release("candidateActivated");
      await restart.beforePublish;
      await restart.release("beforePublish");
    },
  }, stateStep(cell.variantId, "before")];

  if (!usesExtension) {
    for (const { phase, command } of transitions.slice(1)) {
      steps.push(responseStep(command), stateStep(cell.variantId, `${phase}-after`));
    }
  } else if (legacyLifecycle) {
    for (const [index, { phase, command }] of transitions.entries()) {
      const previous = generations[generationIds[index + 1]];
      const candidate = generations[generationIds[index + 2]];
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
      const previous = generations[generationIds[index + 1]];
      const candidate = generations[generationIds[index + 2]];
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
      const active = generations[generationIds.at(-1)];
      await active.cleanupStarted;
      await active.release("cleanupStarted");
    },
  });
  return {
    arguments: arguments_,
    environment: usesExtension ? control.environment(generationIds[0]) : {},
    productExecutions: [
      { rpcSteps: startupSteps },
      { rpcSteps: steps },
    ],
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
  const usesExtension = cell.endpoint !== "rust-standalone";
  const generationIds = usesExtension
    ? [`${generationId}:startup`, `${generationId}:failed`]
    : [generationId];
  const control = await lifecycle.createLifecycleControl({
    registry,
    roots: generationIds.map((id) => ({ generationId: id, path: sandbox.cwd })),
  });
  const evidence = {
    control,
    generationId,
    generationIds,
    usesExtension,
    markerPath: join(sandbox.cwd, "c11-current-generation.marker"),
    startupGenerationId: generationIds[0],
    events: [],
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
  const arguments_ = ["--session-dir", sandbox.sessionDir];
  if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  if (usesExtension) {
    arguments_.push(
      "--extension",
      await failedPreparationExtension(sandbox, generationIds, evidence.markerPath),
    );
  } else {
    arguments_.push("--no-extensions");
  }
  if (usesExtension) {
    const startup = control.generation(generationIds[0]);
    const failed = control.generation(generationIds[1]);
    const transition = {
      type: "prompt",
      id: commandId(cell.variantId, "transition"),
      message: "/lifecycle-fail-preparation",
    };
    return {
      arguments: arguments_,
      environment: control.environment(generationIds[0]),
      rpcSteps: [
        {
          async control(child) {
            control.trackProcess(generationIds[0], child);
            await startup.candidatePrepared;
            await startup.release("candidatePrepared");
            await startup.candidateActivated;
            await startup.release("candidateActivated");
            await startup.beforePublish;
            await startup.release("beforePublish");
          },
        },
        responseStep({ type: "get_state", id: commandId(cell.variantId, "before") }),
        {
          control(child) {
            child.stdin.write(`${JSON.stringify(transition)}\n`);
          },
        },
        {
          async control() {
            await failed.candidatePrepared;
            evidence.events.push("candidate-prepared");
            await failed.release("candidatePrepared");
          },
        },
        waitResponseStep(transition, false),
        {
          control() {
            evidence.events.push("transition-rejected");
          },
        },
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "usable"),
          message: "/lifecycle-current-generation",
        }),
        {
          control() {
            evidence.events.push("current-reused");
          },
        },
        responseStep({ type: "get_state", id: commandId(cell.variantId, "after") }),
        {
          async control(child) {
            child.stdin.end();
            await startup.cleanupStarted;
            await startup.release("cleanupStarted");
          },
        },
      ],
    };
  }

  const invalidPath = join(sandbox.cwd, "invalid-current-session.jsonl");
  await writeFile(invalidPath, "{not-current-jsonl\n");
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
        type: "get_state",
        id: commandId(cell.variantId, "after"),
      }),
    ],
  };
}

export async function projectRollback(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const before = variant === null ? undefined : response(records, variant, "before")?.data;
  const after = variant === null ? undefined : response(records, variant, "after")?.data;
  const restartBefore = variant === null
    ? undefined
    : response(executionOutputRecords(result, 0), variant, "restart-before")?.data;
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
  const completeSnapshotSet = evidence !== undefined &&
    evidence.generationIds.length > 0 &&
    evidence.generationIds.every((generationId) => evidence.final?.[generationId] !== undefined) &&
    Object.keys(evidence.final ?? {}).length === evidence.generationIds.length;
  const cleanup = projectLifecycleCleanup(completeSnapshotSet ? evidence.final : {});
  const cleanupComplete = cleanup.complete;
  const executions = Array.isArray(result.executions) ? result.executions : [];
  const restartedProcess = executions.length === 2 && executions.every((execution) =>
    execution?.outcome?.status === "exited" &&
    execution?.outcome?.exitCode === 0 &&
    execution?.outcome?.signal === null) &&
    typeof restartBefore?.sessionId === "string" &&
    restartBefore.sessionId === before?.sessionId &&
    typeof restartBefore?.sessionFile === "string" &&
    restartBefore.sessionFile === before?.sessionFile &&
    basename(before?.sessionFile ?? "") === basename(evidence?.restartSource ?? "");

  let rollbackHeld;
  let partialPublication = null;
  let order;
  let final;
  let preparationObserved;
  let restartObserved;
  let oldGenerationUsable;
  let preflightOnly;
  let regressionReference = null;
  if (variant === "failed-preparation-rollback") {
    let markerGeneration;
    if (evidence?.usesExtension === true) {
      try {
        markerGeneration = (await readFile(evidence.markerPath, "utf8")).trim();
      } catch {
        markerGeneration = undefined;
      }
    }
    const currentUsable = evidence?.usesExtension === true &&
      usable?.success === true &&
      usable?.command === "prompt" &&
      markerGeneration === evidence.startupGenerationId;
    const sameSession = before?.sessionId === after?.sessionId &&
      before?.sessionFile === after?.sessionFile;
    const failure = projectFailedPreparation({
      events: evidence?.events ?? [],
      failedTransition: failedTransition?.success === false,
      currentUsable,
      sameSession,
    });
    preparationObserved = failure.events.includes("candidate-prepared");
    oldGenerationUsable = currentUsable;
    preflightOnly = evidence?.usesExtension !== true;
    rollbackHeld = evidence?.usesExtension === true
      ? failure.complete
      : failedTransition?.success === false && sameSession;
    partialPublication = rollbackHeld ? false : null;
    regressionReference = preflightOnly && terminal && rollbackHeld && cleanupComplete
      ? regressionReferences[variant]
      : null;
    order = ["prepare", "reject", "reuse-current"];
    final = preflightOnly ? "covered-by-rust-regression" : "current-generation";
  } else if (evidence?.usesExtension) {
    restartObserved = restartedProcess && evidence.restartPrepared === true;
    const phases = ["reload", "new", "resume", "fork"];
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
    const publication = projectConcurrentPublication({
      endpoint: result.endpoint,
      phases: [{
        phase: "restart",
        publishedBefore: null,
        held: { prepared: restartObserved ? evidence.restartSource : undefined },
        publishedAfter: before?.sessionFile,
      }, ...phases.map((phase, index) => ({
        phase,
        publishedBefore: publishedBefore[index]?.sessionFile,
        held: Object.fromEntries(heldPublicationStages.map((stage) => [
          stage,
          response(records, variant, `${phase}-${stage}`)?.data?.sessionFile,
        ])),
        publishedAfter: phaseAfter[phase]?.sessionFile,
      }))],
    });
    const responseOrder = records
      .filter((record) => record.type === "response" && [reload?.id, fresh?.id, resume?.id, fork?.id].includes(record.id))
      .map((record) => record.command);
    rollbackHeld = reload?.success === true &&
      fresh?.success === true &&
      resume?.success === true &&
      fork?.success === true &&
      responseOrder.join("\0") === ["prompt", "new_session", "switch_session", "fork"].join("\0") &&
      restartObserved &&
      publication.complete &&
      publication.coversRequiredOrder &&
      basename(before?.sessionFile ?? "") === basename(evidence.restartSource) &&
      phaseAfter.reload?.sessionFile === before?.sessionFile &&
      phaseAfter.new?.sessionFile !== phaseAfter.reload?.sessionFile &&
      basename(phaseAfter.resume?.sessionFile ?? "") === basename(evidence.source) &&
      phaseAfter.fork?.sessionFile !== phaseAfter.resume?.sessionFile;
    partialPublication = publication.partialPublication;
    order = publication.order;
    final = "forked-resume-source";
  } else {
    restartObserved = restartedProcess;
    const newAfter = response(records, variant, "new-after")?.data;
    const resumeAfter = response(records, variant, "resume-after")?.data;
    const forkAfter = response(records, variant, "fork-after")?.data;
    const responseOrder = records
      .filter((record) => record.type === "response" && [fresh?.id, resume?.id, fork?.id].includes(record.id))
      .map((record) => record.command);
    rollbackHeld = fresh?.success === true &&
      resume?.success === true &&
      fork?.success === true &&
      restartObserved &&
      responseOrder.join("\0") === ["new_session", "switch_session", "fork"].join("\0") &&
      newAfter?.sessionFile !== before?.sessionFile &&
      basename(resumeAfter?.sessionFile ?? "") === basename(evidence.source) &&
      forkAfter?.sessionFile !== resumeAfter?.sessionFile;
    partialPublication = rollbackHeld ? false : null;
    order = ["restart", "new", "resume", "fork"];
    final = "covered-by-rust-regression";
  }

  return {
    variant,
    succeeded: terminal && rollbackHeld && cleanupComplete && partialPublication !== true &&
      preflightOnly !== true,
    regressionReference,
    rollback: {
      oldGenerationUsable: oldGenerationUsable ?? rollbackHeld,
      partialPublication,
    },
    transition: {
      order,
      final,
      preparationObserved: preparationObserved ?? null,
      restartObserved: restartObserved ?? null,
      preflightOnly: preflightOnly ?? null,
    },
    cleanup: {
      complete: cleanupComplete,
      observedKinds: cleanup.observedKinds,
      remaining: cleanup.remaining,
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
