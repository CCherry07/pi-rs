import { execFile } from "node:child_process";
import { access, readFile } from "node:fs/promises";
import { join } from "node:path";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);

function shellQuote(value) {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

function call(id, name, arguments_) {
  return { id, name, arguments: arguments_ };
}

async function fifo(path, env) {
  await execFileAsync("mkfifo", [path], { env });
  return path;
}

export async function shellPlan({ sandbox, variantId }) {
  if (variantId === "powershell") {
    return {
      variant: variantId,
      calls: [call("c03-shell", "powershell", {
        command: "Write-Output 'powershell-ok'; exit 0",
      })],
      expected: "powershell-ok",
    };
  }
  if (process.platform === "win32") {
    throw new Error(`Unsupported Unix shell variant on Windows: ${variantId}`);
  }
  if (variantId === "shell-exit") {
    return {
      variant: variantId,
      calls: [call("c03-shell", "bash", {
        command: "printf 'failure-output\\n' >&2; exit 7",
      })],
      expected: "failure-output",
      expectedExitCode: 7,
    };
  }
  const barrier = await fifo(join(sandbox.cwd, `${variantId}.fifo`), sandbox.env);
  if (variantId === "shell-stream") {
    const readyFile = join(sandbox.cwd, "shell-stream.ready");
    return {
      variant: variantId,
      barrier,
      readyFile,
      calls: [call("c03-shell", "bash", {
        command: `printf 'alpha\\n'; printf ready > ${shellQuote(readyFile)}; ` +
          `read _ < ${shellQuote(barrier)}; printf 'beta\\n'`,
      })],
      expected: "alpha\nbeta",
    };
  }
  if (variantId === "shell-timeout") {
    return {
      variant: variantId,
      barrier,
      calls: [call("c03-shell", "bash", {
        command: `printf 'before-timeout\\n'; read _ < ${shellQuote(barrier)}`,
        timeout: 0.05,
      })],
      expected: "before-timeout",
    };
  }
  if (variantId === "shell-cancel") {
    const readyFile = join(sandbox.cwd, "shell-cancel.ready");
    return {
      variant: variantId,
      barrier,
      readyFile,
      calls: [call("c03-shell", "bash", {
        command: `printf 'before-cancel\\n'; printf ready > ${shellQuote(readyFile)}; ` +
          `read _ < ${shellQuote(barrier)}`,
      })],
      expected: "before-cancel",
    };
  }
  if (variantId === "descendant-cleanup") {
    const pidFile = join(sandbox.cwd, "descendant.pid");
    const command = `(` +
      `read _ < ${shellQuote(barrier)}` +
      `) & child=$!; printf '%s' "$child" > ${shellQuote(pidFile)}; ` +
      `printf 'descendant-started\\n'; wait "$child"`;
    return {
      variant: variantId,
      barrier,
      pidFile,
      calls: [call("c03-shell", "bash", { command })],
      expected: "descendant-started",
    };
  }
  throw new Error(`Unsupported C03-03 variant ${variantId}`);
}

export async function awaitFile(path) {
  while (true) {
    try {
      await access(path);
      return;
    } catch (error) {
      if (error?.code !== "ENOENT") throw error;
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}

export async function awaitPid(path) {
  while (true) {
    try {
      await access(path);
      const value = Number.parseInt((await readFile(path, "utf8")).trim(), 10);
      if (Number.isSafeInteger(value) && value > 0) return value;
    } catch (error) {
      if (error?.code !== "ENOENT") throw error;
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}

export function processAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error?.code === "ESRCH") return false;
    throw error;
  }
}

export async function awaitProcessExit(pid) {
  while (processAlive(pid)) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}
