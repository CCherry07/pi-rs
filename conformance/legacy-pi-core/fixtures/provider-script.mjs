import { createServer } from "node:http";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";

function deferred() {
  return Promise.withResolvers();
}

function parseBody(rawBody) {
  try {
    return JSON.parse(rawBody);
  } catch {
    return undefined;
  }
}

function cloneJson(value) {
  return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
}

function frame(value) {
  return `data: ${typeof value === "string" ? value : JSON.stringify(value)}\n\n`;
}

export function completionFrames(
  chunks,
  {
    id = "c02-fixture",
    model = "fixture-model",
    terminal = true,
    finishReason = "stop",
    usage = { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
  } = {},
) {
  if (!Array.isArray(chunks) || chunks.some((chunk) => typeof chunk !== "string")) {
    throw new TypeError("Completion chunks must be a string array");
  }
  const frames = chunks.map((chunk, index) => frame({
    id,
    object: "chat.completion.chunk",
    model,
    choices: [{
      index: 0,
      delta: { ...(index === 0 ? { role: "assistant" } : {}), content: chunk },
      finish_reason: null,
    }],
  }));
  if (terminal) {
    frames.push(frame({
      id,
      object: "chat.completion.chunk",
      model,
      choices: [{ index: 0, delta: {}, finish_reason: finishReason }],
      usage,
    }));
    frames.push(frame("[DONE]"));
  }
  return frames;
}

export function toolCallFrames(
  calls,
  {
    id = "c02-tool-fixture",
    model = "fixture-model",
    usage = { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
  } = {},
) {
  if (!Array.isArray(calls) || calls.length === 0) {
    throw new TypeError("Tool calls must be a non-empty array");
  }
  const toolCalls = calls.map((call, index) => {
    if (
      call === null ||
      typeof call !== "object" ||
      typeof call.id !== "string" ||
      typeof call.name !== "string"
    ) {
      throw new TypeError("Each tool call must include string id and name fields");
    }
    return {
      index,
      id: call.id,
      type: "function",
      function: {
        name: call.name,
        arguments: JSON.stringify(call.arguments ?? {}),
      },
    };
  });
  return [
    frame({
      id,
      object: "chat.completion.chunk",
      model,
      choices: [{
        index: 0,
        delta: { role: "assistant", tool_calls: toolCalls },
        finish_reason: "tool_calls",
      }],
      usage,
    }),
    frame("[DONE]"),
  ];
}

export async function configureScriptedProvider({
  sandbox,
  endpoint,
  baseUrl,
  retry = { enabled: false, maxRetries: 0, baseDelayMs: 0 },
  compaction = { enabled: false },
}) {
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [{
          id: "fixture-model",
          name: "Fixture Model",
          contextWindow: 32_000,
          maxTokens: 1_024,
        }],
      },
    },
  }));
  await writeFile(join(sandbox.agentDir, "settings.json"), JSON.stringify({ retry, compaction }));
  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--provider",
    "fixture",
    "--model",
    "fixture-model",
    "--no-approve",
  ];
  if (endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  return arguments_;
}

async function writeResponse(response, text, end) {
  if (text.length > 0) {
    await new Promise((resolve, reject) => {
      response.write(text, (error) => {
        if (error) reject(error);
        else resolve();
      });
    });
  }
  if (end) {
    await new Promise((resolve) => response.end(resolve));
  }
}

export class ScriptedTurnServer {
  #server;
  #entries = [];
  #requestWaiters = new Map();
  #closePromise;

  constructor(server) {
    this.#server = server;
    const address = server.address();
    if (address === null || typeof address === "string") {
      throw new Error("Scripted provider did not bind a TCP address");
    }
    this.baseUrl = `http://127.0.0.1:${address.port}/v1`;
  }

