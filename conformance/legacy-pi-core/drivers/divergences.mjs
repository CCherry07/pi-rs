import { readFile } from "node:fs/promises";

import { expandRequiredCells, validateManifest } from "./manifest.mjs";

const ENTRY_ID_PATTERN = /^LPCD-[0-9]{4}$/u;
const DATE_PATTERN = /^[0-9]{4}-[0-9]{2}-[0-9]{2}$/u;
const STATUS_VALUES = new Set(["active", "reopened", "retired"]);
const ALLOWED_ENTRY_FIELDS = new Set([
  "id",
  "status",
  "cells",
  "legacyBehavior",
  "rustBehavior",
  "userConsequence",
  "rationale",
  "migrationGuidance",
  "owner",
  "approvalDate",
  "approvalReference",
  "docsPaths",
  "regressionPaths",
  "reopenConditions",
  "expiresAt",
]);
const REQUIRED_STRING_FIELDS = [
  "legacyBehavior",
  "rustBehavior",
  "userConsequence",
  "rationale",
  "migrationGuidance",
  "owner",
  "approvalDate",
  "approvalReference",
  "reopenConditions",
];

export class DivergenceError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "DivergenceError";
    this.code = code;
  }
}

function fail(code, message) {
  throw new DivergenceError(code, message);
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

export function divergenceCellKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform].join("/");
}

function containsWildcard(value) {
  return typeof value === "string" && (value.includes("*") || value.includes("?") || value === "all");
}

function validatePathList(values, label) {
  if (!Array.isArray(values) || values.length === 0) {
    fail("ERR_DIVERGENCE_SCHEMA", `${label} must be a non-empty array of repository-relative paths`);
  }
  const seen = new Set();
  for (const [index, entry] of values.entries()) {
    if (
      typeof entry !== "string" ||
      entry.length === 0 ||
      entry.startsWith("/") ||
      entry.includes("..") ||
      containsWildcard(entry)
    ) {
      fail("ERR_DIVERGENCE_SCHEMA", `${label}[${index}] must be a concrete repository-relative path`);
    }
    if (seen.has(entry)) {
      fail("ERR_DIVERGENCE_SCHEMA", `${label} contains duplicate path ${entry}`);
    }
    seen.add(entry);
  }
  return Object.freeze([...values]);
}

function validateCellSelector(cell, location, manifestCellMap) {
  if (!isPlainObject(cell)) {
    fail("ERR_DIVERGENCE_SCHEMA", `${location} must be an object`);
  }
  const requiredKeys = ["scenarioId", "variantId", "endpoint", "platform"];
  const keys = Object.keys(cell);
  if (keys.length !== requiredKeys.length || requiredKeys.some((key) => !Object.hasOwn(cell, key))) {
    fail("ERR_DIVERGENCE_SCHEMA", `${location} must specify exact scenarioId, variantId, endpoint, platform`);
  }
  for (const key of requiredKeys) {
    const val = cell[key];
    if (typeof val !== "string" || val.length === 0) {
      fail("ERR_DIVERGENCE_SCHEMA", `${location}.${key} must be a non-empty string`);
    }
    if (containsWildcard(val)) {
      fail("ERR_DIVERGENCE_WILDCARD", `${location}.${key} cannot use wildcard selector "${val}"`);
    }
  }
  const key = divergenceCellKey(cell);
  const declared = manifestCellMap.get(key);
  if (!declared) {
    fail("ERR_DIVERGENCE_CELL", `${location} references cell ${key} which is not declared in manifest`);
  }
  return Object.freeze({
    scenarioId: cell.scenarioId,
    variantId: cell.variantId,
    endpoint: cell.endpoint,
    platform: cell.platform,
    acceptanceKind: declared.acceptanceKind,
  });
}

