import { createServer } from "node:http";
import { crc32 } from "node:zlib";

export const FAMILY_SECRETS = Object.freeze({
  "fake-oauth": {
    access: "fake-oauth-access-c05-marker",
    refresh: "fake-oauth-refresh-c05-marker",
  },
  "anthropic-messages": { key: "fake-anthropic-key-c05-marker" },
  "openai-chat-completions": { key: "fake-openai-chat-key-c05-marker" },
  "openai-responses": { key: "fake-openai-resp-key-c05-marker" },
  "google-generate-content": { key: "fake-google-key-c05-marker" },
  "aws-bedrock-eventstream": { key: "fake-bedrock-bearer-c05-marker" },
});

function encodeEventStreamHeader(name, value) {
  const nameBytes = Buffer.from(name, "utf8");
  const valueBytes = Buffer.from(value, "utf8");
  const header = Buffer.alloc(1 + nameBytes.length + 1 + 2 + valueBytes.length);
  let offset = 0;
  header.writeUInt8(nameBytes.length, offset);
  offset += 1;
  nameBytes.copy(header, offset);
  offset += nameBytes.length;
  header.writeUInt8(7, offset); // string header type
  offset += 1;
  header.writeUInt16BE(valueBytes.length, offset);
  offset += 2;
  valueBytes.copy(header, offset);
  return header;
}

export function encodeBedrockEventFrame(eventType, payload) {
  const headers = Buffer.concat([
    encodeEventStreamHeader(":message-type", "event"),
    encodeEventStreamHeader(":event-type", eventType),
    encodeEventStreamHeader(":content-type", "application/json"),
  ]);
  const body = Buffer.from(JSON.stringify(payload), "utf8");
  const totalLength = 12 + headers.length + body.length + 4;
  const frame = Buffer.alloc(totalLength);
  frame.writeUInt32BE(totalLength, 0);
  frame.writeUInt32BE(headers.length, 4);
  frame.writeUInt32BE(crc32(frame.subarray(0, 8)) >>> 0, 8);
  headers.copy(frame, 12);
  body.copy(frame, 12 + headers.length);
  frame.writeUInt32BE(crc32(frame.subarray(0, totalLength - 4)) >>> 0, totalLength - 4);
  return frame;
}