  static async start() {
    let instance;
    const server = createServer((request, response) => instance.#accept(request, response));
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", resolve);
    });
    instance = new ScriptedTurnServer(server);
    return instance;
  }

  #accept(request, response) {
    const chunks = [];
    request.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
    request.on("end", () => {
      const rawBody = Buffer.concat(chunks).toString("utf8");
      const index = this.#entries.length;
      const closed = deferred();
      const entry = {
        index,
        method: request.method ?? null,
        url: request.url ?? null,
        headers: { ...request.headers },
        rawHeaders: [...request.rawHeaders],
        rawBody,
        body: parseBody(rawBody),
        state: "held",
        clientAborted: false,
        request,
        response,
        closed,
      };
      const markClientAbort = () => {
        if (["held", "streaming"].includes(entry.state)) {
          entry.state = "client-aborted";
          entry.clientAborted = true;
        }
        closed.resolve();
      };
      request.once("aborted", markClientAbort);
      response.once("close", markClientAbort);
      this.#entries.push(entry);
      this.#requestWaiters.get(index)?.resolve(this.#snapshot(entry));
      this.#requestWaiters.delete(index);
    });
  }

  #entry(index) {
    if (!Number.isSafeInteger(index) || index < 0) {
      throw new TypeError("Request index must be a non-negative safe integer");
    }
    const entry = this.#entries[index];
    if (entry === undefined) throw new RangeError(`Provider request ${index} has not arrived`);
    return entry;
  }

  #snapshot(entry) {
    return Object.freeze({
      index: entry.index,
      method: entry.method,
      url: entry.url,
      headers: Object.freeze({ ...entry.headers }),
      rawHeaders: Object.freeze([...entry.rawHeaders]),
      rawBody: entry.rawBody,
      body: cloneJson(entry.body),
      state: entry.state,
      clientAborted: entry.clientAborted,
    });
  }

  awaitRequest(index) {
    if (!Number.isSafeInteger(index) || index < 0) {
      return Promise.reject(new TypeError("Request index must be a non-negative safe integer"));
    }
    const entry = this.#entries[index];
    if (entry !== undefined) return Promise.resolve(this.#snapshot(entry));
    let waiter = this.#requestWaiters.get(index);
    if (waiter === undefined) {
      waiter = deferred();
      this.#requestWaiters.set(index, waiter);
    }
    return waiter.promise;
  }

  async release(
    index,
    {
      status = 200,
      headers = { "content-type": "text/event-stream" },
      frames = [],
      body,
      end = true,
    } = {},
  ) {
    const entry = this.#entry(index);
    if (entry.state !== "held") throw new Error(`Provider request ${index} is ${entry.state}`);
    const text = body === undefined ? frames.join("") : body;
    if (typeof text !== "string") throw new TypeError("Provider response body must be a string");
    entry.response.writeHead(status, headers);
    entry.state = end ? "released" : "streaming";
    await writeResponse(entry.response, text, end);
    return this.#snapshot(entry);
  }

  async failBeforeHeaders(index) {
    const entry = this.#entry(index);
    if (entry.state !== "held") throw new Error(`Provider request ${index} is ${entry.state}`);
    entry.state = "failed-before-headers";
    entry.response.destroy();
    await new Promise((resolve) => setImmediate(resolve));
    return this.#snapshot(entry);
  }

  async failMidStream(index, { frames = completionFrames(["partial"], { terminal: false }) } = {}) {
    const entry = this.#entry(index);
    if (entry.state !== "held") throw new Error(`Provider request ${index} is ${entry.state}`);
    entry.response.writeHead(200, { "content-type": "text/event-stream" });
    entry.state = "streaming";
    await writeResponse(entry.response, frames.join(""), false);
    entry.state = "failed-mid-stream";
    entry.response.destroy();
    await new Promise((resolve) => setImmediate(resolve));
    return this.#snapshot(entry);
  }

  async awaitClientClose(index) {
    const entry = this.#entry(index);
    if (entry.response.closed || entry.clientAborted) return this.#snapshot(entry);
    await entry.closed.promise;
    return this.#snapshot(entry);
  }

  history() {
    return Object.freeze(this.#entries.map((entry) => this.#snapshot(entry)));
  }

  close() {
    if (this.#closePromise === undefined) {
      this.#closePromise = new Promise((resolve, reject) => {
        this.#server.closeAllConnections?.();
        this.#server.close((error) => {
          if (error) reject(error);
          else resolve();
        });
      });
    }
    return this.#closePromise;
  }
}
