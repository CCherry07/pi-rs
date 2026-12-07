import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { stripTerminalSequences } from "@earendil-works/pi-tui";

import { CustomEditor, keyText } from "../src/ui/custom-editor.js";
import { ExtensionHost } from "../src/runtime/extension-host.js";
import { parseGenerationManifest } from "../src/protocol/extension.js";
import { ExtensionUI } from "../src/ui/extension-ui.js";
import type { UiSnapshot } from "../src/protocol/ui-frame.js";
import type { NativeExtensionContext } from "../src/host/native-binding.js";

const baseSnapshot: UiSnapshot = {
  columns: 80,
  rows: 24,
  editorText: "",
  toolsExpanded: false,
  isRunning: false,
  transcript: [],
  transcriptWidth: 80,
  areas: [
    { placement: "editor", row: 20, column: 0, width: 80, height: 3 },
    { placement: "footer", row: 23, column: 0, width: 80, height: 1 },
  ],
  regions: [],
};

const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

function createFrontend(initial: Partial<UiSnapshot> = {}) {
  const frames: any[] = [];
  const productCommands: any[] = [];
  const hostOperations: any[] = [];
  const notices: any[] = [];
  let current: UiSnapshot = { ...baseSnapshot, ...initial };
  let pending: ((value: string) => void) | undefined;

  const deliver = (value: unknown) => {
    const resolve = pending;
    pending = undefined;
    resolve?.(JSON.stringify(value));
  };

  const client: NativeExtensionContext = {
    query(raw) {
      const parsed = JSON.parse(raw);
      if (parsed.type === "mode") return JSON.stringify("tui");
      if (parsed.type === "commands") {
        return JSON.stringify([{ name: "starline", description: "Configure Starline" }]);
      }
      return JSON.stringify(current);
    },
    notify(raw) {
      const parsed = JSON.parse(raw);
      if (parsed.type === "uiNotify") {
        notices.push(parsed);
        return;
      }
      if (parsed.type !== "uiCommand") return;
      const envelope = parsed.command;
      if (envelope.channel === "product") {
        productCommands.push(envelope.command);
        if (envelope.command.type === "editorText") {
          current = {
            ...current,
            editorText: envelope.command.append
              ? `${current.editorText}${envelope.command.text}`
              : envelope.command.text,
          };
        }
        return;
      }
      if (envelope.channel === "host") {
        hostOperations.push(envelope.command);
        return;
      }
      if (envelope.channel === "surface" && envelope.command.type === "wake") {
        deliver({ type: "refresh", snapshot: current });
      }
      if (envelope.channel === "surface" && envelope.command.type === "close") {
        deliver({ type: "closed" });
      }
    },
    request(raw) {
      const parsed = JSON.parse(raw);
      if (parsed.type === "uiExchange") {
        frames.push(parsed.frame);
        const owner = parsed.frame.owner;
        current = {
          ...current,
          regions: parsed.frame.regions.map((region: any) => ({
            owner,
            regionId: region.id,
            focused: region.placement === "editor",
            bounds: { row: 20, col: 0, width: current.columns, height: 3 },
          })),
        };
        return new Promise<string>((resolve) => {
          pending = resolve;
        });
      }
      return Promise.resolve("null");
    },
  };

  return {
    client,
    frames,
    productCommands,
    hostOperations,
    notices,
    refresh(patch: Partial<UiSnapshot>) {
      current = { ...current, ...patch };
      deliver({ type: "refresh", snapshot: current });
    },
    sendInput(regionId: string, nodeId: string, data: string) {
      const last = frames.at(-1);
      deliver({
        type: "interaction",
        regionId,
        nodeId,
        revision: last.revision,
        event: { type: "customInput", data },
        snapshot: current,
      });
    },
    finishHostOp(id: number, result: string | null, error: string | null = null) {
      deliver({
        type: "hostResult",
        id,
        result,
        error,
        snapshot: current,
      });
    },
  };
}

