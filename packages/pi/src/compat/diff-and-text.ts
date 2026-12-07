import { piTheme } from "../ui/component-adapter.js";

export interface EditDiffResult {
  diff: string;
  firstChangedLine: number | undefined;
}

export interface RenderDiffOptions {
  filePath?: string;
}

export interface ParsedFrontmatter<T extends Record<string, unknown> = Record<string, unknown>> {
  frontmatter: T;
  body: string;
}

interface DiffPart {
  value: string[];
  added?: boolean;
  removed?: boolean;
}

function splitLinesPreservingBody(text: string): string[] {
  if (text.length === 0) return [];
  const lines = text.split("\n");
  if (lines[lines.length - 1] === "") lines.pop();
  return lines;
}

/**
 * Compute minimal line or token diff parts using common prefix/suffix trimming
 * plus DP LCS (with linear fallback when `m * n` exceeds the memory budget).
 */
function diffSequence(oldItems: string[], newItems: string[]): DiffPart[] {
  let prefix = 0;
  const maxPrefix = Math.min(oldItems.length, newItems.length);
  while (prefix < maxPrefix && oldItems[prefix] === newItems[prefix]) {
    prefix += 1;
  }

  let suffix = 0;
  const maxSuffix = Math.min(oldItems.length - prefix, newItems.length - prefix);
  while (
    suffix < maxSuffix
    && oldItems[oldItems.length - 1 - suffix] === newItems[newItems.length - 1 - suffix]
  ) {
    suffix += 1;
  }

  const oldMid = oldItems.slice(prefix, oldItems.length - suffix);
  const newMid = newItems.slice(prefix, newItems.length - suffix);

  const parts: DiffPart[] = [];
  const pushPart = (kind: "equal" | "added" | "removed", items: string[]) => {
    if (items.length === 0) return;
    const prev = parts[parts.length - 1];
    if (
      prev
      && ((kind === "equal" && !prev.added && !prev.removed)
        || (kind === "added" && prev.added)
        || (kind === "removed" && prev.removed))
    ) {
      for (const item of items) prev.value.push(item);
      return;
    }
    if (kind === "added") parts.push({ value: [...items], added: true });
    else if (kind === "removed") parts.push({ value: [...items], removed: true });
    else parts.push({ value: [...items] });
  };

  pushPart("equal", oldItems.slice(0, prefix));

  if (oldMid.length === 0) {
    pushPart("added", newMid);
  } else if (newMid.length === 0) {
    pushPart("removed", oldMid);
  } else if (oldMid.length * newMid.length > 2_000_000) {
    // Huge disjoint blocks fall back to clean remove+add to avoid allocating a massive DP matrix.
    pushPart("removed", oldMid);
    pushPart("added", newMid);
  } else {
    const m = oldMid.length;
    const n = newMid.length;
    const cols = n + 1;
    const dp = new Int32Array((m + 1) * cols);

    for (let i = m - 1; i >= 0; i -= 1) {
      const a = oldMid[i];
      const rowOffset = i * cols;
      const nextRowOffset = (i + 1) * cols;
      for (let j = n - 1; j >= 0; j -= 1) {
        if (a === newMid[j]) {
          dp[rowOffset + j] = (dp[nextRowOffset + j + 1] ?? 0) + 1;
        } else {
          const down = dp[nextRowOffset + j] ?? 0;
          const right = dp[rowOffset + j + 1] ?? 0;
          dp[rowOffset + j] = down >= right ? down : right;
        }
      }
    }

    let i = 0;
    let j = 0;
    while (i < m && j < n) {
      const a = oldMid[i] ?? "";
      const b = newMid[j] ?? "";
      if (a === b) {
        pushPart("equal", [a]);
        i += 1;
        j += 1;
      } else if ((dp[(i + 1) * cols + j] ?? 0) >= (dp[i * cols + j + 1] ?? 0)) {
        pushPart("removed", [a]);
        i += 1;
      } else {
        pushPart("added", [b]);
        j += 1;
      }
    }
    if (i < m) pushPart("removed", oldMid.slice(i));
    if (j < n) pushPart("added", newMid.slice(j));
  }

  pushPart("equal", oldItems.slice(oldItems.length - suffix));
  return parts;
}

