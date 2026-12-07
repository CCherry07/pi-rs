import { mkdir as fsMkdir, writeFile as fsWriteFile } from "node:fs/promises";
import { dirname } from "node:path";

import { Type, type Static } from "typebox";

import { withFileMutationQueue } from "../truncate.js";
import { resolveToCwd } from "../ui-and-system.js";
import {
  throwIfAborted,
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";

const writeSchema = Type.Object({
  path: Type.String({ description: "Path to the file to write (relative or absolute)" }),
  content: Type.String({ description: "Content to write to the file" }),
});

export type WriteToolInput = Static<typeof writeSchema>;

export interface WriteOperations {
  writeFile: (absolutePath: string, content: string) => Promise<void>;
  mkdir: (dir: string) => Promise<void>;
}

const defaultWriteOperations: WriteOperations = {
  writeFile: (p, content) => fsWriteFile(p, content, "utf-8"),
  mkdir: (dir) => fsMkdir(dir, { recursive: true }).then(() => {}),
};

export interface WriteToolOptions {
  operations?: WriteOperations;
}

export function createWriteToolDefinition(
  cwd: string,
  options?: WriteToolOptions,
): CompatToolDefinition<typeof writeSchema, undefined> {
  const ops = options?.operations ?? defaultWriteOperations;
  return {
    name: "write",
    label: "write",
    description:
      "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
    promptSnippet: "Create or overwrite files",
    promptGuidelines: ["Use write only for new files or complete rewrites."],
    parameters: writeSchema,
    async execute(_toolCallId, { path: filePath, content }, signal, _onUpdate, ctx) {
      const absolutePath = resolveToCwd(filePath, ctx?.cwd || cwd);
      const dir = dirname(absolutePath);
      return withFileMutationQueue(absolutePath, async () => {
        throwIfAborted(signal);
        await ops.mkdir(dir);
        throwIfAborted(signal);
        await ops.writeFile(absolutePath, content);
        throwIfAborted(signal);
        return {
          content: [{ type: "text", text: `Successfully wrote to ${filePath}` }],
          details: undefined,
        };
      });
    },
  };
}

export function createWriteTool(
  cwd: string,
  options?: WriteToolOptions,
): CompatAgentTool<typeof writeSchema, undefined> {
  return wrapToolDefinition(createWriteToolDefinition(cwd, options));
}
