import type { Static, TSchema } from "typebox";

import type { PiExtensionContext, PiToolDefinition, PiToolResult } from "../../protocol/api.js";

export type CompatToolUpdateCallback<TDetails = unknown> = (
  result: Pick<PiToolResult, "content"> & { details?: TDetails },
) => void;

export interface CompatToolDefinition<TParams extends TSchema = TSchema, TDetails = unknown>
  extends Omit<PiToolDefinition<Static<TParams>>, "parameters" | "execute">
{
  parameters: TParams;
  execute(
    toolCallId: string,
    input: Static<TParams>,
    signal?: AbortSignal,
    update?: CompatToolUpdateCallback<TDetails>,
    context?: PiExtensionContext,
  ): Promise<PiToolResult & { details?: TDetails }>;
}

export interface CompatAgentTool<TParams extends TSchema = TSchema, TDetails = unknown> {
  name: string;
  label?: string;
  description?: string;
  parameters: TParams;
  promptSnippet?: string;
  promptGuidelines?: string[];
  prepareArguments?: (input: Static<TParams>, context?: PiExtensionContext) => Static<TParams> | Promise<Static<TParams>>;
  execute(
    toolCallId: string,
    input: Static<TParams>,
    signal?: AbortSignal,
    update?: CompatToolUpdateCallback<TDetails>,
    context?: PiExtensionContext,
  ): Promise<PiToolResult & { details?: TDetails }>;
}

export function wrapToolDefinition<TParams extends TSchema, TDetails = unknown>(
  definition: CompatToolDefinition<TParams, TDetails>,
): CompatAgentTool<TParams, TDetails> {
  return {
    name: definition.name,
    label: definition.label,
    description: definition.description,
    parameters: definition.parameters,
    promptSnippet: definition.promptSnippet,
    promptGuidelines: definition.promptGuidelines,
    prepareArguments: definition.prepareArguments,
    execute: (toolCallId, params, signal, onUpdate, ctx) =>
      definition.execute(toolCallId, params, signal, onUpdate, ctx),
  };
}

export function wrapToolDefinitions(
  definitions: readonly CompatToolDefinition<TSchema, unknown>[],
): CompatAgentTool<TSchema, unknown>[] {
  return definitions.map((definition) => wrapToolDefinition(definition));
}

export const DEFAULT_IGNORED_DIRS = new Set([".git", "node_modules"]);

export function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) throw new Error("Operation aborted");
}

export function globToRegExp(pattern: string): RegExp {
  let out = "^";
  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i] ?? "";
    if (ch === "*") {
      if (pattern[i + 1] === "*") {
        if (pattern[i + 2] === "/") {
          out += "(?:.*/)?";
          i += 2;
        } else {
          out += ".*";
          i += 1;
        }
      } else {
        out += "[^/]*";
      }
    } else if (ch === "?") {
      out += "[^/]";
    } else if (ch === "{") {
      const end = pattern.indexOf("}", i);
      if (end > i) {
        const inner = pattern
          .slice(i + 1, end)
          .split(",")
          .map((part) => part.replace(/[.+^$|()[\]\\]/g, "\\$&"))
          .join("|");
        out += `(?:${inner})`;
        i = end;
      } else {
        out += "\\{";
      }
    } else if (/[.+^$|()[\]\\]/.test(ch)) {
      out += `\\${ch}`;
    } else {
      out += ch;
    }
  }
  out += "$";
  return new RegExp(out);
}
