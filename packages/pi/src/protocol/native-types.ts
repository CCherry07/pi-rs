export interface NativeExtensionContext {
  query(operation: string): string;
  notify(operation: string): void;
  request(operation: string, requestId?: string): Promise<string>;
  prepareRequest?(): string;
  cancelRequest?(requestId: string): void;
  update?(result: string): void;
  bashData?(data: Uint8Array): void;
  providerStreamEvent?(eventJson: string): void;
  providerStreamError?(message: string): void;
}

export interface NativeBinding {
  runPi(
    arguments_: string[],
    dispatch: (
      operation: string,
      context?: NativeExtensionContext,
    ) => Promise<string>,
  ): Promise<number | void>;
  runPiEval(
    arguments_: string[],
    dispatch: (
      operation: string,
      context?: NativeExtensionContext,
    ) => Promise<string>,
  ): Promise<void>;
}
