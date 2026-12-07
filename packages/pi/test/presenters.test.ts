import assert from "node:assert/strict";
import { mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { ExtensionHost } from "../src/runtime/extension-host.js";
import { parseGenerationManifest } from "../src/protocol/extension.js";
import { uiSnapshotSchema } from "../src/protocol/ui-frame.js";
import { ExtensionTranscript } from "../src/ui/transcript.js";
import type { NativeExtensionContext } from "../src/host/native-binding.js";
import { presentationSchema, type Presentation } from "../src/protocol/presentation.js";

const snapshot = (
  payload: Record<string, unknown>,
  options: {
    fingerprint?: string;
    toolsExpanded?: boolean;
    preferences?: { density: "compact" | "comfortable"; iconSet: "unicode" | "ascii" | "nerd" };
  } = {},
) =>
  uiSnapshotSchema.parse({
    columns: 80,
    rows: 24,
    editorText: "",
    toolsExpanded: options.toolsExpanded ?? false,
    transcriptWidth: 72,
    presentationPreferences: options.preferences,
    transcript: [{ index: 0, fingerprint: options.fingerprint ?? "fp-1", payload }],
  });

const rustBaseBashPresentation = (): Presentation => ({
  frame: { kind: "boxed", bg: { type: "semantic", color: "toolSuccessBg" } },
  header: {
    spans: [
      { text: "$ cargo test", style: { fg: { type: "semantic", color: "toolTitle" }, modifiers: { bold: true } } },
    ],
  },
  body: [
    {
      type: "paragraph",
      text: "test result: ok. 12 passed",
      style: { fg: { type: "semantic", color: "toolOutput" } },
      maxLines: 5,
      tail: true,
    },
  ],
  collapsible: true,
});

test("JS tool presenters run in reverse registration order and wrap Rust basePresentation via next()", () => {
  const transcript = new ExtensionTranscript(() => {});
  const order: string[] = [];

  transcript.registerToolPresenter({
    matches: "bash",
    present(ctx, next) {
      order.push(`inner:${ctx.preferences.density}:${ctx.preferences.iconSet}`);
      const base = next();
      assert.ok(base, "innermost next() should return Rust basePresentation");
      // Mutate returned clone to verify caller gets an isolated copy.
      base.header.spans.push({ text: " [inner]" });
      return base;
    },
  });

  transcript.registerToolPresenter({
    matches: "*",
    present(ctx, next) {
      order.push(`outer:${ctx.toolName}`);
      const inner = next();
      assert.ok(inner);
      return {
        ...inner,
        frame: {
          kind: "bordered",
          title: "audited-shell",
          color: { type: "slot", key: "audit.border", fallback: "accent" },
        },
        icon: { kind: "spinner", style: { fg: { type: "semantic", color: "accent" } } },
        footer: {
          spans: [{ text: `hint=${ctx.expandHint}`, style: { fg: { type: "semantic", color: "dim" } } }],
        },
      };
    },
  });

  const base = rustBaseBashPresentation();
  const payload = {
    kind: "tool",
    name: "bash",
    toolCallId: "call-bash-1",
    args: { command: "cargo test" },
    cwd: "/workspace",
    executionStarted: true,
    isPending: false,
    isRunning: false,
    isPartial: false,
    isError: false,
    expandHint: "ctrl+o",
    basePresentation: base,
  };

  const rendered = transcript.render(snapshot(payload));
  assert.equal(rendered.length, 1);
  assert.equal(rendered[0]!.root, undefined);
  const doc = rendered[0]!.presentation;
  assert.ok(doc);
  assert.deepEqual(order, ["outer:bash", "inner:comfortable:unicode"]);
  assert.deepEqual(doc.frame, {
    kind: "bordered",
    title: "audited-shell",
    color: { type: "slot", key: "audit.border", fallback: "accent" },
  });
  assert.deepEqual(doc.icon, {
    kind: "spinner",
    style: { fg: { type: "semantic", color: "accent" } },
  });
  assert.equal(doc.header.spans.map((s) => s.text).join(""), "$ cargo test [inner]");
  assert.equal(doc.footer?.spans[0]?.text, "hint=ctrl+o");
  // Original base object in payload was not mutated by clonePresentation.
  assert.equal(base.header.spans.length, 1);

  // Changing presentation preferences invalidates cache and passes updated preferences.
  const compactRendered = transcript.render(
    snapshot(payload, { preferences: { density: "compact", iconSet: "ascii" } }),
  );
  assert.equal(compactRendered.length, 1);
  assert.deepEqual(order, ["outer:bash", "inner:comfortable:unicode", "outer:bash", "inner:compact:ascii"]);
  transcript.dispose();
});

test("registerTool({ present }) and registerMessagePresenter support matchers, fallback, and legacy coexistence", () => {
  const transcript = new ExtensionTranscript(() => {});

  transcript.registerTool("deploy_check", {
    present(ctx) {
      return {
        frame: { kind: "rail", color: { type: "slot", key: "deploy.rail", fallback: "info" } },
        icon: { kind: "symbol", glyph: ctx.preferences.iconSet === "ascii" ? "[ok]" : "✓" },
        header: { spans: [{ text: `deploy ${String(ctx.args.env ?? "prod")}` }] },
        body: [
          {
            type: "tree",
            nodes: [
              {
                label: { spans: [{ text: "healthcheck" }] },
                body: [{ type: "keyValues", entries: [["status", "200"]] }],
              },
            ],
          },
        ],
      };
    },
  });

  // Presenter that declines handling (`undefined`) falls back cleanly to legacy renderCall/renderResult.
  transcript.registerTool("legacy_tool", {
    renderCall: () => ({ id: "call", type: "text", text: "legacy call" }),
  });
  transcript.registerToolPresenter({
    matches: ["legacy_tool"],
    present: () => undefined,
  });

  transcript.registerMessagePresenter({
    matches: (customType) => customType.startsWith("audit:"),
    present(ctx, next) {
      const base = next();
      return {
        frame: { kind: "boxed", bg: { type: "semantic", color: "customMessageBg" } },
        header: {
          spans: [
            { text: `[${ctx.customType}] `, style: { fg: { type: "semantic", color: "customMessageLabel" }, modifiers: { bold: true } } },
            { text: base ? base.header.spans.map((s) => s.text).join("") : ctx.fallback },
          ],
        },
        body: [{ type: "markdown", text: String(ctx.entry.content ?? ""), maxLines: 4 }],
      };
    },
  });

  const deploy = transcript.render(
    snapshot(
      { kind: "tool", name: "deploy_check", toolCallId: "d-1", args: { env: "staging" }, cwd: "/" },
      { preferences: { density: "comfortable", iconSet: "ascii" } },
    ),
  )[0]!;
  assert.ok(deploy.presentation);
  assert.equal(deploy.presentation.icon?.kind, "symbol");
  if (deploy.presentation.icon?.kind === "symbol") {
    assert.equal(deploy.presentation.icon.glyph, "[ok]");
  }
  assert.equal(deploy.presentation.body?.[0]?.type, "tree");

  const legacy = transcript.render(
    snapshot({ kind: "tool", name: "legacy_tool", toolCallId: "l-1", args: {}, cwd: "/" }),
  )[0]!;
  assert.equal(legacy.presentation, undefined);
  assert.ok(legacy.root);

  const msg = transcript.render(
    snapshot({
      kind: "customMessage",
      customType: "audit:policy",
      fallback: "fallback text",
      entry: { id: "m-1", customType: "audit:policy", content: "**verified**" },
      basePresentation: {
        frame: { kind: "plain" },
        header: { spans: [{ text: "rust-base" }] },
      },
    }),
  )[0]!;
  assert.ok(msg.presentation);
  assert.equal(msg.presentation.header.spans.map((s) => s.text).join(""), "[audit:policy] rust-base");
  assert.deepEqual(msg.presentation.body, [{ type: "markdown", text: "**verified**", maxLines: 4 }]);
  transcript.dispose();
});

test("presentationSchema validates all block variants and rejects invalid style colors", () => {
  const valid = presentationSchema.parse({
    frame: { kind: "boxed", bg: { type: "semantic", color: "toolPendingBg" } },
    icon: { kind: "spinner" },
    header: { spans: [{ text: "check" }] },
    body: [
      { type: "line", spans: [{ text: "inline", style: { fg: { type: "rgb", r: 10, g: 20, b: 30 } } }] },
      { type: "paragraph", text: "tail", maxLines: 3, tail: true },
      { type: "markdown", text: "# title", maxLines: 5 },
      { type: "code", code: "const x = 1;", language: "ts", startLine: 1, maxLines: 5 },
      {
        type: "diff",
        diff: "-1 a\n+1 b",
        firstChangedLine: 1,
        filePath: "src/app.ts",
        maxLines: 20,
        contextLines: 3,
        split: true,
        splitMinWidth: 72,
        showExpandHint: true,
      },
      { type: "tree", nodes: [{ label: { spans: [{ text: "leaf" }] } }] },
      { type: "image", mimeType: "image/png", data: "AAAA", alt: "img" },
      { type: "keyValues", entries: [["k", "v"]] },
    ],
    collapsible: true,
  });
  assert.equal(valid.body?.length, 8);

  assert.throws(() =>
    presentationSchema.parse({
      frame: { kind: "plain" },
      header: { spans: [{ text: "bad", style: { fg: { type: "semantic", color: "notAColor" } } }] },
    }),
  );
});

test("ExtensionHost exposes registerToolPresenter, registerMessagePresenter, and tool.present on PiExtensionAPI", async () => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-js-presenters-"));
  const extPath = join(root, "presenters-ext.ts");
  await writeFile(
    extPath,
    `
    export default function (pi: any) {
      pi.registerTool({
        name: "ping_service",
        description: "Ping a service",
        parameters: { type: "object" },
        execute: async () => ({ content: [{ type: "text", text: "pong" }] }),
        present(ctx: any) {
          return {
            frame: { kind: "rail", color: { type: "slot", key: "ping.rail", fallback: "success" } },
            icon: { kind: "symbol", glyph: ctx.preferences.iconSet === "ascii" ? "[+]" : "●" },
            header: { spans: [{ text: "ping " + String(ctx.args.host ?? "localhost") }] },
          };
        },
      });
      pi.registerToolPresenter({
        matches: "bash",
        present(ctx: any, next: any) {
          const base = next();
          if (!base) return undefined;
          base.header.spans.push({ text: " [js-wrapped:" + ctx.preferences.density + "]" });
          return base;
        },
      });
      pi.registerMessagePresenter({
        matches: "status_card",
        present(ctx: any) {
          return {
            frame: { kind: "plain" },
            header: { spans: [{ text: "card:" + String(ctx.entry.content ?? "") }] },
          };
        },
      });
      pi.on("session_start", () => {});
    }
    `,
  );

  const host = new ExtensionHost();
  const manifest = parseGenerationManifest(
    await host.dispatch(
      JSON.stringify({
        type: "prepareGeneration",
        request: { projectTrusted: true, extensionPaths: [extPath], mode: "tui" },
      }),
    ),
  );

  const frames: Array<{
    renderTranscript: boolean;
    transcript: Array<{ index: number; fingerprint: string; root?: unknown; presentation?: Presentation }>;
  }> = [];
  let pending: ((value: string) => void) | undefined;

  const currentSnapshot = {
    columns: 80,
    rows: 24,
    editorText: "",
    toolsExpanded: false,
    transcriptWidth: 72,
    presentationPreferences: { density: "compact", iconSet: "ascii" },
    transcript: [
      {
        index: 0,
        fingerprint: "fp-ping",
        payload: { kind: "tool", name: "ping_service", toolCallId: "t-0", args: { host: "api.local" }, cwd: "/" },
      },
      {
        index: 1,
        fingerprint: "fp-bash",
        payload: {
          kind: "tool",
          name: "bash",
          toolCallId: "t-1",
          args: { command: "cargo test" },
          cwd: "/",
          basePresentation: rustBaseBashPresentation(),
        },
      },
      {
        index: 2,
        fingerprint: "fp-msg",
        payload: {
          kind: "customMessage",
          customType: "status_card",
          entry: { id: "m-2", customType: "status_card", content: "ready" },
        },
      },
    ],
  };

  const client: NativeExtensionContext = {
    query: () => JSON.stringify(currentSnapshot),
    notify: () => {},
    request: (raw) => {
      frames.push(JSON.parse(raw).frame);
      return new Promise((resolve) => {
        pending = resolve;
      });
    },
  };

  const uiStart = manifest.sessionPlugins[0]?.hooks.find((h) => h.callbackId.endsWith(":ui-start"));
  assert.ok(uiStart, "ui-start session_start hook should be registered");
  await host.dispatch(
    JSON.stringify({
      type: "invoke",
      invocation: {
        invocationId: "start-1",
        generationId: manifest.generationId,
        callbackId: uiStart.callbackId,
        kind: "sessionHook",
        payload: {
          hook: "session_start",
          context: { cwd: root },
          event: { type: "session_start" },
        },
      },
    }),
    client,
  );
  // Allow surface exchange microtask to publish the frame.
  await new Promise((resolve) => setImmediate(resolve));
  const frame = frames.at(-1);
  assert.ok(frame, "expected published UI surface frame");
  assert.equal(frame.renderTranscript, true);
  assert.equal(frame.transcript.length, 3);
  assert.equal(frame.transcript[0]!.presentation?.header.spans[0]?.text, "ping api.local");
  assert.equal(
    frame.transcript[1]!.presentation?.header.spans.map((s) => s.text).join(""),
    "$ cargo test [js-wrapped:compact]",
  );
  assert.equal(frame.transcript[2]!.presentation?.header.spans[0]?.text, "card:ready");

  pending?.(JSON.stringify({ type: "closed" }));
  await host.dispatch(JSON.stringify({ type: "retireGeneration", generationId: manifest.generationId }));
});
