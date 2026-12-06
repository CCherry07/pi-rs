import { spawn } from "node:child_process";
import { constants, type Dirent } from "node:fs";
import {
  access as fsAccess,
  mkdir as fsMkdir,
  readdir as fsReaddir,
  readFile as fsReadFile,
  stat as fsStat,
  writeFile as fsWriteFile,
} from "node:fs/promises";
import path, { dirname, join, relative } from "node:path";

import { Type, type Static, type TSchema } from "typebox";

import type { PiExtensionContext, PiToolDefinition, PiToolResult } from "../extension-api.js";
import { generateDiffString, generateUnifiedPatch } from "./diff-and-text.js";
import {
  DEFAULT_MAX_BYTES,
  DEFAULT_MAX_LINES,
  GREP_MAX_LINE_LENGTH,
  formatSize,
  truncateHead,
  truncateLine,
  truncateTail,
  withFileMutationQueue,
  type TruncationResult,
} from "./truncate.js";
import {
  detectSupportedImageMimeType,
  getPowerShellConfig,
  getShellConfig,
  resolveReadPathAsync,
  resolveToCwd,
  type ShellConfig,
} from "./ui-and-system.js";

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
  return definitions.map(definition => wrapToolDefinition(definition));
}

function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) throw new Error("Operation aborted");
}

