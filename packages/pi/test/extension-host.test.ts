import assert from 'node:assert/strict'
import { mkdtemp, mkdir, realpath, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { ExtensionHost } from '../src/runtime/extension-host.js'
import { isRecord, parseGenerationManifest, parseJson } from '../src/protocol/extension.js'
import { execCommand } from '../src/runtime/extension-runtime.js'
import type { NativeExtensionContext } from '../src/host/native-binding.js'

test('keeps session-only extensions in unified plugin registration order', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-unified-order-'))
  const first = join(root, 'session.ts')
  const second = join(root, 'agent.ts')
  await writeFile(first, 'export default (pi: any) => { pi.on("session_start", () => {}); }')
  await writeFile(second, 'export default (pi: any) => { pi.on("agent_start", () => {}); }')
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [first, second], mode: 'print' },
  })))
  assert.equal(manifest.agentPlugins.length, 2)
  assert.equal(manifest.agentPlugins[0]?.id, manifest.sessionPlugins[0]?.id)
  assert.equal(manifest.agentPlugins[1]?.hooks[0]?.name, 'agent_start')
})

test('keeps the first tool when extensions register the same name', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-duplicate-tools-'))
  const first = join(root, 'first.ts')
  const second = join(root, 'second.ts')
  const extension = (description: string) => `
    export default function (pi: any) {
      pi.registerTool({
        name: "shared",
        description: ${JSON.stringify(description)},
        parameters: { type: "object" },
        execute: async () => ({ content: [{ type: "text", text: ${JSON.stringify(description)} }] })
      });
    }
  `
  await writeFile(first, extension('first'))
  await writeFile(second, extension('second'))

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [first, second], mode: 'print' },
  })))
  const tools = manifest.agentPlugins.flatMap(plugin => plugin.tools)
  assert.deepEqual(tools.map(tool => [tool.name, tool.description]), [['shared', 'first']])

  const tool = tools[0]
  assert.ok(tool)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'duplicate-tool',
      generationId: manifest.generationId,
      callbackId: tool.callbackId,
      kind: 'tool',
      payload: { input: {}, context: { toolCallId: 'call-1' } },
    },
  })))
  assert.deepEqual(result, {
    content: [{ type: 'text', text: 'first' }],
    isError: false,
    terminate: false,
  })
})

test('preserves registered tool namespace aliases and optional omissions', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-tool-namespaces-'))
  const extension = join(root, 'extension.ts')
  await writeFile(extension, `export default (pi: any) => {
    for (const [name, namespace] of [
      ['full', { name: 'docs', aliases: ['dev-radius'], description: '', instructions: 'Read the guide.' }],
      ['minimal', { name: 'minimal' }], ['plain', undefined],
    ]) pi.registerTool({ name, namespace, parameters: {type:'object'}, execute: async () => ({content:[]}) });
  }`)
  const manifest = parseGenerationManifest(await new ExtensionHost().dispatch(JSON.stringify({
    type: 'prepareGeneration', request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const tools = manifest.agentPlugins.flatMap(plugin => plugin.tools)
  assert.deepEqual(tools[0]?.namespace, { name: 'docs', aliases: ['dev-radius'], description: '', instructions: 'Read the guide.' })
  assert.deepEqual(tools[1]?.namespace, { name: 'minimal' })
  assert.equal(Object.hasOwn(tools[2]!, 'namespace'), false)
})

test('suffixes duplicate command invocation names in extension order', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-duplicate-commands-'))
  const first = join(root, 'first.ts')
  const second = join(root, 'second.ts')
  const extension = (description: string) => `
    export default function (pi: any) {
      pi.registerCommand("shared", {
        description: ${JSON.stringify(description)},
        handler: () => ({ action: "transform", text: ${JSON.stringify(description)} })
      });
    }
  `
  await writeFile(first, extension('first'))
  await writeFile(second, extension('second'))

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [first, second], mode: 'print' },
  })))
  const commands = manifest.agentPlugins.flatMap(plugin => plugin.commands)
  assert.deepEqual(commands.map(command => command.sourceInfo), [first, second].map(path => ({
    path,
    source: 'local',
    scope: 'temporary',
    origin: 'top-level',
    baseDir: root,
  })))
  assert.deepEqual(
    commands.map(command => [command.name, command.invocationName, command.description]),
    [
      ['shared', 'shared:1', 'first'],
      ['shared', 'shared:2', 'second'],
    ],
  )

  for (const command of commands) {
    const result = parseJson(await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        invocationId: command.invocationName,
        generationId: manifest.generationId,
        callbackId: command.callbackId,
        kind: 'command',
        payload: { arguments: '', context: {} },
      },
    }))) as { text: string }
    assert.equal(result.text, command.description)
  }
})

test('uses the last same-extension tool and command registrations', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-reregister-tool-'))
  const extension = join(root, 'extension.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      for (const description of ["first", "second"]) {
        pi.registerTool({
          name: "shared",
          description,
          parameters: { type: "object" },
          execute: async () => ({ content: [{ type: "text", text: description }] })
        });
        pi.registerCommand("shared-command", {
          description,
          handler: () => ({ action: "transform", text: description })
        });
      }
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  assert.deepEqual(
    manifest.agentPlugins[0]?.tools.map(tool => [tool.name, tool.description]),
    [['shared', 'second']],
  )
  assert.deepEqual(
    manifest.agentPlugins[0]?.commands.map(command => [command.name, command.invocationName, command.description]),
    [['shared-command', 'shared-command', 'second']],
  )
})

test('pi.on self-removal applies after the current hook snapshot', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-hook-unsubscribe-'))
  const extension = join(root, 'extension.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      const calls: string[] = [];
      const stopA = pi.on("agent_end", () => {
        calls.push("A");
        stopA();
      });
      pi.on("agent_end", () => { calls.push("B"); });
      pi.registerCommand("read", {
        handler: () => ({ action: "transform", text: JSON.stringify(calls) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const emit = async (invocationId: string) => {
    const snapshot = parseJson(await host.dispatch(JSON.stringify({
      type: 'snapshotHooks',
      generationId: manifest.generationId,
      hook: 'agent_end',
    }))) as { callbacks: { pluginId: string; callbackId: string }[] }
    return parseJson(await host.dispatch(JSON.stringify({
      type: 'invokeHookBatch',
      invocation: {
        invocationId,
        generationId: manifest.generationId,
        hook: 'agent_end',
        callbacks: snapshot.callbacks.map(callback => ({
          callbackId: callback.callbackId,
          context: { pluginId: callback.pluginId },
        })),
        event: { type: 'agent_end', messages: [] },
      },
    })))
  }

  assert.deepEqual(await emit('first'), { errors: [] })
  assert.deepEqual(await emit('second'), { errors: [] })

  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'read', generationId: manifest.generationId,
      callbackId: command.callbackId, kind: 'command', payload: { arguments: '', context: {} },
    },
  }))) as { text: string }
  assert.deepEqual(JSON.parse(result.text), ['A', 'B', 'B'])
})

test('pi.on removes duplicate handler registrations independently', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-hook-duplicates-'))
  const extension = join(root, 'extension.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      const calls: string[] = [];
      const shared = () => { calls.push("shared"); };
      const stops = [
        pi.on("agent_end", shared),
        pi.on("agent_end", () => { calls.push("B"); }),
        pi.on("agent_end", shared),
      ];
      pi.registerCommand("stop", { handler: (index: string) => { stops[Number(index)](); } });
      pi.registerCommand("read", {
        handler: () => ({ action: "transform", text: JSON.stringify(calls) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const commands = Object.fromEntries(
    manifest.agentPlugins[0]?.commands.map(command => [command.name, command]) ?? [],
  )
  const invokeCommand = async (name: string, arguments_: string) => {
    const command = commands[name]
    assert.ok(command)
    return parseJson(await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        invocationId: `${name}-${arguments_}`, generationId: manifest.generationId,
        callbackId: command.callbackId, kind: 'command', payload: { arguments: arguments_, context: {} },
      },
    }))) as { text?: string }
  }
  const emit = async (invocationId: string) => {
    const snapshot = parseJson(await host.dispatch(JSON.stringify({
      type: 'snapshotHooks', generationId: manifest.generationId, hook: 'agent_end',
    }))) as { callbacks: { pluginId: string; callbackId: string }[] }
    await host.dispatch(JSON.stringify({
      type: 'invokeHookBatch',
      invocation: {
        invocationId, generationId: manifest.generationId, hook: 'agent_end',
        callbacks: snapshot.callbacks.map(callback => ({ callbackId: callback.callbackId, context: { pluginId: callback.pluginId } })),
        event: { type: 'agent_end', messages: [] },
      },
    }))
    return snapshot.callbacks.length
  }

  await invokeCommand('stop', '2')
  await invokeCommand('stop', '2')
  assert.equal(await emit('first'), 2)
  await invokeCommand('stop', '0')
  assert.equal(await emit('second'), 1)
  await invokeCommand('stop', '1')
  assert.equal(await emit('third'), 0)
  const result = await invokeCommand('read', '')
  assert.deepEqual(JSON.parse(result.text ?? 'null'), ['shared', 'B', 'B'])
})

test('pi.on defers removals and additions until the next hook snapshot', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-hook-snapshot-'))
  const extension = join(root, 'extension.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      const calls: string[] = [];
      let added = false;
      pi.on("agent_end", () => {
        calls.push("A");
        stopB();
        if (!added) {
          added = true;
          pi.on("agent_end", () => { calls.push("C"); });
        }
      });
      const stopB = pi.on("agent_end", () => { calls.push("B"); });
      pi.registerCommand("read", {
        handler: () => ({ action: "transform", text: JSON.stringify(calls) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const emit = async (invocationId: string) => {
    const snapshot = parseJson(await host.dispatch(JSON.stringify({
      type: 'snapshotHooks', generationId: manifest.generationId, hook: 'agent_end',
    }))) as { callbacks: { pluginId: string; callbackId: string }[] }
    await host.dispatch(JSON.stringify({
      type: 'invokeHookBatch',
      invocation: {
        invocationId, generationId: manifest.generationId, hook: 'agent_end',
        callbacks: snapshot.callbacks.map(callback => ({ callbackId: callback.callbackId, context: { pluginId: callback.pluginId } })),
        event: { type: 'agent_end', messages: [] },
      },
    }))
  }

  await emit('first')
  await emit('second')
  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'read', generationId: manifest.generationId,
      callbackId: command.callbackId, kind: 'command', payload: { arguments: '', context: {} },
    },
  }))) as { text: string }
  assert.deepEqual(JSON.parse(result.text), ['A', 'B', 'A', 'C'])
})

