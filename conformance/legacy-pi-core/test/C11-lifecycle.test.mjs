import assert from "node:assert/strict";
import test from "node:test";

import { C11_01, projectRollback } from "../scenarios/C11-01.mjs";
import { C11_02 } from "../scenarios/C11-02.mjs";
import { C11_03, projectMutation } from "../scenarios/C11-03.mjs";
import { classifyProductDivergence } from "../drivers/run.mjs";

const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";

function cell(scenarioId, variantId, endpoint = "rust-standalone", acceptanceKind = "dual") {
  return { scenarioId, variantId, endpoint, platform, acceptanceKind };
}

test("C11 lifecycle scenarios expose the manifest variants", () => {
  assert.equal(typeof C11_01.createScenario, "function");
  assert.equal(typeof C11_02.createScenario, "function");
  assert.equal(typeof C11_03.createScenario, "function");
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
  assert.equal(projected.rollback.oldGenerationUsable, true);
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
});