export function validateDivergenceRegister(value, manifest) {
  validateManifest(manifest);
  if (!isPlainObject(value)) {
    fail("ERR_DIVERGENCE_SCHEMA", "Divergence register must be a JSON object");
  }
  const rootKeys = Object.keys(value);
  if (rootKeys.some((key) => key !== "schemaVersion" && key !== "entries")) {
    fail("ERR_DIVERGENCE_SCHEMA", "Divergence register has unknown top-level property");
  }
  if (value.schemaVersion !== 1) {
    fail("ERR_DIVERGENCE_SCHEMA", "Divergence register schemaVersion must be 1");
  }
  if (!Array.isArray(value.entries)) {
    fail("ERR_DIVERGENCE_SCHEMA", "Divergence register entries must be an array");
  }

  const manifestCells = expandRequiredCells(manifest);
  const manifestCellMap = new Map(manifestCells.map((cell) => [divergenceCellKey(cell), cell]));

  const seenIds = new Set();
  const activeOwnersByCell = new Map();
  const entries = [];

  for (const [index, entry] of value.entries.entries()) {
    const location = `entries[${index}]`;
    if (!isPlainObject(entry)) {
      fail("ERR_DIVERGENCE_SCHEMA", `${location} must be an object`);
    }
    for (const key of Object.keys(entry)) {
      if (!ALLOWED_ENTRY_FIELDS.has(key)) {
        fail("ERR_DIVERGENCE_SCHEMA", `${location} has unknown property ${key}`);
      }
    }
    if (typeof entry.id !== "string" || !ENTRY_ID_PATTERN.test(entry.id)) {
      fail("ERR_DIVERGENCE_SCHEMA", `${location}.id must match LPCD-####`);
    }
    if (seenIds.has(entry.id)) {
      fail("ERR_DIVERGENCE_DUPLICATE", `Duplicate divergence id ${entry.id}`);
    }
    seenIds.add(entry.id);

    if (!STATUS_VALUES.has(entry.status)) {
      fail("ERR_DIVERGENCE_SCHEMA", `${location}.status must be active, reopened, or retired`);
    }

    for (const field of REQUIRED_STRING_FIELDS) {
      if (typeof entry[field] !== "string" || entry[field].trim().length === 0) {
        fail("ERR_DIVERGENCE_SCHEMA", `${location}.${field} must be a non-empty string`);
      }
    }
    if (!DATE_PATTERN.test(entry.approvalDate)) {
      fail("ERR_DIVERGENCE_SCHEMA", `${location}.approvalDate must use YYYY-MM-DD`);
    }
    if (entry.expiresAt !== undefined) {
      if (typeof entry.expiresAt !== "string" || !DATE_PATTERN.test(entry.expiresAt)) {
        fail("ERR_DIVERGENCE_SCHEMA", `${location}.expiresAt must use YYYY-MM-DD`);
      }
    }

    const docsPaths = validatePathList(entry.docsPaths, `${location}.docsPaths`);
    const regressionPaths = validatePathList(entry.regressionPaths, `${location}.regressionPaths`);

    if (!Array.isArray(entry.cells) || entry.cells.length === 0) {
      fail("ERR_DIVERGENCE_SCHEMA", `${location}.cells must be a non-empty array`);
    }
    const localKeys = new Set();
    const cells = entry.cells.map((cell, cellIndex) => {
      const validated = validateCellSelector(cell, `${location}.cells[${cellIndex}]`, manifestCellMap);
      const key = divergenceCellKey(validated);
      if (localKeys.has(key)) {
        fail("ERR_DIVERGENCE_DUPLICATE", `${entry.id} lists duplicate cell ${key}`);
      }
      localKeys.add(key);
      if (entry.status === "active") {
        if (activeOwnersByCell.has(key)) {
          fail(
            "ERR_DIVERGENCE_OVERLAP",
            `Active divergence entries ${activeOwnersByCell.get(key)} and ${entry.id} overlap on cell ${key}`,
          );
        }
        activeOwnersByCell.set(key, entry.id);
      }
      return validated;
    });

    entries.push(
      Object.freeze({
        id: entry.id,
        status: entry.status,
        cells: Object.freeze(cells),
        legacyBehavior: entry.legacyBehavior,
        rustBehavior: entry.rustBehavior,
        userConsequence: entry.userConsequence,
        rationale: entry.rationale,
        migrationGuidance: entry.migrationGuidance,
        owner: entry.owner,
        approvalDate: entry.approvalDate,
        approvalReference: entry.approvalReference,
        docsPaths,
        regressionPaths,
        reopenConditions: entry.reopenConditions,
        ...(entry.expiresAt === undefined ? {} : { expiresAt: entry.expiresAt }),
      }),
    );
  }

  return Object.freeze({
    schemaVersion: 1,
    entries: Object.freeze(entries),
  });
}

export async function loadDivergences(registerPath, manifest) {
  let raw;
  try {
    raw = JSON.parse(await readFile(registerPath, "utf8"));
  } catch (error) {
    fail("ERR_DIVERGENCE_IO", `Unable to read divergence register ${registerPath}: ${error.message}`);
  }
  return validateDivergenceRegister(raw, manifest);
}

function isExpired(entry, now) {
  if (!entry.expiresAt) return false;
  const expiry = new Date(`${entry.expiresAt}T23:59:59.999Z`);
  return now.getTime() > expiry.getTime();
}

export function validateDivergenceCoverage(run, register, options = {}) {
  if (!isPlainObject(run) || !Array.isArray(run.cells)) {
    fail("ERR_DIVERGENCE_INPUT", "Run must provide a cells array");
  }
  const now = options.now instanceof Date ? options.now : new Date();
  const activeByCell = new Map();
  for (const entry of register.entries) {
    if (entry.status !== "active") continue;
    for (const cell of entry.cells) {
      activeByCell.set(divergenceCellKey(cell), entry);
    }
  }

  const coveredCells = [];
  const entryByCell = Object.create(null);

  for (const record of run.cells) {
    const key = divergenceCellKey(record.cell);
    const matching = activeByCell.get(key);
    if (record.state === "Failed" || record.state === "Blocked") {
      if (matching) {
        fail(
          "ERR_DIVERGENCE_WAIVER",
          `Divergence ${matching.id} cannot waive ${record.state} cell ${key}`,
        );
      }
      fail("ERR_DIVERGENCE_WAIVER", `Cannot waive ${record.state} cell ${key}`);
    }
    if (record.state === "P") {
      if (!matching) {
        fail(
          "ERR_DIVERGENCE_UNCOVERED",
          `Product-divergence receipt P for ${key} has no active divergence entry`,
        );
      }
      if (isExpired(matching, now)) {
        fail(
          "ERR_DIVERGENCE_EXPIRED",
          `Divergence ${matching.id} covering ${key} expired on ${matching.expiresAt}`,
        );
      }
      coveredCells.push(key);
      entryByCell[key] = matching.id;
    }
  }

  return Object.freeze({
    valid: true,
    coveredCount: coveredCells.length,
    coveredCells: Object.freeze(coveredCells),
    entryByCell: Object.freeze(entryByCell),
  });
}
