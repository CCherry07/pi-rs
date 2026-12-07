import { z } from "zod";

import { parseWithSchema } from "../shared/validation.js";

const callableSchema = z.custom<(...arguments_: never[]) => unknown>(
  (value) => typeof value === "function",
  "expected a function",
);

export interface ExtensionEventBus {
  emit(channel: string, data: unknown): void;
  on(channel: string, handler: unknown): () => void;
  clear(): void;
}

export function createExtensionEventBus(): ExtensionEventBus {
  const listeners = new Map<string, Set<(data: unknown) => unknown>>();
  return {
    emit: (channel, data) => {
      for (const listener of listeners.get(channel) ?? []) {
        try {
          Promise.resolve(listener(data)).catch(() => undefined);
        } catch {
          // Cross-extension event failures are isolated from the emitter.
        }
      }
    },
    on: (channel, value) => {
      const registeredHandler = parseWithSchema(
        callableSchema,
        value,
        `pi.events.on("${channel}") handler`,
      );
      const handler = (data: unknown): unknown => Reflect.apply(registeredHandler, undefined, [data]);
      const listenersForChannel = listeners.get(channel) ?? new Set();
      listenersForChannel.add(handler);
      listeners.set(channel, listenersForChannel);
      return () => {
        listenersForChannel.delete(handler);
        if (listenersForChannel.size === 0) listeners.delete(channel);
      };
    },
    clear: () => listeners.clear(),
  };
}
