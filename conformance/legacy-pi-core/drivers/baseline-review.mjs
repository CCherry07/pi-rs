import { createHash } from "node:crypto";
import { copyFile, mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { basename, isAbsolute, join, relative, resolve, sep } from "node:path";

export class BaselineReviewError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "BaselineReviewError";
    this.code = code;
  }
}

function fail(code, message) {
  throw new BaselineReviewError(code, message);
}

function sha256Buffer(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

function isContained(parent, child) {
  const rel = relative(parent, child);
  return rel === "" || (!isAbsolute(rel) && rel !== ".." && !rel.startsWith(`..${sep}`));
}

function computeLineDiff(oldText, newText) {
  const oldLines = oldText.split(/\r?\n/);
  const newLines = newText.split(/\r?\n/);
  const lines = [];
  const max = Math.max(oldLines.length, newLines.length);
  for (let i = 0; i < max; i += 1) {
    const a = oldLines[i];
    const b = newLines[i];
    if (a === b) continue;
    if (a !== undefined) lines.push(`- ${a}`);
    if (b !== undefined) lines.push(`+ ${b}`);
  }
  return lines;
}

export async function createBaselineDiff({
  oracleReceiptDir,
  baselineDir,
  expectedOldHash,
  outputDir,
}) {
  const resolvedReceipt = resolve(oracleReceiptDir);
  const resolvedBaseline = resolve(baselineDir);
  const resolvedOutput = resolve(outputDir);

  if (isContained(resolvedBaseline, resolvedOutput)) {
    fail(
      "ERR_BASELINE_REVIEW_PATH",
      "Baseline review output directory must be outside baselines/",
    );
  }

  const receipt = JSON.parse(await readFile(join(resolvedReceipt, "receipt.json"), "utf8"));
  if (!receipt.targetBaselineFile || !receipt.semanticPath || !receipt.rawPath) {
    fail("ERR_BASELINE_RECEIPT", "Oracle receipt is missing targetBaselineFile, semanticPath, or rawPath");
  }
  if (!Array.isArray(receipt.cells) || receipt.cells.length === 0) {
    fail("ERR_BASELINE_RECEIPT", "Oracle receipt must list exact scenario/variant cells");
  }

  const baselineFilePath = join(resolvedBaseline, receipt.targetBaselineFile);
  const oldBytes = await readFile(baselineFilePath);
  const actualOldHash = sha256Buffer(oldBytes);
  if (actualOldHash !== expectedOldHash) {
    fail(
      "ERR_BASELINE_OLD_HASH",
      `Expected baseline hash ${expectedOldHash} does not match current ${actualOldHash}`,
    );
  }

  const newSemanticPath = join(resolvedReceipt, receipt.semanticPath);
  const newRawPath = join(resolvedReceipt, receipt.rawPath);
  const newSemanticBytes = await readFile(newSemanticPath);
  const newRawBytes = await readFile(newRawPath);
  const newSemanticSha256 = sha256Buffer(newSemanticBytes);
  const newRawSha256 = sha256Buffer(newRawBytes);
  const changed = actualOldHash !== newSemanticSha256;
  const diffLines = computeLineDiff(oldBytes.toString("utf8"), newSemanticBytes.toString("utf8"));

  await mkdir(join(resolvedOutput, "old"), { recursive: true });
  await mkdir(join(resolvedOutput, "new"), { recursive: true });

  await writeFile(join(resolvedOutput, "old", basename(baselineFilePath)), oldBytes);
  await writeFile(join(resolvedOutput, "new", basename(newSemanticPath)), newSemanticBytes);
  await writeFile(join(resolvedOutput, "new", basename(newRawPath)), newRawBytes);

  const reviewManifest = {
    schemaVersion: 1,
    targetBaselineFile: receipt.targetBaselineFile,
    cells: [...receipt.cells],
    expectedOldHash: actualOldHash,
    newSemanticSha256,
    newRawSha256,
    changed,
    noOp: !changed,
    oldSemanticArtifact: `old/${basename(baselineFilePath)}`,
    newSemanticArtifact: `new/${basename(newSemanticPath)}`,
    newRawArtifact: `new/${basename(newRawPath)}`,
    diffLineCount: diffLines.length,
  };

  await writeFile(
    join(resolvedOutput, "diff.json"),
    `${JSON.stringify({ changed, lines: diffLines }, null, 2)}\n`,
    "utf8",
  );
  await writeFile(
    join(resolvedOutput, "diff.md"),
    `# Baseline Review Diff: ${receipt.targetBaselineFile}\n\n\`\`\`diff\n${diffLines.join("\n")}\n\`\`\`\n`,
    "utf8",
  );
  await writeFile(
    join(resolvedOutput, "review-manifest.json"),
    `${JSON.stringify(reviewManifest, null, 2)}\n`,
    "utf8",
  );

  return reviewManifest;
}

export async function promoteBaseline({
  reviewDir,
  approvalPath,
  baselineDir,
  sourceMode = "manual",
}) {
  if (sourceMode !== "manual") {
    fail(
      "ERR_BASELINE_MANUAL_ONLY",
      `Baseline promotion cannot run automatically from mode "${sourceMode}"`,
    );
  }

  const resolvedReview = resolve(reviewDir);
  const resolvedBaseline = resolve(baselineDir);
  const review = JSON.parse(await readFile(join(resolvedReview, "review-manifest.json"), "utf8"));
  const approval = JSON.parse(await readFile(resolve(approvalPath), "utf8"));

  if (
    typeof approval.approvedBy !== "string" ||
    approval.approvedBy.trim().length === 0 ||
    typeof approval.approvedAt !== "string" ||
    approval.approvedAt.trim().length === 0
  ) {
    fail("ERR_BASELINE_APPROVAL", "Approval file must specify approvedBy and approvedAt");
  }

  if (
    !Array.isArray(approval.cells) ||
    approval.cells.length === 0 ||
    approval.cells.some((c) => typeof c !== "string" || c.includes("*") || c.includes("?"))
  ) {
    fail("ERR_BASELINE_APPROVAL", "Approval must list exact non-wildcard scenario/variant cells");
  }

  const expectedCells = [...review.cells].sort();
  const approvedCells = [...approval.cells].sort();
  if (JSON.stringify(expectedCells) !== JSON.stringify(approvedCells)) {
    fail("ERR_BASELINE_APPROVAL", "Approval cells do not exactly match the review manifest");
  }

  if (
    approval.expectedOldHash !== review.expectedOldHash ||
    approval.expectedNewHash !== review.newSemanticSha256
  ) {
    fail("ERR_BASELINE_APPROVAL", "Approval hashes do not match the review manifest");
  }

  const targetPath = join(resolvedBaseline, review.targetBaselineFile);
  const currentBytes = await readFile(targetPath);
  const currentHash = sha256Buffer(currentBytes);
  if (currentHash !== review.expectedOldHash) {
    fail(
      "ERR_BASELINE_CONFLICT",
      `Baseline file changed concurrently: expected ${review.expectedOldHash}, found ${currentHash}`,
    );
  }

  if (review.noOp) {
    return {
      promoted: false,
      noOp: true,
      targetBaselineFile: review.targetBaselineFile,
      sha256: currentHash,
    };
  }

  const reviewedSemanticPath = join(resolvedReview, review.newSemanticArtifact);
  const stagedPath = `${targetPath}.promoting.${process.pid}.tmp`;
  await copyFile(reviewedSemanticPath, stagedPath);
  await rename(stagedPath, targetPath);

  return {
    promoted: true,
    noOp: false,
    targetBaselineFile: review.targetBaselineFile,
    previousSha256: review.expectedOldHash,
    sha256: review.newSemanticSha256,
    approvedBy: approval.approvedBy,
    cells: approvedCells,
  };
}
