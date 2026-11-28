import { types } from "node:util";

const BUILTIN_NORMALIZER_NAMES = new Set([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);

const STRING_PLACEHOLDER_PATTERNS = Object.freeze({
  "temp-paths": /^<temp:[1-9][0-9]*>$/u,
  "generated-uuids": /^<uuid:[1-9][0-9]*>$/u,
  timestamps: /^<timestamp:[1-9][0-9]*>$/u,
  "loopback-ports": /^<port:[1-9][0-9]*>$/u,
});

const RESERVED_PLACEHOLDER_PATTERN = /<(?:temp|uuid|timestamp|port):[1-9][0-9]*>/u;
const UUID_SOURCE_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/iu;
const TIMESTAMP_SOURCE_PATTERN = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.\d+)?(?:Z|[+-](\d{2}):(\d{2}))$/u;
const STRING_PORT_SOURCE_PATTERN = /^[1-9][0-9]{0,4}$/u;
const IDENTIFIER_TOKEN_PATTERN = /[\p{L}\p{M}\p{N}_-]/u;
const LOOPBACK_HOSTS = Object.freeze(["localhost", "127.0.0.1", "[::1]"]);

// Numeric timestamps accept 10-digit epoch seconds or 13-digit epoch
// milliseconds. Their sentinels occupy Number.MIN_SAFE_INTEGER..-1000000,
// disjoint from numeric loopback-port sentinels -65535..-1.
const EPOCH_SECONDS_MIN = 1_000_000_000;
const EPOCH_SECONDS_MAX = 9_999_999_999;
const EPOCH_MILLISECONDS_MIN = 1_000_000_000_000;
const EPOCH_MILLISECONDS_MAX = 9_999_999_999_999;
const NUMERIC_TIMESTAMP_PLACEHOLDER_MAX = -1_000_000;
const PATH_LEFT_DELIMITERS = new Set([
  "\"",
  "'",
  "(",
  "[",
  "{",
  "=",
  ",",
  ":",
  ";",
  "?",
  "&",
]);
const PATH_RIGHT_DELIMITERS = new Set([
  "\\",
  "/",
  "?",
  "#",
  "&",
  "=",
  ",",
  ";",
  ":",
  "\"",
  "'",
  ")",
  "]",
  "}",
]);
const LOOPBACK_HOST_LEFT_DELIMITERS = new Set([
  "@",
  "=",
  "(",
  "[",
  "{",
  "\"",
  "'",
]);
const ENDPOINT_RIGHT_DELIMITERS = new Set([
  "/",
  "?",
  "#",
  "&",
  ",",
  ";",
  "\"",
  "'",
  ")",
  "]",
  "}",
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
    if (types.isProxy(current)) {
      throw invalidJson(label, path, "Proxy values are unsupported");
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
        if (!descriptor.enumerable) {
          throw invalidJson(label, [...path, key], "non-enumerable array elements are unsupported");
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
  if (types.isProxy(rules)) {
    throw new TypeError("normalizer rules must not be a Proxy");
  }
  if (!Array.isArray(rules) || Object.getPrototypeOf(rules) !== Array.prototype) {
    throw new TypeError("normalizer rules must be an array");
  }
  const validated = [];
  const names = new Set();
  for (let index = 0; index < rules.length; index += 1) {
    const descriptor = Object.getOwnPropertyDescriptor(rules, String(index));
    if (descriptor === undefined) throw new TypeError("normalizer rules must not be sparse");
    if (!("value" in descriptor)) throw new TypeError("normalizer rule accessors are unsupported");
    if (!descriptor.enumerable) {
      throw new TypeError("normalizer rule array elements must be enumerable");
    }
    const metadata = descriptor.value;
    if (metadata !== null && typeof metadata === "object" && types.isProxy(metadata)) {
      throw new TypeError(`normalizer rule ${index} must not be a Proxy`);
    }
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
    if (types.isProxy(metadata.normalize)) {
      throw new TypeError(`normalizer '${metadata.name}' normalize function must not be a Proxy`);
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
  if (types.isProxy(paths)) {
    throw new TypeError(`normalizer '${name}' paths must not be a Proxy`);
  }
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
    if (!descriptor.enumerable) {
      throw new TypeError(`normalizer '${name}' path ${index} must be enumerable`);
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

function isWhitespace(character) {
  return /\s/u.test(character);
}

function isLeapYear(year) {
  return year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
}

function isTimestampSource(value) {
  const match = TIMESTAMP_SOURCE_PATTERN.exec(value);
  if (match === null) return false;
  const [, yearText, monthText, dayText, hourText, minuteText, secondText, offsetHourText, offsetMinuteText] = match;
  const year = Number(yearText);
  const month = Number(monthText);
  const day = Number(dayText);
  const hour = Number(hourText);
  const minute = Number(minuteText);
  const second = Number(secondText);
  const days = [31, isLeapYear(year) ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  if (month < 1 || month > 12 || day < 1 || day > days[month - 1]) return false;
  if (hour > 23 || minute > 59 || second > 59) return false;
  if (offsetHourText === undefined) return true;
  return Number(offsetHourText) <= 23 && Number(offsetMinuteText) <= 59;
}

function isNumericTimestampSource(value) {
  if (!Number.isSafeInteger(value)) return false;
  return (
    (value >= EPOCH_SECONDS_MIN && value <= EPOCH_SECONDS_MAX) ||
    (value >= EPOCH_MILLISECONDS_MIN && value <= EPOCH_MILLISECONDS_MAX)
  );
}

function hasNonSeparator(value, start) {
  return /[^/\\]/u.test(value.slice(start));
}

function isFileUriPathSource(value) {
  const path = value.slice("file:///".length);
  if (!/[^/\\]/u.test(path)) return false;
  return !/^[A-Za-z]:[/\\]*$/u.test(path);
}

function isTemporaryPathSource(value) {
  if (
    value.length === 0 ||
    /[\u0000-\u001f\u007f]/u.test(value) ||
    RESERVED_PLACEHOLDER_PATTERN.test(value)
  ) {
    return false;
  }
  if (value.startsWith("file:///")) return isFileUriPathSource(value);
  if (value.startsWith("/") && !value.startsWith("//")) return hasNonSeparator(value, 1);
  if (/^[A-Za-z]:[\\/]/u.test(value)) return hasNonSeparator(value, 3);
  return /^\\\\[^\\/]+\\[^\\/]+(?:\\.*)?$/u.test(value);
}

function validateStringPlaceholder(name, placeholder, index) {
  if (!STRING_PLACEHOLDER_PATTERNS[name].test(placeholder)) {
    throw new TypeError(
      `normalizer '${name}' mapping ${index} has an invalid reserved placeholder`,
    );
  }
}

function validateBuiltinMapping(name, source, placeholder, index) {
  if (name === "temp-paths") {
    if (typeof source !== "string" || !isTemporaryPathSource(source)) {
      throw new TypeError(
        `normalizer '${name}' mapping ${index} source must be a non-root absolute path or file URI`,
      );
    }
    validateStringPlaceholder(name, placeholder, index);
    return;
  }
  if (name === "generated-uuids") {
    if (typeof source !== "string" || !UUID_SOURCE_PATTERN.test(source)) {
      throw new TypeError(
        `normalizer '${name}' mapping ${index} source must be a canonical UUID`,
      );
    }
    validateStringPlaceholder(name, placeholder, index);
    return;
  }
  if (name === "timestamps") {
    if (typeof source === "string") {
      if (!isTimestampSource(source)) {
        throw new TypeError(
          `normalizer '${name}' mapping ${index} source must be an RFC3339 timestamp`,
        );
      }
      validateStringPlaceholder(name, placeholder, index);
      return;
    }
    if (
      typeof source !== "number" ||
      !isNumericTimestampSource(source) ||
      !Number.isSafeInteger(placeholder) ||
      placeholder < Number.MIN_SAFE_INTEGER ||
      placeholder > NUMERIC_TIMESTAMP_PLACEHOLDER_MAX
    ) {
      throw new TypeError(
        `normalizer '${name}' mapping ${index} numeric source or placeholder is outside the timestamp range`,
      );
    }
    return;
  }
  if (typeof source === "string") {
    if (!STRING_PORT_SOURCE_PATTERN.test(source) || Number(source) > 65535) {
      throw new TypeError(
        `normalizer '${name}' mapping ${index} source must be a canonical port from 1 through 65535`,
      );
    }
    validateStringPlaceholder(name, placeholder, index);
    return;
  }
  if (
    typeof source !== "number" ||
    !Number.isInteger(source) ||
    source < 1 ||
    source > 65535 ||
    !Number.isInteger(placeholder) ||
    placeholder < -65535 ||
    placeholder > -1
  ) {
    throw new TypeError(
      "loopback-port numeric mappings must use source ports from 1 through 65535 and placeholders from -65535 through -1",
    );
  }
}

function validateMappingEntries(name, entries) {
  if (types.isProxy(entries)) {
    throw new TypeError(`normalizer '${name}' mapping must not be a Proxy`);
  }
  if (!Array.isArray(entries) || Object.getPrototypeOf(entries) !== Array.prototype) {
    throw new TypeError(`normalizer '${name}' mapping must be an array`);
  }
  const mappings = [];
  const sources = new Set();
  const placeholders = new Set();
  for (let index = 0; index < entries.length; index += 1) {
    const descriptor = Object.getOwnPropertyDescriptor(entries, String(index));
    if (descriptor === undefined) throw new TypeError(`normalizer '${name}' mapping must not be sparse`);
    if (!("value" in descriptor)) {
      throw new TypeError(`normalizer '${name}' mapping ${index} must be a data property`);
    }
    if (!descriptor.enumerable) {
      throw new TypeError(`normalizer '${name}' mapping ${index} must be enumerable`);
    }
    const entry = descriptor.value;
    if (entry !== null && typeof entry === "object" && types.isProxy(entry)) {
      throw new TypeError(`normalizer '${name}' mapping ${index} must not be a Proxy`);
    }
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
    if (BUILTIN_NORMALIZER_NAMES.has(name)) {
      validateBuiltinMapping(name, source, placeholder, index);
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

function pathLeftBoundaryMatches(text, source, start) {
  if (start === 0) return true;
  if (source.startsWith("/") && text.slice(0, start).endsWith("file://")) return true;
  const character = text[start - 1];
  return isWhitespace(character) || PATH_LEFT_DELIMITERS.has(character);
}

function pathRightBoundaryMatches(text, source, end) {
  if (end === text.length || source.endsWith("/") || source.endsWith("\\")) return true;
  const character = text[end];
  return isWhitespace(character) || PATH_RIGHT_DELIMITERS.has(character);
}

function codePointBefore(text, index) {
  const trailingCodeUnit = text.charCodeAt(index - 1);
  if (trailingCodeUnit >= 0xdc00 && trailingCodeUnit <= 0xdfff && index >= 2) {
    const leadingCodeUnit = text.charCodeAt(index - 2);
    if (leadingCodeUnit >= 0xd800 && leadingCodeUnit <= 0xdbff) {
      return text.slice(index - 2, index);
    }
  }
  return text[index - 1];
}

function codePointAt(text, index) {
  const leadingCodeUnit = text.charCodeAt(index);
  if (leadingCodeUnit >= 0xd800 && leadingCodeUnit <= 0xdbff && index + 1 < text.length) {
    const trailingCodeUnit = text.charCodeAt(index + 1);
    if (trailingCodeUnit >= 0xdc00 && trailingCodeUnit <= 0xdfff) {
      return text.slice(index, index + 2);
    }
  }
  return text[index];
}

function tokenBoundaryMatches(text, start, end) {
  const leftMatches = start === 0 || !IDENTIFIER_TOKEN_PATTERN.test(codePointBefore(text, start));
  const rightMatches = end === text.length || !IDENTIFIER_TOKEN_PATTERN.test(codePointAt(text, end));
  return leftMatches && rightMatches;
}

function loopbackHostBoundaryMatches(text, hostStart) {
  if (hostStart === 0) return true;
  const character = text[hostStart - 1];
  if (character === "/") {
    return hostStart >= 2 && text[hostStart - 2] === "/";
  }
  return isWhitespace(character) || LOOPBACK_HOST_LEFT_DELIMITERS.has(character);
}

function loopbackPortMatches(text, source, start, end) {
  if (start === 0 && end === text.length) return true;
  if (start === 0 || text[start - 1] !== ":") return false;
  if (end < text.length) {
    const character = text[end];
    if (!isWhitespace(character) && !ENDPOINT_RIGHT_DELIMITERS.has(character)) return false;
  }
  const hostEnd = start - 1;
  const prefix = text.slice(0, hostEnd).toLowerCase();
  return LOOPBACK_HOSTS.some((host) => {
    if (!prefix.endsWith(host)) return false;
    return loopbackHostBoundaryMatches(text, hostEnd - host.length);
  });
}

function stringMappingMatchesAt(name, text, mapping, start) {
  const { source } = mapping;
  if (!text.startsWith(source, start)) return false;
  const end = start + source.length;
  if (!BUILTIN_NORMALIZER_NAMES.has(name)) {
    return start === 0 && end === text.length;
  }
  if (name === "temp-paths") {
    return (
      pathLeftBoundaryMatches(text, source, start) &&
      pathRightBoundaryMatches(text, source, end)
    );
  }
  if (name === "loopback-ports") return loopbackPortMatches(text, source, start, end);
  return tokenBoundaryMatches(text, start, end);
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
    const mapping = stringMappings.find((candidate) => (
      stringMappingMatchesAt(name, value, candidate, index)
    ));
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

function primitiveContainsMappingSource(name, value, mapping) {
  if (typeof mapping.source !== typeof value) return false;
  if (typeof value !== "string" || !BUILTIN_NORMALIZER_NAMES.has(name)) {
    return Object.is(mapping.source, value);
  }
  for (let index = 0; index <= value.length - mapping.source.length; index += 1) {
    if (stringMappingMatchesAt(name, value, mapping, index)) return true;
  }
  return false;
}

function primitiveContainsPlaceholder(value, placeholder) {
  if (typeof value !== typeof placeholder) return false;
  if (typeof value !== "string") return Object.is(value, placeholder);
  return placeholder.length === 0 ? value.length === 0 : value.includes(placeholder);
}

function semanticTreeContains(value, predicate) {
  if (Array.isArray(value)) return value.some((entry) => semanticTreeContains(entry, predicate));
  if (value !== null && typeof value === "object") {
    return Object.keys(value).some((key) => semanticTreeContains(value[key], predicate));
  }
  return predicate(value);
}

function assertMappingOccurrencesAreSafe(value, pipeline) {
  for (const { rule, mappings } of pipeline) {
    for (const mapping of mappings) {
      const sourceOccurs = semanticTreeContains(value, (entry) => (
        primitiveContainsMappingSource(rule.name, entry, mapping)
      ));
      if (!sourceOccurs) continue;
      const placeholderOccurs = semanticTreeContains(value, (entry) => (
        primitiveContainsPlaceholder(entry, mapping.placeholder)
      ));
      if (placeholderOccurs) {
        throw new TypeError(
          `normalizer '${rule.name}' source and placeholder coexist in scenario data`,
        );
      }
    }
  }
}

function placeholderFormsMappingSource(producer, produced, consumed) {
  if (
    typeof produced.source !== "string" ||
    typeof produced.placeholder !== "string" ||
    produced.placeholder.length === 0 ||
    typeof consumed.source !== "string" ||
    !consumed.source.includes(produced.placeholder)
  ) {
    return false;
  }
  const reconstructed = consumed.source.replaceAll(
    produced.placeholder,
    () => produced.source,
  );
  return normalizePrimitive(
    producer.rule.name,
    reconstructed,
    producer.mappings,
  ) === consumed.source;
}

function preparePipelineMappings(rules, replacements) {
  const pipeline = rules.map((rule) => ({
    rule,
    mappings: validateMappingEntries(rule.name, replacements[rule.name] ?? []),
  }));
  const sourceOwners = new Map();
  const placeholderOwners = new Map();

  for (const { rule, mappings } of pipeline) {
    for (const mapping of mappings) {
      const sourceIdentity = primitiveIdentity(mapping.source);
      const placeholderIdentity = primitiveIdentity(mapping.placeholder);
      if (sourceOwners.has(sourceIdentity)) {
        throw new TypeError(
          `normalizer pipeline has duplicate source mappings in '${sourceOwners.get(sourceIdentity)}' and '${rule.name}'`,
        );
      }
      if (placeholderOwners.has(placeholderIdentity)) {
        throw new TypeError(
          `normalizer pipeline has duplicate placeholders in '${placeholderOwners.get(placeholderIdentity)}' and '${rule.name}'`,
        );
      }
      if (placeholderOwners.has(sourceIdentity) || sourceOwners.has(placeholderIdentity)) {
        throw new TypeError("normalizer pipeline source and placeholder identities collide");
      }
      sourceOwners.set(sourceIdentity, rule.name);
      placeholderOwners.set(placeholderIdentity, rule.name);
    }
  }

  for (const producer of pipeline) {
    for (const produced of producer.mappings) {
      for (const consumer of pipeline) {
        for (const consumed of consumer.mappings) {
          if (
            primitiveContainsMappingSource(
              consumer.rule.name,
              produced.placeholder,
              consumed,
            ) ||
            placeholderFormsMappingSource(producer, produced, consumed)
          ) {
            throw new TypeError(
              `normalizer '${producer.rule.name}' placeholder can form a source consumed by '${consumer.rule.name}'`,
            );
          }
        }
      }
    }
  }

  return pipeline;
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
    const isolatedValue = copyJsonValue(value, `normalizer '${name}' value`);
    const isolatedContext = copyJsonValue(context, `normalizer '${name}' context`);
    const entries = isolatedContext.replacements?.[name] ?? [];
    const mappings = validateMappingEntries(name, entries);
    return mapJsonPrimitives(
      isolatedValue,
      (entry) => normalizePrimitive(name, entry, mappings),
    );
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
  const pipeline = preparePipelineMappings(validatedRules, preparedContext.replacements);
  assertMappingOccurrencesAreSafe(current, pipeline);

  for (const { rule: reviewedRule, mappings } of pipeline) {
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