function countLines(text: string): number {
  let count = 1;
  for (let index = text.indexOf("\n"); index !== -1; index = text.indexOf("\n", index + 1)) {
    count += 1;
  }
  return count;
}

/**
 * Generate a display-oriented diff string with line numbers and context matching legacy Pi.
 */
export function generateDiffString(
  oldContent: string,
  newContent: string,
  contextLines = 4,
): EditDiffResult {
  const parts = diffSequence(splitLinesPreservingBody(oldContent), splitLinesPreservingBody(newContent));
  const lineNumWidth = String(Math.max(countLines(oldContent), countLines(newContent))).length;
  const output: string[] = [];

  let oldLineNum = 1;
  let newLineNum = 1;
  let lastWasChange = false;
  let firstChangedLine: number | undefined;

  for (let i = 0; i < parts.length; i += 1) {
    const part = parts[i];
    if (!part) continue;
    const raw = part.value;

    if (part.added || part.removed) {
      if (firstChangedLine === undefined) firstChangedLine = newLineNum;
      for (const line of raw) {
        if (part.added) {
          output.push(`+${String(newLineNum).padStart(lineNumWidth, " ")} ${line}`);
          newLineNum += 1;
        } else {
          output.push(`-${String(oldLineNum).padStart(lineNumWidth, " ")} ${line}`);
          oldLineNum += 1;
        }
      }
      lastWasChange = true;
    } else {
      const nextPart = parts[i + 1];
      const hasLeadingChange = lastWasChange;
      const hasTrailingChange = Boolean(nextPart && (nextPart.added || nextPart.removed));

      if (hasLeadingChange && hasTrailingChange) {
        if (raw.length <= contextLines * 2) {
          for (const line of raw) {
            output.push(` ${String(oldLineNum).padStart(lineNumWidth, " ")} ${line}`);
            oldLineNum += 1;
            newLineNum += 1;
          }
        } else {
          const leadingLines = raw.slice(0, contextLines);
          const trailingLines = raw.slice(raw.length - contextLines);
          const skippedLines = raw.length - leadingLines.length - trailingLines.length;
          for (const line of leadingLines) {
            output.push(` ${String(oldLineNum).padStart(lineNumWidth, " ")} ${line}`);
            oldLineNum += 1;
            newLineNum += 1;
          }
          output.push(` ${"".padStart(lineNumWidth, " ")} ...`);
          oldLineNum += skippedLines;
          newLineNum += skippedLines;
          for (const line of trailingLines) {
            output.push(` ${String(oldLineNum).padStart(lineNumWidth, " ")} ${line}`);
            oldLineNum += 1;
            newLineNum += 1;
          }
        }
      } else if (hasLeadingChange) {
        const shownLines = raw.slice(0, contextLines);
        const skippedLines = raw.length - shownLines.length;
        for (const line of shownLines) {
          output.push(` ${String(oldLineNum).padStart(lineNumWidth, " ")} ${line}`);
          oldLineNum += 1;
          newLineNum += 1;
        }
        if (skippedLines > 0) {
          output.push(` ${"".padStart(lineNumWidth, " ")} ...`);
          oldLineNum += skippedLines;
          newLineNum += skippedLines;
        }
      } else if (hasTrailingChange) {
        const skippedLines = Math.max(0, raw.length - contextLines);
        if (skippedLines > 0) {
          output.push(` ${"".padStart(lineNumWidth, " ")} ...`);
          oldLineNum += skippedLines;
          newLineNum += skippedLines;
        }
        for (const line of raw.slice(skippedLines)) {
          output.push(` ${String(oldLineNum).padStart(lineNumWidth, " ")} ${line}`);
          oldLineNum += 1;
          newLineNum += 1;
        }
      } else {
        oldLineNum += raw.length;
        newLineNum += raw.length;
      }

      lastWasChange = false;
    }
  }

  return { diff: output.join("\n"), firstChangedLine };
}