function validateAndRespond(variant, request, body, response) {
  const url = request.url ?? "";
  const method = request.method ?? "";
  const headers = request.headers ?? {};
  const replyText = `family-${variant}-ok`;

  if (variant === "openai-chat-completions" || variant === "fake-oauth") {
    const expectedToken = variant === "fake-oauth"
      ? FAMILY_SECRETS["fake-oauth"].access
      : FAMILY_SECRETS["openai-chat-completions"].key;
    const schemaValid = method === "POST" &&
      url === "/v1/chat/completions" &&
      body?.model === "family-model" &&
      Array.isArray(body?.messages) &&
      body?.stream === true &&
      !Object.hasOwn(body ?? {}, "input") &&
      !Object.hasOwn(body ?? {}, "contents");
    const authValid = headers.authorization === `Bearer ${expectedToken}`;
    if (!schemaValid || !authValid) {
      response.writeHead(400, { "content-type": "application/json" });
      response.end(JSON.stringify({ error: { message: "strict schema/auth mismatch" } }));
      return { schemaValid, authValid };
    }
    response.writeHead(200, { "content-type": "text/event-stream" });
    const chunk = {
      id: "c05-chat",
      object: "chat.completion.chunk",
      model: "family-model",
      choices: [{ index: 0, delta: { role: "assistant", content: replyText }, finish_reason: null }],
    };
    const end = {
      id: "c05-chat",
      object: "chat.completion.chunk",
      model: "family-model",
      choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
      usage: { prompt_tokens: 4, completion_tokens: 2, total_tokens: 6 },
    };
    response.end(`data: ${JSON.stringify(chunk)}\n\ndata: ${JSON.stringify(end)}\n\ndata: [DONE]\n\n`);
    return { schemaValid, authValid };
  }

  if (variant === "openai-responses") {
    const expectedToken = FAMILY_SECRETS["openai-responses"].key;
    const schemaValid = method === "POST" &&
      url === "/v1/responses" &&
      body?.model === "family-model" &&
      Array.isArray(body?.input) &&
      body?.stream === true &&
      !Object.hasOwn(body ?? {}, "messages");
    const authValid = headers.authorization === `Bearer ${expectedToken}`;
    if (!schemaValid || !authValid) {
      response.writeHead(400, { "content-type": "application/json" });
      response.end(JSON.stringify({ error: { message: "strict responses schema/auth mismatch" } }));
      return { schemaValid, authValid };
    }
    const events = [
      { type: "response.created", response: { id: "resp_c05", status: "in_progress" } },
      {
        type: "response.output_item.added",
        output_index: 0,
        item: { type: "message", id: "msg_c05", role: "assistant", status: "in_progress", content: [] },
      },
      {
        type: "response.content_part.added",
        item_id: "msg_c05",
        output_index: 0,
        content_index: 0,
        part: { type: "output_text", text: "" },
      },
      {
        type: "response.output_text.delta",
        item_id: "msg_c05",
        output_index: 0,
        content_index: 0,
        delta: replyText,
      },
      {
        type: "response.output_item.done",
        output_index: 0,
        item: {
          type: "message",
          id: "msg_c05",
          role: "assistant",
          status: "completed",
          content: [{ type: "output_text", text: replyText }],
        },
      },
      {
        type: "response.completed",
        response: {
          id: "resp_c05",
          status: "completed",
          usage: {
            input_tokens: 4,
            output_tokens: 2,
            total_tokens: 6,
            input_tokens_details: { cached_tokens: 0 },
          },
        },
      },
    ];
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.end(events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join(""));
    return { schemaValid, authValid };
  }

  if (variant === "anthropic-messages") {
    const expectedKey = FAMILY_SECRETS["anthropic-messages"].key;
    const parsedUrl = new URL(url, "http://127.0.0.1");
    const schemaValid = method === "POST" &&
      parsedUrl.pathname === "/v1/messages" &&
      body?.model === "family-model" &&
      Array.isArray(body?.messages) &&
      body?.stream === true &&
      typeof headers["anthropic-version"] === "string";
    const authValid = headers["x-api-key"] === expectedKey ||
      headers.authorization === `Bearer ${expectedKey}`;
    if (!schemaValid || !authValid) {
      response.writeHead(400, { "content-type": "application/json" });
      response.end(JSON.stringify({ type: "error", error: { type: "invalid_request_error", message: "strict anthropic schema/auth mismatch" } }));
      return { schemaValid, authValid };
    }
    const events = [
      {
        type: "message_start",
        message: {
          id: "msg_c05",
          type: "message",
          role: "assistant",
          model: "family-model",
          content: [],
          stop_reason: null,
          usage: { input_tokens: 4, output_tokens: 0 },
        },
      },
      { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
      { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: replyText } },
      { type: "content_block_stop", index: 0 },
      { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 2 } },
      { type: "message_stop" },
    ];
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.end(events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join(""));
    return { schemaValid, authValid };
  }

  if (variant === "google-generate-content") {
    const expectedKey = FAMILY_SECRETS["google-generate-content"].key;
    const parsedUrl = new URL(url, "http://127.0.0.1");
    const schemaValid = method === "POST" &&
      parsedUrl.pathname === "/v1beta/models/family-model:streamGenerateContent" &&
      Array.isArray(body?.contents) &&
      !Object.hasOwn(body ?? {}, "messages");
    const authValid = headers["x-goog-api-key"] === expectedKey ||
      parsedUrl.searchParams.get("key") === expectedKey;
    if (!schemaValid || !authValid) {
      response.writeHead(400, { "content-type": "application/json" });
      response.end(JSON.stringify({ error: { message: "strict google schema/auth mismatch" } }));
      return { schemaValid, authValid };
    }
    const payload = {
      candidates: [{
        index: 0,
        content: { role: "model", parts: [{ text: replyText }] },
        finishReason: "STOP",
      }],
      usageMetadata: {
        promptTokenCount: 4,
        candidatesTokenCount: 2,
        totalTokenCount: 6,
      },
    };
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.end(`data: ${JSON.stringify(payload)}\n\n`);
    return { schemaValid, authValid };
  }

  if (variant === "aws-bedrock-eventstream") {
    const expectedBearer = FAMILY_SECRETS["aws-bedrock-eventstream"].key;
    const schemaValid = method === "POST" &&
      decodeURIComponent(url) === "/model/family-model/converse-stream" &&
      Array.isArray(body?.messages);
    const authHeader = String(headers.authorization ?? "");
    const authValid = authHeader === `Bearer ${expectedBearer}` ||
      authHeader.startsWith("AWS4-HMAC-SHA256 ");
    if (!schemaValid || !authValid) {
      response.writeHead(400, { "content-type": "application/json" });
      response.end(JSON.stringify({ message: "strict bedrock schema/auth mismatch" }));
      return { schemaValid, authValid };
    }
    const frames = Buffer.concat([
      encodeBedrockEventFrame("messageStart", { role: "assistant" }),
      encodeBedrockEventFrame("contentBlockStart", { contentBlockIndex: 0, start: {} }),
      encodeBedrockEventFrame("contentBlockDelta", {
        contentBlockIndex: 0,
        delta: { text: replyText },
      }),
      encodeBedrockEventFrame("contentBlockStop", { contentBlockIndex: 0 }),
      encodeBedrockEventFrame("messageStop", { stopReason: "end_turn" }),
      encodeBedrockEventFrame("metadata", {
        usage: { inputTokens: 4, outputTokens: 2, totalTokens: 6 },
      }),
    ]);
    response.writeHead(200, { "content-type": "application/vnd.amazon.eventstream" });
    response.end(frames);
    return { schemaValid, authValid };
  }

  response.writeHead(404, { "content-type": "text/plain" });
  response.end("unknown family");
  return { schemaValid: false, authValid: false };
}

export async function startProviderFamilyServer(variant) {
  const requests = [];
  const server = createServer((request, response) => {
    const chunks = [];
    request.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
    request.on("end", () => {
      const rawBody = Buffer.concat(chunks).toString("utf8");
      let body;
      try {
        body = JSON.parse(rawBody);
      } catch {
        body = undefined;
      }
      const validation = validateAndRespond(variant, request, body, response);
      requests.push({
        method: request.method ?? null,
        url: request.url ?? null,
        schemaValid: validation.schemaValid,
        authValid: validation.authValid,
      });
    });
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  return {
    origin: `http://127.0.0.1:${address.port}`,
    requests() {
      return [...requests];
    },
    close() {
      return new Promise((resolve) => server.close(() => resolve()));
    },
  };
}
