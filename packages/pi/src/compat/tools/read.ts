import { constants } from "node:fs";
import { access as fsAccess, readFile as fsReadFile } from "node:fs/promises";

import { Type, type Static } from "typebox";

import {
  DEFAULT_MAX_BYTES,
  DEFAULT_MAX_LINES,
  formatSize,
  truncateHead,
  type TruncationResult,
} from "../truncate.js";
import { detectSupportedImageMimeType, resolveReadPathAsync, resolveToCwd } from "../ui-and-system.js";
import {
  throwIfAborted,
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const readSchema = Type.Object({
  path: Type.String({ description: "Path to the file to read (relative or absolute)" }),
  offset: Type.Optional(Type.Number({ description: "Line number to start reading from (1-indexed)" })),
  limit: Type.Optional(Type.Number({ description: "Maximum number of lines to read" })),
});

export type ReadToolInput = Static<typeof readSchema>;

export interface ReadToolDetails {
  truncation?: TruncationResult;
}

export interface ReadOperations {
  readFile: (absolutePath: string) => Promise<Buffer>;
  access: (absolutePath: string) => Promise<void>;
  detectImageMimeType?: (absolutePath: string) => Promise<string | null | undefined>;
}

const defaultReadOperations: ReadOperations = {
  readFile: (p) => fsReadFile(p),
  access: (p) => fsAccess(p, constants.R_OK),
};

export interface ReadToolOptions {
  autoResizeImages?: boolean;
  operations?: ReadOperations;
}

export function createReadToolDefinition(
  cwd: string,
  options?: ReadToolOptions,
): CompatToolDefinition<typeof readSchema, ReadToolDetails | undefined> {
  const ops = options?.operations ?? defaultReadOperations;
  return {
    name: "read",
    label: "read",
    description: `Read the contents of a file. Output is truncated to ${DEFAULT_MAX_LINES} lines or ${DEFAULT_MAX_BYTES / 1024}KB (whichever is hit first). Use offset/limit for large files.`,
    promptSnippet: "Read file contents",
    promptGuidelines: ["Use read to examine files instead of cat or sed."],
    parameters: readSchema,
    async execute(_toolCallId, { path: filePath, offset, limit }, signal, _onUpdate, ctx) {
      throwIfAborted(signal);
      const effectiveCwd = ctx?.cwd || cwd;
      const absolutePath = options?.operations
        ? resolveToCwd(filePath, effectiveCwd)
        : await resolveReadPathAsync(filePath, effectiveCwd);
      await ops.access(absolutePath);
      throwIfAborted(signal);
      const buffer = await ops.readFile(absolutePath);
      throwIfAborted(signal);

      const mimeType = ops.detectImageMimeType
        ? await ops.detectImageMimeType(absolutePath)
        : detectSupportedImageMimeType(buffer);
      if (mimeType) {
        return {
          content: [
            { type: "text", text: `Read image file [${mimeType}]` },
            { type: "image", data: buffer.toString("base64"), mimeType },
          ],
          details: undefined,
        };
      }

      const textContent = buffer.toString("utf-8");
      const allLines = textContent.split("\n");
      const totalFileLines = allLines.length;
      const startLine = offset ? Math.max(0, offset - 1) : 0;
      const startLineDisplay = startLine + 1;
      if (startLine >= totalFileLines) {
        throw new Error(`Offset ${offset} is beyond end of file (${totalFileLines} lines total)`);
      }

      const selectedLines = limit !== undefined
        ? allLines.slice(startLine, startLine + limit)
        : allLines.slice(startLine);
      const selectedText = selectedLines.join("\n");
      const truncation = truncateHead(selectedText);

      let outputText = truncation.content;
      let details: ReadToolDetails | undefined;

      if (truncation.firstLineExceedsLimit) {
        const firstLineSize = formatSize(Buffer.byteLength(selectedLines[0] ?? "", "utf-8"));
        outputText = `[Line ${startLineDisplay} is ${firstLineSize}, exceeds ${formatSize(DEFAULT_MAX_BYTES)} limit. Use bash: sed -n '${startLineDisplay}p' ${filePath} | head -c ${DEFAULT_MAX_BYTES}]`;
        details = { truncation };
      } else if (truncation.truncated) {
        const endLineDisplay = startLineDisplay + truncation.outputLines - 1;
        const nextOffset = endLineDisplay + 1;
        if (truncation.truncatedBy === "lines") {
          outputText += `\n\n[Showing lines ${startLineDisplay}-${endLineDisplay} of ${totalFileLines}. Use offset=${nextOffset} to continue.]`;
        } else {
          outputText += `\n\n[Showing lines ${startLineDisplay}-${endLineDisplay} of ${totalFileLines} (${formatSize(DEFAULT_MAX_BYTES)} limit). Use offset=${nextOffset} to continue.]`;
        }
        details = { truncation };
      } else if (limit !== undefined && startLine + selectedLines.length < totalFileLines) {
        const endLineDisplay = startLine + selectedLines.length;
        const remaining = totalFileLines - endLineDisplay;
        outputText += `\n\n[${remaining} more lines in file. Use offset=${endLineDisplay + 1} to continue.]`;
      }

      return {
        content: [{ type: "text", text: outputText }],
        details,
      };
    },
  };
}

export function createReadTool(
  cwd: string,
  options?: ReadToolOptions,
): CompatAgentTool<typeof readSchema, ReadToolDetails | undefined> {
  return wrapToolDefinition(createReadToolDefinition(cwd, options));
}
