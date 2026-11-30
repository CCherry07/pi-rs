import { connectLifecycleControl } from "./lifecycle-control.mjs";

const CONTROL_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_CONTROL";

type LifecycleGlobal = typeof globalThis & {
  __piConformanceLifecycleExtensionInstance?: number;
};

type LifecycleContext = {
  sessionManager?: {
    getSessionId?: () => string;
  };
};

type LifecycleExtensionApi = {
  on(
    event: "session_start",
    handler: (event: unknown, context: LifecycleContext) => Promise<void>,
  ): () => void;
  on(event: "session_before_fork" | "session_shutdown", handler: () => Promise<void>): () => void;
  registerCommand(name: string, command: {
    description: string;
    handler: () => Promise<void>;
  }): void;
};

function nextInstanceId() {
  const state = globalThis as LifecycleGlobal;
  const next = (state.__piConformanceLifecycleExtensionInstance ?? 0) + 1;
  state.__piConformanceLifecycleExtensionInstance = next;
  return `${process.pid}:generation-${next}`;
}

function currentSessionId(context: LifecycleContext, clientId: string) {
  const sessionId = context?.sessionManager?.getSessionId?.();
  return typeof sessionId === "string" && sessionId.length > 0
    ? sessionId
    : `${clientId}:session`;
}

export default async function lifecycleExtension(pi: LifecycleExtensionApi) {
  const encodedDescriptor = process.env[CONTROL_ENVIRONMENT_KEY];
  if (!encodedDescriptor) {
    throw new Error(`${CONTROL_ENVIRONMENT_KEY} is required by the lifecycle conformance fixture`);
  }

  const clientId = nextInstanceId();
  const control = await connectLifecycleControl(encodedDescriptor, { clientId });
  const callbackIds = [
    `${clientId}:session_start`,
    `${clientId}:session_before_fork`,
    `${clientId}:session_shutdown`,
    `${clientId}:lifecycle-mutation`,
  ];
  let sessionRegistration;

  pi.on("session_start", async (_event, context) => {
    sessionRegistration = currentSessionId(context, clientId);
    await control.resource("registered", "sessionRegistrations", sessionRegistration);
    await control.barrier("candidateActivated");
    await control.barrier("beforePublish");
  });

  pi.on("session_before_fork", async () => {
    await control.barrier("descendantAcquiring");
  });

  pi.on("session_shutdown", async () => {
    if (sessionRegistration !== undefined) {
      await control.resource("closing", "sessionRegistrations", sessionRegistration);
    }
    for (const callbackId of callbackIds) {
      await control.resource("closing", "callbackIds", callbackId);
    }
    if (sessionRegistration !== undefined) {
      await control.resource("closed", "sessionRegistrations", sessionRegistration);
    }
    for (const callbackId of callbackIds) {
      await control.resource("closed", "callbackIds", callbackId);
    }
    await control.close();
  });

  pi.registerCommand("lifecycle-mutation", {
    description: "Hold a lifecycle mutation at the conformance control barrier",
    async handler() {
      await control.barrier("mutationSubmitted");
    },
  });

  for (const callbackId of callbackIds) {
    await control.resource("registered", "callbackIds", callbackId);
  }
  await control.barrier("candidatePrepared");
}
