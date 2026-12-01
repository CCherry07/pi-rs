import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { C11_01, prepareRollback, projectRollback } from "../scenarios/C11-01.mjs";
import { C11_02, prepareClose, projectClose } from "../scenarios/C11-02.mjs";
import { C11_03, prepareMutation, projectMutation } from "../scenarios/C11-03.mjs";
import { classifyProductDivergence } from "../drivers/run.mjs";

const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";

function cell(scenarioId, variantId, endpoint = "rust-standalone", acceptanceKind = "dual") {
  return { scenarioId, variantId, endpoint, platform, acceptanceKind };
}

async function withSandbox(t, name, callback) {
  const root = await mkdtemp(join(tmpdir(), `${name}-`));
  const sandbox = {
    root,
    cwd: join(root, "cwd"),
    agentDir: join(root, "agent"),
    sessionDir: join(root, "sessions"),
  };
  await Promise.all(Object.values(sandbox).slice(1).map((path) => mkdir(path, { recursive: true })));
  t.after(() => rm(root, { recursive: true, force: true }));
  return callback(sandbox);
}

function closedSnapshot(pid = 1234) {
  return {
    registered: { childPids: [] },
    closing: { childPids: [] },
    closed: { childPids: [pid] },
  };
}

function fakeLifecycle({
  mutationResult = { outcome: "accepted", mcpRegistered: true },
  onRelease = async () => {},
} = {}) {
  const generations = new Map();
  const control = {
    roots: [],
    async createLifecycleControl({ roots }) {
      control.roots = roots;
      return {
        generation(id) {
          if (!generations.has(id)) {
            generations.set(id, {
              candidatePrepared: Promise.resolve(),
              candidateActivated: Promise.resolve(),
              beforePublish: Promise.resolve(),
              descendantAcquiring: Promise.resolve(),
              mutationSubmitted: Promise.resolve(),
              mutationResult: Promise.resolve(mutationResult),
              cleanupStarted: Promise.resolve(),
              async release(barrier) {
                await onRelease(id, barrier);
              },
            });
          }
          return generations.get(id);
        },
        environment() {
          return {};
        },
        trackProcess() {},
        async snapshot() {
          return closedSnapshot();
        },
      };
    },
  };
  return control;
}

async function runControlSteps(steps, pid = 1234) {
  const writes = [];
  const child = {
    pid,
    once() {},
    stdin: {
      write(value) {
        writes.push(JSON.parse(value));
      },
      end() {},
    },
  };
  for (const step of steps) {
    if (typeof step.control === "function") await step.control(child);
  }
  return writes;
}

test("C11 lifecycle scenarios expose the manifest variants", () => {
  assert.equal(typeof C11_01.createScenario, "function");
  assert.equal(typeof C11_02.createScenario, "function");
  assert.equal(typeof C11_03.createScenario, "function");
});

test("C11 scenario modules load from their verified bytes", async () => {
  for (const scenarioId of ["C11-01", "C11-02", "C11-03"]) {
    const source = await readFile(new URL(`../scenarios/${scenarioId}.mjs`, import.meta.url));
    const namespace = await import(
      `data:text/javascript;base64,${source.toString("base64")}#${scenarioId}`
    );
    assert.equal(typeof namespace[scenarioId.replaceAll("-", "_")]?.createScenario, "function");
  }
});