/** Generate a standard unified patch (`--- path`, `+++ path`, `@@ ... @@`). */
export function generateUnifiedPatch(
  filePath: string,
  oldContent: string,
  newContent: string,
  contextLines = 4,
): string {
  const parts = diffSequence(splitLinesPreservingBody(oldContent), splitLinesPreservingBody(newContent));
  const lines: string[] = [`--- ${filePath}`, `+++ ${filePath}`];

  interface HunkLine {
    prefix: " " | "+" | "-";
    text: string;
    oldLine: number;
    newLine: number;
  }

  const annotated: HunkLine[] = [];
  let oldLine = 1;
  let newLine = 1;
  for (const part of parts) {
    for (const text of part.value) {
      if (part.added) {
        annotated.push({ prefix: "+", text, oldLine, newLine });
        newLine += 1;
      } else if (part.removed) {
        annotated.push({ prefix: "-", text, oldLine, newLine });
        oldLine += 1;
      } else {
        annotated.push({ prefix: " ", text, oldLine, newLine });
        oldLine += 1;
        newLine += 1;
      }
    }
  }

  const changeIndices: number[] = [];
  for (let i = 0; i < annotated.length; i += 1) {
    if (annotated[i]?.prefix !== " ") changeIndices.push(i);
  }
  if (changeIndices.length === 0) return `${lines.join("\n")}\n`;

  const ranges: Array<[number, number]> = [];
  for (const idx of changeIndices) {
    const start = Math.max(0, idx - contextLines);
    const end = Math.min(annotated.length, idx + contextLines + 1);
    const prev = ranges[ranges.length - 1];
    if (prev && start <= prev[1]) prev[1] = Math.max(prev[1], end);
    else ranges.push([start, end]);
  }

  for (const [start, end] of ranges) {
    const slice = annotated.slice(start, end);
    const first = slice[0];
    if (!first) continue;
    const oldCount = slice.filter(entry => entry.prefix !== "+").length;
    const newCount = slice.filter(entry => entry.prefix !== "-").length;
    const oldStart = oldCount === 0 ? Math.max(0, first.oldLine - 1) : first.oldLine;
    const newStart = newCount === 0 ? Math.max(0, first.newLine - 1) : first.newLine;
    lines.push(`@@ -${oldStart},${oldCount} +${newStart},${newCount} @@`);
    for (const entry of slice) {
      lines.push(`${entry.prefix}${entry.text}`);
    }
  }

  return `${lines.join("\n")}\n`;
}

function parseDiffLine(line: string): { prefix: string; lineNum: string; content: string } | null {
  const match = line.match(/^([+-\s])(\s*\d*)\s(.*)$/);
  if (!match) return null;
  return { prefix: match[1] ?? " ", lineNum: match[2] ?? "", content: match[3] ?? "" };
}

function replaceTabs(text: string): string {
  return text.replace(/\t/g, "   ");
}

function tokenizeWords(text: string): string[] {
  return text.match(/\s+|\w+|[^\s\w]/g) ?? [];
}

function renderIntraLineDiff(oldContent: string, newContent: string): { removedLine: string; addedLine: string } {
  let commonIndentLength = 0;
  while (
    commonIndentLength < oldContent.length
    && oldContent[commonIndentLength] === newContent[commonIndentLength]
    && /\s/.test(oldContent[commonIndentLength] ?? "")
  ) {
    commonIndentLength += 1;
  }

  const commonIndent = oldContent.slice(0, commonIndentLength);
  const wordDiff = diffSequence(
    tokenizeWords(oldContent.slice(commonIndentLength)),
    tokenizeWords(newContent.slice(commonIndentLength)),
  );
  let removedLine = commonIndent;
  let addedLine = commonIndent;
  let isFirstRemoved = true;
  let isFirstAdded = true;

  for (const part of wordDiff) {
    let value = part.value.join("");
    if (part.removed) {
      if (isFirstRemoved) {
        const leadingWs = value.match(/^(\s*)/)?.[1] ?? "";
        value = value.slice(leadingWs.length);
        removedLine += leadingWs;
        isFirstRemoved = false;
      }
      if (value) removedLine += piTheme.inverse(value);
    } else if (part.added) {
      if (isFirstAdded) {
        const leadingWs = value.match(/^(\s*)/)?.[1] ?? "";
        value = value.slice(leadingWs.length);
        addedLine += leadingWs;
        isFirstAdded = false;
      }
      if (value) addedLine += piTheme.inverse(value);
    } else {
      removedLine += value;
      addedLine += value;
    }
  }

  return { removedLine, addedLine };
}

