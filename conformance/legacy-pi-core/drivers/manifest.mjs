import { readFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { isDeepStrictEqual } from "node:util";

export const LEGACY_ORACLE_COMMIT = "2126569de40d5595dd3f41f7af126001f04c1de0";

const schema = JSON.parse(
  readFileSync(new URL("../schemas/manifest.schema.json", import.meta.url), "utf8"),
);
const requiredScenarioMatrix = schema["x-requiredScenarioMatrix"];
const requiredNormalizerRegistry = schema.properties.normalizers.const;

const evidenceStates = new Set(["S", "O", "R", "D", "P", "Blocked", "Failed"]);
const acceptanceKinds = new Set(["dual", "product-divergence"]);
const endpoints = new Set(["legacy-node", "rust-standalone", "rust-node", "rust-acp"]);
const platforms = new Set(["linux", "macos", "windows"]);

/**
 * @typedef {{schemaVersion: 1, legacy: {repository: string, commit: string}, normalizers: string[], scenarios: ScenarioDefinition[]}} CoreManifest
 * @typedef {{id: string, contract: string}} VariantDefinition
 * @typedef {{variants: string[], endpoints: string[], platforms: string[], acceptanceKind: "dual" | "product-divergence", evidenceState: "S" | "O" | "R" | "D" | "P" | "Blocked" | "Failed"}} CellDeclaration
 * @typedef {{id: string, group: string, contract: string, variants: VariantDefinition[], cells: CellDeclaration[], fixtures: string[], driver: string, normalizers: string[], owningTests: string[], divergence?: string}} ScenarioDefinition
 * @typedef {{scenarioId: string, variantId: string, endpoint: string, platform: string, acceptanceKind: "dual" | "product-divergence"}} RequiredCell
 */

function fail(message) {
  throw new TypeError(`Invalid legacy Pi core manifest: ${message}`);
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function requireObject(value, location) {
  if (!isPlainObject(value)) {
    fail(`${location} must be an object`);
  }
}

function requireExactProperties(value, allowedProperties, location) {
  const extras = Object.keys(value).filter((property) => !allowedProperties.includes(property));
  if (extras.length > 0) {
    fail(`${location} has unknown property ${extras[0]}`);
  }
}

function requireNonEmptyString(value, location) {
  if (typeof value !== "string" || value.length === 0) {
    fail(`${location} must be a non-empty string`);
  }
}

function requireUniqueStrings(value, location) {
  if (!Array.isArray(value) || value.length === 0) {
    fail(`${location} must be a non-empty array`);
  }

  const seen = new Set();
  for (const [index, entry] of value.entries()) {
    requireNonEmptyString(entry, `${location}[${index}]`);
    if (seen.has(entry)) {
      fail(`${location} contains duplicate value ${entry}`);
    }
    seen.add(entry);
  }
}

function requireStringArraySubset(value, allowed, location) {
  requireUniqueStrings(value, location);
  for (const entry of value) {
    if (!allowed.has(entry)) {
      fail(`${location} contains unsupported value ${entry}`);
    }
  }
}

function sameOrderedStrings(actual, expected) {
  return actual.length === expected.length && actual.every((value, index) => value === expected[index]);
}

function requiredCellKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform].join("/");
}

function expandMatrixCells(matrix = requiredScenarioMatrix) {
  const cells = [];
  for (const scenario of matrix) {
    for (const declaration of scenario.cells) {
      for (const variantId of declaration.variants) {
        for (const endpoint of declaration.endpoints) {
          for (const platform of declaration.platforms) {
            cells.push({
              scenarioId: scenario.id,
              variantId,
              endpoint,
              platform,
              acceptanceKind: declaration.acceptanceKind,
            });
          }
        }
      }
    }
  }
  return cells;
}

function expandManifestCellsUnchecked(manifest) {
  const cells = [];
  for (const scenario of manifest.scenarios) {
    for (const declaration of scenario.cells) {
      for (const variantId of declaration.variants) {
        for (const endpoint of declaration.endpoints) {
          for (const platform of declaration.platforms) {
            cells.push({
              scenarioId: scenario.id,
              variantId,
              endpoint,
              platform,
              acceptanceKind: declaration.acceptanceKind,
            });
          }
        }
      }
    }
  }
  return cells;
}

