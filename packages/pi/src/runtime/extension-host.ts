import type { PiExtensionCommandContext, PiExtensionContext } from "../protocol/api.js";
import {
  parseHostOperation,
  type ContextHookBatchInvocation,
  type HookBatchInvocation,
  type Invocation,
  type StreamHookBatchInvocation,
} from "../protocol/extension.js";
import type { NativeExtensionContext } from "../protocol/native-types.js";
import { isRecord } from "../shared/validation.js";
import { createExtensionContext } from "./extension-context.js";
import { evaluateProjectTrust, prepareGeneration } from "./generation-loader.js";
import {
  callbackErrorMessage,
  extensionContextInputSchema,
  type GenerationState,
  type HostGenerationCallbacks,
  type StartedInvocation,
} from "./generation-state.js";
import {
  applyStreamUpdate,
  createAssistantStream,
  createStreamHookEvent,
  type AssistantStreamState,
} from "./provider-stream.js";

/**
 * Coordinates generation-scoped JavaScript extension runtimes and dispatches
 * native host callback operations across active generations.
 */
export class ExtensionHost {
  #generation = 0;
  readonly #generations = new Map<string, GenerationState>();
  readonly #hostCallbacks: HostGenerationCallbacks;

  constructor() {
    this.#hostCallbacks = {
      registerGeneration: (generationId, state) => {
        this.#generations.set(generationId, state);
      },
      requireGeneration: (generationId) => this.#requireGeneration(generationId),
      retireGeneration: (generationId) => this.#retireGeneration(generationId),
      startInvocation: (state, invocationId) => this.#startInvocation(state, invocationId),
      extensionContext: (context, generationId, signal, nativeContext, command, currentSystemPrompt, uiSignal) =>
        this.#extensionContext(context, generationId, signal, nativeContext, command, currentSystemPrompt, uiSignal),
    };
  }

  async dispatch(rawOperation: string, nativeContext?: NativeExtensionContext): Promise<string> {
    const operation = parseHostOperation(rawOperation);
    switch (operation.type) {
      case "prepareGeneration":
        return JSON.stringify(
          await prepareGeneration(`js-${++this.#generation}`, operation.request, this.#hostCallbacks),
        );
      case "evaluateProjectTrust":
        return JSON.stringify(await evaluateProjectTrust(operation.request));
      case "snapshotHooks": {
        const state = this.#requireGeneration(operation.generationId);
        return JSON.stringify({
          callbacks: state.hooks.snapshot(operation.hook).map((callback) => ({
            ...callback,
            sourcePath: state.sources.get(callback.pluginId),
          })),
        });
      }
      case "invoke":
        return JSON.stringify((await this.#invoke(operation.invocation, nativeContext)) ?? null);
      case "invokeHookBatch":
        return JSON.stringify(await this.#invokeHookBatch(operation.invocation, nativeContext));
      case "invokeContextHookBatch":
        return JSON.stringify(await this.#invokeContextHookBatch(operation.invocation, nativeContext));
      case "invokeStreamHookBatch":
        return JSON.stringify(await this.#invokeStreamHookBatch(operation.invocation, nativeContext));
      case "releaseStream":
        this.#releaseStream(operation.generationId, operation.streamId);
        return "null";
      case "cancel":
        this.#cancel(operation.invocationId);
        return "null";
      case "retireGeneration":
        this.#retireGeneration(operation.generationId);
        return "null";
    }
  }

  #requireGeneration(generationId: string): GenerationState {
    const state = this.#generations.get(generationId);
    if (!state) throw new Error(`JavaScript generation is retired: ${generationId}`);
    return state;
  }

  #startInvocation(state: GenerationState, invocationId: string): StartedInvocation {
    const invocation = new AbortController();
    const ui = new AbortController();
    state.active.set(invocationId, {
      cancel() {
        invocation.abort();
        ui.abort();
      },
    });
    return {
      signal: invocation.signal,
      uiSignal: ui.signal,
      finish() {
        // Normal completion ends the callback's invocation signal (`ctx.signal`)
        // while keeping `uiSignal` live for retained UI contexts (footers,
        // widgets, floating overlays) until explicit cancellation or retirement.
        invocation.abort();
        state.active.delete(invocationId);
      },
    };
  }

  #extensionContext(
    context: Record<string, unknown>,
    generationId: string,
    signal: AbortSignal,
    nativeContext: NativeExtensionContext | undefined,
    command: boolean,
    currentSystemPrompt?: () => string,
    uiSignal?: AbortSignal,
  ): PiExtensionContext | PiExtensionCommandContext {
    const parsedContext = extensionContextInputSchema.parse(context);
    const state = this.#requireGeneration(generationId);
    const contextFacade = createExtensionContext({
      ui: state.ui,
      payload: { workspace: state.workspace, ...context, ...parsedContext },
      nativeContext,
      mode: state.mode,
      projectTrusted: state.projectTrusted,
      signal,
      uiSignal,
      command,
      assertActive: () => {
        this.#requireGeneration(generationId);
      },
    });
    if (currentSystemPrompt !== undefined) {
      contextFacade.getSystemPrompt = currentSystemPrompt;
    }
    return contextFacade;
  }

  async #invoke(invocation: Invocation, nativeContext: NativeExtensionContext | undefined): Promise<unknown> {
    const state = this.#requireGeneration(invocation.generationId);
    state.runtime.bind(nativeContext);
    const callback = state.callbacks.get(invocation.callbackId);
    if (!callback) throw new Error(`Unknown JavaScript callback: ${invocation.callbackId}`);
    const active = this.#startInvocation(state, invocation.invocationId);
    try {
      return await callback(invocation, active.signal, nativeContext, active.uiSignal);
    } finally {
      active.finish();
    }
  }

  async #invokeHookBatch(
    invocation: HookBatchInvocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<{ errors: { callbackId: string; message: string }[] }> {
    const state = this.#requireGeneration(invocation.generationId);
    state.runtime.bind(nativeContext);
    const active = this.#startInvocation(state, invocation.invocationId);
    const event = invocation.event;
    const errors: { callbackId: string; message: string }[] = [];
    try {
      for (const entry of invocation.callbacks) {
        if (active.signal.aborted) break;
        const callback = state.callbacks.get(entry.callbackId);
        if (!callback) {
          errors.push({
            callbackId: entry.callbackId,
            message: `Unknown JavaScript callback: ${entry.callbackId}`,
          });
          continue;
        }
        const callbackInvocation: Invocation = {
          invocationId: invocation.invocationId,
          generationId: invocation.generationId,
          callbackId: entry.callbackId,
          kind: "agentHook",
          payload: {
            hook: invocation.hook,
            context: entry.context,
            event,
          },
        };
        try {
          await callback(callbackInvocation, active.signal, nativeContext, active.uiSignal);
        } catch (error) {
          errors.push({ callbackId: entry.callbackId, message: callbackErrorMessage(error) });
        }
      }
      return { errors };
    } finally {
      active.finish();
    }
  }

  async #invokeContextHookBatch(
    invocation: ContextHookBatchInvocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<{ processed: number; errors: { callbackId: string; message: string }[]; replacement?: { messages: unknown } }> {
    const state = this.#requireGeneration(invocation.generationId);
    const active = this.#startInvocation(state, invocation.invocationId);
    const errors: { callbackId: string; message: string }[] = [];
    let processed = 0;
    try {
      for (const entry of invocation.callbacks) {
        if (active.signal.aborted) break;
        processed++;
        const callback = state.callbacks.get(entry.callbackId);
        if (!callback) {
          errors.push({ callbackId: entry.callbackId, message: `Unknown JavaScript callback: ${entry.callbackId}` });
          continue;
        }
        // Keep the existing per-hook mutable input and signal lifetimes. Only
        // returned replacements advance the chain; retained inputs stay detached.
        const callbackController = new AbortController();
        const cancel = (): void => callbackController.abort();
        active.signal.addEventListener("abort", cancel, { once: true });
        try {
          // Another invocation may have rebound retained Pi APIs while the
          // preceding hook awaited. Match individual callback dispatch.
          state.runtime.bind(nativeContext);
          const result = await callback(
            {
              invocationId: invocation.invocationId,
              generationId: invocation.generationId,
              callbackId: entry.callbackId,
              kind: "agentHook",
              payload: {
                hook: "context",
                context: entry.context,
                event: { type: "context", messages: structuredClone(invocation.messages) },
              },
            },
            callbackController.signal,
            nativeContext,
            active.uiSignal,
          );
          // Individual dispatch ends the callback before encoding its result.
          callbackController.abort();
          // Preserve JSON result semantics, including unserializable hook errors.
          // Rust remains the sole validator/normalizer of message replacements.
          const wireResult: unknown = JSON.parse(JSON.stringify(result ?? null));
          if (isRecord(wireResult) && wireResult.messages !== undefined) {
            return { processed, errors, replacement: { messages: wireResult.messages } };
          }
        } catch (error) {
          errors.push({ callbackId: entry.callbackId, message: callbackErrorMessage(error) });
        } finally {
          callbackController.abort();
          active.signal.removeEventListener("abort", cancel);
        }
      }
      return { processed, errors };
    } finally {
      active.finish();
    }
  }

  async #invokeStreamHookBatch(
    invocation: StreamHookBatchInvocation,
    nativeContext: NativeExtensionContext | undefined,
  ): Promise<{ errors: { callbackId: string; message: string }[] }> {
    const generation = this.#requireGeneration(invocation.generationId);
    generation.runtime.bind(nativeContext);
    let stream: AssistantStreamState;
    if (invocation.initialMessage) {
      stream = createAssistantStream(invocation.initialMessage);
      generation.streams.set(invocation.streamId, stream);
    } else {
      const current = generation.streams.get(invocation.streamId);
      if (!current) {
        throw new Error(`Assistant stream ${invocation.streamId} has no initial message`);
      }
      stream = applyStreamUpdate(current, invocation.update);
      generation.streams.set(invocation.streamId, stream);
    }
    const event = createStreamHookEvent(invocation.streamId, stream, invocation.update);
    if (!event) return { errors: [] };

    const active = this.#startInvocation(generation, invocation.invocationId);
    const errors: { callbackId: string; message: string }[] = [];
    try {
      for (const entry of invocation.callbacks) {
        if (active.signal.aborted) break;
        const callback = generation.callbacks.get(entry.callbackId);
        if (!callback) {
          errors.push({
            callbackId: entry.callbackId,
            message: `Unknown JavaScript callback: ${entry.callbackId}`,
          });
          continue;
        }
        const callbackInvocation: Invocation = {
          invocationId: invocation.invocationId,
          generationId: invocation.generationId,
          callbackId: entry.callbackId,
          kind: "agentHook",
          payload: {
            hook: "message_update",
            context: entry.context,
            event,
          },
        };
        try {
          await callback(callbackInvocation, active.signal, nativeContext, active.uiSignal);
        } catch (error) {
          errors.push({ callbackId: entry.callbackId, message: callbackErrorMessage(error) });
        }
      }
      return { errors };
    } finally {
      active.finish();
      if (invocation.update.type === "done") generation.streams.delete(invocation.streamId);
    }
  }

  #cancel(invocationId: string): void {
    for (const state of this.#generations.values()) {
      const active = state.active.get(invocationId);
      if (active) {
        active.cancel();
        return;
      }
    }
  }

  #releaseStream(generationId: string, streamId: string): void {
    this.#generations.get(generationId)?.streams.delete(streamId);
  }

  #retireGeneration(generationId: string): void {
    const state = this.#generations.get(generationId);
    if (!state) return;
    for (const active of state.active.values()) active.cancel();
    state.active.clear();
    state.callbacks.clear();
    state.streams.clear();
    state.hooks.clear();
    state.events.clear();
    state.ui.retire();
    state.runtime.retire();
    this.#generations.delete(generationId);
  }
}