/**
 * Render a display diff string with colored lines and intra-line word diff highlighting.
 */
export function renderDiff(diffText: string, _options: RenderDiffOptions = {}): string {
  const lines = diffText.split("\n");
  const result: string[] = [];

  let i = 0;
  while (i < lines.length) {
    const line = lines[i] ?? "";
    const parsed = parseDiffLine(line);
    if (!parsed) {
      result.push(piTheme.fg("toolDiffContext", line));
      i += 1;
      continue;
    }

    if (parsed.prefix === "-") {
      const removedLines: Array<{ lineNum: string; content: string }> = [];
      while (i < lines.length) {
        const p = parseDiffLine(lines[i] ?? "");
        if (!p || p.prefix !== "-") break;
        removedLines.push({ lineNum: p.lineNum, content: p.content });
        i += 1;
      }

      const addedLines: Array<{ lineNum: string; content: string }> = [];
      while (i < lines.length) {
        const p = parseDiffLine(lines[i] ?? "");
        if (!p || p.prefix !== "+") break;
        addedLines.push({ lineNum: p.lineNum, content: p.content });
        i += 1;
      }

      if (removedLines.length === 1 && addedLines.length === 1) {
        const removed = removedLines[0]!;
        const added = addedLines[0]!;
        const { removedLine, addedLine } = renderIntraLineDiff(
          replaceTabs(removed.content),
          replaceTabs(added.content),
        );
        result.push(piTheme.fg("toolDiffRemoved", `-${removed.lineNum} ${removedLine}`));
        result.push(piTheme.fg("toolDiffAdded", `+${added.lineNum} ${addedLine}`));
      } else {
        for (const removed of removedLines) {
          result.push(piTheme.fg("toolDiffRemoved", `-${removed.lineNum} ${replaceTabs(removed.content)}`));
        }
        for (const added of addedLines) {
          result.push(piTheme.fg("toolDiffAdded", `+${added.lineNum} ${replaceTabs(added.content)}`));
        }
      }
    } else if (parsed.prefix === "+") {
      result.push(piTheme.fg("toolDiffAdded", `+${parsed.lineNum} ${replaceTabs(parsed.content)}`));
      i += 1;
    } else {
      result.push(piTheme.fg("toolDiffContext", ` ${parsed.lineNum} ${replaceTabs(parsed.content)}`));
      i += 1;
    }
  }

  return result.join("\n");
}

const EXT_TO_LANG: Readonly<Record<string, string>> = {
  ts: "typescript",
  tsx: "typescript",
  mts: "typescript",
  cts: "typescript",
  js: "javascript",
  jsx: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  py: "python",
  rb: "ruby",
  rs: "rust",
  go: "go",
  java: "java",
  kt: "kotlin",
  swift: "swift",
  dart: "dart",
  groovy: "groovy",
  gradle: "groovy",
  nix: "nix",
  c: "c",
  h: "c",
  cpp: "cpp",
  cc: "cpp",
  cxx: "cpp",
  hpp: "cpp",
  cs: "csharp",
  php: "php",
  sh: "bash",
  bash: "bash",
  zsh: "bash",
  fish: "fish",
  ps1: "powershell",
  sql: "sql",
  html: "html",
  htm: "html",
  css: "css",
  scss: "scss",
  sass: "sass",
  less: "less",
  json: "json",
  jsonc: "json",
  yaml: "yaml",
  yml: "yaml",
  toml: "toml",
  xml: "xml",
  md: "markdown",
  markdown: "markdown",
  dockerfile: "dockerfile",
  makefile: "makefile",
  cmake: "cmake",
  lua: "lua",
  perl: "perl",
  r: "r",
  scala: "scala",
  clj: "clojure",
  ex: "elixir",
  exs: "elixir",
  erl: "erlang",
  hs: "haskell",
  ml: "ocaml",
  vim: "vim",
  graphql: "graphql",
  proto: "protobuf",
  tf: "hcl",
  hcl: "hcl",
  zig: "zig",
};

