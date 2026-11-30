import { connectLifecycleControl } from "./lifecycle-control.mjs";

const CONTROL_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_CONTROL";
const GENERATION_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_GENERATION";

type LifecycleExtensionApi = {
  on(event: "session_start" | "session_before_fork" | "session_shutdown", handler: () => Promise<void>): () => void;
  registerCommand(name: string, command: {
    description: string;
    handler: () => Promise<void>;
  }): void;
  registerMcpServer(name: string, config: { command: string; enabled: boolean }): void;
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
    description: "Hold a lifecycle mutation at the conformance control barrier",
    async handler() {
      await control.barrier("mutationSubmitted");
      try {
        pi.registerMcpServer("lifecycle-fixture", { command: "unused", enabled: false });
      } catch (error) {
        await control.mutationResult({ outcome: "rejected", message: errorMessage(error) });
        throw error;
      }
      await control.mutationResult({ outcome: "accepted" });
    },
  });

  await control.barrier("candidatePrepared");
}