test('pi.on uses a fresh hook snapshot for nested dispatch', async t => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-hook-nested-'))
  const extension = join(root, 'extension.ts')
  const emitKey = '__piRsNestedHookEmit'
  delete (globalThis as Record<string, unknown>)[emitKey]
  t.after(() => { delete (globalThis as Record<string, unknown>)[emitKey] })
  await writeFile(extension, `
    export default function (pi: any) {
      const calls: string[] = [];
      const stopA = pi.on("agent_end", async () => {
        calls.push("A");
        stopA();
        stopB();
        pi.on("agent_end", () => { calls.push("C"); });
        await globalThis.${emitKey}();
      });
      const stopB = pi.on("agent_end", () => { calls.push("B"); });
      pi.registerCommand("read", {
        handler: () => ({ action: "transform", text: JSON.stringify(calls) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  let nextInvocation = 0
  const emit = async () => {
    const snapshot = parseJson(await host.dispatch(JSON.stringify({
      type: 'snapshotHooks', generationId: manifest.generationId, hook: 'agent_end',
    }))) as { callbacks: { pluginId: string; callbackId: string }[] }
    await host.dispatch(JSON.stringify({
      type: 'invokeHookBatch',
      invocation: {
        invocationId: `nested-${nextInvocation++}`,
        generationId: manifest.generationId,
        hook: 'agent_end',
        callbacks: snapshot.callbacks.map(callback => ({ callbackId: callback.callbackId, context: { pluginId: callback.pluginId } })),
        event: { type: 'agent_end', messages: [] },
      },
    }))
  }
  ;(globalThis as Record<string, unknown>)[emitKey] = emit

  await emit()
  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'read', generationId: manifest.generationId,
      callbackId: command.callbackId, kind: 'command', payload: { arguments: '', context: {} },
    },
  }))) as { text: string }
  assert.deepEqual(JSON.parse(result.text), ['A', 'C', 'B'])
})

test('exposes the resolved generation agent directory during extension loading and callbacks', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-agent-dir-'))
  const agentDir = join(root, 'agent')
  const extension = join(root, 'agent-dir.ts')
  await writeFile(extension, `
    import { getAgentDir } from "@earendil-works/pi-coding-agent";
    const loadedAgentDir = getAgentDir();
    export default function (pi: any) {
      pi.registerCommand("agent-dir", {
        handler: () => ({ action: "transform", text: JSON.stringify({ loadedAgentDir, callbackAgentDir: getAgentDir() }) })
      });
    }
  `)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, agentDir, extensionPaths: [extension], mode: 'print' },
  })))
  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'agent-dir', generationId: manifest.generationId,
      callbackId: command.callbackId, kind: 'command', payload: { arguments: '', context: {} },
    },
  }))) as { text: string }
  assert.deepEqual(JSON.parse(result.text), { loadedAgentDir: agentDir, callbackAgentDir: agentDir })
})

test("accepts the resolved agent directory and rejects malformed host operations before dispatch", async () => {
  const host = new ExtensionHost();
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: "prepareGeneration",
    request: {
      cwd: "/workspace",
      projectTrusted: true,
      extensionPaths: [],
      mode: "print",
      agentDir: "/resolved-agent",
    },
  })));
  assert.equal(manifest.generationId, "js-1");
  await assert.rejects(
    host.dispatch(JSON.stringify({ type: "retireGeneration", generation_id: "legacy-shape" })),
    /at generationId/,
  );
  await assert.rejects(
    host.dispatch(JSON.stringify({ type: "invoke", invocation: { kind: "unknown" } })),
    /at invocation\.kind/,
  );
  await assert.rejects(
    host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        cwd: "/workspace",
        projectTrusted: true,
        extensionPaths: [],
        mode: "print",
        explicitPaths: ["/legacy-node-discovery"],
      },
    })),
    /Unrecognized key: "explicitPaths"/,
  );
});

test('preserves provider thinking levels through lazy stream snapshots', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-provider-thinking-'))
  const extension = join(root, 'thinking.ts')
  await writeFile(extension, `export default (pi: any) => {
    const events: any[] = [];
    pi.on('message_update', (event: any) => { events.push(event); });
    pi.registerCommand('levels', { handler: () => ({ action: 'transform', text: JSON.stringify(events.map(event => event.message.providerThinkingLevel)) }) });
  }`)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration', request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const plugin = manifest.agentPlugins[0]
  assert.ok(plugin?.hooks[0] && plugin.commands[0])
  const update = (value: object, initialMessage?: object) => host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch', invocation: {
      invocationId: 'thinking-update', generationId: manifest.generationId, streamId: 'thinking',
      callbacks: [{ callbackId: plugin.hooks[0]!.callbackId, context: {} }], update: value, initialMessage,
    },
  }))
  await update({ type: 'textStart', contentIndex: 0 }, {
    role: 'assistant', providerThinkingLevel: 'high', content: [{ type: 'text', text: '' }],
  })
  await update({ type: 'textDelta', contentIndex: 0, delta: 'first' })
  await update({ type: 'start', metadata: { provider: 'openai', model: 'model', api: 'openai-responses', timestamp: 1, providerThinkingLevel: 'low' } })
  await update({ type: 'textDelta', contentIndex: 0, delta: 'second' })
  const result = parseJson(await host.dispatch(JSON.stringify({ type: 'invoke', invocation: {
    invocationId: 'read-levels', generationId: manifest.generationId, callbackId: plugin.commands[0].callbackId,
    kind: 'command', payload: { context: {}, arguments: '' },
  } }))) as { text: string }
  assert.deepEqual(JSON.parse(result.text), ['high', 'high', 'low', 'low'])
  await host.dispatch(JSON.stringify({ type: 'retireGeneration', generationId: manifest.generationId }))
})

test('keeps unread stream events lazy and stable across later updates', async (t) => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-lazy-stream-'))
  const extension = join(root, 'retained.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      const events: any[] = [];
      pi.on("message_update", (event: any) => { events.push(event); });
      for (let i = 0; i < 3; i++) pi.on("message_update", () => {});
      pi.registerCommand("read-events", {
        handler: () => ({ action: "transform", text: JSON.stringify(events.map(event => {
          const message = event.message;
          const partial = event.assistantMessageEvent.partial ?? event.assistantMessageEvent.message;
          return { message, shared: message.content === partial.content, stable: message === event.message };
        })) })
      });
    }
  `)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const plugin = manifest.agentPlugins[0]
  assert.ok(plugin)
  const callbacks = plugin.hooks.map(hook => ({ callbackId: hook.callbackId, context: { cwd: root } }))
  const clone = structuredClone
  let snapshots = 0
  t.mock.method(globalThis, 'structuredClone', (value: unknown) => {
    if (isRecord(value) && value.role === 'assistant') snapshots++
    return clone(value)
  })
  const update = async (value: object, initialMessage?: object): Promise<void> => {
    assert.deepEqual(parseJson(await host.dispatch(JSON.stringify({
      type: 'invokeStreamHookBatch',
      invocation: {
        invocationId: 'stream-update', generationId: manifest.generationId,
        callbacks, streamId: 'retained', update: value, initialMessage,
      },
    }))), { errors: [] })
  }
  const metadata = { responseModel: null, responseId: null, diagnostics: null, deferred: null, rawStopReason: null, endTurn: null }
  await update({ type: 'metadata', patch: metadata }, {
    role: 'assistant', responseId: 'original', stopReason: 'pending',
    content: [{ type: 'text', text: 'start' }],
  })
  for (let i = 0; i < 8; i++) await update({ type: 'textDelta', contentIndex: 0, delta: String(i) })
  const observedUsage = { input: 7, output: 2, totalTokens: 9, cost: { totalFromProvider: false } }
  await update({ type: 'metadata', patch: { ...metadata, responseId: 'new', usage: observedUsage } })
  await update({ type: 'textEnd', contentIndex: 0, textSignature: 'signed' })
  await update({ type: 'toolCallStart', contentIndex: 1, id: 'call', name: 'read' })
  await update({ type: 'toolCallDelta', contentIndex: 1, argumentsDelta: '{"id":1}' })
  await update({ type: 'toolCallEnd', contentIndex: 1, thoughtSignature: null })
  await update({ type: 'done', reason: 'toolUse', usage: { totalTokens: 2 } })
  assert.equal(snapshots, 0, 'callbacks which retain events without reading messages must stay lazy')

  const command = plugin.commands[0]
  assert.ok(command)
  const read = async (): Promise<{ message: Record<string, unknown>; shared: boolean; stable: boolean }[]> => {
    const result = parseJson(await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        invocationId: 'read-events', generationId: manifest.generationId,
        callbackId: command.callbackId, kind: 'command', payload: { context: {}, arguments: '' },
      },
    }))) as { text: string }
    return JSON.parse(result.text)
  }
  const events = await read()
  assert.equal(events.length, 13)
  assert.ok(events.every(event => event.shared && event.stable))
  for (let i = 0; i < 8; i++) {
    assert.deepEqual(events[i]?.message, {
      role: 'assistant', responseId: 'original', stopReason: 'pending',
      content: [{ type: 'text', text: `start${'01234567'.slice(0, i + 1)}` }],
    })
  }
  assert.deepEqual(events[8]?.message.usage, observedUsage, 'usage patches reach later snapshots, never prior retained events')
  assert.deepEqual(events[9]?.message.content, [
    { type: 'text', text: 'start01234567', textSignature: 'signed' },
    { type: 'toolCall', id: 'call', name: 'read', arguments: null },
  ])
  assert.deepEqual(events[12]?.message, {
    role: 'assistant', responseId: 'new', stopReason: 'toolUse', usage: { totalTokens: 2 },
    content: [
      { type: 'text', text: 'start01234567', textSignature: 'signed' },
      { type: 'toolCall', id: 'call', name: 'read', arguments: { id: 1 } },
    ],
  })
  assert.equal(snapshots, events.length, 'first reads materialize each batch exactly once')
  assert.deepEqual(await read(), events)
  assert.equal(snapshots, events.length, 'repeated reads reuse the materialized snapshot')
})