/** Resolve a syntax highlighting language identifier from a file path. */
export function getLanguageFromPath(filePath: string): string | undefined {
  const base = filePath.split(/[\\/]/).pop()?.toLowerCase() ?? "";
  if (base === "dockerfile" || base.startsWith("dockerfile.")) return "dockerfile";
  if (base === "makefile" || base === "gnumakefile") return "makefile";
  if (base === "cmakelists.txt") return "cmake";
  const dotIndex = base.lastIndexOf(".");
  if (dotIndex <= 0) return undefined;
  return EXT_TO_LANG[base.slice(dotIndex + 1)];
}

const COMMON_KEYWORDS = new Set([
  "async", "await", "break", "case", "catch", "class", "const", "continue", "default", "def",
  "do", "else", "enum", "export", "extends", "false", "finally", "fn", "for", "from", "func",
  "function", "if", "impl", "import", "in", "interface", "let", "loop", "match", "mod", "mut",
  "new", "null", "nil", "none", "pub", "return", "self", "static", "struct", "super", "switch",
  "this", "throw", "trait", "true", "try", "type", "typeof", "undefined", "use", "var", "void",
  "where", "while", "yield", "echo", "export", "local", "then", "fi", "done", "esac",
]);

function highlightLineTokens(line: string, lang: string): string {
  const hashComments = lang === "bash" || lang === "python" || lang === "ruby" || lang === "yaml" || lang === "toml" || lang === "fish" || lang === "powershell" || lang === "dockerfile" || lang === "makefile";
  const tokenRegex = hashComments
    ? /(#.*$)|("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`)|\b(\d+(?:\.\d+)?)\b|\b([A-Za-z_]\w*)\b/g
    : /(\/\/.*$|\/\*.*?\*\/)|("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`)|\b(\d+(?:\.\d+)?)\b|\b([A-Za-z_]\w*)\b/g;

  let out = "";
  let cursor = 0;
  for (const match of line.matchAll(tokenRegex)) {
    const start = match.index ?? 0;
    if (start > cursor) {
      out += piTheme.fg("mdCodeBlock", line.slice(cursor, start));
    }
    const raw = match[0];
    if (match[1]) {
      out += piTheme.fg("syntaxComment", raw);
    } else if (match[2]) {
      out += piTheme.fg("syntaxString", raw);
    } else if (match[3]) {
      out += piTheme.fg("syntaxNumber", raw);
    } else if (match[4]) {
      out += COMMON_KEYWORDS.has(match[4])
        ? piTheme.fg("syntaxKeyword", raw)
        : piTheme.fg("mdCodeBlock", raw);
    } else {
      out += piTheme.fg("mdCodeBlock", raw);
    }
    cursor = start + raw.length;
  }
  if (cursor < line.length) {
    out += piTheme.fg("mdCodeBlock", line.slice(cursor));
  }
  return out || piTheme.fg("mdCodeBlock", line);
}

/** Highlight code lines using the compatibility theme palette. */
export function highlightCode(code: string, lang?: string): string[] {
  const normalizedLang = lang?.trim().toLowerCase();
  const lines = code.split("\n");
  if (!normalizedLang) {
    return lines.map(line => piTheme.fg("mdCodeBlock", line));
  }
  return lines.map(line => highlightLineTokens(line, normalizedLang));
}

function stripBom(text: string): string {
  return text.startsWith("\uFEFF") ? text.slice(1) : text;
}

function normalizeNewlines(value: string): string {
  return value.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
}

function stripInlineComment(raw: string): string {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (inDouble && ch === "\\") {
      escaped = true;
      continue;
    }
    if (!inDouble && ch === "'") inSingle = !inSingle;
    else if (!inSingle && ch === '"') inDouble = !inDouble;
    else if (!inSingle && !inDouble && ch === "#" && (i === 0 || /\s/.test(raw[i - 1] ?? ""))) {
      return raw.slice(0, i).trimEnd();
    }
  }
  return raw.trimEnd();
}

function splitTopLevelComma(inner: string): string[] {
  const parts: string[] = [];
  let current = "";
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  let depth = 0;
  for (let i = 0; i < inner.length; i += 1) {
    const ch = inner[i] ?? "";
    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }
    if (inDouble && ch === "\\") {
      current += ch;
      escaped = true;
      continue;
    }
    if (!inDouble && ch === "'") inSingle = !inSingle;
    else if (!inSingle && ch === '"') inDouble = !inDouble;
    else if (!inSingle && !inDouble) {
      if (ch === "[" || ch === "{") depth += 1;
      else if (ch === "]" || ch === "}") depth = Math.max(0, depth - 1);
      else if (ch === "," && depth === 0) {
        parts.push(current.trim());
        current = "";
        continue;
      }
    }
    current += ch;
  }
  if (current.trim().length > 0) parts.push(current.trim());
  return parts;
}

