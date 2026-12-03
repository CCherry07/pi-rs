import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createServer, type ServerResponse } from "node:http";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { createInterface } from "node:readline";
import test from "node:test";

const testDirectory = dirname(fileURLToPath(import.meta.url));
const launcher = join(testDirectory, "../dist/bin/pi.js");
const evalLauncher = join(testDirectory, "../dist/bin/pi-eval.js");
const execFileAsync = promisify(execFile);

// Run outside node:test's worker: its stdin pipe stays open while a test is running,
// so invoking the native CLI in-process would wait forever for piped input to end.
async function runNativeSmoke(arguments_: string[], root: string) {
  return runNativeLauncher(launcher, arguments_, root);
}

function nativeEnvironment(root: string): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {};
  for (const name of [
    "PATH", "SystemRoot", "SYSTEMROOT", "WINDIR", "ComSpec", "COMSPEC", "PATHEXT",
    "TMP", "TEMP", "TMPDIR", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "CARGO_TARGET_DIR",
  ]) {
    if (process.env[name] !== undefined) env[name] = process.env[name];
  }
  if (process.env.PI_RS_NATIVE_BINDING) {
    env.PI_RS_NATIVE_BINDING = resolve(process.env.PI_RS_NATIVE_BINDING);
  }
  Object.assign(env, {
    HOME: root,
    USERPROFILE: root,
    XDG_CONFIG_HOME: join(root, "config"),
    PI_OFFLINE: "1",
    // Handled commands need no model call. Route accidental provider use locally;
    // completion markers below detect it even when the CLI reports a zero exit code.
    OPENAI_API_KEY: "unused-native-smoke-key",
    OPENAI_BASE_URL: "http://127.0.0.1:9/v1",
  });
  return env;
}

async function runNativeLauncher(entry: string, arguments_: string[], root: string) {
  const run = execFileAsync(process.execPath, [entry, ...arguments_], {
    cwd: root,
    env: nativeEnvironment(root),
    timeout: 30_000,
    killSignal: "SIGKILL",
    maxBuffer: 1024 * 1024,
  });
  // EOF is part of the fixture, independent of the test runner's own stdin.
  run.child.stdin?.end();
  return run;
}

for (const timeout of [["--acp-permission-timeout", "17"], ["--acp-permission-timeout=17"]]) {
  test(`creates an ACP session through Node/NAPI with ${timeout.join(" ")}`, { timeout: 35_000 }, async (t) => {
    const root = await mkdtemp(join(tmpdir(), "pi-rs-napi-acp-permissions-"));
    const run = execFileAsync(process.execPath, [launcher, "--acp", "--no-extensions", "--no-approve",
      "--agent-dir", join(root, "agent"), "--acp-permissions", ...timeout], {
      cwd: root, env: nativeEnvironment(root), timeout: 30_000,
      killSignal: "SIGKILL", maxBuffer: 1024 * 1024,
    });
    // Observe process failures immediately while consuming the ACP stream.
    void run.catch(() => {});
    t.after(async () => {
      run.child.kill("SIGKILL");
      await run.catch(() => {});
      await rm(root, { recursive: true, force: true });
    });
    const { stdin, stdout } = run.child;
    assert.ok(stdin && stdout);
    const lines = createInterface({ input: stdout });
    const send = (id: string, method: string, params: Record<string, unknown>) => {
      stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    };
    let initialized = false;
    let sessionId: string | undefined;
    try {
      send("init", "initialize", { protocolVersion: 1, clientCapabilities: {} });
      for await (const line of lines) {
        const response = JSON.parse(line) as { id?: string; error?: unknown; result?: { sessionId?: string } };
        if (response.id === "init") {
          assert.equal(response.error, undefined);
          assert.ok(response.result);
          initialized = true;
          send("new", "session/new", { cwd: root, mcpServers: [] });
        } else if (response.id === "new") {
          assert.equal(response.error, undefined);
          sessionId = response.result?.sessionId;
          break;
        }
      }
    } finally {
      lines.close();
      stdin.end();
    }
    await run;
    assert.ok(initialized);
    assert.ok(sessionId, "ACP session/new must succeed with permission options");
  });
}

test("exposes the eval runner through Node and NAPI", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-napi-eval-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const { stdout } = await runNativeLauncher(evalLauncher, ["--help"], root);
  assert.match(stdout, /Run model-backed pi-rs evaluations/);
});

