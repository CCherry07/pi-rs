import type { z } from "zod";

import { parseJson, parseWithSchema } from "../shared/validation.js";
import type { NativeExtensionContext } from "./native-types.js";

export type NativeOperation = Record<string, unknown> & { type: string };

export interface NativeBridgeClientOptions {
  readonly label: string;
  readonly missingNativeMessage: (operationType: string) => string;
  readonly assertActive?: () => void;
}

/**
 * Shared typed JSON transport over `NativeExtensionContext` (`query` / `notify` / `request`).
 */
export class NativeBridgeClient {
  readonly #options: NativeBridgeClientOptions;
  #nativeContext: NativeExtensionContext | undefined;

  constructor(
    nativeContext: NativeExtensionContext | undefined,
    options: NativeBridgeClientOptions,
  ) {
    this.#nativeContext = nativeContext;
    this.#options = options;
  }

  get nativeContext(): NativeExtensionContext | undefined {
    return this.#nativeContext;
  }

  bind(nativeContext: NativeExtensionContext | undefined): void {
    if (nativeContext) this.#nativeContext = nativeContext;
  }

  clear(): void {
    this.#nativeContext = undefined;
  }

  query<T>(operation: NativeOperation, schema: z.ZodType<T>, fallback: () => T): T {
    this.#options.assertActive?.();
    if (!this.#nativeContext) return fallback();
    const decoded = parseJson(
      this.#nativeContext.query(JSON.stringify(operation)),
      `${this.#options.label} ${operation.type} result`,
    );
    return parseWithSchema(
      schema,
      decoded,
      `${this.#options.label} ${operation.type}`,
      "returned an invalid value",
    );
  }

  notify(operation: NativeOperation, options?: { requireNative?: boolean }): void {
    this.#options.assertActive?.();
    if (!this.#nativeContext) {
      if (options?.requireNative) {
        throw new Error(this.#options.missingNativeMessage(operation.type));
      }
      return;
    }
    this.#nativeContext.notify(JSON.stringify(operation));
  }

  async request<T>(operation: NativeOperation, schema: z.ZodType<T>): Promise<T> {
    this.#options.assertActive?.();
    if (!this.#nativeContext) {
      throw new Error(this.#options.missingNativeMessage(operation.type));
    }
    const decoded = parseJson(
      await this.#nativeContext.request(JSON.stringify(operation)),
      `${this.#options.label} ${operation.type} result`,
    );
    this.#options.assertActive?.();
    return parseWithSchema(
      schema,
      decoded,
      `${this.#options.label} ${operation.type}`,
      "returned an invalid value",
    );
  }
}
