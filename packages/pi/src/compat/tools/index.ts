import type { TSchema } from "typebox";

import {
  createEditTool,
  createEditToolDefinition,
  type EditToolOptions,
} from "./edit.js";
import {
  createFindTool,
  createFindToolDefinition,
  type FindToolOptions,
} from "./find.js";
import {
  createGrepTool,
  createGrepToolDefinition,
  type GrepToolOptions,
} from "./grep.js";
import {
  createLsTool,
  createLsToolDefinition,
  type LsToolOptions,
} from "./ls.js";
import {
  createReadTool,
  createReadToolDefinition,
  type ReadToolOptions,
} from "./read.js";
import {
  wrapToolDefinition,
  type CompatAgentTool,
  type CompatToolDefinition,
} from "./shared.js";
import {
  createBashTool,
  createBashToolDefinition,
  createPowerShellTool,
  createPowerShellToolDefinition,
  type BashToolOptions,
  type PowerShellToolOptions,
} from "./shell.js";
import {
  createWriteTool,
  createWriteToolDefinition,
  type WriteToolOptions,
} from "./write.js";

export {
  wrapToolDefinition,
  wrapToolDefinitions,
  type CompatAgentTool,
  type CompatToolDefinition,
  type CompatToolUpdateCallback,
} from "./shared.js";
export * from "./read.js";
export * from "./write.js";
export * from "./edit.js";
export * from "./shell.js";
export * from "./ls.js";
export * from "./find.js";
export * from "./grep.js";

export type ToolName = "read" | "bash" | "powershell" | "edit" | "write" | "grep" | "find" | "ls";

export const allToolNames: Set<ToolName> = new Set([
  "read",
  "bash",
  "powershell",
  "edit",
  "write",
  "grep",
  "find",
  "ls",
]);

export interface ToolsOptions {
  read?: ReadToolOptions;
  bash?: BashToolOptions;
  powershell?: PowerShellToolOptions;
  write?: WriteToolOptions;
  edit?: EditToolOptions;
  grep?: GrepToolOptions;
  find?: FindToolOptions;
  ls?: LsToolOptions;
}

export function createToolDefinition(
  toolName: ToolName,
  cwd: string,
  options?: ToolsOptions,
): CompatToolDefinition<TSchema, unknown> {
  switch (toolName) {
    case "read":
      return createReadToolDefinition(cwd, options?.read) as CompatToolDefinition<TSchema, unknown>;
    case "bash":
      return createBashToolDefinition(cwd, options?.bash) as CompatToolDefinition<TSchema, unknown>;
    case "powershell":
      return createPowerShellToolDefinition(cwd, options?.powershell) as CompatToolDefinition<TSchema, unknown>;
    case "edit":
      return createEditToolDefinition(cwd, options?.edit) as CompatToolDefinition<TSchema, unknown>;
    case "write":
      return createWriteToolDefinition(cwd, options?.write) as CompatToolDefinition<TSchema, unknown>;
    case "grep":
      return createGrepToolDefinition(cwd, options?.grep) as CompatToolDefinition<TSchema, unknown>;
    case "find":
      return createFindToolDefinition(cwd, options?.find) as CompatToolDefinition<TSchema, unknown>;
    case "ls":
      return createLsToolDefinition(cwd, options?.ls) as CompatToolDefinition<TSchema, unknown>;
  }
}

export function createTool(
  toolName: ToolName,
  cwd: string,
  options?: ToolsOptions,
): CompatAgentTool<TSchema, unknown> {
  return wrapToolDefinition(createToolDefinition(toolName, cwd, options));
}

export function createCodingTools(cwd: string, options?: ToolsOptions): CompatAgentTool<TSchema, unknown>[] {
  return [
    createReadTool(cwd, options?.read) as CompatAgentTool<TSchema, unknown>,
    createBashTool(cwd, options?.bash) as CompatAgentTool<TSchema, unknown>,
    createEditTool(cwd, options?.edit) as CompatAgentTool<TSchema, unknown>,
    createWriteTool(cwd, options?.write) as CompatAgentTool<TSchema, unknown>,
  ];
}

export function createReadOnlyTools(cwd: string, options?: ToolsOptions): CompatAgentTool<TSchema, unknown>[] {
  return [
    createReadTool(cwd, options?.read) as CompatAgentTool<TSchema, unknown>,
    createGrepTool(cwd, options?.grep) as CompatAgentTool<TSchema, unknown>,
    createFindTool(cwd, options?.find) as CompatAgentTool<TSchema, unknown>,
    createLsTool(cwd, options?.ls) as CompatAgentTool<TSchema, unknown>,
  ];
}