test("CustomEditor, keyText, and selector stubs load cleanly from both Pi package scopes", async () => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-custom-editor-scopes-"));
  try {
    for (const scope of ["@earendil-works", "@mariozechner"]) {
      const extension = join(root, `${scope.slice(1)}.ts`);
      await writeFile(
        extension,
        `
          import {
            CustomEditor,
            ModelSelectorComponent,
            SettingsSelectorComponent,
            keyText,
          } from "${scope}/pi-coding-agent";

          class MyEditor extends CustomEditor {
            readonly embedWorkingStatus = true;
          }

          export default function (pi: any) {
            const hasProto =
              typeof ModelSelectorComponent.prototype.render === "function" &&
              typeof SettingsSelectorComponent.prototype.render === "function";
            pi.registerCommand("check-editor", {
              handler: async () => ({
                action: "handled",
                message: JSON.stringify({
                  isFn: typeof MyEditor === "function",
                  hasProto,
                  externalKey: keyText("app.editor.external"),
                  copyKey: keyText("app.message.copy"),
                }),
              }),
            });
          }
        `,
      );

      const host = new ExtensionHost();
      const trust = JSON.parse(await host.dispatch(JSON.stringify({
        type: "evaluateProjectTrust",
        request: { cwd: root, extensionPaths: [extension], mode: "tui" },
      })));
      assert.deepEqual(trust.errors, []);

      const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
        type: "prepareGeneration",
        request: { projectTrusted: true, cwd: root, extensionPaths: [extension], mode: "tui" },
      })));
      const command = manifest.agentPlugins[0]?.commands[0];
      assert.equal(command?.name, "check-editor");

      const result = JSON.parse(await host.dispatch(JSON.stringify({
        type: "invoke",
        invocation: {
          generationId: manifest.generationId,
          invocationId: `check-${scope}`,
          callbackId: command!.callbackId,
          kind: "command",
          payload: { arguments: "", context: { cwd: root } },
        },
      })));
      const parsed = JSON.parse(result.message);
      assert.equal(parsed.isFn, true);
      assert.equal(parsed.hasProto, true);
      assert.equal(parsed.externalKey, "ctrl+g");
      assert.equal(parsed.copyKey, "ctrl+x");
      await host.dispatch(JSON.stringify({ type: "retireGeneration", generationId: manifest.generationId }));
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("setEditorComponent mounts CustomEditor, preserves drafts, routes actions, and handles dialog stacking", async () => {
  const ui = new ExtensionUI();
  const app = createFrontend({ editorText: "seed" });
  ui.bind(app.client);

  let disposed = 0;
  let indicatorRef: unknown;
  class TrackingEditor extends CustomEditor {
    override readonly embedWorkingStatus = true;
    override setWorkingStatusIndicator(indicator: any): void {
      indicatorRef = indicator;
      super.setWorkingStatusIndicator(indicator);
    }
    dispose(): void {
      disposed += 1;
    }
  }

  try {
    assert.equal(ui.getEditorComponent(), undefined);
    const factory = (tui: any, theme: any, keybindings: any) => new TrackingEditor(tui, theme, keybindings);
    ui.setEditorComponent(factory);
    assert.equal(ui.getEditorComponent(), factory);
    assert.equal(ui.getEditorText(), "seed");
    await tick();

    // Rust native draft was cleared once moved into the custom editor.
    assert.deepEqual(app.productCommands.at(-1), { type: "editorText", text: "", append: false });
    const initialFrame = app.frames.at(-1);
    assert.equal(initialFrame.hideWorking, true);
    const editorRegion = initialFrame.regions.find((region: any) => region.id === "editor");
    assert.ok(editorRegion);
    assert.equal(editorRegion.placement, "editor");
    assert.equal(editorRegion.root.interactive, true);
    assert.ok(editorRegion.root.lines.some((line: string) => stripTerminalSequences(line).includes("seed")));

    // setEditorText and pasteToEditor mutate the custom editor directly.
    ui.setEditorText("hello");
    ui.pasteToEditor(" world");
    assert.equal(ui.getEditorText(), "hello world");
    await tick();

    // Ctrl+C clears non-empty draft locally without sending Clear; second Ctrl+C sends Clear.
    const beforeClear = app.productCommands.length;
    app.sendInput("editor", "editor-content", "\x03");
    await tick();
    assert.equal(ui.getEditorText(), "");
    assert.equal(app.productCommands.length, beforeClear);
    app.sendInput("editor", "editor-content", "\x03");
    await tick();
    assert.deepEqual(app.productCommands.at(-1), { type: "appAction", action: "clear" });

    // Type text and submit via Enter.
    for (const ch of ["h", "i", "\r"]) {
      app.sendInput("editor", "editor-content", ch);
      await tick();
    }
    assert.deepEqual(app.productCommands.at(-1), { type: "submit", text: "hi" });
    assert.equal(ui.getEditorText(), "");

    // App keybindings forward to Rust AppAction commands.
    app.sendInput("editor", "editor-content", "\x0c"); // ctrl+l -> modelSelect
    await tick();
    assert.deepEqual(app.productCommands.at(-1), { type: "appAction", action: "modelSelect" });

    app.sendInput("editor", "editor-content", "\x1b[Z"); // shift+tab -> thinkingCycle
    await tick();
    assert.deepEqual(app.productCommands.at(-1), { type: "appAction", action: "thinkingCycle" });

    app.sendInput("editor", "editor-content", "\x0f"); // ctrl+o -> toolsExpand
    await tick();
    assert.deepEqual(app.productCommands.at(-1), { type: "appAction", action: "toolsExpand" });

    // External editor host operation updates custom editor text on completion.
    ui.setEditorText("before");
    await tick();
    app.sendInput("editor", "editor-content", "\x07"); // ctrl+g -> externalEditor
    await tick();
    const extOp = app.hostOperations.at(-1);
    assert.equal(extOp.operation.type, "externalEditor");
    assert.equal(extOp.operation.text, "before");
    app.finishHostOp(extOp.id, "after external edit");
    await tick();
    assert.equal(ui.getEditorText(), "after external edit");

    // External Rust snapshot editorText (e.g. paste) merges into custom editor and clears Rust input.
    app.sendInput("editor", "editor-content", "\x16"); // ctrl+v -> paste
    await tick();
    assert.deepEqual(app.productCommands.at(-1), { type: "appAction", action: "paste" });
    app.refresh({ editorText: "!" });
    await tick();
    assert.equal(ui.getEditorText(), "after external edit!");

    // Running state activates and clears embedded working status indicator.
    app.refresh({ editorText: "", isRunning: true });
    await tick();
    assert.ok(indicatorRef);
    app.refresh({ isRunning: false });
    await tick();
    assert.equal(indicatorRef, undefined);

    // Non-overlay custom() dialog temporarily takes the editor slot and restores custom editor on close.
    let closeDialog!: () => void;
    const dialogPromise = ui.custom<void>((_tui, _theme, _kb, done) => {
      closeDialog = () => done(undefined);
      return { render: () => ["settings dialog"], invalidate() {} };
    });
    await tick();
    const dialogFrame = app.frames.at(-1);
    assert.equal(dialogFrame.regions.some((region: any) => region.id === "editor"), false);
    assert.equal(dialogFrame.regions.some((region: any) => region.placement === "editor"), true);
    closeDialog();
    await dialogPromise;
    await tick();
    const restoredFrame = app.frames.at(-1);
    assert.equal(restoredFrame.regions.some((region: any) => region.id === "editor"), true);

    // Clearing the custom editor disposes it and writes draft back to Rust composer.
    ui.setEditorText("keep draft");
    ui.setEditorComponent(undefined);
    await tick();
    assert.equal(ui.getEditorComponent(), undefined);
    assert.equal(disposed, 1);
    assert.deepEqual(app.productCommands.at(-1), { type: "editorText", text: "keep draft", append: false });
    assert.equal(app.frames.at(-1).regions.some((region: any) => region.id === "editor"), false);
  } finally {
    ui.retire();
  }
});