function parseYamlScalar(rawInput: string): unknown {
  const trimmed = stripInlineComment(rawInput).trim();
  if (trimmed === "" || trimmed === "null" || trimmed === "~") return null;
  if (trimmed === "true") return true;
  if (trimmed === "false") return false;
  if (/^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(trimmed)) {
    const num = Number(trimmed);
    if (Number.isFinite(num)) return num;
  }
  if (trimmed.startsWith('"') && trimmed.endsWith('"') && trimmed.length >= 2) {
    try {
      return JSON.parse(trimmed);
    } catch {
      return trimmed.slice(1, -1);
    }
  }
  if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
    return trimmed.slice(1, -1).replace(/''/g, "'");
  }
  if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
    const inner = trimmed.slice(1, -1).trim();
    if (!inner) return [];
    return splitTopLevelComma(inner).map(parseYamlScalar);
  }
  if (trimmed.startsWith("{") && trimmed.endsWith("}")) {
    const inner = trimmed.slice(1, -1).trim();
    if (!inner) return {};
    const obj: Record<string, unknown> = {};
    for (const entry of splitTopLevelComma(inner)) {
      const colonIdx = entry.indexOf(":");
      if (colonIdx === -1) continue;
      const key = String(parseYamlScalar(entry.slice(0, colonIdx)) ?? entry.slice(0, colonIdx).trim());
      obj[key] = parseYamlScalar(entry.slice(colonIdx + 1));
    }
    return obj;
  }
  return trimmed;
}

function indentOf(line: string): number {
  let count = 0;
  while (count < line.length && line[count] === " ") count += 1;
  return count;
}