test('batches stream hooks over chunked state and shares one lazy message snapshot', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-hook-batch-'))
  const first = join(root, 'first.ts')
  const second = join(root, 'second.ts')
  await writeFile(first, `
    export default function (pi: any) {
      pi.on("message_update", (event: any) => {
        event.order = ["first"];
        event.canonicalBeforeMutation = event.message.content[0].text;
        event.message.content[0].text = "mutated-by-first";
        throw new Error("first observer failed");
      });
    }
  `)
  await writeFile(second, `
    export default function (pi: any) {
      let observed: unknown = null;
      pi.on("message_update", (event: any, ctx: any) => {
        event.order.push("second");
        observed = {
          order: event.order,
          canonicalBeforeMutation: event.canonicalBeforeMutation,
          text: event.message.content[0].text,
          sameNestedContent: event.message.content === event.assistantMessageEvent.partial.content,
          distinctTopLevelMessage: event.message !== event.assistantMessageEvent.partial,
          cwd: ctx.cwd,
        };
      });
      pi.registerCommand("read-observed", {
        handler: () => ({ action: "transform", text: JSON.stringify(observed) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [first, second],
      mode: 'print',
      cwd: root,
      flagValues: {},
    },
  })))
  const firstHook = manifest.agentPlugins[0]?.hooks[0]
  const secondHook = manifest.agentPlugins[1]?.hooks[0]
  assert.ok(firstHook)
  assert.ok(secondHook)

  await host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'message-update-batch',
      generationId: manifest.generationId,
      callbacks: [
        { callbackId: firstHook.callbackId, context: { cwd: join(root, 'first-context') } },
        { callbackId: secondHook.callbackId, context: { cwd: join(root, 'second-context') } },
      ],
      streamId: 'stream-1',
      initialMessage: {
        role: 'assistant',
        content: [{ type: 'text', text: 'cumulative' }],
      },
      update: { type: 'textDelta', contentIndex: 0, delta: 'delta' },
    },
  }))
  const batchResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'message-update-batch-2',
      generationId: manifest.generationId,
      callbacks: [
        { callbackId: firstHook.callbackId, context: { cwd: join(root, 'first-context') } },
        { callbackId: secondHook.callbackId, context: { cwd: join(root, 'second-context') } },
      ],
      streamId: 'stream-1',
      update: { type: 'textDelta', contentIndex: 0, delta: '-next' },
    },
  })))
  assert.deepEqual(batchResult, {
    errors: [{ callbackId: firstHook.callbackId, message: 'first observer failed' }],
  })

  const command = manifest.agentPlugins[1]?.commands[0]
  assert.ok(command)
  const commandResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'read-observed',
      generationId: manifest.generationId,
      callbackId: command.callbackId,
      kind: 'command',
      payload: { context: { cwd: root }, arguments: '' },
    },
  }))) as { text: string }
  assert.deepEqual(JSON.parse(commandResult.text), {
    order: ['first', 'second'],
    canonicalBeforeMutation: 'cumulative-next',
    text: 'mutated-by-first',
    sameNestedContent: true,
    distinctTopLevelMessage: true,
    cwd: join(root, 'second-context'),
  })
})

test('stream hooks apply metadata and tool chunks before lazy terminal projection', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-stream-state-'))
  const extension = join(root, 'stream.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      const observed: unknown[] = [];
      pi.on("message_update", (event: any) => {
        const type = event.assistantMessageEvent.type;
        if (type === "toolcall_end") {
          observed.push({ type, arguments: event.assistantMessageEvent.toolCall.arguments });
        } else if (type === "done") {
          observed.push({
            type,
            responseId: event.message.responseId,
            stopReason: event.message.stopReason,
          });
        } else {
          observed.push({ type });
        }
      });
      pi.registerCommand("read-stream", {
        handler: () => ({ action: "transform", text: JSON.stringify(observed) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
      cwd: root,
      flagValues: {},
    },
  })))
  const hook = manifest.agentPlugins[0]?.hooks[0]
  assert.ok(hook)
  const callbacks = [{ callbackId: hook.callbackId, context: { cwd: root } }]
  const generationId = manifest.generationId
  const streamId = 'tool-stream'

  await host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'metadata', generationId, callbacks, streamId,
      initialMessage: {
        content: [], api: 'test', provider: 'test', model: 'test', responseId: 'response-1',
        usage: {}, stopReason: 'pending', timestamp: 0,
      },
      update: {
        type: 'metadata',
        patch: {
          responseModel: null, responseId: 'response-1', diagnostics: null,
          deferred: null, rawStopReason: null, endTurn: null,
        },
      },
    },
  }))
  await host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'tool-start', generationId, callbacks, streamId,
      update: { type: 'toolCallStart', contentIndex: 0, id: 'call-1', name: 'read' },
    },
  }))
  for (const [index, argumentsDelta] of ['{"path":', '"README.md"}'].entries()) {
    await host.dispatch(JSON.stringify({
      type: 'invokeStreamHookBatch',
      invocation: {
        invocationId: `tool-delta-${index}`, generationId, callbacks, streamId,
        update: { type: 'toolCallDelta', contentIndex: 0, argumentsDelta },
      },
    }))
  }
  await host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'tool-end', generationId, callbacks, streamId,
      update: { type: 'toolCallEnd', contentIndex: 0, thoughtSignature: null },
    },
  }))
  await host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'done', generationId, callbacks, streamId,
      update: { type: 'done', reason: 'toolUse', usage: { totalTokens: 3 } },
    },
  }))

  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const commandResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'read-stream', generationId, callbackId: command.callbackId,
      kind: 'command', payload: { context: { cwd: root }, arguments: '' },
    },
  }))) as { text: string }
  assert.deepEqual(JSON.parse(commandResult.text), [
    { type: 'toolcall_start' },
    { type: 'toolcall_delta' },
    { type: 'toolcall_delta' },
    { type: 'toolcall_end', arguments: { path: 'README.md' } },
    { type: 'done', responseId: 'response-1', stopReason: 'toolUse' },
  ])
  await assert.rejects(host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId: 'after-done', generationId, callbacks, streamId,
      update: { type: 'textStart', contentIndex: 0 },
    },
  })), /has no initial message/)
})

test('cancelling an observer batch aborts the active hook and skips later callbacks', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-hook-batch-cancel-'))
  const first = join(root, 'first.ts')
  const second = join(root, 'second.ts')
  await writeFile(first, `
    export default function (pi: any) {
      pi.on("message_update", async (_event: any, ctx: any) => {
        ctx.sessionManager.appendSessionInfo("batch-started");
        await new Promise<void>(resolve => {
          if (ctx.signal.aborted) resolve();
          else ctx.signal.addEventListener("abort", () => resolve(), { once: true });
        });
      });
    }
  `)
  await writeFile(second, `
    export default function (pi: any) {
      let calls = 0;
      pi.on("message_update", () => { calls += 1; });
      pi.registerCommand("read-calls", {
        handler: () => ({ action: "transform", text: String(calls) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [first, second],
      mode: 'print',
      cwd: root,
      flagValues: {},
    },
  })))
  const firstHook = manifest.agentPlugins[0]?.hooks[0]
  const secondHook = manifest.agentPlugins[1]?.hooks[0]
  assert.ok(firstHook)
  assert.ok(secondHook)

  let markStarted: (() => void) | undefined
  const started = new Promise<void>(resolve => { markStarted = resolve })
  const invocationId = 'cancelled-message-update-batch'
  const pending = host.dispatch(JSON.stringify({
    type: 'invokeStreamHookBatch',
    invocation: {
      invocationId,
      generationId: manifest.generationId,
      callbacks: [
        { callbackId: firstHook.callbackId, context: { cwd: root } },
        { callbackId: secondHook.callbackId, context: { cwd: root } },
      ],
      streamId: 'stream-cancel',
      initialMessage: { role: 'assistant', content: [{ type: 'text', text: '' }] },
      update: { type: 'textStart', contentIndex: 0 },
    },
  }), {
    query: () => 'null',
    notify: rawOperation => {
      const operation = parseJson(rawOperation) as { type?: string; name?: string }
      if (operation.type === 'setSessionName' && operation.name === 'batch-started') markStarted?.()
    },
    request: async () => 'null',
  })
  await started
  await host.dispatch(JSON.stringify({ type: 'cancel', invocationId }))
  assert.deepEqual(parseJson(await pending), { errors: [] })

  const command = manifest.agentPlugins[1]?.commands[0]
  assert.ok(command)
  const commandResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'read-calls',
      generationId: manifest.generationId,
      callbackId: command.callbackId,
      kind: 'command',
      payload: { context: { cwd: root }, arguments: '' },
    },
  }))) as { text: string }
  assert.equal(commandResult.text, '0')
})

test('pi.exec reports timeout and pre-aborted process termination', async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'pi-rs-js-exec-')))
  const timedOut = await execCommand(
    process.execPath,
    ['-e', 'setInterval(() => {}, 1000)'],
    root,
    { timeout: 20 },
  )
  assert.equal(timedOut.killed, true)
  assert.equal(timedOut.stdout, '')

  const controller = new AbortController()
  controller.abort()
  const aborted = await execCommand(
    process.execPath,
    ['-e', 'setInterval(() => {}, 1000)'],
    root,
    { signal: controller.signal },
  )
  assert.equal(aborted.killed, true)
  assert.equal(aborted.stdout, '')
})

