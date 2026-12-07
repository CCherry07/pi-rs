import { constants } from "node:fs";
import { access as fsAccess, readdir as fsReaddir, stat as fsStat } from "node:fs/promises";
import { join } from "node:path";

import { Type, type Static } from "typebox";

import { DEFAULT_MAX_BYTES, formatSize, truncateHead, type TruncationResult } from "../truncate.js";
import { resolveToCwd } from "../ui-and-system.js";
import {
  throwIfAborted,
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const lsSchema = Type.Object({
  path: Type.Optional(Type.String({ description: "Directory to list (default: current directory)" })),
  limit: Type.Optional(Type.Number({ description: "Maximum number of entries to return (default: 500)" })),
});

export type LsToolInput = Static<typeof lsSchema>;

export interface LsToolDetails {
  truncation?: TruncationResult;
  entryLimitReached?: number;
}

export interface LsOperations {
  exists: (absolutePath: string) => Promise<boolean> | boolean;
  stat: (absolutePath: string) => Promise<{ isDirectory: () => boolean }> | { isDirectory: () => boolean };
  readdir: (absolutePath: string) => Promise<string[]> | string[];
}

const defaultLsOperations: LsOperations = {
  exists: async (p) => {
    try {
      await fsAccess(p, constants.F_OK);
      return true;
    } catch {
      return false;
    }
  },
  stat: (p) => fsStat(p),
  readdir: (p) => fsReaddir(p),
};

export interface LsToolOptions {
  operations?: LsOperations;
}

export function createLsToolDefinition(
  cwd: string,
  options?: LsToolOptions,
): CompatToolDefinition<typeof lsSchema, LsToolDetails | undefined> {
  const ops = options?.operations ?? defaultLsOperations;
  return {
    name: "ls",
    label: "ls",
    description: "List directory contents. Entries are sorted alphabetically, with '/' suffix for directories.",
    promptSnippet: "List directory contents",
    promptGuidelines: [],
    parameters: lsSchema,
    async execute(_toolCallId, { path: dirPath, limit }, signal, _onUpdate, ctx) {
      throwIfAborted(signal);
      const effectiveLimit = limit ?? 500;
      const dir = resolveToCwd(dirPath || ".", ctx?.cwd || cwd);
      if (!(await ops.exists(dir))) throw new Error(`Path not found: ${dir}`);
      const st = await ops.stat(dir);
      if (!st.isDirectory()) throw new Error(`Not a directory: ${dir}`);

      const rawEntries = [...(await ops.readdir(dir))].sort((a, b) =>
        a.toLowerCase().localeCompare(b.toLowerCase()),
      );

      const results: string[] = [];
      let entryLimitReached = false;
      for (const entry of rawEntries) {
        throwIfAborted(signal);
        if (results.length >= effectiveLimit) {
          entryLimitReached = true;
          break;
        }
        let suffix = "";
        try {
          const entryStat = await ops.stat(join(dir, entry));
          if (entryStat.isDirectory()) suffix = "/";
        } catch {
          continue;
        }
        results.push(`${entry}${suffix}`);
      }

      if (results.length === 0) {
        return { content: [{ type: "text", text: "(empty directory)" }], details: undefined };
      }

      const truncation = truncateHead(results.join("\n"), { maxLines: Number.MAX_SAFE_INTEGER });
      let output = truncation.content;
      const details: LsToolDetails = {};
      const notices: string[] = [];
      if (entryLimitReached) {
        notices.push(`${effectiveLimit} entries limit reached. Use limit=${effectiveLimit * 2} for more`);
        details.entryLimitReached = effectiveLimit;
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

export function createLsTool(
  cwd: string,
  options?: LsToolOptions,
): CompatAgentTool<typeof lsSchema, LsToolDetails | undefined> {
  return wrapToolDefinition(createLsToolDefinition(cwd, options));
}