function validateVariantDefinitions(scenario, requiredScenario) {
  if (!Array.isArray(scenario.variants) || scenario.variants.length === 0) {
    fail(`${scenario.id}.variants must be a non-empty array`);
  }

  const actualIds = [];
  for (const [index, variant] of scenario.variants.entries()) {
    requireObject(variant, `${scenario.id}.variants[${index}]`);
    requireExactProperties(variant, ["id", "contract"], `${scenario.id}.variants[${index}]`);
    requireNonEmptyString(variant.id, `${scenario.id}.variants[${index}].id`);
    requireNonEmptyString(variant.contract, `${scenario.id}.variants[${index}].contract`);
    if (actualIds.includes(variant.id)) {
      fail(`${scenario.id}.variants contains duplicate variant ${variant.id}`);
    }
    actualIds.push(variant.id);
  }

  for (const requiredVariantId of requiredScenario.variants) {
    if (!actualIds.includes(requiredVariantId)) {
      fail(`${scenario.id} is missing variant ${requiredVariantId}`);
    }
  }
  for (const actualVariantId of actualIds) {
    if (!requiredScenario.variants.includes(actualVariantId)) {
      fail(`${scenario.id} has undeclared variant ${actualVariantId}`);
    }
  }
  if (!sameOrderedStrings(actualIds, requiredScenario.variants)) {
    fail(`${scenario.id}.variants must use the binding-matrix order`);
  }
}

function validateCellDeclarations(scenario) {
  if (!Array.isArray(scenario.cells) || scenario.cells.length === 0) {
    fail(`${scenario.id}.cells must be a non-empty array`);
  }

  const scenarioVariantIds = new Set(scenario.variants.map(({ id }) => id));
  let hasProductDivergence = false;

  for (const [index, declaration] of scenario.cells.entries()) {
    const location = `${scenario.id}.cells[${index}]`;
    requireObject(declaration, location);
    if (Object.hasOwn(declaration, "skip") || Object.hasOwn(declaration, "optional") || declaration.required === false) {
      fail(`${location} contains an undeclared skip`);
    }
    requireExactProperties(
      declaration,
      ["variants", "endpoints", "platforms", "acceptanceKind", "evidenceState"],
      location,
    );
    requireUniqueStrings(declaration.variants, `${location}.variants`);
    for (const variantId of declaration.variants) {
      if (!scenarioVariantIds.has(variantId)) {
        fail(`${location} references undeclared variant ${variantId}`);
      }
    }
    requireStringArraySubset(declaration.endpoints, endpoints, `${location}.endpoints`);
    requireStringArraySubset(declaration.platforms, platforms, `${location}.platforms`);

    if (!acceptanceKinds.has(declaration.acceptanceKind)) {
      fail(`${location} has unknown acceptance kind ${declaration.acceptanceKind}`);
    }
    if (!evidenceStates.has(declaration.evidenceState)) {
      fail(`unknown evidence state ${declaration.evidenceState}`);
    }
    if (declaration.endpoints.includes("rust-acp") && declaration.acceptanceKind !== "product-divergence") {
      fail("ACP cells must use product-divergence");
    }
    if (declaration.acceptanceKind === "dual" && declaration.evidenceState !== "D") {
      fail(`${location} dual cells must require D evidence`);
    }
    if (declaration.acceptanceKind === "product-divergence" && declaration.evidenceState !== "P") {
      fail(`${location} product-divergence cells must require P evidence`);
    }
    hasProductDivergence ||= declaration.acceptanceKind === "product-divergence";
  }

  if (hasProductDivergence && !scenario.divergence) {
    fail(`${scenario.id} product-divergence cells require a divergence reference`);
  }
}

function validateScenario(scenario, requiredScenario, declaredNormalizers) {
  requireObject(scenario, requiredScenario.id);
  requireExactProperties(
    scenario,
    ["id", "group", "contract", "variants", "cells", "fixtures", "driver", "normalizers", "owningTests", "divergence"],
    requiredScenario.id,
  );
  if (scenario.id !== requiredScenario.id) {
    fail(`expected scenario ${requiredScenario.id}, found ${scenario.id}`);
  }
  if (scenario.group !== requiredScenario.group) {
    fail(`${scenario.id}.group must be ${requiredScenario.group}`);
  }
  if (scenario.contract !== requiredScenario.contract) {
    fail(`${scenario.id}.contract does not match the binding matrix`);
  }
  requireNonEmptyString(scenario.driver, `${scenario.id}.driver`);
  requireUniqueStrings(scenario.fixtures, `${scenario.id}.fixtures`);
  requireUniqueStrings(scenario.owningTests, `${scenario.id}.owningTests`);
  if (scenario.divergence !== undefined) {
    requireNonEmptyString(scenario.divergence, `${scenario.id}.divergence`);
  }

  requireUniqueStrings(scenario.normalizers, `${scenario.id}.normalizers`);
  for (const normalizer of scenario.normalizers) {
    if (!declaredNormalizers.has(normalizer)) {
      fail(`${scenario.id} normalizer ${normalizer} is not declared`);
    }
  }

  validateVariantDefinitions(scenario, requiredScenario);
  validateCellDeclarations(scenario);
}

