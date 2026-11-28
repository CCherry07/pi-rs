import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const scriptPath = fileURLToPath(import.meta.url);
const role = process.argv[2] ?? "root";
const keepAlive = setInterval(() => {}, 60_000);
process.stdout.on("error", () => {});

function writeRecord(record) {
  process.stdout.write(`${JSON.stringify(record)}\n`);
}

function readRecords(stream, onRecord) {
  let buffer = "";
  stream.setEncoding("utf8");
  stream.on("data", (chunk) => {
    buffer += chunk;
    for (let newline = buffer.indexOf("\n"); newline !== -1; newline = buffer.indexOf("\n")) {
      const line = buffer.slice(0, newline);
      buffer = buffer.slice(newline + 1);
      if (line) onRecord(JSON.parse(line));
    }
  });
}

function exitAfter(child) {
  let closing = false;
  process.on("SIGTERM", () => {
    if (closing) return;
    closing = true;
    clearInterval(keepAlive);
    if (child.exitCode !== null || child.signalCode !== null) process.exit(0);
    child.once("close", () => process.exit(0));
  });
}

if (role === "grandchild") {
  writeRecord({ type: "grandchild-ready", grandchildPid: process.pid });
  process.on("SIGTERM", () => {
    clearInterval(keepAlive);
    process.exit(0);
  });
} else if (role === "child") {
  const grandchild = spawn(process.execPath, [scriptPath, "grandchild"], {
    shell: false,
    stdio: ["ignore", "pipe", "ignore"],
    windowsHide: true,
  });
  readRecords(grandchild.stdout, (record) => {
    if (record.type === "grandchild-ready") {
      writeRecord({
        type: "child-ready",
        childPid: process.pid,
        grandchildPid: record.grandchildPid,
      });
    }
  });
  exitAfter(grandchild);
} else if (role === "root" || role === "leader-exits-first") {
  const child = spawn(process.execPath, [scriptPath, "child"], {
    shell: false,
    stdio: ["ignore", "pipe", "ignore"],
    windowsHide: true,
  });
  readRecords(child.stdout, (record) => {
    if (record.type === "child-ready") {
      const ready = {
        type: "tree-ready",
        rootPid: process.pid,
        childPid: record.childPid,
        grandchildPid: record.grandchildPid,
      };
      if (role === "leader-exits-first") {
        process.stdout.write(`${JSON.stringify(ready)}\n`, () => {
          clearInterval(keepAlive);
          process.exit(0);
        });
      } else {
        writeRecord(ready);
      }
    }
  });
  exitAfter(child);
} else {
  clearInterval(keepAlive);
  throw new Error(`Unknown process-tree fixture role: ${role}`);
}
