import { type Dirent } from "node:fs";
import { readdir as fsReaddir, readFile as fsReadFile, stat as fsStat } from "node:fs/promises";
import path, { join, relative } from "node:path";

import { Type, type Static } from "typebox";

import {
  DEFAULT_MAX_BYTES,
  GREP_MAX_LINE_LENGTH,
  formatSize,
  truncateHead,
  truncateLine,
  type TruncationResult,
} from "../truncate.js";
import { resolveToCwd } from "../ui-and-system.js";
import {
  DEFAULT_IGNORED_DIRS,
  globToRegExp,
  throwIfAborted,
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const grepSchema = Type.Object({
  pattern: Type.String({ description: "Search pattern (regex or literal string)" }),
  path: Type.Optional(Type.String({ description: "Directory or file to search (default: current directory)" })),
  glob: Type.Optional(Type.String({ description: "Filter files by glob pattern, e.g. '*.ts'" })),
  ignoreCase: Type.Optional(Type.Boolean({ description: "Case-insensitive search (default: false)" })),
  literal: Type.Optional(Type.Boolean({ description: "Treat pattern as literal string instead of regex (default: false)" })),
  context: Type.Optional(Type.Number({ description: "Number of lines to show before and after each match (default: 0)" })),
  limit: Type.Optional(Type.Number({ description: "Maximum number of matches to return (default: 100)" })),
});

export type GrepToolInput = Static<typeof grepSchema>;

export interface GrepToolDetails {
  truncation?: TruncationResult;
  matchLimitReached?: number;
  linesTruncated?: boolean;
}

export interface GrepOperations {
  isDirectory: (absolutePath: string) => Promise<boolean> | boolean;
  readFile: (absolutePath: string) => Promise<string> | string;
}

const defaultGrepOperations: GrepOperations = {
  isDirectory: async (p) => (await fsStat(p)).isDirectory(),
  readFile: (p) => fsReadFile(p, "utf-8"),
};

export interface GrepToolOptions {
  operations?: GrepOperations;
}

function escapeRegExp(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

async function collectFilesForGrep(
  root: string,
  fileGlob: RegExp | undefined,
  signal?: AbortSignal,
): Promise<string[]> {
  const files: string[] = [];
  const stack: string[] = [root];
  while (stack.length > 0) {
    throwIfAborted(signal);
    const current = stack.pop()!;
    let entries: Dirent[];
    try {
      entries = await fsReaddir(current, { withFileTypes: true });
    } catch {
      continue;
    }
    entries.sort((a, b) => a.name.localeCompare(b.name));
    for (const entry of entries) {
      if (entry.isDirectory() && DEFAULT_IGNORED_DIRS.has(entry.name)) continue;
      const fullPath = join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(fullPath);
      } else {
        const rel = relative(root, fullPath).split(path.sep).join("/");
        if (!fileGlob || fileGlob.test(rel) || fileGlob.test(entry.name)) {
          files.push(fullPath);
        }
      }
    }
  }
  return files;
}

export function createGrepToolDefinition(
  cwd: string,
  options?: GrepToolOptions,
): CompatToolDefinition<typeof grepSchema, GrepToolDetails | undefined> {
  const ops = options?.operations ?? defaultGrepOperations;
  return {
    name: "grep",
    label: "grep",
    description: "Search file contents for a pattern. Returns matching lines with file paths and line numbers.",
    promptSnippet: "Search file contents for patterns",
    promptGuidelines: [],
    parameters: grepSchema,
    async execute(_toolCallId, { pattern, path: searchDir, glob, ignoreCase, literal, context, limit }, signal, _onUpdate, ctx) {
      throwIfAborted(signal);
      const effectiveLimit = Math.max(1, limit ?? 100);
      const contextLines = Math.max(0, context ?? 0);
      const searchPath = resolveToCwd(searchDir || ".", ctx?.cwd || cwd);
      const isDir = await ops.isDirectory(searchPath);
      const matcher = new RegExp(literal ? escapeRegExp(pattern) : pattern, ignoreCase ? "i" : "");
      const fileGlob = glob ? globToRegExp(glob) : undefined;

      const files = isDir ? await collectFilesForGrep(searchPath, fileGlob, signal) : [searchPath];
      const outputLines: string[] = [];
      let matchCount = 0;
      let matchLimitReached = false;
      let linesTruncated = false;

      for (const filePath of files) {
        if (matchCount >= effectiveLimit) {
          matchLimitReached = true;
          break;
        }
        throwIfAborted(signal);
        let content: string;
        try {
          content = await ops.readFile(filePath);
        } catch {
          continue;
        }
        const fileLines = content.replace(/\r\n/g, "\n").split("\n");
        const displayPath = isDir ? relative(searchPath, filePath).split(path.sep).join("/") : path.basename(filePath);

        for (let idx = 0; idx < fileLines.length; idx += 1) {
          const line = fileLines[idx] ?? "";
          if (!matcher.test(line)) continue;
          matchCount += 1;
          const start = Math.max(0, idx - contextLines);
          const end = Math.min(fileLines.length - 1, idx + contextLines);
          for (let lineIdx = start; lineIdx <= end; lineIdx += 1) {
            const rawLine = fileLines[lineIdx] ?? "";
            const { text, wasTruncated } = truncateLine(rawLine, GREP_MAX_LINE_LENGTH);
            if (wasTruncated) linesTruncated = true;
            const sep = lineIdx === idx ? ":" : "-";
            outputLines.push(`${displayPath}${sep}${lineIdx + 1}${sep} ${text}`);
          }
          if (matchCount >= effectiveLimit) {
            matchLimitReached = true;
            break;
          }
        }
      }

      if (matchCount === 0) {
        return { content: [{ type: "text", text: "No matches found" }], details: undefined };
      }

      const truncation = truncateHead(outputLines.join("\n"), { maxLines: Number.MAX_SAFE_INTEGER });
      let output = truncation.content;
      const details: GrepToolDetails = {};
      const notices: string[] = [];
      if (matchLimitReached) {
        notices.push(`${effectiveLimit} matches limit reached`);
        details.matchLimitReached = effectiveLimit;
      }
      if (truncation.truncated) {
        notices.push(`${formatSize(DEFAULT_MAX_BYTES)} limit reached`);
        details.truncation = truncation;
      }
      if (linesTruncated) {
        notices.push(`Some lines truncated to ${GREP_MAX_LINE_LENGTH} chars`);
        details.linesTruncated = true;
      }
      if (notices.length > 0) output += `\n\n[${notices.join(". ")}]`;

      return {
        content: [{ type: "text", text: output }],
        details: Object.keys(details).length > 0 ? details : undefined,
      };
    },
  };
}

export function createGrepTool(
  cwd: string,
  options?: GrepToolOptions,
): CompatAgentTool<typeof grepSchema, GrepToolDetails | undefined> {
  return wrapToolDefinition(createGrepToolDefinition(cwd, options));
}