test('extension flags accept Pi value forms, keep the first registration, and reject unknown names', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-flags-'))
  const first = join(root, 'first.ts')
  const second = join(root, 'second.ts')
  await writeFile(first, `
    export default function (pi: any) {
      pi.registerFlag("shared", { type: "string", default: "first" });
      pi.registerCommand("first-flag", {
        handler: () => ({ action: "transform", text: String(pi.getFlag("shared")) })
      });
    }
  `)
  await writeFile(second, `
    export default function (pi: any) {
      pi.registerFlag("shared", { type: "boolean", default: false });
      pi.registerCommand("second-flag", {
        handler: () => ({ action: "transform", text: String(pi.getFlag("shared")) })
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [first, second],
      mode: 'print',
      cwd: root,
      flagValues: { shared: 'command-line' },
    },
  })))
  assert.deepEqual(manifest.diagnostics, [])
  for (const plugin of manifest.agentPlugins) {
    const command = plugin.commands[0]
    assert.ok(command)
    const result = parseJson(await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        invocationId: command.name,
        generationId: manifest.generationId,
        callbackId: command.callbackId,
        kind: 'command',
        payload: { context: { cwd: root }, arguments: '' },
      },
    }))) as { text: string }
    assert.equal(result.text, 'command-line')
  }

  await assert.rejects(
    host.dispatch(JSON.stringify({
      type: 'prepareGeneration',
      request: {
        projectTrusted: true,
        extensionPaths: [first],
        mode: 'print',
        cwd: root,
        flagValues: { missing: true },
      },
    })),
    /Unknown JavaScript extension flag: --missing/,
  )
})

test('runs non-UI extension actions and streams prepared tool updates through the native seam', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-core-actions-'))
  const extension = join(root, 'core-actions.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      pi.registerFlag("fixture-mode", { type: "string", default: "safe" });
      pi.registerTool({
        name: "prepared-tool",
        description: "Exercises preparation and updates",
        parameters: { type: "object", properties: { value: { type: "string" } } },
        prepareArguments(input: any) {
          return { ...input, value: String(input.value).toUpperCase() };
        },
        async execute(_id: string, input: any, _signal: AbortSignal, update: any) {
          update({
            content: [{ type: "text", text: "working:" + input.value }],
            details: { phase: 1 }
          });
          return { content: [{ type: "text", text: "done:" + input.value }] };
        }
      });
      pi.registerCommand("core-actions", {
        async handler() {
          pi.sendMessage({ customType: "fixture", content: "context" }, { triggerTurn: false });
          pi.sendUserMessage("continue", { deliverAs: "followUp" });
          pi.appendEntry("fixture-state", { count: 1 });
          pi.setSessionName("Core actions");
          pi.setLabel("entry-1", "checkpoint");
          pi.setActiveTools(["prepared-tool"]);
          pi.setThinkingLevel("high");
          const selected = await pi.setModel({ provider: "scripted", id: "model-1" });
          const executed = await pi.exec(process.execPath, ["-e", "process.stdout.write(process.cwd())"]);
          return {
            action: "transform",
            text: JSON.stringify({
              flag: pi.getFlag("fixture-mode"),
              sessionName: pi.getSessionName(),
              activeTools: pi.getActiveTools(),
              tools: pi.getAllTools(),
              commands: pi.getCommands(),
              thinking: pi.getThinkingLevel(),
              selected,
              executed
            })
          };
        }
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
      cwd: root,
      flagValues: { 'fixture-mode': 'fast' },
    },
  })))
  assert.deepEqual(manifest.diagnostics, [])

  const notifications: Record<string, unknown>[] = []
  const requests: Record<string, unknown>[] = []
  const updates: Record<string, unknown>[] = []
  const nativeContext: NativeExtensionContext = {
    query(operation) {
      const { type } = parseJson(operation) as { type: string }
      const values: Record<string, unknown> = {
        sessionName: 'Native session',
        activeTools: ['read'],
        allTools: [{ name: 'read' }],
        commands: [{ name: 'help' }],
        thinkingLevel: 'medium',
      }
      return JSON.stringify(values[type] ?? null)
    },
    notify(operation) { notifications.push(parseJson(operation) as Record<string, unknown>) },
    async request(operation) {
      requests.push(parseJson(operation) as Record<string, unknown>)
      return 'true'
    },
    update(result) { updates.push(parseJson(result) as Record<string, unknown>) },
  }

  const tool = manifest.agentPlugins[0]?.tools[0]
  assert.ok(tool)
  assert.ok(tool.prepareCallbackId)
  const preparedInput = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'prepare-tool', generationId: manifest.generationId,
      callbackId: tool.prepareCallbackId, kind: 'toolPrepareArguments',
      payload: { input: { value: 'hello' } },
    },
  }), nativeContext))
  assert.deepEqual(preparedInput, { value: 'HELLO' })
  const toolResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'prepared-tool', generationId: manifest.generationId,
      callbackId: tool.callbackId, kind: 'tool',
      payload: { context: { cwd: root, toolCallId: 'call-1' }, input: preparedInput },
    },
  }), nativeContext))
  assert.deepEqual(toolResult, {
    content: [{ type: 'text', text: 'done:HELLO' }],
    isError: false,
    terminate: false,
  })
  assert.deepEqual(updates, [{
    content: [{ type: 'text', text: 'working:HELLO' }],
    details: { phase: 1 },
  }])

  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const commandResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'core-actions', generationId: manifest.generationId,
      callbackId: command.callbackId, kind: 'command',
      payload: { context: { cwd: root }, arguments: '' },
    },
  }), nativeContext)) as { action: string; text: string }
  assert.equal(commandResult.action, 'transform')
  assert.deepEqual(JSON.parse(commandResult.text), {
    flag: 'fast',
    sessionName: 'Native session',
    activeTools: ['read'],
    tools: [{ name: 'read' }],
    commands: [{ name: 'help' }],
    thinking: 'medium',
    selected: true,
    executed: { stdout: await realpath(root), stderr: '', code: 0, killed: false },
  })
  assert.deepEqual(notifications.map(operation => operation.type), [
    'sendMessage', 'sendUserMessage', 'appendEntry', 'setSessionName',
    'setLabel', 'setActiveTools', 'setThinkingLevel',
  ])
  assert.deepEqual(requests, [{ type: 'setModel', provider: 'scripted', modelId: 'model-1' }])
})

test('loads a TypeScript Pi tool and retires its callback generation', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-'))
  const extensionDirectory = join(root, '.pi/extensions')
  await mkdir(extensionDirectory, { recursive: true })
  await writeFile(
    join(extensionDirectory, 'hello.ts'),
    `
      import { CONFIG_DIR_NAME, defineTool } from "@earendil-works/pi-coding-agent";

      interface TestExtensionApi {
        registerTool(definition: unknown): void;
        registerCommand(name: string, options: unknown): void;
        on(event: string, handler: unknown): void;
      }
      interface TestExtensionContext {
        mode: string;
        signal: AbortSignal;
        isProjectTrusted(): boolean;
      }

      export default function (pi: TestExtensionApi) {
        pi.registerTool(defineTool({
          name: "hello",
          label: "Hello",
          description: "Say hello from " + CONFIG_DIR_NAME,
          parameters: {
            type: "object",
            properties: { name: { type: "string" } },
            required: ["name"]
          },
          promptSnippet: "Say hello",
          promptGuidelines: ["Use hello for greetings."],
          executionMode: "sequential",
          async execute(_id: string, input: { name: string }, _signal: AbortSignal, _update: unknown, ctx: TestExtensionContext) {
            return {
              content: [{ type: "text", text: "Hello " + input.name }],
              details: {
                mode: ctx.mode,
                projectTrusted: ctx.isProjectTrusted(),
                hasSignal: ctx.signal instanceof AbortSignal
              }
            };
          }
        }));
        pi.registerCommand("echo", {
          description: "Echo into the model",
          handler: async (args: string) => ({ action: "transform", text: args })
        });
        pi.on("input", (event: { text: string }) => ({
          action: "transform",
          text: event.text + "!"
        }));
        pi.on("before_provider_request", (event: { payload: Record<string, unknown> }) => ({
          ...event.payload,
          fromJavaScript: true
        }));
        pi.on("session_start", () => undefined);
      }
    `,
  )

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(
    await host.dispatch(
      JSON.stringify({
        type: 'prepareGeneration',
        request: {
          projectTrusted: true,
          extensionPaths: [join(extensionDirectory, 'hello.ts')],
          mode: 'tui',
        },
      }),
    ),
  )
  const agentPlugin = manifest.agentPlugins[0]
  const providerPlugin = manifest.providerPlugins[0]
  const sessionPlugin = manifest.sessionPlugins[0]
  assert.ok(agentPlugin)
  assert.ok(providerPlugin)
  assert.ok(sessionPlugin)
  const tool = agentPlugin.tools[0]
  const inputHook = agentPlugin.hooks[0]
  assert.ok(tool)
  assert.ok(inputHook)
  assert.equal(agentPlugin.commands[0]?.name, 'echo')
  assert.equal(inputHook.name, 'input')
  assert.equal(providerPlugin.hooks[0]?.name, 'before_provider_request')
  assert.equal(sessionPlugin.hooks[0]?.name, 'session_start')
  assert.equal(tool.executionMode, 'sequential')
  assert.equal(tool.promptSnippet, 'Say hello')
  const invocation = {
    invocationId: 'invocation-1',
    generationId: manifest.generationId,
    callbackId: tool.callbackId,
    kind: 'tool',
    payload: {
      context: { cwd: root, toolCallId: 'call-1' },
      input: { name: 'Alice' },
    },
  }

  const result = parseJson(await host.dispatch(JSON.stringify({ type: 'invoke', invocation })))
  assert.ok(isRecord(result))
  const content = result.content
  const details = result.details
  assert.ok(Array.isArray(content))
  assert.ok(isRecord(content[0]))
  assert.ok(isRecord(details))
  assert.equal(content[0].text, 'Hello Alice')
  assert.equal(details.mode, 'tui')
  assert.equal(details.projectTrusted, true)
  assert.equal(details.hasSignal, true)

  const inputResult = parseJson(
    await host.dispatch(
      JSON.stringify({
        type: 'invoke',
        invocation: {
          ...invocation,
          invocationId: 'invocation-2',
          callbackId: inputHook.callbackId,
          kind: 'agentHook',
          payload: {
            hook: 'input',
            context: { cwd: root },
            event: { type: 'input', text: 'hello' },
          },
        },
      }),
    ),
  )
  assert.deepEqual(inputResult, { action: 'transform', text: 'hello!' })

  await host.dispatch(JSON.stringify({ type: 'retireGeneration', generationId: manifest.generationId }))
  await assert.rejects(host.dispatch(JSON.stringify({ type: 'invoke', invocation })), /generation is retired/)
})

test('provides host-owned pi-ai and typebox peer modules to managed extensions', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-peers-'))
  const extension = join(root, 'peer-extension.ts')
  await writeFile(
    extension,
    `
      import { StringEnum } from "@earendil-works/pi-ai";
      import { Type } from "typebox";
      import { Compile } from "typebox/compile";
      import { Value } from "typebox/value";
      import { Type as LegacyType } from "@sinclair/typebox";
      import { Compile as LegacyCompile } from "@sinclair/typebox/compile";
      import { Value as LegacyValue } from "@sinclair/typebox/value";

      export default function (pi: { registerTool(definition: unknown): void }) {
        pi.registerTool({
          name: "peer_modules",
          description:
            typeof Compile === "function" && typeof Value.Check === "function" &&
            typeof LegacyCompile === "function" && typeof LegacyValue.Check === "function"
              ? "Verify host-owned peer modules"
              : "Missing TypeBox subpath exports",
          parameters: Type.Object({
            mode: StringEnum(["fast", "thorough"] as const),
            legacy: LegacyType.Boolean()
          }),
          async execute() {
            return { content: [{ type: "text", text: "ok" }] };
          }
        });
      }
    `,
  )

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(
    await host.dispatch(
      JSON.stringify({
        type: 'prepareGeneration',
        request: {
          projectTrusted: true,
          extensionPaths: [extension],
          mode: 'print',
        },
      }),
    ),
  )

  assert.deepEqual(manifest.agentPlugins[0]?.tools[0]?.parameters, {
    type: 'object',
    required: ['mode', 'legacy'],
    properties: {
      mode: { type: 'string', enum: ['fast', 'thorough'] },
      legacy: { type: 'boolean' },
    },
  })
  assert.equal(manifest.agentPlugins[0]?.tools[0]?.description, 'Verify host-owned peer modules')
})

test('resolves every non-UI module exposed by the current Pi extension loader', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-all-pi-peers-'))
  const extension = join(root, 'all-pi-peers.ts')
  await writeFile(
    extension,
    `
      import * as EarendilCodingAgent from "@earendil-works/pi-coding-agent";
      import * as EarendilAgentCore from "@earendil-works/pi-agent-core";
      import * as EarendilAi from "@earendil-works/pi-ai";
      import * as EarendilAiCompat from "@earendil-works/pi-ai/compat";
      import * as EarendilAiOauth from "@earendil-works/pi-ai/oauth";
      import * as EarendilAiProviders from "@earendil-works/pi-ai/providers/all";
      import * as MarioCodingAgent from "@mariozechner/pi-coding-agent";
      import * as MarioAgentCore from "@mariozechner/pi-agent-core";
      import * as MarioAi from "@mariozechner/pi-ai";
      import * as MarioAiCompat from "@mariozechner/pi-ai/compat";
      import * as MarioAiOauth from "@mariozechner/pi-ai/oauth";
      import * as MarioAiProviders from "@mariozechner/pi-ai/providers/all";

      const hostModules = [
        EarendilCodingAgent,
        EarendilAgentCore,
        EarendilAi,
        EarendilAiCompat,
        EarendilAiOauth,
        EarendilAiProviders,
        MarioCodingAgent,
        MarioAgentCore,
        MarioAi,
        MarioAiCompat,
        MarioAiOauth,
        MarioAiProviders,
      ];

      export default function (pi: any) {
        pi.registerCommand("all-host-modules", {
          handler: async () => ({
            action: hostModules.every(module => typeof module === "object")
              ? "handled"
              : "failed"
          })
        });
      }
    `,
  )

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
    },
  })))

  const command = manifest.agentPlugins[0]?.commands[0]
  assert.equal(command?.name, 'all-host-modules')
  assert.deepEqual(
    parseJson(await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        generationId: manifest.generationId,
        invocationId: 'all-host-modules-command',
        callbackId: command?.callbackId,
        kind: 'command',
        payload: {
          arguments: '',
          context: { cwd: root },
        },
      },
    }))),
    { action: 'handled' },
  )
})

test('activates provider header mutation and response observation hooks', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-provider-wire-hooks-'))
  const extension = join(root, 'provider-wire-hooks.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      pi.on("before_provider_headers", (event: any) => {
        event.headers["X-Trace"] = "trace-1";
        event.headers["X-Remove"] = null;
        return { ignored: true };
      });
      pi.on("after_provider_response", (event: any) => {
        if (event.status !== 429 || event.headers["retry-after"] !== "2") {
          throw new Error("unexpected provider response event");
        }
        return { ignored: true };
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
      cwd: root,
    },
  })))

  assert.deepEqual(manifest.diagnostics, [])
  assert.deepEqual(
    manifest.providerPlugins[0]?.hooks.map(hook => hook.name),
    ['before_provider_headers', 'after_provider_response'],
  )

  const headerHook = manifest.providerPlugins[0]?.hooks[0]
  assert.ok(headerHook)
  const headers = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'provider-headers',
      generationId: manifest.generationId,
      callbackId: headerHook.callbackId,
      kind: 'providerHook',
      payload: {
        hook: 'before_provider_headers',
        context: { cwd: root },
        event: {
          type: 'before_provider_headers',
          headers: { Existing: 'yes', 'X-Remove': 'remove-me' },
        },
      },
    },
  })))
  assert.deepEqual(headers, {
    Existing: 'yes',
    'X-Remove': null,
    'X-Trace': 'trace-1',
  })

  const responseHook = manifest.providerPlugins[0]?.hooks[1]
  assert.ok(responseHook)
  const observed = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'provider-response',
      generationId: manifest.generationId,
      callbackId: responseHook.callbackId,
      kind: 'providerHook',
      payload: {
        hook: 'after_provider_response',
        context: { cwd: root },
        event: {
          type: 'after_provider_response',
          status: 429,
          headers: { 'retry-after': '2' },
        },
      },
    },
  })))
  assert.equal(observed, null)
})

test('captures configured providers at load time and forwards runtime mutations', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-provider-registration-'))
  const extension = join(root, 'provider-registration.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      pi.registerProvider("temporary", {
        baseUrl: "https://temporary.example/v1",
        api: "openai-responses",
        models: [{ id: "temporary-model" }]
      });
      pi.unregisterProvider("temporary");
      pi.registerProvider("proxy", {
        name: "Proxy",
        baseUrl: "https://proxy.example/v1",
        apiKey: "$PROXY_API_KEY",
        api: "openai-responses",
        authHeader: true,
        models: [{
          id: "model-a",
          name: "Model A",
          reasoning: true,
          input: ["text", "image"],
          cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0.2 },
          contextWindow: 200000,
          maxTokens: 8192,
          headers: { "X-Model": "a" },
          compat: { supportsDeveloperRole: true }
        }]
      });
      pi.registerProvider("future", {
        streamSimple() { throw new Error("streamSimple only runs during requests"); }
      });
      pi.registerCommand("mutate-provider", {
        handler() {
          pi.registerProvider("proxy", { baseUrl: "https://runtime.example/v1" });
          pi.unregisterProvider("proxy");
        }
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
      cwd: root,
    },
  })))

  assert.deepEqual(manifest.providerRegistrations, [
    {
      pluginId: 'js:0:provider-registration.ts',
      path: extension,
      name: 'proxy',
      config: {
        name: 'Proxy',
        baseUrl: 'https://proxy.example/v1',
        apiKey: '$PROXY_API_KEY',
        api: 'openai-responses',
        authHeader: true,
        models: [{
          id: 'model-a',
          name: 'Model A',
          reasoning: true,
          input: ['text', 'image'],
          cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0.2 },
          contextWindow: 200000,
          maxTokens: 8192,
          headers: { 'X-Model': 'a' },
          compat: { supportsDeveloperRole: true },
        }],
      },
    },
    {
      pluginId: 'js:0:provider-registration.ts',
      path: extension,
      name: 'future',
      config: {},
      streamSimpleCallbackId: 'js:0:provider-registration.ts:provider-stream:0',
    },
  ])
  assert.deepEqual(manifest.diagnostics, [])

  const notifications: Record<string, unknown>[] = []
  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'mutate-provider',
      generationId: manifest.generationId,
      callbackId: command.callbackId,
      kind: 'command',
      payload: { context: { cwd: root }, arguments: '' },
    },
  }), {
    query: () => 'null',
    notify: operation => notifications.push(parseJson(operation) as Record<string, unknown>),
    request: async () => 'null',
  })
  assert.deepEqual(notifications, [
    {
      type: 'registerProvider',
      name: 'proxy',
      config: { baseUrl: 'https://runtime.example/v1' },
    },
    { type: 'unregisterProvider', name: 'proxy' },
  ])
})

test('keeps noninteractive UI registrations non-fatal while agent_settled stays active', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-inactive-'))
  const extension = join(root, 'inactive-extension.ts')
  await writeFile(
    extension,
    `
      export default function (pi: any) {
        let eventValue;
        const unsubscribe = pi.events.on("fixture:event", (value: unknown) => { eventValue = value; });
        pi.events.emit("fixture:event", 42);
        unsubscribe();
        if (eventValue !== 42) throw new Error("generation event bus did not dispatch");
        pi.registerShortcut("ctrl+x", () => undefined);
        pi.registerMessageRenderer("custom", () => undefined);
        pi.on("agent_settled", (event: any, ctx: any) => ({
          type: event.type,
          idle: ctx.isIdle()
        }));
        pi.registerCommand("ui-defaults", {
          async handler(_args: string, ctx: any) {
            ctx.ui.notify("ignored");
            ctx.ui.setWidget("example", { id: "note", type: "text", text: "inactive" });
            const selected = await ctx.ui.select("Choose", ["a"]);
            const confirmed = await ctx.ui.confirm("Confirm", "Continue?");
            const edited = await ctx.ui.editor("Edit", "value");
            if (ctx.hasUI || selected !== undefined || confirmed !== false || edited !== undefined) {
              throw new Error("unexpected UI fallback");
            }
          }
        });
      }
    `,
  )

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(
    await host.dispatch(JSON.stringify({
      type: 'prepareGeneration',
      request: {
        projectTrusted: true,
        extensionPaths: [extension],
        mode: 'print',
      },
    })),
  )

  const settledHook = manifest.agentPlugins[0]?.hooks[0]
  assert.equal(settledHook?.name, 'agent_settled')
  assert.deepEqual(
    manifest.diagnostics.map(diagnostic => diagnostic.feature),
    ['pi.registerMessageRenderer'],
  )

  assert.deepEqual(parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'active-agent-settled',
      generationId: manifest.generationId,
      callbackId: settledHook?.callbackId,
      kind: 'agentHook',
      payload: {
        hook: 'agent_settled',
        context: { cwd: root },
        event: { type: 'agent_settled' },
      },
    },
  }))), { type: 'agent_settled', idle: true })

  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'inactive-ui-command',
      generationId: manifest.generationId,
      callbackId: command.callbackId,
      kind: 'command',
      payload: { context: { cwd: root }, arguments: '' },
    },
  })))
  assert.deepEqual(result, { action: 'handled' })
})

// Adapted from legacy/pi regression #7193. Each pi-rs generation owns one
// event bus, so retiring the generation must remove extension listeners while
// leaving a captured emitter harmless.
test('retires extension event-bus listeners with their generation', async t => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-event-bus-retirement-'))
  const extension = join(root, 'event-bus.ts')
  const probeKey = '__piRsExtensionEventBusRetirementProbe'
  delete (globalThis as Record<string, unknown>)[probeKey]
  t.after(() => { delete (globalThis as Record<string, unknown>)[probeKey] })
  await writeFile(extension, `
    export default function (pi: any) {
      const probe = globalThis.${probeKey} = { api: pi, calls: 0 };
      pi.events.on("reload:test", () => { probe.calls++; });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const probe = (globalThis as Record<string, unknown>)[probeKey] as {
    api: { events: { emit(channel: string, data: unknown): void }; getCommands(): unknown[] }
    calls: number
  }

  probe.api.events.emit('reload:test', undefined)
  await new Promise(resolve => setImmediate(resolve))
  assert.equal(probe.calls, 1)

  await host.dispatch(JSON.stringify({ type: 'retireGeneration', generationId: manifest.generationId }))
  probe.api.events.emit('reload:test', undefined)
  await new Promise(resolve => setImmediate(resolve))
  assert.equal(probe.calls, 1)
  assert.throws(() => probe.api.getCommands(), /generation is retired/)
})

test('keeps ordinary missing extension dependencies fatal', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-missing-peer-'))
  const extension = join(root, 'broken-extension.ts')
  await writeFile(
    extension,
    `
      import missing from "a-package-that-definitely-does-not-exist";
      export default function () { return missing; }
    `,
  )

  const host = new ExtensionHost()
  await assert.rejects(
    host.dispatch(JSON.stringify({
      type: 'prepareGeneration',
      request: {
        projectTrusted: true,
        extensionPaths: [extension],
        mode: 'tui',
      },
    })),
    /Cannot find module 'a-package-that-definitely-does-not-exist'/,
  )
})

