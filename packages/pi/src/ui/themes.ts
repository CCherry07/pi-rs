import { readdirSync, readFileSync, statSync } from "node:fs";
import { basename, extname, isAbsolute, join, resolve } from "node:path";

import { colorToHex, parseColor } from "@earendil-works/pi-tui";

import type { ThemeInfo } from "../protocol/ui-types.js";
import { PiTheme, piTheme } from "./component-adapter.js";

export type { ThemeInfo };

export interface ThemeDiscoveryOptions {
  agentDir?: string;
  cwd?: string;
  projectTrusted?: boolean;
  extraThemePaths?: readonly string[];
}

const BUILTIN_DARK_COLORS: Readonly<Record<string, string>> = {
  accent: "#cf88d6",
  border: "#687ae0",
  borderAccent: "#c87cd0",
  borderMuted: "#7d7f93",
  success: "#68dbab",
  error: "#e77c69",
  warning: "#d8ea6b",
  muted: "#a5a7b8",
  dim: "#86889b",
  text: "#e2e3e8",
  thinkingText: "#9ca0b5",
  selectedBg: "#293257",
  userMessageBg: "#293257",
  userMessageText: "#e2e3e8",
  customMessageBg: "#4e2853",
  customMessageText: "#a5a7b8",
  customMessageLabel: "#cf88d6",
  toolPendingBg: "#393a43",
  toolSuccessBg: "#245644",
  toolErrorBg: "#5d2d23",
  toolTitle: "#e2e3e8",
  toolOutput: "#a5a7b8",
  mdHeading: "#d8ea6b",
  mdLink: "#7b8ce0",
  mdLinkUrl: "#a5a7b8",
  mdCode: "#cf88d6",
  mdCodeBlock: "#68dbab",
  mdCodeBlockBorder: "#a5a7b8",
  mdQuote: "#a5a7b8",
  mdQuoteBorder: "#a5a7b8",
  mdHr: "#a5a7b8",
  mdListBullet: "#cf88d6",
  toolDiffAdded: "#68dbab",
  toolDiffRemoved: "#e77c69",
  toolDiffContext: "#a5a7b8",
  syntaxComment: "#a5a7b8",
  syntaxKeyword: "#7b8ce0",
  syntaxFunction: "#d8ea6b",
  syntaxVariable: "#68b5db",
  syntaxString: "#e5d56b",
  syntaxNumber: "#68dbab",
  syntaxType: "#cf88d6",
  syntaxOperator: "#a5a7b8",
  syntaxPunctuation: "#a5a7b8",
  thinkingOff: "#73758a",
  thinkingMinimal: "#727b9e",
  thinkingLow: "#6073ba",
  thinkingMedium: "#8668c9",
  thinkingHigh: "#be68c9",
  thinkingXhigh: "#e368a1",
  thinkingMax: "#ff7440",
  bashMode: "#6ee0b8",
};

const BUILTIN_LIGHT_COLORS: Readonly<Record<string, string>> = {
  accent: "#9f3aa8",
  border: "#3c54d4",
  borderAccent: "#aa48b3",
  borderMuted: "#a0a2b2",
  success: "#1da16d",
  error: "#d43d22",
  warning: "#a3bd00",
  muted: "#6d7082",
  dim: "#8c8ea1",
  text: "#41434a",
  thinkingText: "#808398",
  selectedBg: "#e3e5ee",
  userMessageBg: "#e3e5ee",
  userMessageText: "#41434a",
  customMessageBg: "#efe1f0",
  customMessageText: "#6d7082",
  customMessageLabel: "#9f3aa8",
  toolPendingBg: "#ececf0",
  toolSuccessBg: "#dcf0e7",
  toolErrorBg: "#f4dfd9",
  toolTitle: "#41434a",
  toolOutput: "#6d7082",
  mdHeading: "#a3bd00",
  mdLink: "#2d45c8",
  mdLinkUrl: "#6d7082",
  mdCode: "#9f3aa8",
  mdCodeBlock: "#1da16d",
  mdCodeBlockBorder: "#6d7082",
  mdQuote: "#6d7082",
  mdQuoteBorder: "#6d7082",
  mdHr: "#6d7082",
  mdListBullet: "#9f3aa8",
  toolDiffAdded: "#1da16d",
  toolDiffRemoved: "#d43d22",
  toolDiffContext: "#6d7082",
  syntaxComment: "#6d7082",
  syntaxKeyword: "#2d45c8",
  syntaxFunction: "#a3bd00",
  syntaxVariable: "#1c7aa6",
  syntaxString: "#a88f00",
  syntaxNumber: "#1da16d",
  syntaxType: "#9f3aa8",
  syntaxOperator: "#6d7082",
  syntaxPunctuation: "#6d7082",
  thinkingOff: "#9b9daf",
  thinkingMinimal: "#7d88b0",
  thinkingLow: "#4e64bf",
  thinkingMedium: "#7250c2",
  thinkingHigh: "#a33db0",
  thinkingXhigh: "#cf347a",
  thinkingMax: "#eb4c10",
  bashMode: "#1da16d",
};

const BACKGROUND_TOKENS = new Set([
  "selectedBg",
  "searchMatchBg",
  "userMessageBg",
  "customMessageBg",
  "toolPendingBg",
  "toolSuccessBg",
  "toolErrorBg",
]);

function splitPalette(colors: Readonly<Record<string, string | number>>): {
  foreground: Record<string, string | number>;
  background: Record<string, string | number>;
} {
  const foreground: Record<string, string | number> = {};
  const background: Record<string, string | number> = {};
  for (const [key, value] of Object.entries(colors)) {
    if (BACKGROUND_TOKENS.has(key)) background[key] = value;
    else foreground[key] = value;
  }
  return { foreground, background };
}

