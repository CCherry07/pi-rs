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
  new URL("../../../packages/pi/src/extension-host.ts", import.meta.url),
));
const { parseGenerationManifest } = await jiti.import(fileURLToPath(
  new URL("../../../packages/pi/src/extension-protocol.ts", import.meta.url),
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
  const control = await createLifecycleControl({ registry, roots: [sandbox.cwd] });
  return callback({ control, registry, sandbox });
}

test("lifecycle barriers wait for control messages and release exactly once", async (t) => {
  await withControl(t, "barriers", async ({ control }) => {
    const client = await connectLifecycleControl(control.descriptor, { clientId: "barrier-client" });
    t.after(() => client.close());

    for (const name of LIFECYCLE_BARRIER_NAMES) {
      await assertPending(control[name], `${name} resolved before the client reached it`);
      const release = client.barrier(name);
      assert.deepEqual(await control[name], { clientId: "barrier-client", name });
      await assertPending(release, `${name} released before the controller allowed it`);
      await control.release(name);
      await release;
      await assert.rejects(
        control.release(name),
        (error) => error?.code === "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
      );
    }
  });
});

test("lifecycle control rejects unknown and duplicate client transitions", async (t) => {
  await withControl(t, "invalid-transitions", async ({ control }) => {
    const client = await connectLifecycleControl(control.descriptor, { clientId: "invalid-client" });
    t.after(() => client.close());

    await assert.rejects(
      client.barrier("not-a-lifecycle-barrier"),
      (error) => error?.code === "ERR_LIFECYCLE_UNKNOWN_BARRIER",
    );

    const first = client.barrier("candidatePrepared");
    await control.candidatePrepared;
    await control.release("candidatePrepared");
    await first;
    await assert.rejects(
      client.barrier("candidatePrepared"),
      (error) => error?.code === "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
    );
  });
});

test("tracked process exit cancels every unresolved lifecycle waiter", { timeout: 10_000 }, async (t) => {
  await withControl(t, "process-exit", async ({ control, registry, sandbox }) => {
    const child = registry.spawn({
      command: process.execPath,
      args: ["-e", "process.exit(0)"],
      cwd: sandbox.cwd,
      env: sandbox.env,
    });
    control.trackProcess(child);
    await once(child, "close");

    for (const name of LIFECYCLE_BARRIER_NAMES) {
      await assert.rejects(
        control[name],
        (error) => error?.code === "ERR_LIFECYCLE_PROCESS_EXIT",
      );
    }
  });
});

test("resource snapshots preserve registered, closing, and closed inventories", async (t) => {
  await withControl(t, "inventory", async ({ control, registry, sandbox }) => {
    const emptyInventory = Object.fromEntries(
      LIFECYCLE_RESOURCE_KINDS.map((kind) => [kind, []]),
    );
    const client = await connectLifecycleControl(control.descriptor, { clientId: "inventory-client" });
    t.after(() => client.close());
    const listener = createServer();
    const address = await listenLoopback(listener);
    control.trackListener(listener, `127.0.0.1:${address.port}`);

    const child = registry.spawn({
      command: process.execPath,
      args: ["-e", "setInterval(() => {}, 1 << 30)"],
      cwd: sandbox.cwd,
      env: sandbox.env,
    });
    control.trackProcess(child);

    const lockPath = join(sandbox.cwd, "candidate.publish.lock");
    const partialPath = join(sandbox.cwd, "candidate.json.partial");
    await writeFile(lockPath, "held");
    await writeFile(partialPath, "partial");
    await client.resource("registered", "sessionRegistrations", "session-7");
    await client.resource("registered", "callbackIds", "callback-7");

    const registered = await control.snapshot();
    assert.deepEqual(registered.registered, {
      childPids: [child.pid],
      listeners: [`127.0.0.1:${address.port}`],
      lockFiles: [lockPath],
      sessionRegistrations: ["session-7"],
      callbackIds: ["callback-7"],
      partialFiles: [partialPath],
    });
    assert.deepEqual(registered.closing, emptyInventory);
    assert.deepEqual(registered.closed, emptyInventory);

    for (const [kind, id] of [
      ["childPids", child.pid],
      ["listeners", `127.0.0.1:${address.port}`],
      ["lockFiles", lockPath],
      ["sessionRegistrations", "session-7"],
      ["callbackIds", "callback-7"],
      ["partialFiles", partialPath],
    ]) {
      await control.resource("closing", kind, id);
    }
    const closing = await control.snapshot();
    assert.deepEqual(closing.registered, emptyInventory);
    assert.deepEqual(closing.closing, registered.registered);

    child.kill("SIGTERM");
    await once(child, "close");
    await new Promise((resolve, reject) => listener.close((error) => {
      if (error) reject(error);
      else resolve();
    }));
    await unlink(lockPath);
    await unlink(partialPath);
    await control.resource("closed", "sessionRegistrations", "session-7");
    await control.resource("closed", "callbackIds", "callback-7");

    const closed = await control.snapshot();
    assert.deepEqual(closed.registered, emptyInventory);
    assert.deepEqual(closed.closing, emptyInventory);
    assert.deepEqual(closed.closed, registered.registered);
    assert.deepEqual(registry.snapshot(), { children: 0, closeables: 1 });
  });
});

test("session .tmp files remain partial resources through removal", async (t) => {
  await withControl(t, "tmp-partial", async ({ control, sandbox }) => {
    const sessionTempPath = join(sandbox.cwd, "session.json.tmp");
    await writeFile(sessionTempPath, "partial session");

    const present = await control.snapshot();
    assert.deepEqual(present.registered.partialFiles, [sessionTempPath]);

    await unlink(sessionTempPath);
    const removed = await control.snapshot();
    assert.deepEqual(removed.registered.partialFiles, []);
    assert.deepEqual(removed.closed.partialFiles, [sessionTempPath]);
  });
});

test("the current extension host exposes accepted mutation and retirement evidence", async (t) => {
  await withControl(t, "extension-host", async ({ control }) => {
    const extensionPath = fileURLToPath(
      new URL("../fixtures/lifecycle-extension.ts", import.meta.url),
    );
    const previous = process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL;
    process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL = control.environment.PI_CONFORMANCE_LIFECYCLE_CONTROL;
    t.after(() => {
      if (previous === undefined) delete process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL;
      else process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL = previous;
    });

    const host = new ExtensionHost();
    const preparing = host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        projectTrusted: true,
        extensionPaths: [extensionPath],
        mode: "print",
      },
    }));
    await control.candidatePrepared;
    await control.release("candidatePrepared");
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
    assert.equal(callbackIds.length, 4);
    for (const id of sessionRegistrationIds) {
      await control.resource("registered", "sessionRegistrations", id);
    }
    for (const id of callbackIds) {
      await control.resource("registered", "callbackIds", id);
    }

    const sessionHooks = manifest.sessionPlugins.flatMap((plugin) => plugin.hooks);
    const startHook = sessionHooks.find((hook) => hook.name === "session_start");
    const beforeForkHook = sessionHooks.find((hook) => hook.name === "session_before_fork");
    const shutdownHook = sessionHooks.find((hook) => hook.name === "session_shutdown");
    const mutationCommand = manifest.agentPlugins
      .flatMap((plugin) => plugin.commands)
      .find((command) => command.name === "lifecycle-mutation");
    assert.ok(startHook);
    assert.ok(beforeForkHook);
    assert.ok(shutdownHook);
    assert.ok(mutationCommand);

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
    await control.candidateActivated;
    await control.release("candidateActivated");
    await control.beforePublish;
    await control.release("beforePublish");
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
    await control.descendantAcquiring;
    await control.release("descendantAcquiring");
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
    await control.mutationSubmitted;
    await control.release("mutationSubmitted");
    assert.deepEqual(await control.mutationResult, { outcome: "accepted" });
    await mutation;
    assert.deepEqual(notifications, [{
      type: "registerMcpServer",
      extensionPath,
      name: "lifecycle-fixture",
      config: { command: "unused", enabled: false },
    }]);

    const registered = await control.snapshot();
    assert.deepEqual(registered.registered.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(registered.registered.callbackIds, [...callbackIds].sort());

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
    await control.cleanupStarted;
    for (const id of sessionRegistrationIds) {
      await control.resource("closing", "sessionRegistrations", id);
    }
    for (const id of callbackIds) {
      await control.resource("closing", "callbackIds", id);
    }
    const cleaning = await control.snapshot();
    assert.deepEqual(cleaning.closing.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(cleaning.closing.callbackIds, [...callbackIds].sort());
    await assertPending(shuttingDown, "session shutdown completed before cleanup inspection");
    await control.release("cleanupStarted");
    await shuttingDown;

    const beforeRetirement = await control.snapshot();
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
    for (const id of sessionRegistrationIds) {
      await control.resource("closed", "sessionRegistrations", id);
    }
    for (const id of callbackIds) {
      await control.resource("closed", "callbackIds", id);
    }
    const closed = await control.snapshot();
    assert.deepEqual(closed.registered.sessionRegistrations, []);
    assert.deepEqual(closed.closing.sessionRegistrations, []);
    assert.deepEqual(closed.closed.sessionRegistrations, sessionRegistrationIds);
    assert.deepEqual(closed.registered.callbackIds, []);
    assert.deepEqual(closed.closing.callbackIds, []);
    assert.deepEqual(closed.closed.callbackIds, [...callbackIds].sort());
  });
});

test("the current extension host exposes rejected mutation evidence", async (t) => {
  await withControl(t, "extension-host-rejection", async ({ control }) => {
    const extensionPath = fileURLToPath(
      new URL("../fixtures/lifecycle-extension.ts", import.meta.url),
    );
    const previous = process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL;
    process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL = control.environment.PI_CONFORMANCE_LIFECYCLE_CONTROL;
    t.after(() => {
      if (previous === undefined) delete process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL;
      else process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL = previous;
    });

    const host = new ExtensionHost();
    const preparing = host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        projectTrusted: true,
        extensionPaths: [extensionPath],
        mode: "print",
      },
    }));
    await control.candidatePrepared;
    await control.release("candidatePrepared");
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
      notify: () => {
        throw new Error("owner rejected lifecycle mutation");
      },
      request: async () => "null",
    });
    await control.mutationSubmitted;
    await control.release("mutationSubmitted");
    assert.deepEqual(await control.mutationResult, {
      outcome: "rejected",
      message: "owner rejected lifecycle mutation",
    });
    await assert.rejects(mutation, /owner rejected lifecycle mutation/);
  });
});