test('builds command context from the native query notify and request capability', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-context-'))
  const extension = join(root, 'context-extension.ts')
  await writeFile(
    extension,
    `
      export default function (pi: any) {
        pi.registerCommand("inspect-context", {
          async handler(_args: string, ctx: any) {
            const before = {
              cwd: ctx.cwd,
              trusted: ctx.isProjectTrusted(),
              idle: ctx.isIdle(),
              pending: ctx.hasPendingMessages(),
              model: ctx.model,
              thinkingLevel: ctx.thinkingLevel,
              sessionId: ctx.sessionManager.getSessionId(),
              sessionName: ctx.sessionManager.getSessionName(),
              entry: ctx.sessionManager.getEntry("entry-1"),
              header: ctx.sessionManager.getHeader(),
              prompt: ctx.getSystemPrompt(),
              promptOptions: ctx.getSystemPromptOptions()
            };
            ctx.ui.notify("Extension notice", "warning");
            ctx.abort();
            ctx.compact({ customInstructions: "shorten" });
            await ctx.waitForIdle();
            await ctx.navigateTree("entry-1", {
              summarize: true,
              customInstructions: "focus",
              label: "branch"
            });
            let replacementSessionId;
            const replacement = await ctx.newSession({
              parentSession: "/sessions/parent.jsonl",
              setup: async (manager: any) => {
                manager.appendCustomEntry("initialized", { ready: true });
              },
              withSession: async (next: any) => {
                replacementSessionId = next.sessionManager.getSessionId();
                await next.sendMessage(
                  { customType: "replacement-state", content: "ready" },
                  { triggerTurn: false }
                );
                await next.sendUserMessage("continue", { deliverAs: "followUp" });
              }
            });
            await ctx.reload();
            return {
              action: "transform",
              text: JSON.stringify({ before, replacement, replacementSessionId })
            };
          }
        });
      }
    `,
  )

  const queries: string[] = []
  const notifications: Record<string, unknown>[] = []
  const requests: Record<string, unknown>[] = []
  let sessionId = 'session-before'
  const nativeContext: NativeExtensionContext = {
    query(rawOperation) {
      const operation = parseJson(rawOperation) as { type: string }
      queries.push(operation.type)
      const values: Record<string, unknown> = {
        cwd: root,
        isProjectTrusted: false,
        hasUi: false,
        isIdle: true,
        hasPendingMessages: false,
        model: { provider: 'test', id: 'model-1' },
        thinkingLevel: 'high',
        sessionId,
        sessionName: 'Native session',
        sessionEntry: {
          id: 'entry-1',
          seq: 7,
          parentId: null,
          timestamp: 1_700_000_000_000,
          type: 'message',
          message: { role: 'user', content: 'hello' },
        },
        sessionHeader: {
          kind: 'header',
          version: 4,
          id: 'session-before',
          createdAt: 1_700_000_000_000,
          cwd: root,
          parentSessionId: 'parent-id',
          legacyParentSessionPath: '/sessions/parent.jsonl',
        },
        systemPrompt: 'native prompt',
        systemPromptOptions: { cwd: root, selectedTools: ['read'] },
      }
      return JSON.stringify(values[operation.type] ?? null)
    },
    notify(rawOperation) {
      notifications.push(parseJson(rawOperation) as Record<string, unknown>)
    },
    async request(rawOperation) {
      const operation = parseJson(rawOperation) as Record<string, unknown> & { type: string }
      requests.push(operation)
      if (operation.type === 'newSession') {
        sessionId = 'session-after'
        return JSON.stringify({ cancelled: false })
      }
      if (operation.type === 'navigateTree') return JSON.stringify({ cancelled: false })
      return 'null'
    },
  }

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
    },
  })))
  const command = manifest.agentPlugins[0]?.commands[0]
  assert.ok(command)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'native-context-command',
      generationId: manifest.generationId,
      callbackId: command.callbackId,
      kind: 'command',
      payload: { context: { cwd: '/stale-payload-cwd' }, arguments: '' },
    },
  }), nativeContext))
  assert.ok(isRecord(result))
  assert.equal(result.action, 'transform')
  assert.deepEqual(JSON.parse(String(result.text)), {
    before: {
      cwd: root,
      trusted: false,
      idle: true,
      pending: false,
      model: { provider: 'test', id: 'model-1' },
      thinkingLevel: 'high',
      sessionId: 'session-before',
      sessionName: 'Native session',
      entry: {
        id: 'entry-1',
        parentId: null,
        timestamp: '2023-11-14T22:13:20.000Z',
        type: 'message',
        message: { role: 'user', content: 'hello' },
      },
      header: {
        type: 'session',
        version: 3,
        id: 'session-before',
        timestamp: '2023-11-14T22:13:20.000Z',
        cwd: root,
      },
      prompt: 'native prompt',
      promptOptions: { cwd: root, selectedTools: ['read'] },
    },
    replacement: { cancelled: false },
    replacementSessionId: 'session-after',
  })
  assert.deepEqual(notifications, [
    { type: 'uiNotify', message: 'Extension notice', level: 'warning' },
    { type: 'abort' },
    { type: 'compact', customInstructions: 'shorten' },
    { type: 'appendEntry', customType: 'initialized', data: { ready: true } },
  ])
  assert.deepEqual(requests, [
    { type: 'waitForIdle' },
    {
      type: 'navigateTree',
      targetId: 'entry-1',
      summarize: true,
      customInstructions: 'focus',
      replaceInstructions: false,
      label: 'branch',
    },
    { type: 'newSession', parentSession: '/sessions/parent.jsonl' },
    {
      type: 'sendMessage',
      message: { customType: 'replacement-state', content: 'ready' },
      options: { triggerTurn: false },
    },
    {
      type: 'sendUserMessage',
      content: 'continue',
      options: { deliverAs: 'followUp' },
    },
    { type: 'reload' },
  ])
  assert.ok(queries.includes('sessionId'))
})