function globToRegExp(pattern: string): RegExp {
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
          .map(part => part.replace(/[.+^$|()[\]\\]/g, "\\$&"))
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

// ============================================================================
// Read Tool
// ============================================================================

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
  readFile: p => fsReadFile(p),
  access: p => fsAccess(p, constants.R_OK),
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

// ============================================================================
// Write Tool
// ============================================================================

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
  mkdir: dir => fsMkdir(dir, { recursive: true }).then(() => {}),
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
    description: "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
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

// ============================================================================
// Edit Tool
// ============================================================================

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
  readFile: p => fsReadFile(p),
  writeFile: (p, content) => fsWriteFile(p, content, "utf-8"),
  access: p => fsAccess(p, constants.R_OK | constants.W_OK),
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
    prepareArguments: input => normalizeEditInput(input),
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

// ============================================================================
// Bash & PowerShell Tools
// ============================================================================

const bashSchema = Type.Object({
  command: Type.String({ description: "Shell command to execute" }),
  timeout: Type.Optional(Type.Number({ description: "Timeout in seconds (optional, no default timeout)" })),
});

export type BashToolInput = Static<typeof bashSchema>;
export type PowerShellToolInput = BashToolInput;

export interface BashToolDetails {
  truncation?: TruncationResult;
  fullOutputPath?: string;
  fullOutputError?: string;
}

export type PowerShellToolDetails = BashToolDetails;

export interface BashOperations {
  exec: (
    command: string,
    cwd: string,
    options: {
      onData: (data: Buffer) => void;
      signal?: AbortSignal;
      timeout?: number;
      env?: NodeJS.ProcessEnv;
    },
  ) => Promise<{ exitCode: number | null }>;
}

export type PowerShellOperations = BashOperations;

export interface BashSpawnContext {
  command: string;
  cwd: string;
  env: NodeJS.ProcessEnv;
}

export type BashSpawnHook = (context: BashSpawnContext) => BashSpawnContext;
export type PowerShellSpawnContext = BashSpawnContext;
export type PowerShellSpawnHook = BashSpawnHook;

export interface BashToolOptions {
  operations?: BashOperations;
  commandPrefix?: string;
  spawnHook?: BashSpawnHook;
  shellPath?: string;
}

export type PowerShellToolOptions = BashToolOptions;

function createLocalShellOperations(resolveShell: () => ShellConfig): BashOperations {
  return {
    exec: (command, cwd, { onData, signal, timeout, env }) =>
      new Promise((resolvePromise, rejectPromise) => {
        if (signal?.aborted) {
          rejectPromise(new Error("aborted"));
          return;
        }
        const { shell, args } = resolveShell();
        const child = spawn(shell, [...args, command], {
          cwd,
          env: env ?? process.env,
          stdio: ["ignore", "pipe", "pipe"],
          windowsHide: true,
        });

        let settled = false;
        let timedOut = false;
        let timer: ReturnType<typeof setTimeout> | undefined;

        const cleanup = () => {
          if (timer) clearTimeout(timer);
          signal?.removeEventListener("abort", onAbort);
        };
        const onAbort = () => {
          child.kill("SIGTERM");
          if (!settled) {
            settled = true;
            cleanup();
            rejectPromise(new Error("aborted"));
          }
        };
        signal?.addEventListener("abort", onAbort, { once: true });

        if (timeout !== undefined && Number.isFinite(timeout) && timeout > 0) {
          timer = setTimeout(() => {
            timedOut = true;
            child.kill("SIGKILL");
          }, Math.min(timeout * 1000, 2_147_483_647));
        }

        child.stdout?.on("data", (chunk: Buffer) => onData(chunk));
        child.stderr?.on("data", (chunk: Buffer) => onData(chunk));

        child.on("error", err => {
          if (settled) return;
          settled = true;
          cleanup();
          rejectPromise(err);
        });

        child.on("close", (code, sig) => {
          if (settled) return;
          settled = true;
          cleanup();
          if (timedOut) {
            rejectPromise(new Error(`timeout:${timeout}`));
            return;
          }
          const exitCode = code !== null ? code : sig ? 128 : null;
          resolvePromise({ exitCode });
        });
      }),
  };
}

export function createLocalBashOperations(shellPath?: string): BashOperations {
  return createLocalShellOperations(() => getShellConfig(shellPath));
}

export function createLocalPowerShellOperations(shellPath?: string): PowerShellOperations {
  return createLocalShellOperations(() => getPowerShellConfig(shellPath));
}

function createShellToolDefinition(
  toolName: "bash" | "powershell",
  cwd: string,
  options: BashToolOptions | undefined,
  defaultOps: () => BashOperations,
): CompatToolDefinition<typeof bashSchema, BashToolDetails | undefined> {
  const ops = options?.operations ?? defaultOps();
  return {
    name: toolName,
    label: toolName,
    description: `Execute a ${toolName} command in the current working directory. Output is truncated to the last ${DEFAULT_MAX_LINES} lines or ${DEFAULT_MAX_BYTES / 1024}KB.`,
    promptSnippet: `Execute ${toolName} commands`,
    promptGuidelines: [],
    parameters: bashSchema,
    async execute(_toolCallId, { command, timeout }, signal, onUpdate, ctx) {
      let effectiveCommand = options?.commandPrefix ? `${options.commandPrefix}\n${command}` : command;
      let effectiveCwd = ctx?.cwd || cwd;
      let effectiveEnv: NodeJS.ProcessEnv = { ...process.env };
      if (options?.spawnHook) {
        const hooked = options.spawnHook({ command: effectiveCommand, cwd: effectiveCwd, env: effectiveEnv });
        effectiveCommand = hooked.command;
        effectiveCwd = hooked.cwd;
        effectiveEnv = hooked.env;
      }

      const chunks: Buffer[] = [];
      let totalBytes = 0;

      const onData = (chunk: Buffer) => {
        chunks.push(chunk);
        totalBytes += chunk.length;
        if (onUpdate) {
          const currentText = Buffer.concat(chunks, totalBytes).toString("utf-8");
          const preview = truncateTail(currentText);
          onUpdate({
            content: [{ type: "text", text: preview.content }],
            details: preview.truncated ? { truncation: preview } : undefined,
          });
        }
      };

      try {
        const { exitCode } = await ops.exec(effectiveCommand, effectiveCwd, {
          onData,
          signal,
          timeout,
          env: effectiveEnv,
        });
        const fullOutput = Buffer.concat(chunks, totalBytes).toString("utf-8");
        const truncation = truncateTail(fullOutput);
        let outputText = truncation.content || "(no output)";
        const details: BashToolDetails | undefined = truncation.truncated ? { truncation } : undefined;

        if (truncation.truncated) {
          outputText += `\n\n[Showing last ${truncation.outputLines} of ${truncation.totalLines} lines (${formatSize(truncation.outputBytes)} of ${formatSize(truncation.totalBytes)})]`;
        }
        if (exitCode !== 0 && exitCode !== null) {
          outputText += `\n\nCommand exited with code ${exitCode}`;
          throw new Error(outputText);
        }
        return {
          content: [{ type: "text", text: outputText }],
          details,
        };
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        if (message === "aborted") {
          const partial = Buffer.concat(chunks, totalBytes).toString("utf-8");
          throw new Error(partial ? `${partial}\n\nCommand aborted` : "Command aborted");
        }
        if (message.startsWith("timeout:")) {
          const partial = Buffer.concat(chunks, totalBytes).toString("utf-8");
          const secs = message.slice("timeout:".length);
          throw new Error(partial ? `${partial}\n\nCommand timed out after ${secs} seconds` : `Command timed out after ${secs} seconds`);
        }
        throw err;
      }
    },
  };
}

export function createBashToolDefinition(
  cwd: string,
  options?: BashToolOptions,
): CompatToolDefinition<typeof bashSchema, BashToolDetails | undefined> {
  return createShellToolDefinition("bash", cwd, options, () => createLocalBashOperations(options?.shellPath));
}

export function createBashTool(
  cwd: string,
  options?: BashToolOptions,
): CompatAgentTool<typeof bashSchema, BashToolDetails | undefined> {
  return wrapToolDefinition(createBashToolDefinition(cwd, options));
}

export function createPowerShellToolDefinition(
  cwd: string,
  options?: PowerShellToolOptions,
): CompatToolDefinition<typeof bashSchema, PowerShellToolDetails | undefined> {
  return createShellToolDefinition("powershell", cwd, options, () =>
    createLocalPowerShellOperations(options?.shellPath),
  );
}

export function createPowerShellTool(
  cwd: string,
  options?: PowerShellToolOptions,
): CompatAgentTool<typeof bashSchema, PowerShellToolDetails | undefined> {
  return wrapToolDefinition(createPowerShellToolDefinition(cwd, options));
}

// ============================================================================
// Ls Tool
// ============================================================================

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
  exists: async p => {
    try {
      await fsAccess(p, constants.F_OK);
      return true;
    } catch {
      return false;
    }
  },
  stat: p => fsStat(p),
  readdir: p => fsReaddir(p),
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

// ============================================================================
// Find Tool
// ============================================================================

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

const DEFAULT_IGNORED_DIRS = new Set([".git", "node_modules"]);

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
        matches = raw.map(entry =>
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

// ============================================================================
// Grep Tool
// ============================================================================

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
  isDirectory: async p => (await fsStat(p)).isDirectory(),
  readFile: p => fsReadFile(p, "utf-8"),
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

// ============================================================================
// Tool Collections & Generic Factories
// ============================================================================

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
