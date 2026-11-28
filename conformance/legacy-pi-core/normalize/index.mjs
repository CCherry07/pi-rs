import {
  applyNormalizerRules,
  compareJsonValues,
  copyJsonValue,
  createMappedNormalizerRule,
} from "./common.mjs";

const NORMALIZER_NAMES = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);

const registry = Object.create(null);
for (const name of NORMALIZER_NAMES) registry[name] = createMappedNormalizerRule(name);

export const NORMALIZERS = Object.freeze(registry);

function selectDeclaredRules(names) {
  const copiedNames = copyJsonValue(names, "normalizer names");
  if (!Array.isArray(copiedNames)) throw new TypeError("normalizer names must be an array");
  const selected = [];
  const seen = new Set();
  for (const name of copiedNames) {
    if (typeof name !== "string") throw new TypeError("normalizer names must contain strings");
    if (seen.has(name)) throw new TypeError(`duplicate normalizer '${name}'`);
    seen.add(name);
    if (!Object.hasOwn(NORMALIZERS, name)) throw new TypeError(`unknown normalizer '${name}'`);
    selected.push(NORMALIZERS[name]);
  }
  return selected;
}

export function applyDeclaredNormalizers(records, names, context = {}) {
  const selectedRules = selectDeclaredRules(names);
  return applyNormalizerRules(records, selectedRules, context, NORMALIZER_NAMES);
}

export function compareScenarioCell(oracle, candidate, contract) {
  return compareJsonValues(oracle, candidate, contract);
}