test('still rejects unknown hook names as extension mistakes', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-unknown-hook-'))
  const extension = join(root, 'unknown-hook.ts')
  await writeFile(extension, 'export default pi => pi.on("agent_settledd", () => undefined)')
  const host = new ExtensionHost()

  await assert.rejects(
    host.dispatch(JSON.stringify({
      type: 'prepareGeneration',
      request: {
        projectTrusted: true,
        extensionPaths: [extension],
        mode: 'print',
      },
    })),
    /not a recognized Pi hook/,
  )
})

test('before_agent_start preserves message injection and exposes the chained system prompt', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-before-agent-start-'))
  const extension = join(root, 'before-agent-start.ts')
  await writeFile(
    extension,
    `
      export default function (pi: any) {
        pi.on("before_agent_start", (event: any, ctx: any) => ({
          message: {
            customType: "fixture-context",
            content: "injected context",
            display: false,
            details: { source: "fixture" }
          },
          systemPrompt: ctx.getSystemPrompt() + "|current"
        }));
      }
    `,
  )

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
    },
  })))
  const hook = manifest.agentPlugins[0]?.hooks[0]
  assert.ok(hook)

  const nativeContext: NativeExtensionContext = {
    query(rawOperation) {
      const operation = parseJson(rawOperation) as { type: string }
      return JSON.stringify(operation.type === 'systemPrompt' ? 'stale native prompt' : null)
    },
    notify() {},
    async request() {
      return 'null'
    },
  }
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'before-agent-start',
      generationId: manifest.generationId,
      callbackId: hook.callbackId,
      kind: 'agentHook',
      payload: {
        context: { cwd: root },
        event: {
          type: 'before_agent_start',
          prompt: 'hello',
          systemPrompt: 'base|previous',
          systemPromptOptions: { cwd: root },
        },
      },
    },
  }), nativeContext))

  assert.deepEqual(result, {
    message: {
      customType: 'fixture-context',
      content: 'injected context',
      display: false,
      details: { source: 'fixture' },
    },
    systemPrompt: 'base|previous|current',
    __systemPromptOptions: { cwd: root },
  })
})

test('before_agent_start returns mutated options after an undefined result and renders both prompt getters', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-prompt-options-'))
  const extension = join(root, 'prompt-options.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      pi.on("before_agent_start", (event: any, ctx: any) => {
        event.systemPromptOptions.sections.hint = "changed";
        const eventPrompt = event.systemPrompt;
        event.systemPromptOptions.appendSystemPrompt = "tail";
        const contextPrompt = ctx.getSystemPrompt();
        event.systemPromptOptions.observed = [eventPrompt, contextPrompt];
      });
    }
  `)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const hook = manifest.agentPlugins[0]?.hooks[0]
  assert.ok(hook)
  const queries: Record<string, unknown>[] = []
  const nativeContext: NativeExtensionContext = {
    query(rawOperation) {
      const operation = parseJson(rawOperation) as { type: string; options: { customPrompt: string; sections: { hint: string }; appendSystemPrompt: string } }
      assert.equal(operation.type, 'renderSystemPrompt')
      queries.push(operation)
      return JSON.stringify(`${operation.options.customPrompt}|${operation.options.sections.hint}|${operation.options.appendSystemPrompt}`)
    },
    notify() {},
    async request() { return 'null' },
  }
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'prompt-options', generationId: manifest.generationId,
      callbackId: hook.callbackId, kind: 'agentHook',
      payload: {
        context: { cwd: root },
        event: {
          type: 'before_agent_start', systemPrompt: 'stale prompt', supportsSystemPromptOptions: true,
          systemPromptOptions: { customPrompt: 'base', sections: {}, appendSystemPrompt: '' },
        },
      },
    },
  }), nativeContext))
  assert.deepEqual(result, {
    __systemPromptOptions: {
      customPrompt: 'base', sections: { hint: 'changed' }, appendSystemPrompt: 'tail',
      observed: ['base|changed|', 'base|changed|tail'],
    },
  })
  assert.equal(queries.length, 2)
})

test('before_agent_start preserves prompt option mutations when a handler throws', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-prompt-error-'))
  const extension = join(root, 'prompt-error.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      pi.on("before_agent_start", (event: any) => {
        event.systemPromptOptions.sections.hint = "retained hint";
        throw new Error("handler failed after mutation");
      });
    }
  `)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const hook = manifest.agentPlugins[0]?.hooks[0]
  assert.ok(hook)
  const result = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'prompt-error', generationId: manifest.generationId,
      callbackId: hook.callbackId, kind: 'agentHook',
      payload: {
        context: { cwd: root },
        event: {
          type: 'before_agent_start', systemPrompt: 'base', supportsSystemPromptOptions: true,
          systemPromptOptions: { sections: {} },
        },
      },
    },
  })))
  assert.deepEqual(result, {
    __systemPromptOptions: { sections: { hint: 'retained hint' } },
    __promptError: 'handler failed after mutation',
  })
})

