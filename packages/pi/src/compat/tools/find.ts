import { constants, type Dirent } from "node:fs";
import { access as fsAccess, readdir as fsReaddir } from "node:fs/promises";
import path, { join, relative } from "node:path";

import { Type, type Static } from "typebox";

import { DEFAULT_MAX_BYTES, formatSize, truncateHead, type TruncationResult } from "../truncate.js";
import { resolveToCwd } from "../ui-and-system.js";
import {
  DEFAULT_IGNORED_DIRS,
  globToRegExp,
  throwIfAborted,
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const findSchema = Type.Object({
  pattern: Type.String({ description: "Glob pattern to match files, e.g. '*.ts', '**/*.json'" }),
  path: Type.Optional(Type.String({ description: "Directory to search in (default: current directory)" })),
  limit: Type.Optional(Type.Number({ description: "Maximum number of results (default: 1000)" })),
});

export type FindToolInput = Static<typeof findSchema>;

export interface FindToolDetails {
  truncation?: TruncationResult;
  resultLimitReached?: number;
}

export interface FindOperations {
  exists: (absolutePath: string) => Promise<boolean> | boolean;
  glob: (pattern: string, cwd: string, options: { ignore: string[]; limit: number }) => Promise<string[]> | string[];
}

export interface FindToolOptions {
  operations?: FindOperations;
}

async function walkFilesForFind(
  root: string,
  matcher: RegExp,
  limit: number,
  signal?: AbortSignal,
): Promise<string[]> {
  const results: string[] = [];
  const stack: string[] = [root];
  while (stack.length > 0 && results.length < limit) {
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
      if (results.length >= limit) break;
      if (entry.isDirectory() && DEFAULT_IGNORED_DIRS.has(entry.name)) continue;
      const fullPath = join(current, entry.name);
      const relPosix = relative(root, fullPath).split(path.sep).join("/");
      if (entry.isDirectory()) {
        stack.push(fullPath);
        if (matcher.test(relPosix) || matcher.test(entry.name)) {
          results.push(`${relPosix}/`);
        }
      } else if (matcher.test(relPosix) || matcher.test(entry.name)) {
        results.push(relPosix);
      }
    }
  }
  return results;
}

export function createFindToolDefinition(
  cwd: string,
  options?: FindToolOptions,
): CompatToolDefinition<typeof findSchema, FindToolDetails | undefined> {
  return {
    name: "find",
    label: "find",
    description: "Search for files by glob pattern. Returns matching file paths relative to the search directory.",
    promptSnippet: "Find files by glob pattern",
    promptGuidelines: [],
    parameters: findSchema,
    async execute(_toolCallId, { pattern, path: searchDir, limit }, signal, _onUpdate, ctx) {
      throwIfAborted(signal);
      const effectiveLimit = limit ?? 1000;
      const searchPath = resolveToCwd(searchDir || ".", ctx?.cwd || cwd);

      let matches: string[];
      if (options?.operations) {
        if (!(await options.operations.exists(searchPath))) {
          throw new Error(`Path not found: ${searchPath}`);
        }
        const raw = await options.operations.glob(pattern, searchPath, {
          ignore: ["**/node_modules/**", "**/.git/**"],
          limit: effectiveLimit,
        });
        matches = raw.map((entry) =>
          path.isAbsolute(entry) ? relative(searchPath, entry).split(path.sep).join("/") : entry,
        );
      } else {
        await fsAccess(searchPath, constants.F_OK);
        matches = await walkFilesForFind(searchPath, globToRegExp(pattern), effectiveLimit, signal);
      }

      if (matches.length === 0) {
        return { content: [{ type: "text", text: "No files found matching pattern" }], details: undefined };
      }

      const limitReached = matches.length >= effectiveLimit;
      const truncation = truncateHead(matches.join("\n"), { maxLines: Number.MAX_SAFE_INTEGER });
      let output = truncation.content;
      const details: FindToolDetails = {};
      const notices: string[] = [];
      if (limitReached) {
        notices.push(`${effectiveLimit} results limit reached`);
        details.resultLimitReached = effectiveLimit;
      }
      if (truncation.truncated) {
        notices.push(`${formatSize(DEFAULT_MAX_BYTES)} limit reached`);
        details.truncation = truncation;
      }
      if (notices.length > 0) output += `\n\n[${notices.join(". ")}]`;

      return {
        content: [{ type: "text", text: output }],
        details: Object.keys(details).length > 0 ? details : undefined,
      };
    },
  };
}

export function createFindTool(
  cwd: string,
  options?: FindToolOptions,
): CompatAgentTool<typeof findSchema, FindToolDetails | undefined> {
  return wrapToolDefinition(createFindToolDefinition(cwd, options));
}
