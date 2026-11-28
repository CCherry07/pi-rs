const BUILTIN_NORMALIZER_NAMES = new Set([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);

const DISCRIMINATOR_KEYS = new Set([
  "type",
  "kind",
  "role",
  "event",
  "eventType",
  "messageType",
  "recordType",
  "phase",
  "status",
  "method",
]);

// Path patterns use JSON Pointer segments. The empty string matches the root,
// ~0, ~1, and ~2 escape ~, /, and a literal *, while * matches one segment and
// ** matches zero or more segments. Authorization applies to changed leaf paths.

function codeUnitCompare(left, right) {
  const length = Math.min(left.length, right.length);
  for (let index = 0; index < length; index += 1) {
    const difference = left.charCodeAt(index) - right.charCodeAt(index);
    if (difference !== 0) return difference;
  }
  return left.length - right.length;
}

function pointerToken(value) {
  return value.replaceAll("~", "~0").replaceAll("/", "~1");
}

function pointerFromSegments(segments) {
  return segments.length === 0 ? "" : `/${segments.map(pointerToken).join("/")}`;
}

function defineJsonProperty(target, key, value) {
  Object.defineProperty(target, key, {
    value,
    enumerable: true,
    configurable: true,
    writable: true,
  });
}

function jsonKind(value) {
  if (value === null) return "null";
  if (Array.isArray(value)) return "array";
  return typeof value;
}

function invalidJson(label, path, reason) {
  const pointer = pointerFromSegments(path);
  const location = pointer === "" ? label : `${label}${pointer}`;
  return new TypeError(`${location} is not JSON data: ${reason}`);
}

export function copyJsonValue(value, label = "value") {
  const seen = new Map();

  function copy(current, path) {
    if (current === null || typeof current === "string" || typeof current === "boolean") {
      return current;
    }
    if (typeof current === "number") {
      if (!Number.isFinite(current)) throw invalidJson(label, path, "number must be finite");
      return current;
    }
    if (typeof current !== "object") {
      throw invalidJson(label, path, `${typeof current} values are unsupported`);
    }

    const firstPath = seen.get(current);
    if (firstPath !== undefined) {
      throw invalidJson(
        label,
        path,
        `shared or cyclic reference first seen at ${firstPath}`,
      );
    }
    seen.set(current, pointerFromSegments(path) || "<root>");

    if (Array.isArray(current)) {
      if (Object.getPrototypeOf(current) !== Array.prototype) {
        throw invalidJson(label, path, "array has an exotic prototype");
      }
      const ownKeys = Reflect.ownKeys(current);
      const symbolKey = ownKeys.find((key) => typeof key === "symbol");
      if (symbolKey !== undefined) {
        throw invalidJson(label, path, "symbol keys are unsupported");
      }
      const lengthDescriptor = Object.getOwnPropertyDescriptor(current, "length");
      const length = lengthDescriptor.value;
      const allowedKeys = new Set(["length"]);
      const result = new Array(length);
      for (let index = 0; index < length; index += 1) {
        const key = String(index);
        allowedKeys.add(key);
        const descriptor = Object.getOwnPropertyDescriptor(current, key);
        if (descriptor === undefined) {
          throw invalidJson(label, [...path, key], "sparse arrays are unsupported");
        }
        if (!("value" in descriptor)) {
          throw invalidJson(label, [...path, key], "accessor properties are unsupported");
        }
        result[index] = copy(descriptor.value, [...path, key]);
      }
      for (const key of ownKeys) {
        if (!allowedKeys.has(key)) {
          throw invalidJson(label, [...path, key], "extra array properties are unsupported");
        }
      }
      return result;
    }

    if (Object.getPrototypeOf(current) !== Object.prototype) {
      throw invalidJson(label, path, "object has an exotic prototype");
    }
    const ownKeys = Reflect.ownKeys(current);
    const result = {};
    for (const key of ownKeys) {
      if (typeof key === "symbol") {
        throw invalidJson(label, path, "symbol keys are unsupported");
      }
      const descriptor = Object.getOwnPropertyDescriptor(current, key);
      if (!("value" in descriptor)) {
        throw invalidJson(label, [...path, key], "accessor properties are unsupported");
      }
      if (!descriptor.enumerable) {
        throw invalidJson(label, [...path, key], "non-enumerable properties are unsupported");
      }
      defineJsonProperty(result, key, copy(descriptor.value, [...path, key]));
    }
    return result;
  }

  return copy(value, []);
}

function freezeJson(value) {
  if (value !== null && typeof value === "object") {
    for (const key of Object.keys(value)) freezeJson(value[key]);
    Object.freeze(value);
  }
  return value;
}

function canonicalJson(value) {
  if (Array.isArray(value)) return value.map(canonicalJson);
  if (value !== null && typeof value === "object") {
    const result = {};
    for (const key of Object.keys(value).sort(codeUnitCompare)) {
      defineJsonProperty(result, key, canonicalJson(value[key]));
    }
    return result;
  }
  return value;
}

function jsonEqual(left, right) {
  const leftKind = jsonKind(left);
  if (leftKind !== jsonKind(right)) return false;
  if (leftKind === "array") {
    return left.length === right.length && left.every((entry, index) => jsonEqual(entry, right[index]));
  }
  if (leftKind === "object") {
    const leftKeys = Object.keys(left).sort(codeUnitCompare);
    const rightKeys = Object.keys(right).sort(codeUnitCompare);
    return (
      leftKeys.length === rightKeys.length &&
      leftKeys.every((key, index) => key === rightKeys[index] && jsonEqual(left[key], right[key]))
    );
  }
  return Object.is(left, right);
}

function validateRuleArray(rules) {
  if (!Array.isArray(rules) || Object.getPrototypeOf(rules) !== Array.prototype) {
    throw new TypeError("normalizer rules must be an array");
  }
  const validated = [];
  const names = new Set();
  for (let index = 0; index < rules.length; index += 1) {
    const descriptor = Object.getOwnPropertyDescriptor(rules, String(index));
    if (descriptor === undefined) throw new TypeError("normalizer rules must not be sparse");
    if (!("value" in descriptor)) throw new TypeError("normalizer rule accessors are unsupported");
    const metadata = descriptor.value;
    if (
      metadata === null ||
      typeof metadata !== "object" ||
      Array.isArray(metadata) ||
      Object.getPrototypeOf(metadata) !== Object.prototype
    ) {
      throw new TypeError(`normalizer rule ${index} must be a plain object`);
    }
    const keys = Reflect.ownKeys(metadata);
    if (keys.some((key) => typeof key === "symbol")) {
      throw new TypeError(`normalizer rule ${index} must not have symbol metadata`);
    }
    for (const key of keys) {
      const field = Object.getOwnPropertyDescriptor(metadata, key);
      if (!("value" in field)) {
        throw new TypeError(`normalizer rule ${index} must not use accessor metadata`);
      }
    }
    const sortedKeys = [...keys].sort(codeUnitCompare);
    if (!jsonEqual(sortedKeys, ["name", "normalize", "paths"])) {
      throw new TypeError(`normalizer rule ${index} must contain only name, paths, and normalize`);
    }
    if (typeof metadata.name !== "string" || metadata.name.length === 0) {
      throw new TypeError(`normalizer rule ${index} has an invalid name`);
    }
    if (names.has(metadata.name)) {
      throw new TypeError(`duplicate normalizer rule '${metadata.name}'`);
    }
    names.add(metadata.name);
    if (typeof metadata.normalize !== "function") {
      throw new TypeError(`normalizer '${metadata.name}' must provide normalize(value, context)`);
    }
    validated.push({
      name: metadata.name,
      normalize: metadata.normalize,
      paths: validatePathPatterns(metadata.name, metadata.paths),
    });
  }
  return validated;
}

function decodePatternToken(rawToken, pattern) {
  if (rawToken === "*") return { kind: "single" };
  if (rawToken === "**") return { kind: "recursive" };
  let decoded = "";
  for (let index = 0; index < rawToken.length; index += 1) {
    const character = rawToken[index];
    if (character !== "~") {
      decoded += character;
      continue;
    }
    const escape = rawToken[index + 1];
    if (escape === "0") decoded += "~";
    else if (escape === "1") decoded += "/";
    else if (escape === "2") decoded += "*";
    else throw new TypeError(`invalid JSON Pointer escape in normalizer path '${pattern}'`);
    index += 1;
  }
  return { kind: "literal", value: decoded };
}

function validatePathPatterns(name, paths) {
  if (!Array.isArray(paths) || Object.getPrototypeOf(paths) !== Array.prototype || paths.length === 0) {
    throw new TypeError(`normalizer '${name}' paths must be a non-empty array`);
  }
  const patterns = [];
  const seen = new Set();
  for (let index = 0; index < paths.length; index += 1) {
    const descriptor = Object.getOwnPropertyDescriptor(paths, String(index));
    if (descriptor === undefined) throw new TypeError(`normalizer '${name}' paths must not be sparse`);
    if (!("value" in descriptor) || typeof descriptor.value !== "string") {
      throw new TypeError(`normalizer '${name}' path ${index} must be a string data property`);
    }
    const pattern = descriptor.value;
    if (seen.has(pattern)) throw new TypeError(`duplicate normalizer path '${pattern}'`);
    seen.add(pattern);
    if (pattern !== "" && !pattern.startsWith("/")) {
      throw new TypeError(`normalizer path '${pattern}' must be a JSON Pointer pattern`);
    }
    const tokens = pattern === "" ? [] : pattern.slice(1).split("/").map((token) => decodePatternToken(token, pattern));
    patterns.push({ source: pattern, tokens });
  }
  return patterns;
}

function patternMatches(pattern, path) {
  const memo = new Map();
  function match(patternIndex, pathIndex) {
    const key = `${patternIndex}:${pathIndex}`;
    if (memo.has(key)) return memo.get(key);
    let result;
    if (patternIndex === pattern.tokens.length) {
      result = pathIndex === path.length;
    } else {
      const token = pattern.tokens[patternIndex];
      if (token.kind === "recursive") {
        result = match(patternIndex + 1, pathIndex) || (
          pathIndex < path.length && match(patternIndex, pathIndex + 1)
        );
      } else if (pathIndex >= path.length) {
        result = false;
      } else if (token.kind === "single") {
        result = match(patternIndex + 1, pathIndex + 1);
      } else {
        result = token.value === path[pathIndex] && match(patternIndex + 1, pathIndex + 1);
      }
    }
    memo.set(key, result);
    return result;
  }
  return match(0, 0);
}

function primitiveIdentity(value) {
  if (typeof value === "number") {
    if (Object.is(value, -0)) return "number:-0";
    return `number:${value}`;
  }
  return `${typeof value}:${String(value)}`;
}

function validateMappingEntries(name, entries) {
  if (!Array.isArray(entries) || Object.getPrototypeOf(entries) !== Array.prototype) {
    throw new TypeError(`normalizer '${name}' mapping must be an array`);
  }
  const mappings = [];
  const sources = new Set();
  const placeholders = new Set();
  for (let index = 0; index < entries.length; index += 1) {
    const descriptor = Object.getOwnPropertyDescriptor(entries, String(index));
    if (descriptor === undefined) throw new TypeError(`normalizer '${name}' mapping must not be sparse`);
    const entry = descriptor.value;
    if (entry === null || typeof entry !== "object" || Array.isArray(entry)) {
      throw new TypeError(`normalizer '${name}' mapping ${index} must be an object`);
    }
    const keys = Object.keys(entry).sort(codeUnitCompare);
    if (!jsonEqual(keys, ["placeholder", "source"])) {
      throw new TypeError(
        `normalizer '${name}' mapping ${index} must contain only source and placeholder`,
      );
    }
    const { source, placeholder } = entry;
    const sourceKind = jsonKind(source);
    const placeholderKind = jsonKind(placeholder);
    if (sourceKind !== placeholderKind) {
      throw new TypeError(`normalizer '${name}' mapping ${index} source and placeholder types differ`);
    }
    if (sourceKind === "array" || sourceKind === "object" || sourceKind === "null") {
      throw new TypeError(`normalizer '${name}' mapping ${index} must use primitive values`);
    }
    if (
      BUILTIN_NORMALIZER_NAMES.has(name) &&
      name !== "loopback-ports" &&
      (sourceKind !== "string" || source.length === 0 || placeholder.length === 0)
    ) {
      throw new TypeError(`normalizer '${name}' mapping ${index} must use non-empty strings`);
    }
    if (name === "loopback-ports") {
      if (sourceKind !== "string" && sourceKind !== "number") {
        throw new TypeError("loopback-port mappings must use strings or numbers");
      }
      if (
        sourceKind === "number" &&
        (!Number.isInteger(source) || !Number.isInteger(placeholder) || source < 1 || source > 65535 || placeholder < 1 || placeholder > 65535)
      ) {
        throw new TypeError("loopback-port numeric mappings must use integer ports from 1 through 65535");
      }
      if (sourceKind === "string" && (source.length === 0 || placeholder.length === 0)) {
        throw new TypeError("loopback-port string mappings must be non-empty");
      }
    }
    const sourceIdentity = primitiveIdentity(source);
    const placeholderIdentity = primitiveIdentity(placeholder);
    if (sources.has(sourceIdentity)) {
      throw new TypeError(`duplicate source in normalizer '${name}' mapping`);
    }
    if (placeholders.has(placeholderIdentity)) {
      throw new TypeError(`duplicate placeholder in normalizer '${name}' mapping`);
    }
    sources.add(sourceIdentity);
    placeholders.add(placeholderIdentity);
    mappings.push({ source, placeholder });
  }
  for (const mapping of mappings) {
    if (sources.has(primitiveIdentity(mapping.placeholder))) {
      throw new TypeError(`normalizer '${name}' placeholders must not also be mapping sources`);
    }
  }
  return mappings;
}

function prepareContext(context, knownRuleNames) {
  const copied = copyJsonValue(context, "normalizer context");
  if (jsonKind(copied) !== "object") {
    throw new TypeError("normalizer context must be a JSON object");
  }
  for (const key of Object.keys(copied)) {
    if (key !== "replacements") throw new TypeError(`unknown context field '${key}'`);
  }
  const replacements = copied.replacements ?? {};
  if (jsonKind(replacements) !== "object") {
    throw new TypeError("normalizer context replacements must be an object");
  }
  const known = new Set(knownRuleNames);
  for (const name of Object.keys(replacements)) {
    if (!known.has(name)) throw new TypeError(`unknown normalizer mapping '${name}'`);
  }
  return {
    copied: freezeJson(copied),
    replacements,
  };
}

function leftBoundaryMatches(name, text, start) {
  if (start === 0 || name === "temp-paths") return true;
  const character = text[start - 1];
  if (name === "loopback-ports") return !/[0-9]/u.test(character);
  if (name === "generated-uuids") return !/[0-9A-Za-z-]/u.test(character);
  return !/[0-9A-Za-z]/u.test(character);
}

function rightBoundaryMatches(name, text, end) {
  if (end === text.length) return true;
  const character = text[end];
  if (name === "temp-paths") return /[\\/?#&=,;:'"\s\])}]/u.test(character);
  if (name === "loopback-ports") return !/[0-9]/u.test(character);
  if (name === "generated-uuids") return !/[0-9A-Za-z-]/u.test(character);
  return !/[0-9A-Za-z]/u.test(character);
}

function replaceDeclaredSubstrings(name, value, mappings) {
  const stringMappings = mappings
    .filter(({ source }) => typeof source === "string")
    .sort((left, right) => right.source.length - left.source.length || codeUnitCompare(left.source, right.source));
  if (stringMappings.length === 0) return value;
  if (!BUILTIN_NORMALIZER_NAMES.has(name)) {
    const exact = stringMappings.find(({ source }) => source === value);
    return exact === undefined ? value : exact.placeholder;
  }

  let result = "";
  let index = 0;
  while (index < value.length) {
    const mapping = stringMappings.find(({ source }) => {
      if (!value.startsWith(source, index)) return false;
      const end = index + source.length;
      return leftBoundaryMatches(name, value, index) && rightBoundaryMatches(name, value, end);
    });
    if (mapping === undefined) {
      result += value[index];
      index += 1;
    } else {
      result += mapping.placeholder;
      index += mapping.source.length;
    }
  }
  return result;
}

function normalizePrimitive(name, value, mappings) {
  if (typeof value === "string") return replaceDeclaredSubstrings(name, value, mappings);
  const exact = mappings.find(({ source }) => Object.is(source, value));
  return exact === undefined ? value : exact.placeholder;
}

function mapJsonPrimitives(value, transform) {
  if (Array.isArray(value)) return value.map((entry) => mapJsonPrimitives(entry, transform));
  if (value !== null && typeof value === "object") {
    const result = {};
    for (const key of Object.keys(value)) {
      defineJsonProperty(result, key, mapJsonPrimitives(value[key], transform));
    }
    return result;
  }
  return transform(value);
}

export function createMappedNormalizerRule(name) {
  const paths = Object.freeze(["/**"]);
  const normalize = Object.freeze((value, context) => {
    const entries = context.replacements?.[name] ?? [];
    const mappings = validateMappingEntries(name, entries);
    return mapJsonPrimitives(value, (entry) => normalizePrimitive(name, entry, mappings));
  });
  return Object.freeze({ name, paths, normalize });
}

function assertSameStructure(before, after, path = []) {
  const beforeKind = jsonKind(before);
  const afterKind = jsonKind(after);
  if (beforeKind !== afterKind) {
    throw new TypeError(
      `normalizer changed value kind at '${pointerFromSegments(path)}' from ${beforeKind} to ${afterKind}`,
    );
  }
  if (beforeKind === "array") {
    if (before.length !== after.length) {
      throw new TypeError(`normalizer changed record or array count at '${pointerFromSegments(path)}'`);
    }
    for (let index = 0; index < before.length; index += 1) {
      assertSameStructure(before[index], after[index], [...path, String(index)]);
    }
    return;
  }
  if (beforeKind !== "object") return;

  const beforeKeys = Object.keys(before).sort(codeUnitCompare);
  const afterKeys = Object.keys(after).sort(codeUnitCompare);
  if (!jsonEqual(beforeKeys, afterKeys)) {
    throw new TypeError(`normalizer changed record fields at '${pointerFromSegments(path)}'`);
  }
  for (const key of beforeKeys) {
    const fieldPath = [...path, key];
    if (DISCRIMINATOR_KEYS.has(key) && !jsonEqual(before[key], after[key])) {
      throw new TypeError(`normalizer changed discriminator '${pointerFromSegments(fieldPath)}'`);
    }
    if (key === "ok" && before[key] === false && after[key] !== false) {
      throw new TypeError(`normalizer converted failure to success at '${pointerFromSegments(fieldPath)}'`);
    }
    assertSameStructure(before[key], after[key], fieldPath);
  }
}

function collectPrimitiveValues(value, output = new Set()) {
  if (Array.isArray(value)) {
    for (const entry of value) collectPrimitiveValues(entry, output);
  } else if (value !== null && typeof value === "object") {
    for (const key of Object.keys(value)) collectPrimitiveValues(value[key], output);
  } else {
    output.add(primitiveIdentity(value));
  }
  return output;
}

function collectChangedLeaves(before, after, path = [], output = []) {
  const kind = jsonKind(before);
  if (kind === "array") {
    for (let index = 0; index < before.length; index += 1) {
      collectChangedLeaves(before[index], after[index], [...path, String(index)], output);
    }
  } else if (kind === "object") {
    for (const key of Object.keys(before).sort(codeUnitCompare)) {
      collectChangedLeaves(before[key], after[key], [...path, key], output);
    }
  } else if (!Object.is(before, after)) {
    output.push({ path, before, after });
  }
  return output;
}

function assertRuleChangesAreReviewed(rule, before, after, mappings) {
  const originalValues = collectPrimitiveValues(before);
  for (const { placeholder } of mappings) {
    if (originalValues.has(primitiveIdentity(placeholder))) {
      throw new TypeError(
        `normalizer '${rule.name}' placeholder already exists in scenario data and could copy future data`,
      );
    }
  }

  for (const change of collectChangedLeaves(before, after)) {
    if (!rule.paths.some((pattern) => patternMatches(pattern, change.path))) {
      throw new TypeError(
        `normalizer '${rule.name}' changed undeclared path '${pointerFromSegments(change.path)}'`,
      );
    }
    const expected = normalizePrimitive(rule.name, change.before, mappings);
    if (!Object.is(expected, change.after)) {
      throw new TypeError(
        `normalizer '${rule.name}' changed '${pointerFromSegments(change.path)}' outside its declared mapping`,
      );
    }
  }
}

export function applyNormalizerRules(records, rules, context = {}, knownRuleNames) {
  let current = copyJsonValue(records, "normalizer records");
  const validatedRules = validateRuleArray(rules);
  const allKnownNames = knownRuleNames ?? validatedRules.map(({ name }) => name);
  const preparedContext = prepareContext(context, allKnownNames);

  for (const reviewedRule of validatedRules) {
    const entries = preparedContext.replacements[reviewedRule.name] ?? [];
    const mappings = validateMappingEntries(reviewedRule.name, entries);
    const before = copyJsonValue(current, `normalizer '${reviewedRule.name}' input`);
    const isolatedInput = copyJsonValue(current, `normalizer '${reviewedRule.name}' input`);
    let returned;
    try {
      returned = reviewedRule.normalize(isolatedInput, preparedContext.copied);
    } catch (error) {
      throw new TypeError(
        `normalizer '${reviewedRule.name}' failed: ${error instanceof Error ? error.message : String(error)}`,
        { cause: error },
      );
    }
    const after = copyJsonValue(returned, `normalizer '${reviewedRule.name}' result`);
    assertSameStructure(before, after);
    assertRuleChangesAreReviewed(reviewedRule, before, after, mappings);
    current = after;
  }
  return current;
}

function compareJson(oracle, candidate, path, differences) {
  const oracleKind = jsonKind(oracle);
  const candidateKind = jsonKind(candidate);
  const pointer = pointerFromSegments(path);
  if (oracleKind !== candidateKind) {
    differences.push({
      path: pointer,
      kind: "value-kind",
      oracleKind,
      candidateKind,
      oracle: canonicalJson(oracle),
      candidate: canonicalJson(candidate),
    });
    return;
  }
  if (oracleKind === "array") {
    const commonLength = Math.min(oracle.length, candidate.length);
    for (let index = 0; index < commonLength; index += 1) {
      compareJson(oracle[index], candidate[index], [...path, String(index)], differences);
    }
    for (let index = commonLength; index < oracle.length; index += 1) {
      differences.push({
        path: pointerFromSegments([...path, String(index)]),
        kind: "missing-in-candidate",
        oracle: canonicalJson(oracle[index]),
      });
    }
    for (let index = commonLength; index < candidate.length; index += 1) {
      differences.push({
        path: pointerFromSegments([...path, String(index)]),
        kind: "missing-in-oracle",
        candidate: canonicalJson(candidate[index]),
      });
    }
    return;
  }
  if (oracleKind === "object") {
    const keys = [...new Set([...Object.keys(oracle), ...Object.keys(candidate)])].sort(codeUnitCompare);
    for (const key of keys) {
      const childPath = [...path, key];
      const oracleHas = Object.hasOwn(oracle, key);
      const candidateHas = Object.hasOwn(candidate, key);
      if (!candidateHas) {
        differences.push({
          path: pointerFromSegments(childPath),
          kind: "missing-in-candidate",
          oracle: canonicalJson(oracle[key]),
        });
      } else if (!oracleHas) {
        differences.push({
          path: pointerFromSegments(childPath),
          kind: "missing-in-oracle",
          candidate: canonicalJson(candidate[key]),
        });
      } else {
        compareJson(oracle[key], candidate[key], childPath, differences);
      }
    }
    return;
  }
  if (!Object.is(oracle, candidate)) {
    differences.push({ path: pointer, kind: "unequal", oracle, candidate });
  }
}

export function compareJsonValues(oracle, candidate, contract) {
  const oracleCopy = copyJsonValue(oracle, "oracle");
  const candidateCopy = copyJsonValue(candidate, "candidate");
  const contractCopy = copyJsonValue(contract, "comparison contract");
  const differences = [];
  compareJson(oracleCopy, candidateCopy, [], differences);
  return {
    equal: differences.length === 0,
    differences,
    contract: canonicalJson(contractCopy),
  };
}