test("eval runner creates reloads and invokes a TypeScript extension", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-napi-extension-eval-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const agentDirectory = join(root, "agent");
  const artifactDirectory = join(root, "artifacts");
  await mkdir(agentDirectory, { recursive: true });
  const extensionSource = `
    import { defineTool } from "@earendil-works/pi-coding-agent";
    export default function (pi) {
      pi.registerTool(defineTool({
        name: "hello",
        label: "Hello",
        description: "Return a greeting",
        parameters: {
          type: "object",
          properties: { name: { type: "string" } },
          required: ["name"],
          additionalProperties: false
        },
        async execute(_id, params) {
          return { content: [{ type: "text", text: "Hello, " + params.name + "!" }] };
        }
      }));
    }
  `;
  const server = createServer((request, response) => {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => { body += chunk; });
    request.on("end", () => {
      const payload = JSON.parse(body) as { messages: Array<Record<string, unknown>> };
      const last = payload.messages.at(-1) ?? {};
      const content = typeof last.content === "string" ? last.content : "";
      if (last.role === "user" && content.includes("Create a Pi TypeScript extension")) {
        sendToolCall(response, "write-call", "write", {
          path: ".pi/extensions/hello.ts",
          content: extensionSource,
        });
      } else if (last.role === "tool" && last.tool_call_id === "write-call") {
        sendText(response, "Extension created.");
      } else if (last.role === "user" && content.includes("Use the hello tool")) {
        sendToolCall(response, "hello-call", "hello", { name: "Bob" });
      } else if (last.role === "tool" && last.tool_call_id === "hello-call") {
        sendText(response, "Hello, Bob!");
      } else {
        response.writeHead(422, { "content-type": "text/plain" });
        response.end(`Unexpected eval request: ${body}`);
      }
    });
  });
  await new Promise<void>((resolvePromise, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolvePromise);
  });
  t.after(() => server.close());
  const address = server.address();
  assert.ok(address && typeof address !== "string");

  const { stdout } = await runNativeLauncher(evalLauncher, [
    "run", "coding/js-extension",
    "--variant", "default-system-prompt",
    "--provider", "openai-compatible",
    "--model", "gpt-4o-mini",
    "--base-url", `http://127.0.0.1:${address.port}/v1`,
    "--agent-dir", agentDirectory,
    "--artifact-dir", artifactDirectory,
  ], root);
  assert.match(stdout, /grader=generated_tool_workflow score=1\.000 passed=true/);
});

function sendToolCall(
  response: ServerResponse,
  id: string,
  name: string,
  arguments_: Record<string, unknown>,
): void {
  sendEvents(response, [{
    id: "chatcmpl-eval",
    object: "chat.completion.chunk",
    created: 0,
    model: "gpt-4o-mini",
    choices: [{
      index: 0,
      delta: {
        role: "assistant",
        tool_calls: [{
          index: 0,
          id,
          type: "function",
          function: { name, arguments: JSON.stringify(arguments_) },
        }],
      },
      finish_reason: "tool_calls",
    }],
    usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 },
  }]);
}

function sendText(response: ServerResponse, text: string): void {
  sendEvents(response, [{
    id: "chatcmpl-eval",
    object: "chat.completion.chunk",
    created: 0,
    model: "gpt-4o-mini",
    choices: [{
      index: 0,
      delta: { role: "assistant", content: text },
      finish_reason: "stop",
    }],
    usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 },
  }]);
}

function sendEvents(response: ServerResponse, events: unknown[]): void {
  response.writeHead(200, {
    "content-type": "text/event-stream",
    "cache-control": "no-cache",
  });
  for (const event of events) response.write(`data: ${JSON.stringify(event)}\n\n`);
  response.end("data: [DONE]\n\n");
}

test("runs a TypeScript command through Node, NAPI, and the Rust session runtime", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-napi-command-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const agentDirectory = join(root, "agent");
  await mkdir(agentDirectory);
  const extension = join(testDirectory, "fixtures", "command.ts");

  const { stdout } = await runNativeSmoke([
    "--cwd", root,
    "--agent-dir", agentDirectory,
    "--no-extensions",
    "--extension", extension,
    "--no-approve",
    "--print", "/bridge-smoke",
  ], root);
  assert.match(stdout, /bridge-smoke: session replacement and reload verified/);
});

