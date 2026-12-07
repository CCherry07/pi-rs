import { constants } from "node:fs";
import { access as fsAccess, readFile as fsReadFile, writeFile as fsWriteFile } from "node:fs/promises";

import { Type, type Static } from "typebox";

import { generateDiffString, generateUnifiedPatch } from "../diff-and-text.js";
import { withFileMutationQueue } from "../truncate.js";
import { resolveToCwd } from "../ui-and-system.js";
import {
  throwIfAborted,
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const replaceEditSchema = Type.Object({
  oldText: Type.String({ description: "Exact text to find and replace" }),
  newText: Type.String({ description: "Replacement text" }),
});

const editSchema = Type.Object({
  path: Type.String({ description: "Path to the file to edit (relative or absolute)" }),
  edits: Type.Array(replaceEditSchema, { description: "One or more targeted replacements." }),
});

export type EditToolInput = Static<typeof editSchema>;

export interface EditToolDetails {
  diff: string;
  patch: string;
  firstChangedLine?: number;
}

export interface EditOperations {
  readFile: (absolutePath: string) => Promise<Buffer>;
  writeFile: (absolutePath: string, content: string) => Promise<void>;
  access: (absolutePath: string) => Promise<void>;
}

const defaultEditOperations: EditOperations = {
  readFile: (p) => fsReadFile(p),
  writeFile: (p, content) => fsWriteFile(p, content, "utf-8"),
  access: (p) => fsAccess(p, constants.R_OK | constants.W_OK),
};

export interface EditToolOptions {
  operations?: EditOperations;
}

function normalizeEditInput(input: unknown): EditToolInput {
  if (!input || typeof input !== "object") return input as EditToolInput;
  const args = { ...(input as Record<string, unknown>) };
  if (typeof args.edits === "string") {
    try {
      const parsed = JSON.parse(args.edits);
      if (Array.isArray(parsed)) args.edits = parsed;
      else if (parsed && typeof parsed === "object" && typeof parsed.oldText === "string" && typeof parsed.newText === "string") {
        args.edits = [parsed];
      }
    } catch {}
  } else if (
    args.edits
    && typeof args.edits === "object"
    && !Array.isArray(args.edits)
    && typeof (args.edits as Record<string, unknown>).oldText === "string"
    && typeof (args.edits as Record<string, unknown>).newText === "string"
  ) {
    args.edits = [args.edits];
  }
  if (!Array.isArray(args.edits) && typeof args.oldText === "string" && typeof args.newText === "string") {
    args.edits = [{ oldText: args.oldText, newText: args.newText }];
  }
  return args as EditToolInput;
}

export function createEditToolDefinition(
  cwd: string,
  options?: EditToolOptions,
): CompatToolDefinition<typeof editSchema, EditToolDetails> {
  const ops = options?.operations ?? defaultEditOperations;
  return {
    name: "edit",
    label: "edit",
    description: "Make precise file edits with exact text replacement, including multiple disjoint edits in one call.",
    promptSnippet: "Make precise file edits with exact text replacement, including multiple disjoint edits in one call",
    promptGuidelines: [
      "Use edit for targeted changes. Batch changes to one file in a single call.",
      "Each edits[].oldText must exactly and uniquely match the original file.",
    ],
    parameters: editSchema,
    prepareArguments: (input) => normalizeEditInput(input),
    async execute(_toolCallId, rawInput, signal, _onUpdate, ctx) {
      const { path: filePath, edits } = normalizeEditInput(rawInput);
      const absolutePath = resolveToCwd(filePath, ctx?.cwd || cwd);
      return withFileMutationQueue(absolutePath, async () => {
        throwIfAborted(signal);
        await ops.access(absolutePath);
        throwIfAborted(signal);
        const rawText = (await ops.readFile(absolutePath)).toString("utf-8");
        const bom = rawText.startsWith("\uFEFF") ? "\uFEFF" : "";
        const body = bom ? rawText.slice(1) : rawText;
        const usesCrlf = body.includes("\r\n");
        const normalized = body.replace(/\r\n/g, "\n");

        if (!Array.isArray(edits) || edits.length === 0) {
          throw new Error(`No edits provided for ${filePath}`);
        }

        const ranges: Array<{ start: number; end: number; newText: string }> = [];
        for (const edit of edits) {
          const oldNormalized = edit.oldText.replace(/\r\n/g, "\n");
          const newNormalized = edit.newText.replace(/\r\n/g, "\n");
          const firstIdx = normalized.indexOf(oldNormalized);
          if (firstIdx === -1) {
            throw new Error(`Could not find the exact text in ${filePath}.`);
          }
          const secondIdx = normalized.indexOf(oldNormalized, firstIdx + 1);
          if (secondIdx !== -1) {
            throw new Error(`Found multiple occurrences of the text in ${filePath}. Please provide more context.`);
          }
          ranges.push({ start: firstIdx, end: firstIdx + oldNormalized.length, newText: newNormalized });
        }

        ranges.sort((a, b) => a.start - b.start);
        for (let i = 1; i < ranges.length; i += 1) {
          if ((ranges[i]?.start ?? 0) < (ranges[i - 1]?.end ?? 0)) {
            throw new Error(`Edits in ${filePath} overlap; merge nearby edits into one.`);
          }
        }

        let updated = normalized;
        for (let i = ranges.length - 1; i >= 0; i -= 1) {
          const range = ranges[i]!;
          updated = updated.slice(0, range.start) + range.newText + updated.slice(range.end);
        }

        if (updated === normalized) {
          throw new Error(`No changes made to ${filePath}.`);
        }

        const finalDiskText = bom + (usesCrlf ? updated.replace(/\n/g, "\r\n") : updated);
        throwIfAborted(signal);
        await ops.writeFile(absolutePath, finalDiskText);

        const { diff, firstChangedLine } = generateDiffString(normalized, updated);
        const patch = generateUnifiedPatch(filePath, normalized, updated);
        return {
          content: [{ type: "text", text: `Successfully replaced text in ${filePath}.` }],
          details: { diff, patch, firstChangedLine },
        };
      });
    },
  };
}

export function createEditTool(
  cwd: string,
  options?: EditToolOptions,
): CompatAgentTool<typeof editSchema, EditToolDetails> {
  return wrapToolDefinition(createEditToolDefinition(cwd, options));
}
