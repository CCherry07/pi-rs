import { basename, dirname, isAbsolute, join, relative } from "node:path";

import { z } from "zod";

import type { PiExtensionCommandContext, PiExtensionContext } from "../protocol/api.js";
import type {
  CommandManifest,
  GenerationRequest,
  HookManifest,
  HostMode,
  Invocation,
  ProviderRegistrationManifest,
  ToolManifest,
} from "../protocol/extension.js";
import type { McpServerRegistry } from "../protocol/mcp-servers.js";
import type { NativeExtensionContext } from "../protocol/native-types.js";
import type { ExtensionUI } from "../ui/extension-ui.js";
import type { ExtensionEventBus } from "./event-bus.js";
import type { ExtensionRuntime } from "./extension-runtime.js";
import type { GenerationHookRegistry } from "./hook-registry.js";
import type { AssistantStreamState } from "./provider-stream.js";
import type { RegistrationPlanner, UnplannedCommandManifest } from "./registration.js";

export const jsonObjectSchema = z.looseObject({});
export const callableSchema = z.custom<(...arguments_: never[]) => unknown>(
  (value) => typeof value === "function",
  "expected a function",
);
export const extensionContextInputSchema = z.looseObject({
  cwd: z.string().optional(),
  session: z.looseObject({ cwd: z.string().optional() }).optional(),
});

export const AGENT_HOOKS = new Set([
  "input",
  "before_agent_start",
  "agent_start",
  "agent_end",
  "agent_settled",
  "agent_before_settle",
  "turn_start",
  "turn_end",
  "message_start",
  "message_update",
  "message_end",
  "tool_execution_start",
  "tool_execution_update",
  "tool_execution_end",
  "context",
  "tool_call",
  "tool_result",
]);
export const PROVIDER_HOOKS = new Set([
  "before_provider_request",
  "before_provider_headers",
  "after_provider_response",
]);
export const SESSION_HOOKS = new Set([
  "session_start",
  "model_select",
  "thinking_level_select",
  "user_bash",
  "session_info_changed",
  "session_before_switch",
  "session_before_fork",
  "session_before_compact",
  "session_compact",
  "session_compact_failed",
  "session_shutdown",
  "session_before_tree",
  "session_tree",
]);
export const KNOWN_HOOKS = new Set([...AGENT_HOOKS, ...PROVIDER_HOOKS, ...SESSION_HOOKS]);

export type HookHandler = (event: Record<string, unknown>, context: PiExtensionContext) => unknown | Promise<unknown>;

export type ExtensionCallback = (
  invocation: Invocation,
  signal: AbortSignal,
  nativeContext: NativeExtensionContext | undefined,
  uiSignal?: AbortSignal,
) => Promise<unknown>;

export interface ActiveInvocation {
  cancel(): void;
}

export interface StartedInvocation {
  signal: AbortSignal;
  uiSignal: AbortSignal;
  finish(): void;
}

export interface Contribution {
  tools: ToolManifest[];
  commands: UnplannedCommandManifest[];
  agentHooks: HookManifest[];
  providerHooks: HookManifest[];
  sessionHooks: HookManifest[];
}

export interface ResourcesDiscoverSubscription {
  pluginId: string;
  path: string;
  handler: HookHandler;
}

export interface ProviderCallbackBundle {
  pluginId: string;
  path: string;
  refreshModels?: (...arguments_: never[]) => unknown;
  modifyModels?: (...arguments_: never[]) => unknown;
}

export interface GenerationState {
  ui: ExtensionUI;
  callbacks: Map<string, ExtensionCallback>;
  active: Map<string, ActiveInvocation>;
  events: ExtensionEventBus;
  mode: HostMode;
  projectTrusted: boolean;
  workspace?: unknown;
  settings: Record<string, unknown>;
  runtime: ExtensionRuntime;
  flagValues: Map<string, boolean | string | undefined>;
  registeredFlags: Map<string, "boolean" | "string">;
  initializing: boolean;
  providerRegistrations: ProviderRegistrationManifest[];
  providerCallbacks: Map<string, ProviderCallbackBundle>;
  resourcesDiscoverHooks: ResourcesDiscoverSubscription[];
  mcpServers: McpServerRegistry;
  streams: Map<string, AssistantStreamState>;
  nextCallbackId: number;
  hooks: GenerationHookRegistry;
  sources: Map<string, string>;
  registrations: RegistrationPlanner;
}

export interface HostGenerationCallbacks {
  registerGeneration(generationId: string, state: GenerationState): void;
  requireGeneration(generationId: string): GenerationState;
  retireGeneration(generationId: string): void;
  startInvocation(state: GenerationState, invocationId: string): StartedInvocation;
  extensionContext(
    context: Record<string, unknown>,
    generationId: string,
    signal: AbortSignal,
    nativeContext: NativeExtensionContext | undefined,
    command: boolean,
    currentSystemPrompt?: () => string,
    uiSignal?: AbortSignal,
  ): PiExtensionContext | PiExtensionCommandContext;
}

export function callDynamic(callback: unknown, thisArgument: unknown, arguments_: readonly unknown[]): unknown {
  if (typeof callback !== "function") throw new Error("dynamic callback is not callable");
  return Reflect.apply(callback, thisArgument, arguments_);
}

export function callbackErrorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function extensionId(index: number, path: string): string {
  return `js:${index}:${basename(path).replace(/[^a-zA-Z0-9._-]/g, "-")}`;
}

export function commandSourceInfo(path: string, request: GenerationRequest): CommandManifest["sourceInfo"] {
  const roots = [
    { root: join(request.agentDir, "extensions"), scope: "user" as const },
    { root: join(request.cwd, ".pi", "extensions"), scope: "project" as const },
  ];
  const match = roots.find(({ root }) => {
    const child = relative(root, path);
    return child === "" || (!child.startsWith("..") && !isAbsolute(child));
  });
  return {
    path,
    source: "local",
    scope: match?.scope ?? "temporary",
    origin: "top-level",
    baseDir: match?.root ?? dirname(path),
  };
}

export function replaceNamed<T extends { name: string }>(registrations: T[], registration: T): void {
  const existing = registrations.findIndex((candidate) => candidate.name === registration.name);
  if (existing === -1) registrations.push(registration);
  else registrations[existing] = registration;
}

export function nextCallbackId(state: GenerationState, pluginId: string, kind: string): string {
  return `${pluginId}:${kind}:${state.nextCallbackId++}`;
}

export function registerGenerationCallback(
  state: GenerationState,
  callbackId: string,
  callback: ExtensionCallback,
): void {
  if (state.callbacks.has(callbackId)) {
    throw new Error(`duplicate JavaScript callback id: ${callbackId}`);
  }
  state.callbacks.set(callbackId, (invocation, signal, native, uiSignal) =>
    state.ui.run(() => callback(invocation, signal, native, uiSignal)),
  );
}
