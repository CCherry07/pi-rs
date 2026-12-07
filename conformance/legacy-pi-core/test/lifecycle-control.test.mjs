import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { mkdtemp, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { createJiti } from "../../../packages/pi/node_modules/jiti/lib/jiti.mjs";

import {
  LIFECYCLE_BARRIER_NAMES,
  LIFECYCLE_RESOURCE_KINDS,
  connectLifecycleControl,
  createLifecycleControl,
} from "../fixtures/lifecycle-control.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";

const jiti = createJiti(import.meta.url, { interopDefault: true });
const { ExtensionHost } = await jiti.import(fileURLToPath(
  new URL("../../../packages/pi/src/runtime/extension-host.ts", import.meta.url),
));
const { parseGenerationManifest } = await jiti.import(fileURLToPath(
  new URL("../../../packages/pi/src/protocol/extension.ts", import.meta.url),
));

function setImmediatePromise() {
  return new Promise((resolve) => setImmediate(resolve));
}

async function assertPending(promise, message) {
  const result = await Promise.race([
    promise.then(
      () => "resolved",
      () => "rejected",
    ),
    setImmediatePromise().then(() => "pending"),
  ]);
  assert.equal(result, "pending", message);
}

async function listenLoopback(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address();
}

function useLifecycleEnvironment(t, control, generationId) {
  const environment = control.environment(generationId);
  const previous = Object.fromEntries(
    Object.keys(environment).map((name) => [name, process.env[name]]),
  );
  Object.assign(process.env, environment);
  t.after(() => {
    for (const [name, value] of Object.entries(previous)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  });
}

async function withControl(t, name, callback) {
  const parent = await mkdtemp(join(tmpdir(), "pi-lifecycle-control-"));
  const sandbox = await createScenarioSandbox({
    root: parent,
    cellKey: name,
  });
  const registry = new ProcessRegistry();
  t.after(async () => {
    await registry.closeAll("lifecycle control test complete");
    await sandbox.dispose();
    await rm(parent, { force: true, recursive: true });
  });
  const generationId = `test:${name}`;
  const control = await createLifecycleControl({
    registry,
    roots: [{ generationId, path: sandbox.cwd }],
  });
  const generation = control.generation(generationId);
  return callback({ control, generation, generationId, registry, sandbox });
}

test("lifecycle barriers wait for control messages and release exactly once", async (t) => {
  await withControl(t, "barriers", async ({ control, generation, generationId }) => {
    const client = await connectLifecycleControl(control.descriptor, {
      clientId: "barrier-client",
      generationId,
    });
    t.after(() => client.close());

    for (const name of LIFECYCLE_BARRIER_NAMES) {
      await assertPending(generation[name], `${name} resolved before the client reached it`);
      const release = client.barrier(name);
      assert.deepEqual(await generation[name], { clientId: "barrier-client", generationId, name });
      await assertPending(release, `${name} released before the controller allowed it`);
      await generation.release(name);
      await release;
      await assert.rejects(
        generation.release(name),
        (error) => error?.code === "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
      );
    }
  });
});

test("lifecycle control rejects unknown and duplicate client transitions", async (t) => {
  await withControl(t, "invalid-transitions", async ({ control, generation, generationId }) => {
    const client = await connectLifecycleControl(control.descriptor, {
      clientId: "invalid-client",
      generationId,
    });
    t.after(() => client.close());

    await assert.rejects(
      client.barrier("not-a-lifecycle-barrier"),
      (error) => error?.code === "ERR_LIFECYCLE_UNKNOWN_BARRIER",
    );

    const first = client.barrier("candidatePrepared");
    await generation.candidatePrepared;
    await generation.release("candidatePrepared");
    await first;
    await assert.rejects(
      client.barrier("candidatePrepared"),
      (error) => error?.code === "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
    );
  });
});

test("tracked process exit cancels every unresolved lifecycle waiter", { timeout: 10_000 }, async (t) => {
  await withControl(t, "process-exit", async ({ control, generation, generationId, registry, sandbox }) => {
    const child = registry.spawn({
      command: process.execPath,
      args: ["-e", "process.exit(0)"],
      cwd: sandbox.cwd,
      env: sandbox.env,
    });
    control.trackProcess(generationId, child);
    await once(child, "close");

    for (const name of LIFECYCLE_BARRIER_NAMES) {
      await assert.rejects(
        generation[name],
        (error) => error?.code === "ERR_LIFECYCLE_PROCESS_EXIT",
      );
    }
  });
});

test("resource snapshots preserve registered, closing, and closed inventories", async (t) => {
  await withControl(t, "inventory", async ({ control, generation, generationId, registry, sandbox }) => {
    const emptyInventory = Object.fromEntries(
      LIFECYCLE_RESOURCE_KINDS.map((kind) => [kind, []]),
    );
    const client = await connectLifecycleControl(control.descriptor, {
      clientId: "inventory-client",
      generationId,
    });
    t.after(() => client.close());
    const listener = createServer();
    const address = await listenLoopback(listener);
    control.trackListener(generationId, listener, `127.0.0.1:${address.port}`);

    const child = registry.spawn({
      command: process.execPath,
      args: ["-e", "setInterval(() => {}, 1 << 30)"],
      cwd: sandbox.cwd,
      env: sandbox.env,
    });
    control.trackProcess(generationId, child);

    const lockPath = join(sandbox.cwd, "candidate.publish.lock");
    const partialPath = join(sandbox.cwd, "candidate.json.partial");
    await writeFile(lockPath, "held");
    await writeFile(partialPath, "partial");
    const registered = await control.snapshot(generationId);
    assert.deepEqual(registered.registered, {
      childPids: [child.pid],
      listeners: [`127.0.0.1:${address.port}`],
      lockFiles: [lockPath],
      sessionRegistrations: [],
      callbackIds: [],
      partialFiles: [partialPath],
    });
    assert.deepEqual(registered.closing, emptyInventory);
    assert.deepEqual(registered.closed, emptyInventory);

    for (const [kind, id] of [
      ["childPids", child.pid],
      ["listeners", `127.0.0.1:${address.port}`],
      ["lockFiles", lockPath],
      ["partialFiles", partialPath],
    ]) {
      await assert.rejects(
        control.assertResourceState(generationId, "closed", kind, id),
        (error) => error?.code === "ERR_LIFECYCLE_RESOURCE_STATE",
      );
    }
    assert.equal(control.resource, undefined);
    assert.equal(client.resource, undefined);

    const cleanup = client.barrier("cleanupStarted");
    await generation.cleanupStarted;
    const closing = await control.snapshot(generationId);
    assert.deepEqual(closing.registered, emptyInventory);
    assert.deepEqual(closing.closing, registered.registered);
    await generation.release("cleanupStarted");
    await cleanup;

    child.kill("SIGTERM");
    await once(child, "close");
    await new Promise((resolve, reject) => listener.close((error) => {
      if (error) reject(error);
      else resolve();
    }));
    await unlink(lockPath);
    await unlink(partialPath);

    const closed = await control.snapshot(generationId);
    assert.deepEqual(closed.registered, emptyInventory);
    assert.deepEqual(closed.closing, emptyInventory);
    assert.deepEqual(closed.closed, registered.registered);
    assert.deepEqual(registry.snapshot(), { children: 0, closeables: 1 });
  });
});

test("session .tmp files remain partial resources through removal", async (t) => {
  await withControl(t, "tmp-partial", async ({ control, generationId, sandbox }) => {
    const sessionTempPath = join(sandbox.cwd, "session.json.tmp");
    await writeFile(sessionTempPath, "partial session");

    const present = await control.snapshot(generationId);
    assert.deepEqual(present.registered.partialFiles, [sessionTempPath]);

    await unlink(sessionTempPath);
    const removed = await control.snapshot(generationId);
    assert.deepEqual(removed.registered.partialFiles, []);
    assert.deepEqual(removed.closed.partialFiles, [sessionTempPath]);
  });
});

test("the current extension host exposes accepted mutation and retirement evidence", async (t) => {
  await withControl(t, "extension-host", async ({ control, generation, generationId }) => {
    const extensionPath = fileURLToPath(
      new URL("../fixtures/lifecycle-extension.ts", import.meta.url),
    );
    const mcpServerPath = fileURLToPath(
      new URL("../fixtures/lifecycle-mcp-server.mjs", import.meta.url),
    );
    useLifecycleEnvironment(t, control, generationId);

    const host = control.trackExtensionHost(new ExtensionHost()).generation(generationId);
    const preparing = host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        projectTrusted: true,
        extensionPaths: [extensionPath],
        mode: "print",
      },
    }));
    await generation.candidatePrepared;
    await generation.release("candidatePrepared");
    const manifest = parseGenerationManifest(await preparing);
    t.after(() => host.dispatch(JSON.stringify({
      type: "retireGeneration",
      generationId: manifest.generationId,
    })));

    const sessionRegistrationIds = manifest.sessionPlugins.map((plugin) => plugin.id);
    const callbackIds = [
      ...manifest.agentPlugins.flatMap((plugin) => [
        ...plugin.tools.flatMap((tool) => [tool.callbackId, tool.prepareCallbackId].filter(Boolean)),
        ...plugin.commands.map((command) => command.callbackId),
        ...plugin.hooks.map((hook) => hook.callbackId),
      ]),
      ...manifest.providerPlugins.flatMap((plugin) => plugin.hooks.map((hook) => hook.callbackId)),
      ...manifest.sessionPlugins.flatMap((plugin) => plugin.hooks.map((hook) => hook.callbackId)),
    ];
    assert.equal(sessionRegistrationIds.length, 1);
    assert.equal(callbackIds.length, 5);

    const sessionHooks = manifest.sessionPlugins.flatMap((plugin) => plugin.hooks);
    const startHook = sessionHooks.find((hook) => hook.name === "session_start");
    const beforeForkHook = sessionHooks.find((hook) => hook.name === "session_before_fork");
    const shutdownHook = sessionHooks.find((hook) => hook.name === "session_shutdown");
    const mutationCommand = manifest.agentPlugins
      .flatMap((plugin) => plugin.commands)
      .find((command) => command.name === "lifecycle-mutation");
    const inspectCommand = manifest.agentPlugins
      .flatMap((plugin) => plugin.commands)
      .find((command) => command.name === "lifecycle-inspect");
    assert.ok(startHook);
    assert.ok(beforeForkHook);
    assert.ok(shutdownHook);
    assert.ok(mutationCommand);
    assert.ok(inspectCommand);

    const starting = host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "lifecycle-session-start",
        generationId: manifest.generationId,
        callbackId: startHook.callbackId,
        kind: "sessionHook",
        payload: { event: { type: "session_start", reason: "startup" }, context: {} },
      },
    }));
    await generation.candidateActivated;
    await generation.release("candidateActivated");
    await generation.beforePublish;
    await generation.release("beforePublish");
    await starting;

    const acquiring = host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "lifecycle-before-fork",
        generationId: manifest.generationId,
        callbackId: beforeForkHook.callbackId,
        kind: "sessionHook",
        payload: { event: { type: "session_before_fork" }, context: {} },
      },
    }));
    await generation.descendantAcquiring;
    await generation.release("descendantAcquiring");
    await acquiring;

    const notifications = [];
    const mutation = host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "lifecycle-mutation",
        generationId: manifest.generationId,
        callbackId: mutationCommand.callbackId,
        kind: "command",
        payload: { arguments: "", context: {} },
      },
    }), {
      query: () => "null",
      notify: (operation) => notifications.push(JSON.parse(operation)),
      request: async () => "null",
    });
    await generation.mutationSubmitted;
    await generation.release("mutationSubmitted");
    assert.deepEqual(await generation.mutationResult, { outcome: "accepted", mcpRegistered: true });
    await mutation;
    assert.deepEqual(notifications, [
      {
        type: "registerProvider",
        name: "lifecycle-provider",
        config: {
          baseUrl: "http://127.0.0.1:1/v1",
          api: "openai-completions",
          apiKey: "lifecycle-fixture-key",
          models: [{
            id: "lifecycle-model",
            name: "Lifecycle Model",
            contextWindow: 128,
            maxTokens: 16,
          }],
        },
      },
      {
        type: "registerMcpServer",
        extensionPath,
        name: "lifecycle-fixture",
        config: { command: process.execPath, args: [mcpServerPath], enabled: true },
      },
    ]);

    const registered = await control.snapshot(generationId);
    assert.deepEqual(registered.registered.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(registered.registered.callbackIds, [...callbackIds].sort());
    await assert.rejects(
      control.assertResourceState(generationId, "closed", "callbackIds", callbackIds[0]),
      (error) => error?.code === "ERR_LIFECYCLE_RESOURCE_STATE",
    );
    assert.deepEqual(
      (await control.snapshot(generationId)).registered.callbackIds,
      [...callbackIds].sort(),
    );

    const shuttingDown = host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "lifecycle-session-shutdown",
        generationId: manifest.generationId,
        callbackId: shutdownHook.callbackId,
        kind: "sessionHook",
        payload: { event: { type: "session_shutdown", reason: "quit" }, context: {} },
      },
    }));
    await generation.cleanupStarted;
    const cleaning = await control.snapshot(generationId);
    assert.deepEqual(cleaning.closing.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(cleaning.closing.callbackIds, [...callbackIds].sort());
    await assertPending(shuttingDown, "session shutdown completed before cleanup inspection");
    await generation.release("cleanupStarted");
    await shuttingDown;

    const beforeRetirement = await control.snapshot(generationId);
    assert.deepEqual(beforeRetirement.closing.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(beforeRetirement.closing.callbackIds, [...callbackIds].sort());
    assert.deepEqual(beforeRetirement.closed.sessionRegistrations, []);
    assert.deepEqual(beforeRetirement.closed.callbackIds, []);

    await host.dispatch(JSON.stringify({
      type: "retireGeneration",
      generationId: manifest.generationId,
    }));
    await assert.rejects(host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "lifecycle-after-retirement",
        generationId: manifest.generationId,
        callbackId: startHook.callbackId,
        kind: "sessionHook",
        payload: { event: { type: "session_start", reason: "reload" }, context: {} },
      },
    })), /retired/);
    const closed = await control.snapshot(generationId);
    assert.deepEqual(closed.registered.sessionRegistrations, []);
    assert.deepEqual(closed.closing.sessionRegistrations, []);
    assert.deepEqual(closed.closed.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(closed.registered.callbackIds, []);
    assert.deepEqual(closed.closing.callbackIds, []);
    assert.deepEqual(closed.closed.callbackIds, [...callbackIds].sort());
  });
});