test('before_agent_start retains the chained prompt when options rendering is unavailable', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-prompt-fallback-'))
  const extension = join(root, 'prompt-fallback.ts')
  await writeFile(extension, `
    export default function (pi: any) {
      pi.on("before_agent_start", (event: any, ctx: any) => {
        event.systemPromptOptions.appendSystemPrompt = "changed";
        return { systemPrompt: event.systemPrompt + "|" + ctx.getSystemPrompt() };
      });
    }
  `)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const hook = manifest.agentPlugins[0]?.hooks[0]
  assert.ok(hook)
  const nativeContext: NativeExtensionContext = {
    query() { throw new Error('rendering is unavailable') },
    notify() {},
    async request() { return 'null' },
  }
  for (const native of [undefined, nativeContext]) {
    const result = parseJson(await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        invocationId: 'prompt-fallback', generationId: manifest.generationId,
        callbackId: hook.callbackId, kind: 'agentHook',
        payload: {
          context: { cwd: root },
          event: {
            type: 'before_agent_start', systemPrompt: 'chained',
            supportsSystemPromptOptions: native === undefined,
            systemPromptOptions: { appendSystemPrompt: '' },
          },
        },
      },
    }), native))
    assert.deepEqual(result, {
      systemPrompt: 'chained|chained',
      __systemPromptOptions: { appendSystemPrompt: 'changed' },
    })
  }
})

test('input images and message_end replacements cross the JavaScript host unchanged', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-js-host-transform-hooks-'))
  const extension = join(root, 'transform-hooks.ts')
  await writeFile(
    extension,
    `
      export default function (pi: any) {
        pi.on("input", (event: any) => ({
          action: "transform",
          text: event.text + "|rewritten",
          images: [{ type: "image", data: "aW1hZ2U=", mimeType: "image/png" }]
        }));
        pi.on("message_end", (event: any) => ({
          message: { ...event.message, content: [{ type: "text", text: "finalized" }] }
        }));
      }
    `,
  )

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extension],
      mode: 'print',
    },
  })))
  assert.deepEqual(manifest.diagnostics, [])
  const [input, messageEnd] = manifest.agentPlugins[0]?.hooks ?? []
  assert.ok(input)
  assert.ok(messageEnd)

  const invoke = async (callbackId: string, event: Record<string, unknown>) => parseJson(
    await host.dispatch(JSON.stringify({
      type: 'invoke',
      invocation: {
        invocationId: callbackId,
        generationId: manifest.generationId,
        callbackId,
        kind: 'agentHook',
        payload: { context: { cwd: root }, event },
      },
    })),
  )
  assert.deepEqual(await invoke(input.callbackId, {
    type: 'input',
    text: 'hello',
    source: 'rpc',
    streamingBehavior: 'followUp',
  }), {
    action: 'transform',
    text: 'hello|rewritten',
    images: [{ type: 'image', data: 'aW1hZ2U=', mimeType: 'image/png' }],
  })
  assert.deepEqual(await invoke(messageEnd.callbackId, {
    type: 'message_end',
    message: { role: 'user', content: [{ type: 'text', text: 'hello' }], timestamp: 1 },
  }), {
    message: { role: 'user', content: [{ type: 'text', text: 'finalized' }], timestamp: 1 },
  })
})

test('actionable boundaries preserve in-place proposals even when a handler throws', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-boundary-'))
  const extension = join(root, 'boundary.ts')
  await writeFile(extension, `export default (pi: any) => {
    pi.on("turn_end", (event: any) => {
      event.entries.push({ type: "context_edit", targetId: event.messageEntryId, replacement: null });
      throw new Error("after mutation");
    });
    pi.on("agent_before_settle", (event: any) => ({ entries: [...event.entries, { type: "custom_message", customType: "verify", content: "verify", display: false }], continue: true }));
  }`)
  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration', request: { projectTrusted: true, extensionPaths: [extension], mode: 'print' },
  })))
  const hooks = manifest.agentPlugins[0]!.hooks
  assert.deepEqual(hooks.map(hook => hook.name), ['turn_end', 'agent_before_settle'])
  async function invoke(index: number) {
    const hook = hooks[index]!
    return parseJson(await host.dispatch(JSON.stringify({ type: 'invoke', invocation: {
      invocationId: `boundary-${index}`, generationId: manifest.generationId, callbackId: hook.callbackId, kind: 'agentHook',
      payload: { hook: hook.name, context: { cwd: root }, event: { type: hook.name, messageEntryId: 'assistant-1', entries: [], continue: false, outcome: 'completed', context: {} } },
    } })))
  }
  assert.deepEqual(await invoke(0), { entries: [{ type: 'context_edit', targetId: 'assistant-1', replacement: null }], __boundaryError: 'after mutation' })
  assert.deepEqual(await invoke(1), { entries: [{ type: 'custom_message', customType: 'verify', content: 'verify', display: false }], continue: true })
})

test('activates resources_discover hook with relative resolution, unsubscribe, error isolation, and reload reason', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-resources-discover-'))
  const nested = join(root, 'extensions')
  await mkdir(nested, { recursive: true })
  const extA = join(nested, 'a.ts')
  const extB = join(nested, 'b.ts')
  await writeFile(extA, `export default (pi: any) => {
    const unsub = pi.on("resources_discover", () => ({
      skillPaths: ["./ignored-after-unsub"],
    }));
    unsub();
    pi.on("resources_discover", (event: any) => ({
      skillPaths: ["./skills-rel", "/abs/skills"],
      promptPaths: [\`./prompts-\${event.reason}\`],
      themePaths: ["./themes-rel"],
    }));
  }`)
  await writeFile(extB, `export default (pi: any) => {
    pi.on("resources_discover", () => {
      throw new Error("discover failed");
    });
    pi.on("resources_discover", () => ({
      skillPaths: ["./skills-rel", "./extra-skills"],
      promptPaths: ["./prompts-startup"],
    }));
  }`)

  const host = new ExtensionHost()
  const startupManifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extA, extB],
      mode: 'print',
      cwd: root,
      reason: 'startup',
    },
  })))

  assert.deepEqual(startupManifest.discoveredResources, {
    skillPaths: [join(nested, 'skills-rel'), '/abs/skills', join(nested, 'extra-skills')],
    promptPaths: [join(nested, 'prompts-startup')],
    themePaths: [join(nested, 'themes-rel')],
  })
  assert.deepEqual(
    startupManifest.diagnostics.map(diagnostic => ({
      feature: diagnostic.feature,
      status: diagnostic.status,
      message: diagnostic.message,
    })),
    [{
      feature: 'pi.on("resources_discover")',
      status: 'error',
      message: 'discover failed',
    }],
  )

  const reloadManifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      extensionPaths: [extA],
      mode: 'print',
      cwd: root,
      reason: 'reload',
    },
  })))
  assert.deepEqual(reloadManifest.discoveredResources, {
    skillPaths: [join(nested, 'skills-rel'), '/abs/skills'],
    promptPaths: [join(nested, 'prompts-reload')],
    themePaths: [join(nested, 'themes-rel')],
  })
  assert.deepEqual(reloadManifest.diagnostics, [])
})

test('activates project_trust hook with legacy trusted schema, fallthrough, remember, unsubscribe, and error isolation', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-project-trust-'))
  const agentDir = join(root, 'agent')
  const extFirst = join(root, 'first.ts')
  const extSecond = join(root, 'second.ts')
  const extBad = join(root, 'bad.ts')

  await writeFile(extFirst, `
    import { getAgentDir } from "@mariozechner/pi-coding-agent";
    export default function(pi: any) {
      const unsub = pi.on("project_trust", () => ({ trusted: "no", remember: true }));
      unsub();
      pi.on("project_trust", (event: any, ctx: any) => {
        if (event.type !== "project_trust" || event.cwd !== ${JSON.stringify(root)}) {
          throw new Error("unexpected project_trust event");
        }
        if ((ctx.mode !== "interactive" && ctx.mode !== "print") || ctx.hasUI !== false || getAgentDir() !== ${JSON.stringify(agentDir)}) {
          throw new Error("unexpected project_trust context");
        }
        return { trusted: "undecided" };
      });
    }
  `)
  await writeFile(extSecond, `
    export default function(pi: any) {
      pi.on("project_trust", () => ({ trusted: "yes", remember: true }));
      pi.on("project_trust", () => ({ trusted: "no", remember: false }));
    }
  `)
  await writeFile(extBad, `
    export default function(pi: any) {
      pi.on("project_trust", () => { throw new Error("trust boom"); });
      pi.on("project_trust", () => ({ trusted: "invalid" }));
    }
  `)

  const host = new ExtensionHost()
  const badThenGood = parseJson(await host.dispatch(JSON.stringify({
    type: 'evaluateProjectTrust',
    request: { agentDir, cwd: root, extensionPaths: [extBad, extFirst, extSecond], mode: 'tui' },
  }))) as { decision?: string; remember: boolean; errors: { path: string; message: string }[] }
  assert.equal(badThenGood.decision, 'yes')
  assert.equal(badThenGood.remember, true)
  assert.equal(badThenGood.errors.length, 2)
  assert.match(badThenGood.errors[0]!.message, /trust boom/)
  assert.match(badThenGood.errors[1]!.message, /invalid result/)

  const undecided = parseJson(await host.dispatch(JSON.stringify({
    type: 'evaluateProjectTrust',
    request: { agentDir, cwd: root, extensionPaths: [extFirst], mode: 'print' },
  }))) as { decision?: string; remember: boolean; errors: { path: string; message: string }[] }
  assert.equal(undecided.decision, undefined)
  assert.equal(undecided.remember, false)
  assert.deepEqual(undecided.errors, [])

  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: { projectTrusted: true, agentDir, extensionPaths: [extFirst, extSecond], mode: 'print', cwd: root },
  })))
  assert.deepEqual(manifest.diagnostics, [])
})

