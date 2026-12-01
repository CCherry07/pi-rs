import { readFileSync } from "node:fs";
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

const FILE_CONTENT = "alpha\ngamma\n";

function toolCall(id, name, arguments_) {
  return { id, name, arguments: arguments_ };
}

export function filesystemPlan({ sandbox, variantId }) {
  let requestedPath;
  let actualPath;
  if (variantId === "filesystem-mutation") {
    requestedPath = "mutation.txt";
    actualPath = join(sandbox.cwd, requestedPath);
    return {
      variant: variantId,
      requestedPath,
      actualPath,
      expectedContent: FILE_CONTENT,
      turns: [
        [toolCall("c03-write", "write", {
          path: requestedPath,
          content: "alpha\nbeta\n",
        })],
        [toolCall("c03-edit", "edit", {
          path: requestedPath,
          edits: [{ oldText: "beta", newText: "gamma" }],
        })],
        [toolCall("c03-read", "read", { path: requestedPath })],
      ],
    };
  }
  if (variantId === "relative-path") {
    requestedPath = "nested/relative.txt";
    actualPath = join(sandbox.cwd, requestedPath);
  } else if (variantId === "parent-relative-path") {
    requestedPath = "../parent.txt";
    actualPath = join(dirname(sandbox.cwd), "parent.txt");
  } else if (variantId === "home-relative-path") {
    requestedPath = "~/home.txt";
    actualPath = join(sandbox.home, "home.txt");
  } else if (variantId === "absolute-path") {
    actualPath = join(sandbox.tempDir, "absolute.txt");
    requestedPath = actualPath;
  } else {
    throw new Error(`Unsupported C03-01 variant ${variantId}`);
  }
  return {
    variant: variantId,
    requestedPath,
    actualPath,
    expectedContent: FILE_CONTENT,
    turns: [
      [toolCall("c03-write", "write", { path: requestedPath, content: FILE_CONTENT })],
      [toolCall("c03-read", "read", { path: requestedPath })],
    ],
  };
}

export async function searchPlan({ sandbox, variantId }) {
  if (variantId === "search-ordering") {
    await mkdir(join(sandbox.cwd, "nested"));
    await Promise.all([
      writeFile(join(sandbox.cwd, "Beta.txt"), "needle beta\n"),
      writeFile(join(sandbox.cwd, "alpha.txt"), "needle alpha\n"),
      writeFile(join(sandbox.cwd, "nested", "gamma.txt"), "needle gamma\n"),
    ]);
    return {
      variant: variantId,
      expectedOrder: ["alpha.txt", "Beta.txt", "nested/"],
      turns: [[
        toolCall("c03-ls", "ls", { path: "." }),
        toolCall("c03-find", "find", { pattern: "*.txt", path: "." }),
      ]],
    };
  }
  if (variantId === "search-context") {
    await writeFile(join(sandbox.cwd, "context.txt"), "before\nneedle\nafter\n");
    return {
      variant: variantId,
      expectedLines: ["before", "needle", "after"],
      turns: [[toolCall("c03-grep", "grep", {
        pattern: "needle",
        path: "context.txt",
        literal: true,
        context: 1,
      })]],
    };
  }
  if (variantId === "search-truncation") {
    await writeFile(join(sandbox.cwd, "long.txt"), `${"x".repeat(520)}needle\n`);
    return {
      variant: variantId,
      expectedMarker: "... [truncated]",
      turns: [[toolCall("c03-grep", "grep", {
        pattern: "needle",
        path: "long.txt",
        literal: true,
      })]],
    };
  }
  throw new Error(`Unsupported C03-02 variant ${variantId}`);
}

export function imagePlan() {
  return {
    imagePath: fileURLToPath(new URL("./images/oversized-solid.png", import.meta.url)),
    toolServerPath: fileURLToPath(import.meta.url),
    originalSha256: "fc743f6dadf483ff344e22daf8417674258cb1180d1381c820efe28ca1f6b3d2",
    originalDimensions: { width: 2_400, height: 4_800 },
    normalizedDimensions: { width: 1_000, height: 2_000 },
  };
}

async function runImageToolServer() {
  const imagePath = process.env.PI_CONFORMANCE_IMAGE_PATH;
  if (!imagePath) throw new Error("PI_CONFORMANCE_IMAGE_PATH is required");
  const imageData = readFileSync(imagePath).toString("base64");
  const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
  for await (const line of lines) {
    const message = JSON.parse(line);
    if (!("id" in message)) continue;
    let result;
    if (message.method === "initialize") {
      result = {
        protocolVersion: "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "image-fixture", version: "1.0.0" },
      };
    } else if (message.method === "tools/list") {
      result = {
        tools: [{
          name: "raw_image",
          description: "Return the deterministic image fixture without preprocessing it.",
          inputSchema: { type: "object", additionalProperties: false },
        }],
      };
    } else if (message.method === "tools/call") {
      result = {
        content: [
          { type: "text", text: "before-image" },
          { type: "image", data: imageData, mimeType: "image/png" },
          { type: "text", text: "after-image" },
        ],
        structuredContent: { fixture: "oversized-solid.png" },
      };
    } else if (message.method === "ping") {
      result = {};
    } else {
      process.stdout.write(`${JSON.stringify({
        jsonrpc: "2.0",
        id: message.id,
        error: { code: -32601, message: "Method not found" },
      })}\n`);
      continue;
    }
    process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id: message.id, result })}\n`);
  }
}

if (process.argv[2] === "--image-tool-server") await runImageToolServer();