test("cleanup remains isolated across simultaneous extension generations", async (t) => {
  await withControl(t, "generation-isolation", async ({ control, generation, generationId }) => {
    const extensionPath = fileURLToPath(
      new URL("../fixtures/lifecycle-extension.ts", import.meta.url),
    );
    const candidateGenerationId = `${generationId}:candidate`;
    const candidateGeneration = control.generation(candidateGenerationId);
    const observedHost = control.trackExtensionHost(new ExtensionHost());

    const prepare = async (fixtureGenerationId, fixtureGeneration) => {
      useLifecycleEnvironment(t, control, fixtureGenerationId);
      const host = observedHost.generation(fixtureGenerationId);
      const preparing = host.dispatch(JSON.stringify({
        type: "prepareGeneration",
        request: {
          projectTrusted: true,
          extensionPaths: [extensionPath],
          mode: "print",
        },
      }));
      await fixtureGeneration.candidatePrepared;
      await fixtureGeneration.release("candidatePrepared");
      const manifest = parseGenerationManifest(await preparing);
      t.after(() => host.dispatch(JSON.stringify({
        type: "retireGeneration",
        generationId: manifest.generationId,
      })));
      const shutdownHook = manifest.sessionPlugins
        .flatMap((plugin) => plugin.hooks)
        .find((hook) => hook.name === "session_shutdown");
      assert.ok(shutdownHook);
      return { fixtureGeneration, host, manifest, shutdownHook };
    };

    const active = await prepare(generationId, generation);
    const candidate = await prepare(candidateGenerationId, candidateGeneration);
    const activeRegistered = await control.snapshot(generationId);
    const candidateRegistered = await control.snapshot(candidateGenerationId);
    assert.equal(activeRegistered.registered.callbackIds.length, 5);
    assert.equal(candidateRegistered.registered.callbackIds.length, 5);

    const shuttingDown = active.host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "isolated-active-shutdown",
        generationId: active.manifest.generationId,
        callbackId: active.shutdownHook.callbackId,
        kind: "sessionHook",
        payload: { event: { type: "session_shutdown", reason: "reload" }, context: {} },
      },
    }));
    await generation.cleanupStarted;
    const activeClosing = await control.snapshot(generationId);
    const candidateStillRegistered = await control.snapshot(candidateGenerationId);
    assert.deepEqual(activeClosing.registered.callbackIds, []);
    assert.equal(activeClosing.closing.callbackIds.length, 5);
    assert.equal(candidateStillRegistered.registered.callbackIds.length, 5);
    assert.deepEqual(candidateStillRegistered.closing.callbackIds, []);
    await generation.release("cleanupStarted");
    await shuttingDown;
    await active.host.dispatch(JSON.stringify({
      type: "retireGeneration",
      generationId: active.manifest.generationId,
    }));
    assert.equal((await control.snapshot(generationId)).closed.callbackIds.length, 5);
    assert.equal((await control.snapshot(candidateGenerationId)).registered.callbackIds.length, 5);

    const candidateShutdown = candidate.host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "isolated-candidate-shutdown",
        generationId: candidate.manifest.generationId,
        callbackId: candidate.shutdownHook.callbackId,
        kind: "sessionHook",
        payload: { event: { type: "session_shutdown", reason: "quit" }, context: {} },
      },
    }));
    await candidateGeneration.cleanupStarted;
    await candidateGeneration.release("cleanupStarted");
    await candidateShutdown;
    await candidate.host.dispatch(JSON.stringify({
      type: "retireGeneration",
      generationId: candidate.manifest.generationId,
    }));
  });
});