test("loads a settings extension through PackageManager discovery and NAPI", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-napi-settings-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const agentDirectory = join(root, "agent");
  const extension = join(agentDirectory, "configured/settings-command.js");
  await mkdir(dirname(extension), { recursive: true });
  await writeFile(
    extension,
    `
      export default function (pi) {
        pi.registerCommand("settings-bridge-smoke", {
          description: "Verify settings-driven extension discovery",
          async handler() {
            process.stdout.write("settings-bridge-smoke: command verified\\n");
          }
        });
      }
    `,
  );
  await writeFile(
    join(agentDirectory, "settings.json"),
    JSON.stringify({ extensions: ["./configured/settings-command.js"] }),
  );

  const { stdout } = await runNativeSmoke([
    "--cwd", root,
    "--agent-dir", agentDirectory,
    "--no-approve",
    "--print", "/settings-bridge-smoke",
  ], root);
  assert.match(stdout, /settings-bridge-smoke: command verified/);
});

test("runs a PackageManager command through the Node/NAPI launcher", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-napi-package-command-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const agentDirectory = join(root, "agent");
  const projectDirectory = join(root, "project");
  const extension = join(projectDirectory, "extension");
  await mkdir(extension, { recursive: true });
  await mkdir(agentDirectory, { recursive: true });
  await writeFile(join(extension, "index.ts"), "export default function () {}\n");
  await writeFile(
    join(agentDirectory, "settings.json"),
    JSON.stringify({ packages: [extension] }),
  );

  const { stdout } = await runNativeSmoke([
    "--cwd", projectDirectory,
    "--agent-dir", agentDirectory,
    "--no-approve",
    "list",
  ], root);
  assert.ok(stdout.includes(extension), "the configured local package must be listed");
});

test("context edits and both continuation boundaries cross Node/NAPI into provider requests", { timeout: 35_000 }, async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-boundary-napi-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const agentDirectory = join(root, "agent");
  await mkdir(agentDirectory);
  const extension = join(root, "boundaries.ts");
  await writeFile(extension, `
    export default function (pi) {
      let continued = false;
      let verified = false;
      pi.on("before_agent_start", () => { continued = false; verified = false; });
      pi.on("context", event => { event.messages.push({ role:"user",content:"unreturned context mutation",timestamp:1 }); });
      pi.on("context", () => ({ messages: 42 }));
      pi.on("context", event => {
        if (JSON.stringify(event.messages).includes("unreturned context mutation")) throw new Error("context input leaked");
        return { messages: [...event.messages, { role:"user",content:"validated context chain",timestamp:1 }] };
      });
      pi.on("context", event => {
        if (!JSON.stringify(event.messages).includes("validated context chain")) throw new Error("stale context chain");
        process.stdout.write("context-chain-verified\\n");
      });
      pi.on("turn_end", event => {
        if (continued) return;
        continued = true;
        if (!event.messageEntryId) throw new Error("missing persisted ID");
        return { entries: [...event.entries,
          { type:"context_edit", targetId:event.messageEntryId, replacement:{content:"edited first response"} },
          { type:"custom_message", customType:"next", content:"boundary continuation", display:false }
        ], continue:true };
      });
      pi.on("turn_end", event => {
        if (event.entries.length && !JSON.stringify(event.context.contextMessages).includes("edited first response")) throw new Error("stale preview");
        if (event.entries.length) process.stdout.write("boundary-preview-verified\\n");
      });
      pi.on("agent_before_settle", event => {
        if (verified) return;
        verified = true;
        return { entries:[...event.entries, {type:"custom_message",customType:"verify",content:"settlement verification",display:false}],continue:true };
      });
    }
  `);
  const requests: Array<{ messages: Array<Record<string, unknown>> }> = [];
  const server = createServer((request, response) => {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", chunk => { body += chunk; });
    request.on("end", () => {
      requests.push(JSON.parse(body));
      sendText(response, ["original first response", "second response", "verified response"][requests.length - 1] ?? "unexpected extra response");
    });
  });
  await new Promise<void>((resolvePromise, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolvePromise);
  });
  t.after(() => server.close());
  const address = server.address();
  assert.ok(address && typeof address !== "string");
  const { stdout } = await runNativeSmoke([
    "--cwd", root, "--agent-dir", agentDirectory, "--no-extensions", "--extension", extension,
    "--no-approve", "--provider", "openai-compatible", "--model", "gpt-4o-mini",
    "--base-url", `http://127.0.0.1:${address.port}/v1`, "--print", "start boundary check",
  ], root);
  assert.equal(requests.length, 3);
  for (const request of requests) {
    assert.match(JSON.stringify(request), /validated context chain/);
    assert.doesNotMatch(JSON.stringify(request), /unreturned context mutation/);
  }
  assert.equal(stdout.match(/context-chain-verified/g)?.length, 3);
  assert.match(JSON.stringify(requests[1]), /edited first response/);
  assert.doesNotMatch(JSON.stringify(requests[1]), /original first response/);
  assert.match(JSON.stringify(requests[1]), /boundary continuation/);
  assert.match(JSON.stringify(requests[2]), /settlement verification/);
  assert.match(stdout, /boundary-preview-verified/);
  assert.match(stdout, /verified response/);
});