test("pi.getSettings returns cloned effective settings and modelRegistry.getApiKeyAndHeaders resolves auth", async () => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-settings-and-auth-"));
  try {
    const extension = join(root, "settings-auth.ts");
    await writeFile(
      extension,
      `
        export default function (pi: any) {
          pi.registerCommand("inspect-host", {
            handler: async (_args: string, ctx: any) => {
              const first = pi.getSettings();
              first.compaction.reserveTokens = 1;
              const second = pi.getSettings();
              const authOk = await ctx.modelRegistry.getApiKeyAndHeaders({
                provider: "anthropic",
                id: "claude-sonnet-4-5",
                headers: { "X-Custom": "yes" },
              });
              const authMissing = await ctx.modelRegistry.getApiKeyAndHeaders({
                provider: "missing",
                id: "m",
                authHeader: true,
              });
              return {
                action: "handled",
                message: JSON.stringify({
                  reserveTokens: second.compaction.reserveTokens,
                  theme: second.theme,
                  authOk,
                  authMissing,
                }),
              };
            },
          });
        }
      `,
    );

    const host = new ExtensionHost();
    const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        projectTrusted: true,
        cwd: root,
        extensionPaths: [extension],
        mode: "print",
        settings: {
          theme: "dark",
          compaction: { enabled: true, reserveTokens: 12345 },
        },
      },
    })));
    const command = manifest.agentPlugins[0]?.commands[0];
    assert.ok(command);

    const native: NativeExtensionContext = {
      query: () => "null",
      notify: () => undefined,
      async request(raw) {
        const parsed = JSON.parse(raw);
        if (parsed.type === "getApiKeyForProvider") {
          return JSON.stringify(parsed.provider === "anthropic" ? "sk-test-key" : null);
        }
        return "null";
      },
    };
    const result = JSON.parse(await host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        generationId: manifest.generationId,
        invocationId: "inspect-host-1",
        callbackId: command.callbackId,
        kind: "command",
        payload: { arguments: "", context: { cwd: root } },
      },
    }), native));
    const parsed = JSON.parse(result.message);
    assert.equal(parsed.reserveTokens, 12345);
    assert.equal(parsed.theme, "dark");
    assert.deepEqual(parsed.authOk, {
      ok: true,
      apiKey: "sk-test-key",
      headers: { "X-Custom": "yes" },
    });
    assert.deepEqual(parsed.authMissing, {
      ok: false,
      error: 'No API key found for "missing"',
    });
    await host.dispatch(JSON.stringify({ type: "retireGeneration", generationId: manifest.generationId }));
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("prepareGeneration load errors include the failing extension path", async () => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-ext-load-error-"));
  try {
    const broken = join(root, "broken.ts");
    await writeFile(broken, `throw new Error("boom during import");`);
    const host = new ExtensionHost();
    await assert.rejects(
      host.dispatch(JSON.stringify({
        type: "prepareGeneration",
        request: { projectTrusted: true, cwd: root, extensionPaths: [broken], mode: "print" },
      })),
      (error: unknown) => {
        assert.ok(error instanceof Error);
        assert.match(error.message, new RegExp(`Failed to load extension "${broken.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}"`));
        assert.match(error.message, /boom during import/);
        return true;
      },
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("keyText formats macOS option/ctrl bindings cleanly", () => {
  assert.equal(keyText("app.editor.external"), "ctrl+g");
  assert.equal(keyText("app.model.select"), "ctrl+l");
});

test("AgentSession compatibility shim exposes thinking levels and pending messages through prototype-wrapped getContextUsage", async () => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-agent-session-shim-"));
  try {
    const extension = join(root, "starline-probe.ts");
    await writeFile(
      extension,
      `
        import { AgentSession, clampThinkingLevel, getSupportedThinkingLevels } from "@earendil-works/pi-coding-agent";

        let captured: any;
        const originalGetContextUsage = AgentSession.prototype.getContextUsage;
        AgentSession.prototype.getContextUsage = function (...args: any[]) {
          captured = this;
          return originalGetContextUsage.apply(this, args);
        };

        export default function (pi: any) {
          pi.registerCommand("probe-live-session", {
            handler: async (_args: string, ctx: any) => {
              const usage = ctx.getContextUsage();
              const levels = captured?.getAvailableThinkingLevels();
              const current = captured?.thinkingLevel;
              const steering = captured?.getSteeringMessages();
              const followUp = captured?.getFollowUpMessages();
              captured?.setThinkingLevel("high");
              return {
                action: "handled",
                message: JSON.stringify({
                  usage,
                  levels,
                  current,
                  steering,
                  followUp,
                  supportedHelper: getSupportedThinkingLevels({ reasoning: true, thinkingLevelMap: { minimal: null, xhigh: "max" } }),
                  clampedHelper: clampThinkingLevel({ reasoning: true, thinkingLevelMap: { minimal: null } }, "minimal"),
                }),
              };
            },
          });
        }
      `,
    );

    const host = new ExtensionHost();
    const manifest = parseGenerationManifest(await host.dispatch(JSON.stringify({
      type: "prepareGeneration",
      request: {
        projectTrusted: true,
        cwd: root,
        extensionPaths: [extension],
        mode: "print",
      },
    })));
    const command = manifest.agentPlugins[0]?.commands[0];
    assert.ok(command);

    const notifications: unknown[] = [];
    const native: NativeExtensionContext = {
      query(raw) {
        const parsed = JSON.parse(raw);
        switch (parsed.type) {
          case "contextUsage":
            return JSON.stringify({ tokens: 16000, contextWindow: 475000, percent: 3.4 });
          case "availableThinkingLevels":
            return JSON.stringify(["off", "minimal", "low", "medium", "high"]);
          case "thinkingLevel":
            return JSON.stringify("medium");
          case "pendingMessages":
            return JSON.stringify({ steering: ["steer now"], followUp: ["next step"] });
          default:
            return "null";
        }
      },
      notify(raw) {
        notifications.push(JSON.parse(raw));
      },
      async request() {
        return "null";
      },
    };

    const result = JSON.parse(await host.dispatch(JSON.stringify({
      type: "invoke",
      invocation: {
        generationId: manifest.generationId,
        invocationId: "probe-live-session-1",
        callbackId: command.callbackId,
        kind: "command",
        payload: { arguments: "", context: { cwd: root } },
      },
    }), native));
    const parsed = JSON.parse(result.message);
    assert.deepEqual(parsed.usage, { tokens: 16000, contextWindow: 475000, percent: 3.4 });
    assert.deepEqual(parsed.levels, ["off", "minimal", "low", "medium", "high"]);
    assert.equal(parsed.current, "medium");
    assert.deepEqual(parsed.steering, ["steer now"]);
    assert.deepEqual(parsed.followUp, ["next step"]);
    assert.deepEqual(parsed.supportedHelper, ["off", "low", "medium", "high", "xhigh"]);
    assert.equal(parsed.clampedHelper, "low");
    assert.deepEqual(notifications, [{ type: "setThinkingLevel", level: "high" }]);

    await host.dispatch(JSON.stringify({ type: "retireGeneration", generationId: manifest.generationId }));
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
