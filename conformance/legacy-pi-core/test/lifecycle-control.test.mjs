import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { mkdtemp, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";

import {
  LIFECYCLE_BARRIER_NAMES,
  LIFECYCLE_RESOURCE_KINDS,
  connectLifecycleControl,
  createLifecycleControl,
} from "../fixtures/lifecycle-control.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import { loadExtensions } from "../../../legacy/pi/packages/coding-agent/src/core/extensions/loader.ts";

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

test("the lifecycle extension reaches runtime barriers without using product output", async (t) => {
  await withControl(t, "extension", async ({ control }) => {
    const extensionPath = fileURLToPath(
      new URL("../fixtures/lifecycle-extension.ts", import.meta.url),
    );
    const previous = process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL;
    process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL = control.environment.PI_CONFORMANCE_LIFECYCLE_CONTROL;
    t.after(() => {
      if (previous === undefined) delete process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL;
      else process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL = previous;
    });

    const loading = loadExtensions([extensionPath], process.cwd());
    await control.candidatePrepared;
    await control.release("candidatePrepared");
    const loaded = await loading;
    assert.deepEqual(loaded.errors, []);
    assert.equal(loaded.extensions.length, 1);
    const extension = loaded.extensions[0];

    const starting = extension.handlers.get("session_start")[0](
      { reason: "startup" },
      { sessionManager: { getSessionId: () => "extension-session" } },
    );
    await control.candidateActivated;
    await control.release("candidateActivated");
    await control.beforePublish;
    await control.release("beforePublish");
    await starting;

    const acquiring = extension.handlers.get("session_before_fork")[0]();
    await control.descendantAcquiring;
    await control.release("descendantAcquiring");
    await acquiring;

    const mutation = extension.commands.get("lifecycle-mutation").handler();
    await control.mutationSubmitted;
    await control.release("mutationSubmitted");
    await mutation;

    const registered = await control.snapshot();
    assert.deepEqual(registered.registered.sessionRegistrations, ["extension-session"]);
    assert.equal(registered.registered.callbackIds.length >= 4, true);

    await extension.handlers.get("session_shutdown")[0]();
    const closed = await control.snapshot();
    assert.deepEqual(closed.registered.sessionRegistrations, []);
    assert.deepEqual(closed.closing.sessionRegistrations, []);
    assert.deepEqual(closed.closed.sessionRegistrations, ["extension-session"]);
    assert.deepEqual(closed.registered.callbackIds, []);
    assert.deepEqual(closed.closing.callbackIds, []);
    assert.equal(closed.closed.callbackIds.length >= 4, true);
  });
});
