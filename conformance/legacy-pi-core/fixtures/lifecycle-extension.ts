import { fileURLToPath } from "node:url";

import { connectLifecycleControl } from "./lifecycle-control.mjs";

const CONTROL_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_CONTROL";
const GENERATION_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_GENERATION";

type LifecycleExtensionApi = {
  on(event: "session_start" | "session_before_fork" | "session_shutdown", handler: () => Promise<void>): () => void;
  registerCommand(name: string, command: {
    description: string;
    handler: (
      arguments_: string,
      context: { modelRegistry: { find(provider: string, modelId: string): unknown } },
    ) => Promise<void> | void;
  }): void;
  registerProvider(name: string, config: {
    baseUrl: string;
    api: string;
    apiKey: string;
    models: Array<{
      id: string;
      name: string;
      contextWindow: number;
      maxTokens: number;
    }>;
  }): void;
  registerMcpServer(name: string, config: {
    command: string;
    args?: string[];
    enabled: boolean;
    env?: Record<string, string>;
  }): void;
  getMcpServers(): Array<{ name: string }>;
  setSessionName(name: string): void;
};

function errorMessage(error: unknown) {
  return error instanceof Error ? error.message : String(error);
}

export default async function lifecycleExtension(pi: LifecycleExtensionApi) {
  const encodedDescriptor = process.env[CONTROL_ENVIRONMENT_KEY];
  if (!encodedDescriptor) {
    throw new Error(`${CONTROL_ENVIRONMENT_KEY} is required by the lifecycle conformance fixture`);
  }
  const generationId = process.env[GENERATION_ENVIRONMENT_KEY];
  if (!generationId) {
    throw new Error(`${GENERATION_ENVIRONMENT_KEY} is required by the lifecycle conformance fixture`);
  }

  const clientId = `${process.pid}:${generationId}`;
  const control = await connectLifecycleControl(encodedDescriptor, { clientId, generationId });

  pi.on("session_start", async () => {
    await control.barrier("candidateActivated");
    await control.barrier("beforePublish");
  });

  pi.on("session_before_fork", async () => {
    await control.barrier("descendantAcquiring");
  });

  pi.on("session_shutdown", async () => {
    await control.barrier("cleanupStarted");
    await control.close();
  });

  pi.registerCommand("lifecycle-mutation", {
    description: "Submit provider and MCP mutations across held lifecycle preparation",
    async handler() {
      pi.registerProvider("lifecycle-provider", {
        baseUrl: "http://127.0.0.1:1/v1",
        api: "openai-completions",
        apiKey: "lifecycle-fixture-key",
        models: [{
          id: "lifecycle-model",
          name: "Lifecycle Model",
          contextWindow: 128,
          maxTokens: 16,
        }],
      });
      await control.barrier("mutationSubmitted");
      try {
        const marker = process.env.PI_CONFORMANCE_MCP_MARKER;
        pi.registerMcpServer("lifecycle-fixture", {
          command: process.execPath,
          args: [fileURLToPath(new URL("./lifecycle-mcp-server.mjs", import.meta.url))],
          enabled: true,
          ...(marker ? { env: { PI_CONFORMANCE_MCP_MARKER: marker } } : {}),
        });
      } catch (error) {
        await control.mutationResult({ outcome: "rejected", message: errorMessage(error) });
        throw error;
      }
      await control.mutationResult({
        outcome: "accepted",
        mcpRegistered: pi.getMcpServers().some(({ name }) => name === "lifecycle-fixture"),
      });
    },
  });

  pi.registerCommand("lifecycle-inspect", {
    description: "Record settled provider and MCP mutation state",
    handler(_arguments, context) {
      pi.setSessionName(JSON.stringify({
        providerApplied: context.modelRegistry.find("lifecycle-provider", "lifecycle-model") !== undefined,
        mcpApplied: pi.getMcpServers().some(({ name }) => name === "lifecycle-fixture"),
      }));
    },
  });

  await control.barrier("candidatePrepared");
}