test('activates registerProvider(Provider) overload, streamSimple, refreshModels, oauth, and modelRegistry helpers', async () => {
  const root = await mkdtemp(join(tmpdir(), 'pi-rs-custom-provider-'))
  const agentDir = join(root, 'agent')
  const extStream = join(root, 'stream-provider.ts')
  const extObject = join(root, 'object-provider.ts')
  const extRefreshErr = join(root, 'refresh-error.ts')

  await writeFile(join(root, 'auth.json'), '')
  await mkdir(agentDir, { recursive: true })
  await writeFile(
    join(agentDir, 'auth.json'),
    JSON.stringify({
      'obj-provider': {
        type: 'oauth',
        access: 'oauth-access-1',
        refresh: 'oauth-refresh-1',
        expires: Date.now() + 3600_000,
        accountId: 'acct-1',
      },
    }),
  )

  await writeFile(extStream, `
    export default function(pi: any) {
      pi.registerProvider("legacy-stream", {
        name: "Legacy Stream",
        api: "custom-api",
        models: [{ id: "m-1", name: "Model 1" }],
        async *streamSimple(model: any, context: any, options: any) {
          yield { type: "thinking_start", contentIndex: 0 };
          yield { type: "thinking_delta", contentIndex: 0, delta: "plan" };
          yield { type: "thinking_end", contentIndex: 0, thinkingSignature: "sig-t" };
          yield { type: "text_start", contentIndex: 1 };
          yield { type: "text_delta", contentIndex: 1, delta: "hello:" + (options.apiKey ?? "") };
          yield { type: "text_end", contentIndex: 1 };
          yield { type: "toolcall_start", contentIndex: 2, id: "call-1", name: "read" };
          yield { type: "toolcall_delta", contentIndex: 2, delta: "{\\"path\\":\\"a.ts\\"}" };
          yield { type: "toolcall_end", contentIndex: 2 };
          yield { type: "done", reason: "toolUse", message: { usage: { input: 3, output: 5 } } };
        }
      });
      pi.registerProvider("err-stream", {
        models: [{ id: "m-err" }],
        async *streamSimple() {
          yield { type: "error", reason: "error", error: { errorMessage: "upstream boom" } };
        }
      });
      pi.registerCommand("inspect-registry", {
        async handler(_args: string, ctx: any) {
          const isOAuth = ctx.modelRegistry.isUsingOAuth({ provider: "obj-provider" });
          const apiKey = await ctx.modelRegistry.getApiKeyForProvider("obj-provider");
          await ctx.modelRegistry.refreshModels("obj-provider");
          return { action: "transform", text: JSON.stringify({ isOAuth, apiKey }) };
        }
      });
    }
  `)

  await writeFile(extObject, `
    export default function(pi: any) {
      pi.registerProvider({
        id: "obj-provider",
        name: "Object Provider",
        baseUrl: "https://object.example/v1",
        auth: {
          type: "oauth",
          name: "Object OAuth",
          isSubscription: true,
          async refreshToken(creds: any) {
            return { ...creds, access: "refreshed-" + creds.access };
          },
          getApiKey(creds: any) {
            return "bearer-" + creds.access + ":" + creds.accountId;
          },
          modifyModels(models: any[], creds: any) {
            return models.map(m => ({ ...m, name: m.name + " [" + creds.accountId + "]" }));
          },
        },
        getAllModels() {
          return [{ id: "base-m", name: "Base", api: "custom-obj" }];
        },
        async refreshModels(ctx: any) {
          await ctx.publish({
            models: [{ id: "refreshed-m", name: "Refreshed", api: "custom-obj" }],
          });
        },
        async *streamSimple(model: any) {
          yield { type: "text_delta", contentIndex: 0, delta: model.id };
          yield { type: "done", reason: "stop" };
        }
      });
    }
  `)

  await writeFile(extRefreshErr, `
    export default function(pi: any) {
      pi.registerProvider("broken-refresh", {
        async refreshModels() {
          throw new Error("refresh exploded");
        }
      });
    }
  `)

  const host = new ExtensionHost()
  const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      agentDir,
      extensionPaths: [extStream, extObject, extRefreshErr],
      mode: 'print',
      cwd: root,
    },
  })))

  assert.equal(manifest.providerRegistrations.length, 4)
  assert.deepEqual(
    manifest.diagnostics.map(d => ({ feature: d.feature, status: d.status, message: d.message })),
    [{
      feature: 'pi.registerProvider.refreshModels',
      status: 'error',
      message: 'refresh exploded',
    }],
  )

  const objReg = manifest.providerRegistrations.find(r => r.name === 'obj-provider')
  assert.ok(objReg?.streamSimpleCallbackId)
  assert.ok(objReg?.refreshModelsCallbackId)
  assert.equal(objReg?.oauth?.isSubscription, true)
  assert.ok(objReg?.oauth?.refreshTokenCallbackId)
  assert.ok(objReg?.oauth?.getApiKeyCallbackId)
  assert.deepEqual(objReg?.config.models, [{
    id: 'refreshed-m',
    name: 'Refreshed [acct-1]',
    api: 'custom-obj',
  }])

  // Offline skips refreshModels so base getAllModels survives.
  const offlineManifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
    type: 'prepareGeneration',
    request: {
      projectTrusted: true,
      agentDir,
      extensionPaths: [extObject],
      mode: 'print',
      cwd: root,
      offline: true,
    },
  })))
  assert.deepEqual(offlineManifest.providerRegistrations[0]?.config.models, [{
    id: 'base-m',
    name: 'Base [acct-1]',
    api: 'custom-obj',
  }])

  // streamSimple pushes mapped camelCase StreamEvents over nativeContext.providerStreamEvent
  const legacyReg = manifest.providerRegistrations.find(r => r.name === 'legacy-stream')!
  const streamedEvents: Record<string, unknown>[] = []
  await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'stream-1',
      generationId: manifest.generationId,
      callbackId: legacyReg.streamSimpleCallbackId!,
      kind: 'providerStream',
      payload: {
        model: { id: 'm-1', provider: 'legacy-stream', api: 'custom-api' },
        context: { systemPrompt: 'sys', messages: [], tools: [] },
        options: { apiKey: 'secret-k' },
      },
    },
  }), {
    query: () => 'null',
    notify: () => undefined,
    request: async () => 'null',
    providerStreamEvent: raw => streamedEvents.push(JSON.parse(raw) as Record<string, unknown>),
  })
  assert.equal(streamedEvents[0]?.type, 'start')
  assert.equal(streamedEvents[1]?.type, 'thinkingStart')
  assert.equal(streamedEvents[2]?.delta, 'plan')
  assert.equal(streamedEvents[5]?.delta, 'hello:secret-k')
  assert.equal(streamedEvents[7]?.id, 'call-1')
  assert.equal(streamedEvents[8]?.argumentsDelta, '{"path":"a.ts"}')
  assert.equal(streamedEvents.at(-1)?.type, 'done')
  assert.equal(streamedEvents.at(-1)?.reason, 'toolUse')

  // Error event routes to nativeContext.providerStreamError
  const errReg = manifest.providerRegistrations.find(r => r.name === 'err-stream')!
  const streamErrors: string[] = []
  await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'stream-err',
      generationId: manifest.generationId,
      callbackId: errReg.streamSimpleCallbackId!,
      kind: 'providerStream',
      payload: {
        model: { id: 'm-err', provider: 'err-stream', api: 'custom' },
        context: { systemPrompt: '', messages: [], tools: [] },
        options: {},
      },
    },
  }), {
    query: () => 'null',
    notify: () => undefined,
    request: async () => 'null',
    providerStreamError: message => streamErrors.push(message),
  })
  assert.deepEqual(streamErrors, ['upstream boom'])

  // OAuth callbacks
  const refreshedCreds = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'oauth-refresh',
      generationId: manifest.generationId,
      callbackId: objReg.oauth!.refreshTokenCallbackId!,
      kind: 'providerOAuth',
      payload: { operation: 'refreshToken', credentials: { access: 'tok1', refresh: 'r1', expires: 1, accountId: 'acct-1' } },
    },
  }))) as Record<string, unknown>
  assert.equal(refreshedCreds.access, 'refreshed-tok1')

  const apiKeyResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'oauth-key',
      generationId: manifest.generationId,
      callbackId: objReg.oauth!.getApiKeyCallbackId!,
      kind: 'providerOAuth',
      payload: { operation: 'getApiKey', credentials: { access: 'tok1', accountId: 'acct-1' } },
    },
  })))
  assert.equal(apiKeyResult, 'bearer-tok1:acct-1')

  // modelRegistry helpers
  const cmd = manifest.agentPlugins[0]?.commands[0]
  assert.ok(cmd)
  const queries: Record<string, unknown>[] = []
  const requests: Record<string, unknown>[] = []
  const cmdResult = parseJson(await host.dispatch(JSON.stringify({
    type: 'invoke',
    invocation: {
      invocationId: 'cmd-registry',
      generationId: manifest.generationId,
      callbackId: cmd.callbackId,
      kind: 'command',
      payload: { arguments: '', context: { cwd: root } },
    },
  }), {
    query: raw => {
      const op = JSON.parse(raw) as Record<string, unknown>
      queries.push(op)
      if (op.type === 'isUsingOAuth') return 'true'
      return 'null'
    },
    notify: () => undefined,
    request: async raw => {
      const op = JSON.parse(raw) as Record<string, unknown>
      requests.push(op)
      if (op.type === 'getApiKeyForProvider') return JSON.stringify('resolved-oauth-key')
      return 'null'
    },
  })) as { text: string }
  assert.deepEqual(JSON.parse(cmdResult.text), { isOAuth: true, apiKey: 'resolved-oauth-key' })
  assert.ok(queries.some(q => q.type === 'isUsingOAuth' && q.provider === 'obj-provider'))
  assert.ok(requests.some(r => r.type === 'getApiKeyForProvider' && r.provider === 'obj-provider'))
  assert.ok(requests.some(r => r.type === 'refreshModels' && r.provider === 'obj-provider'))
})