test("C11-01 declares failed and concurrent replacement evidence", () => {
  const expected = {
    "failed-preparation-rollback": "prepared_resume_validation_failure_aborts_before_publication",
    "concurrent-transition-rollback": "reload_reuses_transport_but_new_same_path_resume_and_fork_replace_it",
  };
  for (const [variantId, regression] of Object.entries(expected)) {
    const scenario = C11_01.createScenario({ cell: cell("C11-01", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareRollback");
    assert.equal(scenario.projectorExport, "projectRollback");
    assert.match(scenario.regressionReference, new RegExp(`#${regression}$`, "u"));
  }
});

test("C11-01 rejects a successful transcript without lifecycle cleanup evidence", async () => {
  const prefix = "c11-01:failed-preparation-rollback";
  const stdout = [
    {
      type: "response",
      id: `${prefix}:before`,
      command: "get_state",
      success: true,
      data: { sessionId: "active", sessionFile: "/tmp/active.jsonl" },
    },
    {
      type: "response",
      id: `${prefix}:transition`,
      command: "switch_session",
      success: false,
    },
    {
      type: "response",
      id: `${prefix}:usable`,
      command: "set_session_name",
      success: true,
    },
    {
      type: "response",
      id: `${prefix}:after`,
      command: "get_state",
      success: true,
      data: {
        sessionId: "active",
        sessionFile: "/tmp/active.jsonl",
        sessionName: "c11-old-generation-usable",
      },
    },
  ].map(JSON.stringify).join("\n");
  const projected = await projectRollback({
    endpoint: "rust-standalone",
    stdout,
    outcome: { status: "exited", exitCode: 0 },
  });
  assert.equal(projected.rollback.oldGenerationUsable, false);
  assert.equal(projected.cleanup.complete, false);
  assert.equal(projected.succeeded, false);
});

test("C11-02 binds isolated lifecycle cells to exact real-product regressions", () => {
  const expected = {
    "manager-close": "manager_shutdown_cancels_an_unpublished_reload_before_waiting_for_the_lifecycle_gate",
    "slot-close": "close_session_cancels_an_unpublished_reload_without_closing_the_manager",
    "tree-close": "owner_close_cancels_unpublished_descendant_reload_before_lifecycle_gate",
    "in-flight-close": "owner_close_rewalks_tree_after_inflight_isolated_acquisition_registers",
    "activated-unpublished-candidate": "close_cancels_activated_unpublished_replacement_without_publishing_candidate",
  };
  for (const [variantId, regression] of Object.entries(expected)) {
    const scenario = C11_02.createScenario({
      cell: cell("C11-02", variantId, "rust-standalone", "product-divergence"),
    });
    assert.match(scenario.regressionReference, new RegExp(`#${regression}$`, "u"));
    assert.equal(scenario.prepareExport, "prepareClose");
    assert.equal(scenario.projectorExport, "projectClose");
  }
});

test("C11-03 declares mutation and cleanup through the lifecycle controller", () => {
  const expected = {
    "dynamic-mutation-interleaving": "dropping_prepared_candidate_preserves_only_later_mutations",
    "complete-resource-cleanup": "reload_reuses_transport_but_new_same_path_resume_and_fork_replace_it",
  };
  for (const [variantId, regression] of Object.entries(expected)) {
    const scenario = C11_03.createScenario({
      cell: cell("C11-03", variantId, "rust-standalone", "product-divergence"),
    });
    assert.equal(scenario.prepareExport, "prepareMutation");
    assert.equal(scenario.projectorExport, "projectMutation");
    assert.match(scenario.regressionReference, new RegExp(`#${regression}$`, "u"));
  }
});

test("C11-03 requires lifecycle cleanup evidence for standalone divergence success", async () => {
  const prefix = "c11-03:complete-resource-cleanup";
  const stdout = [
    {
      type: "response",
      id: `${prefix}:probe`,
      command: "get_state",
      success: true,
    },
    {
      type: "response",
      id: `${prefix}:standalone`,
      command: "get_state",
      success: true,
    },
  ].map(JSON.stringify).join("\n");
  const projected = await projectMutation({
    endpoint: "rust-standalone",
    stdout,
    outcome: { status: "exited", exitCode: 0 },
  });
  assert.equal(projected.cleanup.complete, false);
  assert.equal(projected.succeeded, false);
});

test("formal product-divergence lifecycle cells terminate as P", () => {
  assert.deepEqual(
    classifyProductDivergence({ healthy: true, blocked: false, observationFailed: false }),
    { state: "P", reason: undefined },
  );
  assert.deepEqual(
    classifyProductDivergence({ healthy: false, blocked: false, observationFailed: false }),
    { state: "Failed", reason: "The Rust product did not produce complete successful semantic evidence" },
  );
  assert.deepEqual(
    classifyProductDivergence({
      healthy: true,
      blocked: false,
      observationFailed: false,
      semanticSucceeded: false,
    }),
    { state: "Failed", reason: "The Rust product did not produce complete successful semantic evidence" },
  );
  assert.deepEqual(
    classifyProductDivergence({
      healthy: true,
      blocked: false,
      observationFailed: false,
      semanticSucceeded: false,
      semanticFailed: true,
      projectedRegressionReference: "crates/pi-session/src/management/replacement/tests.rs#focused",
      declaredRegressionReference: "crates/pi-session/src/management/replacement/tests.rs#focused",
    }),
    { state: "P", reason: undefined },
  );
  assert.deepEqual(
    classifyProductDivergence({
      healthy: true,
      blocked: false,
      observationFailed: false,
      semanticSucceeded: false,
      semanticFailed: true,
      projectedRegressionReference: "crates/pi-session/src/management/replacement/tests.rs#other",
      declaredRegressionReference: "crates/pi-session/src/management/replacement/tests.rs#focused",
    }),
    { state: "Failed", reason: "The Rust product did not produce complete successful semantic evidence" },
  );
});

test("C11-01 reports candidate identity exposed before publication", async () => {
  const module = await import("../scenarios/C11-01.mjs");
  assert.equal(typeof module.projectConcurrentPublication, "function");

  const projected = module.projectConcurrentPublication({
    endpoint: "legacy-node",
    phases: [{
      phase: "new",
      publishedBefore: "/tmp/current.jsonl",
      held: {
        cleanup: "/tmp/current.jsonl",
        prepared: "/tmp/current.jsonl",
        activated: "/tmp/activated-candidate.jsonl",
        "before-publish": "/tmp/before-publish-candidate.jsonl",
      },
      publishedAfter: "/tmp/final-candidate.jsonl",
    }],
  });

  assert.equal(projected.complete, true);
  assert.equal(projected.partialPublication, true);
  assert.deepEqual(projected.exposed, [
    { phase: "new", stage: "activated", sessionFile: "/tmp/activated-candidate.jsonl" },
    { phase: "new", stage: "before-publish", sessionFile: "/tmp/before-publish-candidate.jsonl" },
  ]);
});

test("C11-01 requires restart before reload, new, resume, and fork", async () => {
  const module = await import("../scenarios/C11-01.mjs");
  assert.equal(typeof module.projectConcurrentPublication, "function");

  const projected = module.projectConcurrentPublication({
    endpoint: "rust-node",
    phases: [
      {
        phase: "restart",
        publishedBefore: null,
        held: { prepared: "/tmp/restart.jsonl" },
        publishedAfter: "/tmp/restart.jsonl",
      },
      {
        phase: "reload",
        publishedBefore: "/tmp/restart.jsonl",
        held: {
          cleanup: "/tmp/restart.jsonl",
          prepared: "/tmp/restart.jsonl",
          activated: "/tmp/restart.jsonl",
          "before-publish": "/tmp/restart.jsonl",
        },
        publishedAfter: "/tmp/restart.jsonl",
      },
      {
        phase: "new",
        publishedBefore: "/tmp/restart.jsonl",
        held: {
          cleanup: "/tmp/restart.jsonl",
          prepared: "/tmp/restart.jsonl",
          activated: "/tmp/restart.jsonl",
          "before-publish": "/tmp/restart.jsonl",
        },
        publishedAfter: "/tmp/new.jsonl",
      },
      {
        phase: "resume",
        publishedBefore: "/tmp/new.jsonl",
        held: {
          cleanup: "/tmp/new.jsonl",
          prepared: "/tmp/new.jsonl",
          activated: "/tmp/new.jsonl",
          "before-publish": "/tmp/new.jsonl",
        },
        publishedAfter: "/tmp/resume.jsonl",
      },
      {
        phase: "fork",
        publishedBefore: "/tmp/resume.jsonl",
        held: {
          cleanup: "/tmp/resume.jsonl",
          prepared: "/tmp/resume.jsonl",
          activated: "/tmp/resume.jsonl",
          "before-publish": "/tmp/resume.jsonl",
        },
        publishedAfter: "/tmp/fork.jsonl",
      },
    ],
  });

  assert.deepEqual(projected.order, ["restart", "reload", "new", "resume", "fork"]);
  assert.equal(projected.complete, true);
});

test("C11-01 failed preparation requires an observed candidate barrier", async () => {
  const module = await import("../scenarios/C11-01.mjs");
  assert.equal(typeof module.projectFailedPreparation, "function");

  const withoutPreparation = module.projectFailedPreparation({
    events: ["transition-rejected", "current-reused"],
    failedTransition: true,
    currentUsable: true,
    sameSession: true,
  });
  assert.equal(withoutPreparation.complete, false);

  const afterPreparation = module.projectFailedPreparation({
    events: ["candidate-prepared", "transition-rejected", "current-reused"],
    failedTransition: true,
    currentUsable: true,
    sameSession: true,
  });
  assert.equal(afterPreparation.complete, true);
});

test("C11-02 projects variant-specific close evidence", async () => {
  const module = await import("../scenarios/C11-02.mjs");
  assert.equal(typeof module.projectCloseEvidence, "function");

  const cases = {
    "manager-close": ["active", "manager-close-requested", "closed"],
    "slot-close": ["active", "slot-close-requested", "slot-close-requested", "closed"],
    "tree-close": ["active", "descendant-registered", "owner-close-requested", "descendant-closed", "closed"],
    "in-flight-close": ["active", "acquisition-started", "owner-close-requested", "acquisition-registered", "descendant-closed", "closed"],
    "activated-unpublished-candidate": ["active", "candidate-activated", "owner-close-requested", "candidate-cancelled", "closed"],
  };

  for (const [variant, events] of Object.entries(cases)) {
    assert.deepEqual(module.projectCloseEvidence(variant, events), {
      complete: true,
      operation: variant,
      source: "conformance-driver",
      controlSteps: events,
    });
  }
  assert.equal(
    module.projectCloseEvidence("tree-close", cases["manager-close"]).complete,
    false,
  );
});

test("C11 cleanup only succeeds for owner-observed resources", async () => {
  const lifecycle = await import("../fixtures/lifecycle-control.mjs");
  assert.equal(typeof lifecycle.projectLifecycleCleanup, "function");

  assert.deepEqual(lifecycle.projectLifecycleCleanup({}), {
    complete: false,
    observedKinds: [],
    remaining: {},
  });
  assert.deepEqual(lifecycle.projectLifecycleCleanup({
    generation: {
      registered: { childPids: [], callbackIds: [] },
      closing: { childPids: [], callbackIds: [] },
      closed: { childPids: [1234], callbackIds: ["callback-1"] },
    },
  }), {
    complete: true,
    observedKinds: ["childPids", "callbackIds"],
    remaining: { childPids: [], callbackIds: [] },
  });
});

test("C11-03 derives mutation transactionality from recorded overlap events", async () => {
  const module = await import("../scenarios/C11-03.mjs");
  assert.equal(typeof module.projectMutationEvidence, "function");

  const finalStateOnly = module.projectMutationEvidence({
    outcome: "accepted",
    providerApplied: true,
    mcpApplied: true,
    responseSucceeded: true,
    events: [],
  });
  assert.equal(finalStateOnly.transactional, false);
  assert.deepEqual(finalStateOnly.sequence, []);

  const events = [
    "provider-mutation-submitted",
    "provider-candidate-prepared",
    "mcp-mutation-submitted",
    "provider-candidate-activated",
    "provider-before-publish",
    "provider-published",
    "mcp-candidate-prepared",
    "mcp-candidate-activated",
    "mcp-before-publish",
    "mcp-published",
  ];
  const projected = module.projectMutationEvidence({
    outcome: "accepted",
    providerApplied: true,
    mcpApplied: true,
    responseSucceeded: true,
    events,
  });
  assert.equal(projected.transactional, true);
  assert.deepEqual(projected.sequence, events);
});

test("C11-01 rejects and retains Legacy early-publication evidence", async (t) => {
  await withSandbox(t, "c11-01-projector", async (sandbox) => {
    const lifecycle = fakeLifecycle();
    const prepared = await prepareRollback({
      sandbox,
      registry: {},
      cell: cell("C11-01", "concurrent-transition-rollback", "legacy-node"),
      fixtures: {
        "lifecycle-control": lifecycle,
        "session-history": {
          async materializeSessionHistory({ path }) {
            await writeFile(path, "fixture history\n");
          },
        },
      },
    });
    assert.equal(prepared.rpcSteps, undefined);
    assert.equal(prepared.productExecutions.length, 2);
    await runControlSteps(prepared.productExecutions[0].rpcSteps, 1234);
    await runControlSteps(prepared.productExecutions[1].rpcSteps, 5678);
    const resumePath = join(sandbox.cwd, "concurrent-resume-source.jsonl");
    const restartPath = join(sandbox.cwd, "concurrent-restart-source.jsonl");
    const phaseFiles = {
      reload: restartPath,
      new: join(sandbox.sessionDir, "new.jsonl"),
      resume: resumePath,
      fork: join(sandbox.sessionDir, "fork.jsonl"),
    };
    const previousFiles = {
      reload: restartPath,
      new: restartPath,
      resume: phaseFiles.new,
      fork: phaseFiles.resume,
    };
    const records = [{
      type: "response",
      id: "c11-01:concurrent-transition-rollback:before",
      command: "get_state",
      success: true,
      data: { sessionFile: restartPath },
    }];
    const commands = { reload: "prompt", new: "new_session", resume: "switch_session", fork: "fork" };
    for (const phase of ["reload", "new", "resume", "fork"]) {
      for (const stage of ["cleanup", "prepared", "activated", "before-publish"]) {
        const candidateVisible = phase !== "reload" && ["activated", "before-publish"].includes(stage);
        records.push({
          type: "response",
          id: `c11-01:concurrent-transition-rollback:${phase}-${stage}`,
          command: "get_state",
          success: true,
          data: { sessionFile: candidateVisible ? phaseFiles[phase] : previousFiles[phase] },
        });
      }
      records.push(
        {
          type: "response",
          id: `c11-01:concurrent-transition-rollback:${phase}`,
          command: commands[phase],
          success: true,
        },
        {
          type: "response",
          id: `c11-01:concurrent-transition-rollback:${phase}-after`,
          command: "get_state",
          success: true,
          data: { sessionFile: phaseFiles[phase] },
        },
      );
    }

    const restartStdout = JSON.stringify({
      type: "response",
      id: "c11-01:concurrent-transition-rollback:restart-before",
      command: "get_state",
      success: true,
      data: { sessionId: "restart-session", sessionFile: restartPath },
    });
    records[0].data.sessionId = "restart-session";
    const transitionStdout = records.map(JSON.stringify).join("\n");
    const projected = await projectRollback({
      endpoint: "legacy-node",
      stdout: `${restartStdout}${transitionStdout}`,
      outcome: { status: "exited", exitCode: 0 },
      executions: [
        {
          stdout: restartStdout,
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
        {
          stdout: transitionStdout,
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
      ],
    });
    assert.deepEqual(projected.transition.order, ["restart", "reload", "new", "resume", "fork"]);
    assert.equal(projected.transition.restartObserved, true);
    assert.equal(projected.rollback.partialPublication, true);
    assert.equal(projected.succeeded, false);
  });
});

test("C11-01 requires observed restart preparation before concurrent success", async (t) => {
  await withSandbox(t, "c11-01-restart", async (sandbox) => {
    const prepared = await prepareRollback({
      sandbox,
      registry: {},
      cell: cell("C11-01", "concurrent-transition-rollback", "rust-node"),
      fixtures: {
        "lifecycle-control": fakeLifecycle(),
        "session-history": {
          async materializeSessionHistory({ path }) {
            await writeFile(path, "fixture history\n");
          },
        },
      },
    });
    const restartPath = join(sandbox.cwd, "concurrent-restart-source.jsonl");
    const resumePath = join(sandbox.cwd, "concurrent-resume-source.jsonl");
    const phaseFiles = {
      reload: restartPath,
      new: join(sandbox.sessionDir, "new.jsonl"),
      resume: resumePath,
      fork: join(sandbox.sessionDir, "fork.jsonl"),
    };
    const previousFiles = {
      reload: restartPath,
      new: restartPath,
      resume: phaseFiles.new,
      fork: phaseFiles.resume,
    };
    const records = [{
      type: "response",
      id: "c11-01:concurrent-transition-rollback:before",
      command: "get_state",
      success: true,
      data: { sessionFile: restartPath },
    }];
    const commands = { reload: "prompt", new: "new_session", resume: "switch_session", fork: "fork" };
    for (const phase of ["reload", "new", "resume", "fork"]) {
      for (const stage of ["prepared", "cleanup", "activated", "before-publish"]) {
        records.push({
          type: "response",
          id: `c11-01:concurrent-transition-rollback:${phase}-${stage}`,
          command: "get_state",
          success: true,
          data: { sessionFile: previousFiles[phase] },
        });
      }
      records.push(
        {
          type: "response",
          id: `c11-01:concurrent-transition-rollback:${phase}`,
          command: commands[phase],
          success: true,
        },
        {
          type: "response",
          id: `c11-01:concurrent-transition-rollback:${phase}-after`,
          command: "get_state",
          success: true,
          data: { sessionFile: phaseFiles[phase] },
        },
      );
    }
    assert.equal(prepared.rpcSteps, undefined);
    assert.equal(prepared.productExecutions.length, 2);
    const restartStdout = JSON.stringify({
      type: "response",
      id: "c11-01:concurrent-transition-rollback:restart-before",
      command: "get_state",
      success: true,
      data: { sessionId: "restart-session", sessionFile: restartPath },
    });
    records[0].data.sessionId = "restart-session";
    const transitionStdout = records.map(JSON.stringify).join("\n");
    const result = {
      endpoint: "rust-node",
      stdout: `${restartStdout}${transitionStdout}`,
      outcome: { status: "exited", exitCode: 0 },
      executions: [
        {
          stdout: restartStdout,
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
        {
          stdout: transitionStdout,
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
      ],
    };

    await runControlSteps(prepared.productExecutions[0].rpcSteps, 1234);
    const withoutRestart = await projectRollback(result);
    assert.equal(withoutRestart.rollback.partialPublication, false);
    assert.equal(withoutRestart.transition.restartObserved, false);
    assert.equal(withoutRestart.succeeded, false);

    await runControlSteps(prepared.productExecutions[1].rpcSteps, 5678);
    const withRestart = await projectRollback(result);
    assert.equal(withRestart.transition.restartObserved, true);
    assert.equal(withRestart.succeeded, true);

    const failedFirstExecution = await projectRollback({
      ...result,
      executions: [
        {
          stdout: restartStdout,
          outcome: { status: "exited", exitCode: 7, signal: null },
        },
        {
          stdout: transitionStdout,
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
      ],
    });
    assert.equal(failedFirstExecution.transition.restartObserved, false);
    assert.equal(failedFirstExecution.succeeded, false);

    const switchedSession = await projectRollback({
      ...result,
      executions: [
        {
          stdout: JSON.stringify({
            type: "response",
            id: "c11-01:concurrent-transition-rollback:restart-before",
            command: "get_state",
            success: true,
            data: { sessionId: "different-session", sessionFile: restartPath },
          }),
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
        result.executions[1],
      ],
    });
    assert.equal(switchedSession.transition.restartObserved, false);
    assert.equal(switchedSession.succeeded, false);
  });
});

test("C11-01 standalone restart requires two successful product executions", async (t) => {
  await withSandbox(t, "c11-01-standalone-restart", async (sandbox) => {
    const prepared = await prepareRollback({
      sandbox,
      registry: {},
      cell: cell(
        "C11-01",
        "concurrent-transition-rollback",
        "rust-standalone",
        "product-divergence",
      ),
      fixtures: {
        "lifecycle-control": fakeLifecycle(),
        "session-history": {
          async materializeSessionHistory({ path }) {
            await writeFile(path, "fixture history\n");
          },
        },
      },
    });
    assert.equal(prepared.productExecutions.length, 2);
    await runControlSteps(prepared.productExecutions[0].rpcSteps, 1234);
    await runControlSteps(prepared.productExecutions[1].rpcSteps, 5678);

    const restartPath = join(sandbox.cwd, "concurrent-restart-source.jsonl");
    const resumePath = join(sandbox.cwd, "concurrent-resume-source.jsonl");
    const newPath = join(sandbox.sessionDir, "new.jsonl");
    const forkPath = join(sandbox.sessionDir, "fork.jsonl");
    const records = [
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:before",
        command: "get_state",
        success: true,
        data: { sessionFile: restartPath },
      },
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:new",
        command: "new_session",
        success: true,
      },
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:new-after",
        command: "get_state",
        success: true,
        data: { sessionFile: newPath },
      },
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:resume",
        command: "switch_session",
        success: true,
      },
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:resume-after",
        command: "get_state",
        success: true,
        data: { sessionFile: resumePath },
      },
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:fork",
        command: "fork",
        success: true,
      },
      {
        type: "response",
        id: "c11-01:concurrent-transition-rollback:fork-after",
        command: "get_state",
        success: true,
        data: { sessionFile: forkPath },
      },
    ];
    records[0].data.sessionId = "restart-session";
    const transitionStdout = records.map(JSON.stringify).join("\n");
    const successfulExecution = {
      stdout: transitionStdout,
      outcome: { status: "exited", exitCode: 0, signal: null },
    };
    const result = {
      endpoint: "rust-standalone",
      stdout: transitionStdout,
      outcome: { status: "exited", exitCode: 0 },
      executions: [
        {
          stdout: JSON.stringify({
            type: "response",
            id: "c11-01:concurrent-transition-rollback:restart-before",
            command: "get_state",
            success: true,
            data: { sessionId: "restart-session", sessionFile: restartPath },
          }),
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
        successfulExecution,
      ],
    };

    const restarted = await projectRollback(result);
    assert.equal(restarted.transition.restartObserved, true);
    assert.equal(restarted.succeeded, true);

    const failedRestart = await projectRollback({
      ...result,
      executions: [
        {
          stdout: result.executions[0].stdout,
          outcome: { status: "exited", exitCode: 7, signal: null },
        },
        successfulExecution,
      ],
    });
    assert.equal(failedRestart.transition.restartObserved, false);
    assert.equal(failedRestart.succeeded, false);

    const switchedSession = await projectRollback({
      ...result,
      executions: [
        {
          stdout: JSON.stringify({
            type: "response",
            id: "c11-01:concurrent-transition-rollback:restart-before",
            command: "get_state",
            success: true,
            data: { sessionId: "different-session", sessionFile: restartPath },
          }),
          outcome: { status: "exited", exitCode: 0, signal: null },
        },
        successfulExecution,
      ],
    });
    assert.equal(switchedSession.transition.restartObserved, false);
    assert.equal(switchedSession.succeeded, false);
  });
});

test("C11-01 failed replacement reaches candidate preparation before rejection", async (t) => {
  await withSandbox(t, "c11-01-failed", async (sandbox) => {
    const lifecycle = fakeLifecycle();
    const prepared = await prepareRollback({
      sandbox,
      registry: {},
      cell: cell("C11-01", "failed-preparation-rollback", "rust-node"),
      fixtures: { "lifecycle-control": lifecycle },
    });
    await runControlSteps(prepared.rpcSteps);
    await writeFile(
      join(sandbox.cwd, "c11-current-generation.marker"),
      "c11-01-failed-preparation-rollback-rust-node:startup",
    );
    const before = { sessionId: "active", sessionFile: "/tmp/active.jsonl" };
    const records = [
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:before",
        command: "get_state",
        success: true,
        data: before,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:transition",
        command: "prompt",
        success: false,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:usable",
        command: "prompt",
        success: true,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:after",
        command: "get_state",
        success: true,
        data: before,
      },
    ];
    const projected = await projectRollback({
      endpoint: "rust-node",
      stdout: records.map(JSON.stringify).join("\n"),
      outcome: { status: "exited", exitCode: 0 },
    });
    assert.equal(projected.transition.preparationObserved, true);
    assert.equal(projected.rollback.oldGenerationUsable, true);
    assert.equal(projected.succeeded, true);
  });
});

test("C11-01 core state commands do not prove the old extension generation is usable", async (t) => {
  await withSandbox(t, "c11-01-core-only", async (sandbox) => {
    const prepared = await prepareRollback({
      sandbox,
      registry: {},
      cell: cell("C11-01", "failed-preparation-rollback", "rust-node"),
      fixtures: { "lifecycle-control": fakeLifecycle() },
    });
    await runControlSteps(prepared.rpcSteps);
    const before = { sessionId: "active", sessionFile: "/tmp/active.jsonl" };
    const records = [
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:before",
        command: "get_state",
        success: true,
        data: before,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:transition",
        command: "prompt",
        success: false,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:usable",
        command: "set_session_name",
        success: true,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:after",
        command: "get_state",
        success: true,
        data: { ...before, sessionName: "c11-old-generation-usable" },
      },
    ];
    const projected = await projectRollback({
      endpoint: "rust-node",
      stdout: records.map(JSON.stringify).join("\n"),
      outcome: { status: "exited", exitCode: 0 },
    });
    assert.equal(projected.rollback.oldGenerationUsable, false);
    assert.equal(projected.succeeded, false);
  });
});

test("C11-01 standalone preflight rejection does not claim candidate preparation", async (t) => {
  await withSandbox(t, "c11-01-standalone-preflight", async (sandbox) => {
    const scenario = C11_01.createScenario({
      cell: cell(
        "C11-01",
        "failed-preparation-rollback",
        "rust-standalone",
        "product-divergence",
      ),
    });
    const prepared = await prepareRollback({
      sandbox,
      registry: {},
      cell: scenario.cell,
      fixtures: { "lifecycle-control": fakeLifecycle() },
    });
    await runControlSteps(prepared.rpcSteps);
    const before = { sessionId: "active", sessionFile: "/tmp/active.jsonl" };
    const records = [
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:before",
        command: "get_state",
        success: true,
        data: before,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:transition",
        command: "switch_session",
        success: false,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:usable",
        command: "set_session_name",
        success: true,
      },
      {
        type: "response",
        id: "c11-01:failed-preparation-rollback:after",
        command: "get_state",
        success: true,
        data: { ...before, sessionName: "c11-old-generation-usable" },
      },
    ];
    const projected = await projectRollback({
      endpoint: "rust-standalone",
      stdout: records.map(JSON.stringify).join("\n"),
      outcome: { status: "exited", exitCode: 0 },
    });
    assert.equal(projected.transition.preparationObserved, false);
    assert.equal(projected.rollback.oldGenerationUsable, false);
    assert.equal(projected.succeeded, false);
    assert.equal(projected.regressionReference, scenario.regressionReference);

    const rejectedEvidence = await projectRollback({
      endpoint: "rust-standalone",
      stdout: records.map((record) => JSON.stringify(
        record.id.endsWith(":after")
          ? { ...record, data: { ...before, sessionFile: "/tmp/replacement.jsonl" } }
          : record,
      )).join("\n"),
      outcome: { status: "exited", exitCode: 0 },
    });
    assert.equal(rejectedEvidence.succeeded, false);
    assert.equal(rejectedEvidence.regressionReference, null);
  });
});

test("C11-02 prepared variants emit their exact driver control contracts", async (t) => {
  await withSandbox(t, "c11-02-events", async (sandbox) => {
    const expected = {
      "manager-close": ["active", "manager-close-requested", "closed"],
      "slot-close": ["active", "slot-close-requested", "slot-close-requested", "closed"],
      "tree-close": ["active", "descendant-registered", "owner-close-requested", "descendant-closed", "closed"],
      "in-flight-close": ["active", "acquisition-started", "owner-close-requested", "acquisition-registered", "descendant-closed", "closed"],
      "activated-unpublished-candidate": ["active", "candidate-activated", "owner-close-requested", "candidate-cancelled", "closed"],
    };
    for (const [variant, events] of Object.entries(expected)) {
      const prepared = await prepareClose({
        sandbox,
        registry: {},
        cell: cell("C11-02", variant, "rust-standalone", "product-divergence"),
        fixtures: { "lifecycle-control": fakeLifecycle() },
      });
      await runControlSteps(prepared.rpcSteps);
      const projected = await projectClose({
        endpoint: "rust-standalone",
        stdout: JSON.stringify({
          type: "response",
          id: `c11-02:${variant}:active`,
          command: "get_state",
          success: true,
        }),
        outcome: { status: "exited", exitCode: 0 },
      });
      assert.equal(projected.close.source, "conformance-driver");
      assert.deepEqual(projected.close.controlSteps, events);
      assert.equal(projected.succeeded, true);
    }
  });
});

test("C11-03 projector returns controller-recorded mutation and publication events", async (t) => {
  await withSandbox(t, "c11-03-events", async (sandbox) => {
    let markerPath;
    const prepared = await prepareMutation({
      sandbox,
      registry: {},
      cell: cell("C11-03", "dynamic-mutation-interleaving", "rust-node"),
      fixtures: {
        "lifecycle-control": fakeLifecycle({
          async onRelease(generationId, barrier) {
            if (generationId.endsWith(":mcp") && barrier === "candidatePrepared") {
              await writeFile(markerPath, JSON.stringify({ pid: 999_999 }));
            }
          },
        }),
      },
    });
    assert.equal(typeof prepared.environment.PI_CONFORMANCE_MCP_MARKER, "string");
    markerPath = prepared.environment.PI_CONFORMANCE_MCP_MARKER;
    await runControlSteps(prepared.rpcSteps);
    const records = [
      {
        type: "response",
        id: "c11-03:dynamic-mutation-interleaving:probe",
        command: "get_state",
        success: true,
      },
      {
        type: "response",
        id: "c11-03:dynamic-mutation-interleaving:mutation",
        command: "prompt",
        success: true,
      },
      {
        type: "response",
        id: "c11-03:dynamic-mutation-interleaving:models",
        command: "get_available_models",
        success: true,
        data: { models: [{ provider: "lifecycle-provider", id: "lifecycle-model" }] },
      },
      {
        type: "response",
        id: "c11-03:dynamic-mutation-interleaving:settled",
        command: "get_state",
        success: true,
        data: { sessionName: JSON.stringify({ providerApplied: true, mcpApplied: true }) },
      },
    ];
    const projected = await projectMutation({
      endpoint: "rust-node",
      stdout: records.map(JSON.stringify).join("\n"),
      outcome: { status: "exited", exitCode: 0 },
    });
    assert.deepEqual(projected.mutation.sequence, [
      "provider-mutation-submitted",
      "provider-candidate-prepared",
      "mcp-mutation-submitted",
      "provider-candidate-activated",
      "provider-before-publish",
      "provider-published",
      "mcp-candidate-prepared",
      "mcp-candidate-activated",
      "mcp-before-publish",
      "mcp-published",
    ]);
    assert.equal(projected.mutation.transactional, true);
    assert.deepEqual(projected.transport, { started: true, closed: true });
    assert.equal(projected.succeeded, true);
  });
});

test("C11-03 cleanup projection omits endpoint-specific mutation ordering", async (t) => {
  await withSandbox(t, "c11-03-cleanup-projection", async (sandbox) => {
    const prepared = await prepareMutation({
      sandbox,
      registry: {},
      cell: cell("C11-03", "complete-resource-cleanup", "rust-node"),
      fixtures: { "lifecycle-control": fakeLifecycle() },
    });
    await writeFile(
      prepared.environment.PI_CONFORMANCE_MCP_MARKER,
      JSON.stringify({ pid: 999_999 }),
    );
    await runControlSteps(prepared.rpcSteps);
    const records = [
      {
        type: "response",
        id: "c11-03:complete-resource-cleanup:probe",
        command: "get_state",
        success: true,
      },
      {
        type: "response",
        id: "c11-03:complete-resource-cleanup:mutation",
        command: "prompt",
        success: true,
      },
      {
        type: "response",
        id: "c11-03:complete-resource-cleanup:models",
        command: "get_available_models",
        success: true,
        data: { models: [{ provider: "lifecycle-provider", id: "lifecycle-model" }] },
      },
      {
        type: "response",
        id: "c11-03:complete-resource-cleanup:settled",
        command: "get_state",
        success: true,
        data: { sessionName: JSON.stringify({ providerApplied: true, mcpApplied: true }) },
      },
    ];
    const projected = await projectMutation({
      endpoint: "rust-node",
      stdout: records.map(JSON.stringify).join("\n"),
      outcome: { status: "exited", exitCode: 0 },
    });
    assert.equal(Object.hasOwn(projected.mutation, "sequence"), false);
    assert.equal(Object.hasOwn(projected.mutation, "transactional"), false);
    assert.deepEqual(projected.transport, { started: true, closed: true });
    assert.equal(projected.cleanup.complete, true);
    assert.equal(projected.succeeded, true);
  });
});