function validateCompleteCellMatrix(manifest) {
  const actualCells = expandManifestCellsUnchecked(manifest);
  const actualByKey = new Map();
  for (const cell of actualCells) {
    const key = requiredCellKey(cell);
    if (actualByKey.has(key)) {
      fail(`duplicate required cell ${key}`);
    }
    actualByKey.set(key, cell);
  }

  const expectedCells = expandMatrixCells();
  const expectedByKey = new Map(expectedCells.map((cell) => [requiredCellKey(cell), cell]));
  for (const [key, expectedCell] of expectedByKey) {
    const actualCell = actualByKey.get(key);
    if (!actualCell) {
      fail(`missing required cell ${key}`);
    }
    if (actualCell.acceptanceKind !== expectedCell.acceptanceKind) {
      fail(`${key} must use ${expectedCell.acceptanceKind}`);
    }
  }
  for (const key of actualByKey.keys()) {
    if (!expectedByKey.has(key)) {
      fail(`undeclared required cell ${key}`);
    }
  }
}

function validateCanonicalCellDeclarations(manifest) {
  for (const [index, requiredScenario] of requiredScenarioMatrix.entries()) {
    const scenario = manifest.scenarios[index];
    if (!isDeepStrictEqual(scenario.cells, requiredScenario.cells)) {
      fail(`${scenario.id}.cells must use the canonical binding declarations`);
    }
  }
}

/**
 * Validate and return a manifest value.
 *
 * @param {unknown} value
 * @returns {CoreManifest}
 */
export function validateManifest(value) {
  requireObject(value, "manifest");
  requireExactProperties(value, ["schemaVersion", "legacy", "normalizers", "scenarios"], "manifest");

  if (value.schemaVersion !== 1) {
    fail("schemaVersion must be 1");
  }

  requireObject(value.legacy, "legacy");
  requireExactProperties(value.legacy, ["repository", "commit"], "legacy");
  if (value.legacy.repository !== schema.$defs.legacy.properties.repository.const) {
    fail(`legacy.repository must be ${schema.$defs.legacy.properties.repository.const}`);
  }
  if (value.legacy.commit !== LEGACY_ORACLE_COMMIT) {
    fail(`legacy.commit must be ${LEGACY_ORACLE_COMMIT}`);
  }

  requireUniqueStrings(value.normalizers, "normalizers");
  if (!sameOrderedStrings(value.normalizers, requiredNormalizerRegistry)) {
    fail("normalizers must match the v1 registry declaration");
  }
  const declaredNormalizers = new Set(value.normalizers);

  if (!Array.isArray(value.scenarios)) {
    fail("scenarios must be an array");
  }

  const actualIds = value.scenarios
    .filter((scenario) => isPlainObject(scenario) && typeof scenario.id === "string")
    .map((scenario) => scenario.id);
  for (const requiredScenario of requiredScenarioMatrix) {
    if (!actualIds.includes(requiredScenario.id)) {
      fail(`missing scenario definition ${requiredScenario.id}`);
    }
  }
  for (const actualId of actualIds) {
    if (!requiredScenarioMatrix.some(({ id }) => id === actualId)) {
      fail(`undeclared scenario definition ${actualId}`);
    }
  }
  if (value.scenarios.length !== requiredScenarioMatrix.length) {
    fail(`scenarios must contain exactly ${requiredScenarioMatrix.length} definitions`);
  }

  for (const [index, requiredScenario] of requiredScenarioMatrix.entries()) {
    validateScenario(value.scenarios[index], requiredScenario, declaredNormalizers);
  }

  validateCompleteCellMatrix(value);
  validateCanonicalCellDeclarations(value);
  return value;
}

/**
 * Load and validate a manifest from disk.
 *
 * @param {string | URL} path
 * @returns {Promise<CoreManifest>}
 */
export async function loadManifest(path) {
  let value;
  try {
    value = JSON.parse(await readFile(path, "utf8"));
  } catch (error) {
    throw new Error(`Unable to load legacy Pi core manifest from ${path}: ${error.message}`, {
      cause: error,
    });
  }
  return validateManifest(value);
}

/**
 * Expand every required manifest declaration into deterministic cell records.
 *
 * @param {CoreManifest} manifest
 * @returns {RequiredCell[]}
 */
export function expandRequiredCells(manifest) {
  validateManifest(manifest);
  return expandMatrixCells();
}