test("the current extension host exposes rejected mutation evidence", async (t) => {
  await withControl(t, "extension-host-rejection", async ({ control, generation, generationId }) => {
    const extensionPath = fileURLToPath(
      new URL("../fixtures/lifecycle-extension.ts", import.meta.url),
    );
    useLifecycleEnvironment(t, control, generationId);

    const host = new ExtensionHost();
    const preparing = host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        projectTrusted: true,
        extensionPaths: [extensionPath],
        mode: "print",
      },
    }));
    await generation.candidatePrepared;
    await generation.release("candidatePrepared");
    const manifest = parseGenerationManifest(await preparing);
    t.after(() => host.dispatch(JSON.stringify({
      type: "retireGeneration",
      generationId: manifest.generationId,
    })));
    const mutationCommand = manifest.agentPlugins
      .flatMap((plugin) => plugin.commands)
      .find((command) => command.name === "lifecycle-mutation");
    assert.ok(mutationCommand);

    const mutation = host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "lifecycle-mutation-rejected",
        generationId: manifest.generationId,
        callbackId: mutationCommand.callbackId,
        kind: "command",
        payload: { arguments: "", context: {} },
      },
    }), {
      query: () => "null",
      notify: (operation) => {
        if (JSON.parse(operation).type === "registerMcpServer") {
          throw new Error("owner rejected lifecycle mutation");
        }
      },
      request: async () => "null",
    });
    await generation.mutationSubmitted;
    await generation.release("mutationSubmitted");
    assert.deepEqual(await generation.mutationResult, {
      outcome: "rejected",
      message: "owner rejected lifecycle mutation",
    });
    await assert.rejects(mutation, /owner rejected lifecycle mutation/);
  });
});