function parseYamlBlock(lines: string[], startIndex: number, minIndent: number): [unknown, number] {
  let i = startIndex;
  while (i < lines.length && ((lines[i] ?? "").trim() === "" || (lines[i] ?? "").trim().startsWith("#"))) {
    i += 1;
  }
  if (i >= lines.length) return [{}, i];

  const firstLine = lines[i] ?? "";
  const baseIndent = indentOf(firstLine);
  if (baseIndent < minIndent) return [{}, i];

  if (firstLine.slice(baseIndent).startsWith("- ") || firstLine.slice(baseIndent) === "-") {
    const arr: unknown[] = [];
    while (i < lines.length) {
      const line = lines[i] ?? "";
      const trimmed = line.trim();
      if (trimmed === "" || trimmed.startsWith("#")) {
        i += 1;
        continue;
      }
      const indent = indentOf(line);
      if (indent < baseIndent) break;
      if (indent > baseIndent) break;
      const rest = line.slice(indent);
      if (!rest.startsWith("-") || (rest.length > 1 && rest[1] !== " ")) break;
      const afterDash = rest.slice(1).trim();
      i += 1;
      if (afterDash === "") {
        const [nested, nextIdx] = parseYamlBlock(lines, i, baseIndent + 1);
        arr.push(nested);
        i = nextIdx;
      } else {
        arr.push(parseYamlScalar(afterDash));
      }
    }
    return [arr, i];
  }

  const obj: Record<string, unknown> = {};
  while (i < lines.length) {
    const line = lines[i] ?? "";
    const trimmed = line.trim();
    if (trimmed === "" || trimmed.startsWith("#")) {
      i += 1;
      continue;
    }
    const indent = indentOf(line);
    if (indent < baseIndent) break;
    if (indent > baseIndent) {
      i += 1;
      continue;
    }
    const content = line.slice(indent);
    const match = content.match(/^([^:#][^:]*?)\s*:(?:\s+(.*)|\s*)$/);
    if (!match) {
      i += 1;
      continue;
    }
    const rawKey = (match[1] ?? "").trim();
    const key =
      (rawKey.startsWith('"') && rawKey.endsWith('"')) || (rawKey.startsWith("'") && rawKey.endsWith("'"))
        ? String(parseYamlScalar(rawKey))
        : rawKey;
    const rawVal = (match[2] ?? "").trim();
    i += 1;

    if (rawVal === "|" || rawVal === "|-" || rawVal === "|+" || rawVal === ">" || rawVal === ">-" || rawVal === ">+") {
      const folded = rawVal.startsWith(">");
      const chomp = rawVal.endsWith("-") ? "strip" : rawVal.endsWith("+") ? "keep" : "clip";
      const blockLines: string[] = [];
      let blockIndent: number | undefined;
      while (i < lines.length) {
        const bl = lines[i] ?? "";
        if (bl.trim() === "") {
          blockLines.push("");
          i += 1;
          continue;
        }
        const bIndent = indentOf(bl);
        if (bIndent <= baseIndent) break;
        if (blockIndent === undefined) blockIndent = bIndent;
        blockLines.push(bl.slice(Math.min(blockIndent, bIndent)));
        i += 1;
      }
      while (chomp !== "keep" && blockLines.length > 0 && blockLines[blockLines.length - 1] === "") {
        blockLines.pop();
      }
      let joined = folded ? blockLines.join(" ").replace(/ {2,}/g, "\n") : blockLines.join("\n");
      if (chomp === "clip" && joined.length > 0) joined += "\n";
      obj[key] = joined;
    } else if (rawVal === "") {
      const [nested, nextIdx] = parseYamlBlock(lines, i, baseIndent + 1);
      obj[key] = nextIdx === i ? null : nested;
      i = nextIdx;
    } else {
      obj[key] = parseYamlScalar(rawVal);
    }
  }
  return [obj, i];
}

function extractFrontmatter(content: string): { yamlString: string | null; body: string } {
  const normalized = normalizeNewlines(stripBom(content));
  if (!normalized.startsWith("---")) return { yamlString: null, body: normalized };
  if (normalized.length > 3 && normalized[3] !== "\n") return { yamlString: null, body: normalized };
  const endIndex = normalized.indexOf("\n---", 3);
  if (endIndex === -1) return { yamlString: null, body: normalized };
  const afterClose = endIndex + 4;
  if (afterClose < normalized.length && normalized[afterClose] !== "\n") {
    return { yamlString: null, body: normalized };
  }
  return {
    yamlString: normalized.slice(4, endIndex),
    body: normalized.slice(afterClose).trim(),
  };
}

/** Parse YAML frontmatter from a Markdown/prompt/skill document. */
export function parseFrontmatter<T extends Record<string, unknown> = Record<string, unknown>>(
  content: string,
): ParsedFrontmatter<T> {
  const { yamlString, body } = extractFrontmatter(content);
  if (!yamlString) return { frontmatter: {} as T, body };
  const [parsed] = parseYamlBlock(yamlString.split("\n"), 0, 0);
  const frontmatter = parsed && typeof parsed === "object" && !Array.isArray(parsed)
    ? (parsed as T)
    : ({} as T);
  return { frontmatter, body };
}

/** Strip YAML frontmatter and return the trimmed body text. */
export function stripFrontmatter(content: string): string {
  return parseFrontmatter(content).body;
}