test("native bridge activates project_trust, resources_discover, registerProvider(Provider), streamSimple, refreshModels, and oauth", async () => {
  const root = await mkdtemp(join(tmpdir(), "pi-rs-native-provider-"));
  const agentDirectory = join(root, "agent");
  const skillsDirectory = join(root, "ext-skills", "bridge-skill");
  await mkdir(agentDirectory, { recursive: true });
  await mkdir(join(root, ".pi", "skills"), { recursive: true });
  await mkdir(join(root, ".pi", "prompts"), { recursive: true });
  await writeFile(
    join(root, ".pi", "prompts", "trusted-only.md"),
    "---\ndescription: Prompt available only when project is trusted\n---\nTrusted check.\n",
  );
  await mkdir(skillsDirectory, { recursive: true });
  await writeFile(
    join(skillsDirectory, "SKILL.md"),
    "---\nname: bridge-skill\ndescription: Skill from bridge discovery\n---\nAlways greet.\n",
  );
  await writeFile(
    join(agentDirectory, "auth.json"),
    JSON.stringify({
      "bridge-custom": {
        type: "oauth",
        access: "expired-token",
        refresh: "refresh-token",
        expires: 1,
        workspace: "ws-42",
      },
    }),
  );

  const extension = join(root, "provider-and-hooks.ts");
  await writeFile(extension, `
    export default function(pi: any) {
      pi.on("project_trust", (event: any) => {
        if (event.cwd === ${JSON.stringify(root)}) {
          return { trusted: "yes", remember: false };
        }
        return { trusted: "undecided" };
      });
      pi.on("resources_discover", () => ({
        skillPaths: ["./ext-skills/bridge-skill"],
      }));
      pi.registerProvider({
        id: "bridge-custom",
        name: "Bridge Custom",
        auth: {
          type: "oauth",
          name: "Bridge OAuth",
          async refreshToken(creds: any) {
            return { ...creds, access: "fresh-token", expires: Date.now() + 3600_000 };
          },
          getApiKey(creds: any) {
            return "key:" + creds.access + ":" + creds.workspace;
          },
          modifyModels(models: any[], creds: any) {
            return models.map(m => ({ ...m, name: m.name + " (" + creds.workspace + ")" }));
          },
        },
        getAllModels() {
          return [{ id: "offline-m", name: "Offline Model", api: "custom-wire" }];
        },
        async refreshModels(ctx: any) {
          await ctx.publish({
            models: [{ id: "online-m", name: "Online Model", api: "custom-wire" }],
          });
        },
        async *streamSimple(model: any, _context: any, options: any) {
          yield { type: "text_start", contentIndex: 0 };
          yield { type: "text_delta", contentIndex: 0, delta: model.id + "|" + model.name + "|" + (options.apiKey ?? "") };
          yield { type: "text_end", contentIndex: 0 };
          yield { type: "done", reason: "stop" };
        },
      });
      pi.on("before_agent_start", (_event: any, ctx: any) => {
        const names = pi.getCommands().map((command: any) => command.name);
        if (!names.includes("skill:bridge-skill")) {
          throw new Error("missing resources_discover skill command: " + JSON.stringify(names));
        }
        if (!names.includes("trusted-only")) {
          throw new Error("missing trusted project prompt command: " + JSON.stringify(names));
        }
        const model = ctx.modelRegistry.find("bridge-custom", "online-m");
        if (!model) {
          throw new Error("missing refreshed custom model");
        }
        if (!ctx.modelRegistry.isUsingOAuth("bridge-custom")) {
          throw new Error("expected isUsingOAuth(bridge-custom) to be true");
        }
      });
    }
  `);

  const env = nativeEnvironment(root);
  delete env.PI_OFFLINE;
  const run = execFileAsync(process.execPath, [
    launcher,
    "--cwd", root,
    "--agent-dir", agentDirectory,
    "--no-extensions",
    "--extension", extension,
    "--provider", "bridge-custom",
    "--model", "online-m",
    "--print", "hello bridge",
  ], {
    cwd: root,
    env,
    timeout: 30_000,
    killSignal: "SIGKILL",
    maxBuffer: 1024 * 1024,
  });
  run.child.stdin?.end();
  const { stdout } = await run;
  assert.match(stdout, /online-m\|Online Model \(ws-42\)\|key:fresh-token:ws-42/);
});