function createBuiltinTheme(name: "dark" | "light"): PiTheme {
  const { foreground, background } = splitPalette(name === "dark" ? BUILTIN_DARK_COLORS : BUILTIN_LIGHT_COLORS);
  return new PiTheme(foreground, background, undefined, { name });
}

const BUILTIN_DARK_THEME = createBuiltinTheme("dark");
const BUILTIN_LIGHT_THEME = createBuiltinTheme("light");

function collectThemeDir(dir: string, out: Map<string, ThemeInfo>): void {
  let entries: string[];
  try {
    entries = readdirSync(dir).sort();
  } catch {
    return;
  }
  for (const entry of entries) {
    if (extname(entry).toLowerCase() !== ".json") continue;
    const fullPath = join(dir, entry);
    try {
      if (!statSync(fullPath).isFile()) continue;
    } catch {
      continue;
    }
    const name = basename(entry, extname(entry));
    if (!name) continue;
    out.set(name.toLowerCase(), { name, path: fullPath });
  }
}

/** Discover built-in and custom JSON themes from agentDir, trusted project `.pi/themes`, and extra paths. */
export function discoverThemes(options: ThemeDiscoveryOptions = {}): ThemeInfo[] {
  const discovered = new Map<string, ThemeInfo>();
  if (options.agentDir) {
    collectThemeDir(join(options.agentDir, "themes"), discovered);
  }
  if (options.projectTrusted && options.cwd) {
    collectThemeDir(join(options.cwd, ".pi", "themes"), discovered);
  }
  for (const configured of options.extraThemePaths ?? []) {
    const resolved = isAbsolute(configured)
      ? configured
      : options.cwd
        ? resolve(options.cwd, configured)
        : resolve(configured);
    try {
      const st = statSync(resolved);
      if (st.isDirectory()) {
        collectThemeDir(resolved, discovered);
      } else if (st.isFile() && extname(resolved).toLowerCase() === ".json") {
        const name = basename(resolved, extname(resolved));
        if (name) discovered.set(name.toLowerCase(), { name, path: resolved });
      }
    } catch {
      // Missing or unreadable path is ignored to match Rust theme discovery.
    }
  }

  const builtins: ThemeInfo[] = [
    { name: "system", path: undefined },
    { name: "dark", path: undefined },
    { name: "light", path: undefined },
  ];
  const seen = new Set(builtins.map(entry => entry.name));
  const result = [...builtins];
  for (const [key, info] of discovered.entries()) {
    if (!seen.has(key)) {
      seen.add(key);
      result.push(info);
    }
  }
  return result;
}

function resolveVarColor(
  raw: unknown,
  vars: Record<string, unknown>,
  depth = 0,
): string | number | undefined {
  if (depth > 16 || raw === null || raw === undefined || raw === "") return undefined;
  if (typeof raw === "number" && Number.isInteger(raw) && raw >= 0 && raw <= 255) {
    return raw;
  }
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim();
  if (!trimmed) return undefined;
  if (Object.hasOwn(vars, trimmed)) {
    return resolveVarColor(vars[trimmed], vars, depth + 1);
  }
  if (/^#[\da-f]{6}$/i.test(trimmed)) return trimmed;
  if (/^\d+$/.test(trimmed)) {
    const idx = Number(trimmed);
    if (Number.isInteger(idx) && idx >= 0 && idx <= 255) return idx;
  }
  try {
    const parsed = parseColor(trimmed);
    if (parsed) return colorToHex(parsed);
  } catch {}
  return undefined;
}

/** Load and parse a Pi JSON theme file into a `PiTheme`. */
export function loadThemeFromFile(filePath: string, fallbackName?: string): PiTheme | undefined {
  let raw: unknown;
  try {
    raw = JSON.parse(readFileSync(filePath, "utf8").replace(/^\uFEFF/, ""));
  } catch {
    return undefined;
  }
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  const doc = raw as Record<string, unknown>;
  const vars = doc.vars && typeof doc.vars === "object" && !Array.isArray(doc.vars)
    ? (doc.vars as Record<string, unknown>)
    : {};
  const colors = doc.colors && typeof doc.colors === "object" && !Array.isArray(doc.colors)
    ? (doc.colors as Record<string, unknown>)
    : {};
  const slots = doc.slots && typeof doc.slots === "object" && !Array.isArray(doc.slots)
    ? (doc.slots as Record<string, unknown>)
    : {};

  const resolved: Record<string, string | number> = {};
  for (const [token, val] of Object.entries(colors)) {
    const color = resolveVarColor(val, vars);
    if (color !== undefined) resolved[token] = color;
  }
  for (const [slotKey, val] of Object.entries(slots)) {
    const color = resolveVarColor(val, vars);
    if (color !== undefined) resolved[slotKey] = color;
  }
  const { foreground, background } = splitPalette(resolved);
  const name = typeof doc.name === "string" && doc.name.trim()
    ? doc.name.trim()
    : (fallbackName ?? basename(filePath, extname(filePath)));
  return new PiTheme(foreground, background, undefined, { name });
}

/** Resolve a built-in or discovered theme by name (case-insensitive). */
export function resolveThemeByName(
  name: string,
  options: ThemeDiscoveryOptions = {},
): PiTheme | undefined {
  const normalized = name.trim().toLowerCase();
  if (!normalized) return undefined;
  if (normalized === "system") return piTheme;
  if (normalized === "dark") return BUILTIN_DARK_THEME;
  if (normalized === "light") return BUILTIN_LIGHT_THEME;

  for (const entry of discoverThemes(options)) {
    if (entry.path && entry.name.toLowerCase() === normalized) {
      return loadThemeFromFile(entry.path, entry.name);
    }
  }
  return undefined;
}
