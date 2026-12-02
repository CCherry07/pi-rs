import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";

import { divergenceCellKey } from "./divergences.mjs";

const EVIDENCE_STATES = ["D", "P", "R", "O", "S", "Blocked", "Failed"];

function isFormalComplete(runIndex) {
  return (
    runIndex.mode === "formal" &&
    runIndex.complete === true &&
    runIndex.sources?.rust?.dirty === false &&
    runIndex.sources?.legacy?.dirty === false &&
    runIndex.sources?.legacy?.matchesExpectedCommit === true &&
    (runIndex.missingCells?.length ?? 0) === 0 &&
    (runIndex.failedCells?.length ?? 0) === 0 &&
    (runIndex.blockedCells?.length ?? 0) === 0 &&
    runIndex.observedCells === runIndex.totalRequiredCells
  );
}

export function renderReport(runIndex, divergences = null, options = {}) {
  const status = isFormalComplete(runIndex) ? "COMPLETE" : "INCOMPLETE";
  const counts = runIndex.countsByState ?? {};
  const byGroup = runIndex.countsByGroup ?? {};
  const missingCells = runIndex.missingCells ?? [];
  const failedCells = runIndex.failedCells ?? [];
  const blockedCells = runIndex.blockedCells ?? [];
  const gatesNotRun = runIndex.gatesNotRun ?? options.gatesNotRun ?? [];
  const historicalRefs = options.historicalOracleReferences ?? [
    "docs/prompt-conformance.md",
    "docs/tool-test-conformance.md",
    "docs/rpc-conformance.md",
    "docs/mcp-post-auth-gap-matrix.md",
  ];

  const activeDivergenceByCell = new Map();
  if (divergences?.entries) {
    for (const entry of divergences.entries) {
      if (entry.status !== "active") continue;
      for (const cell of entry.cells) {
        activeDivergenceByCell.set(divergenceCellKey(cell), entry);
      }
    }
  }

  const lines = [
    "# Legacy Pi Core Conformance Report",
    "",
    `- Status: **${status}**`,
    `- Mode: \`${runIndex.mode ?? "unknown"}\``,
    `- Run Nonce: \`${runIndex.runNonce ?? "none"}\``,
    `- Rust Commit: \`${runIndex.sources?.rust?.commit ?? "unknown"}\` (dirty: \`${String(runIndex.sources?.rust?.dirty ?? true)}\`)`,
    `- Legacy Oracle Commit: \`${runIndex.sources?.legacy?.commit ?? "unknown"}\` (dirty: \`${String(runIndex.sources?.legacy?.dirty ?? true)}\`, matches pinned: \`${String(runIndex.sources?.legacy?.matchesExpectedCommit ?? false)}\`)`,
    `- Manifest SHA-256: \`${runIndex.manifestSha256 ?? "unknown"}\``,
    `- Platforms: ${(runIndex.platforms ?? []).join(", ") || "none"}`,
    `- Required Cells: ${runIndex.totalRequiredCells ?? 0}`,
    `- Observed Cells: ${runIndex.observedCells ?? 0}`,
    "",
    "## Evidence Counts by State",
    "",
    "| State | Count |",
    "| --- | ---: |",
  ];

  for (const state of EVIDENCE_STATES) {
    lines.push(`| ${state} | ${counts[state] ?? 0} |`);
  }

  lines.push(
    "",
    "## Evidence Counts by Scenario Group",
    "",
    "| Group | D | P | R | O | S | Blocked | Failed |",
    "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
  );

  for (const group of Object.keys(byGroup).sort()) {
    const g = byGroup[group];
    lines.push(
      `| ${group} | ${g.D ?? 0} | ${g.P ?? 0} | ${g.R ?? 0} | ${g.O ?? 0} | ${g.S ?? 0} | ${g.Blocked ?? 0} | ${g.Failed ?? 0} |`,
    );
  }

  lines.push("", "## Missing, Failed, and Blocked Cells", "");
  if (missingCells.length === 0 && failedCells.length === 0 && blockedCells.length === 0) {
    lines.push("None.");
  } else {
    if (missingCells.length > 0) {
      lines.push("### Missing Cells", "");
      for (const cell of missingCells) lines.push(`- \`${cell}\``);
      lines.push("");
    }
    if (failedCells.length > 0) {
      lines.push("### Failed Cells", "");
      for (const cell of failedCells) lines.push(`- \`${cell}\``);
      lines.push("");
    }
    if (blockedCells.length > 0) {
      lines.push("### Blocked Cells", "");
      for (const cell of blockedCells) lines.push(`- \`${cell}\``);
      lines.push("");
    }
  }

  lines.push("", "## Approved Product Divergences (`P`)", "");
  if (divergences?.entries?.length) {
    lines.push("| ID | Status | Cells Covered | Approval Reference |", "| --- | --- | ---: | --- |");
    for (const entry of divergences.entries) {
      lines.push(
        `| ${entry.id} | ${entry.status} | ${entry.cells.length} | \`${entry.approvalReference}\` |`,
      );
    }
  } else {
    lines.push("No divergence register supplied.");
  }

  const pCells = (runIndex.cells ?? []).filter((entry) => entry.state === "P");
  if (pCells.length > 0 && activeDivergenceByCell.size > 0) {
    const uncovered = pCells.filter(
      (entry) => !activeDivergenceByCell.has(divergenceCellKey(entry.cell)),
    );
    if (uncovered.length > 0) {
      lines.push("", "### Uncovered `P` Cells", "");
      for (const entry of uncovered) {
        lines.push(`- \`${divergenceCellKey(entry.cell)}\``);
      }
    }
  }

  lines.push("", "## Historical Oracle References", "");
  for (const ref of historicalRefs) {
    lines.push(`- \`${ref}\``);
  }

  lines.push("", "## Gates Not Run", "");
  if (gatesNotRun.length === 0) {
    lines.push("None.");
  } else {
    for (const gate of gatesNotRun) {
      lines.push(`- ${gate}`);
    }
  }

  lines.push("");
  return lines.join("\n");
}

export async function writeReportFromRun({ runDir, outputPath, divergences = null, options = {} }) {
  const indexPath = join(resolve(runDir), "run-index.json");
  const runIndex = JSON.parse(await readFile(indexPath, "utf8"));
  const markdown = renderReport(runIndex, divergences, options);
  const resolvedOut = resolve(outputPath);
  await mkdir(dirname(resolvedOut), { recursive: true });
  await writeFile(resolvedOut, markdown, "utf8");
  return { outputPath: resolvedOut, status: isFormalComplete(runIndex) ? "COMPLETE" : "INCOMPLETE" };
}
