import { createHash } from "node:crypto";
import {
  chmod,
  lstat,
  mkdir,
  mkdtemp,
  realpath,
  rm,
} from "node:fs/promises";
import {
  delimiter,
  dirname,
  isAbsolute,
  join,
  posix,
  relative,
  resolve,
  sep,
  win32,
} from "node:path";

const DIRECTORY_MODE = 0o700;
const SANDBOX_USER = "pi-conformance";
const OPTIONAL_ENVIRONMENT_KEYS = [
  "LANG",
  "LC_ALL",
  "LC_CTYPE",
  "TERM",
  "COLORTERM",
  "TZ",
];

export class SandboxPathError extends Error {
  constructor(message, code = "ERR_SANDBOX_PATH_ESCAPE", options) {
    super(message, options);
    this.name = "SandboxPathError";
    this.code = code;
  }
}

function isContained(parent, child) {
  const pathFromParent = relative(parent, child);
  return (
    pathFromParent === "" ||
    (!isAbsolute(pathFromParent) &&
      pathFromParent !== ".." &&
      !pathFromParent.startsWith(`..${sep}`))
  );
}

function assertContained(parent, child, message) {
  if (!isContained(parent, child)) {
    throw new SandboxPathError(message);
  }
}

async function makePrivateDirectory(path) {
  await mkdir(path, { mode: DIRECTORY_MODE });
  if (process.platform !== "win32") await chmod(path, DIRECTORY_MODE);
  return realpath(path);
}

function systemPath() {
  if (process.platform === "win32") {
    const systemRoot = process.env.SystemRoot || process.env.WINDIR || "C:\\Windows";
    return [
      win32.join(systemRoot, "System32"),
      systemRoot,
      win32.join(systemRoot, "System32", "Wbem"),
      win32.join(systemRoot, "System32", "WindowsPowerShell", "v1.0"),
    ].join(delimiter);
  }
  return "/usr/bin:/bin:/usr/sbin:/sbin";
}

function buildEnvironment({ home, cwd, agentDir, tempDir }) {
  const env = Object.create(null);
  Object.assign(env, {
    HOME: home,
    LOGNAME: SANDBOX_USER,
    PATH: systemPath(),
    PI_AGENT_DIR: agentDir,
    PWD: cwd,
    TEMP: tempDir,
    TMP: tempDir,
    TMPDIR: tempDir,
    USER: SANDBOX_USER,
    USERNAME: SANDBOX_USER,
    USERPROFILE: home,
  });

  for (const key of OPTIONAL_ENVIRONMENT_KEYS) {
    const value = process.env[key];
    if (value) env[key] = value;
  }

  if (process.platform === "win32") {
    const systemRoot = process.env.SystemRoot || process.env.WINDIR || "C:\\Windows";
    const homeRoot = win32.parse(home).root;
    Object.assign(env, {
      ComSpec: win32.join(systemRoot, "System32", "cmd.exe"),
      HOMEDRIVE: homeRoot.slice(0, 2),
      HOMEPATH: home.slice(homeRoot.length - 1),
      PATHEXT: ".COM;.EXE;.BAT;.CMD",
      SystemRoot: systemRoot,
      WINDIR: systemRoot,
    });
  }

  return Object.freeze(env);
}

function validateRelativeWritablePath(path) {
  if (typeof path !== "string" || path.length === 0 || path.includes("\0")) {
    throw new SandboxPathError(
      "Writable fixture paths must be non-empty relative paths",
      "ERR_SANDBOX_PATH_INVALID",
    );
  }
  if (
    isAbsolute(path) ||
    posix.isAbsolute(path) ||
    win32.isAbsolute(path) ||
    /^[A-Za-z]:/u.test(path)
  ) {
    throw new SandboxPathError("Writable fixture paths must remain beneath the scenario cwd");
  }
  if (path.split(/[\\/]+/u).includes("..")) {
    throw new SandboxPathError("Writable fixture paths cannot traverse above the scenario cwd");
  }
}

async function resolveContainedWritablePath(canonicalCwd, path) {
  validateRelativeWritablePath(path);
  const components = path.split(/[\\/]+/u).filter((component) => component && component !== ".");
  let current = canonicalCwd;

  for (let index = 0; index < components.length; index += 1) {
    const candidate = join(current, components[index]);
    try {
      const canonicalCandidate = await realpath(candidate);
      assertContained(
        canonicalCwd,
        canonicalCandidate,
        "Writable fixture paths cannot follow a symlink outside the scenario cwd",
      );
      current = canonicalCandidate;
    } catch (error) {
      if (error instanceof SandboxPathError) throw error;
      if (error?.code !== "ENOENT") {
        throw new SandboxPathError(
          "Writable fixture path containment could not be verified",
          "ERR_SANDBOX_PATH_INVALID",
          { cause: error },
        );
      }
      try {
        await lstat(candidate);
      } catch (lstatError) {
        if (lstatError?.code !== "ENOENT") {
          throw new SandboxPathError(
            "Writable fixture path containment could not be verified",
            "ERR_SANDBOX_PATH_INVALID",
            { cause: lstatError },
          );
        }
        const unresolved = resolve(current, ...components.slice(index));
        assertContained(
          canonicalCwd,
          unresolved,
          "Writable fixture paths must remain beneath the scenario cwd",
        );
        return unresolved;
      }
      throw new SandboxPathError(
        "Writable fixture paths cannot follow an unresolved symlink or junction",
      );
    }
  }

  assertContained(
    canonicalCwd,
    current,
    "Writable fixture paths must remain beneath the scenario cwd",
  );
  return current;
}

/**
 * Create one private scenario root beneath `root`.
 *
 * `resolveWritablePath()` is the single resolver for fixture-generated files. It rejects
 * absolute paths, traversal, and any existing symlink chain that leaves the sandbox cwd.
 */
export async function createScenarioSandbox({ root, cellKey }) {
  if (typeof root !== "string" || root.length === 0) {
    throw new TypeError("Scenario sandbox root must be a non-empty path");
  }
  if (typeof cellKey !== "string" || cellKey.length === 0) {
    throw new TypeError("Scenario sandbox cellKey must be a non-empty string");
  }

  await mkdir(root, { recursive: true });
  const canonicalParent = await realpath(root);
  const keyDigest = createHash("sha256").update(cellKey).digest("hex").slice(0, 16);
  const scenarioRoot = await mkdtemp(join(canonicalParent, `scenario-${keyDigest}-`));
  if (process.platform !== "win32") await chmod(scenarioRoot, DIRECTORY_MODE);
  const canonicalScenarioRoot = await realpath(scenarioRoot);
  assertContained(
    canonicalParent,
    canonicalScenarioRoot,
    "Scenario root creation escaped its requested parent",
  );

  try {
    const [home, cwd, agentDir, sessionDir, tempDir] = await Promise.all([
      makePrivateDirectory(join(canonicalScenarioRoot, "home")),
      makePrivateDirectory(join(canonicalScenarioRoot, "cwd")),
      makePrivateDirectory(join(canonicalScenarioRoot, "agent")),
      makePrivateDirectory(join(canonicalScenarioRoot, "sessions")),
      makePrivateDirectory(join(canonicalScenarioRoot, "tmp")),
    ]);
    for (const directory of [home, cwd, agentDir, sessionDir, tempDir]) {
      assertContained(
        canonicalScenarioRoot,
        directory,
        "Scenario private directory creation escaped the scenario root",
      );
    }

    let disposePromise;
    let disposed = false;
    const sandbox = {
      home,
      cwd,
      agentDir,
      sessionDir,
      tempDir,
      env: buildEnvironment({ home, cwd, agentDir, tempDir }),
      async resolveWritablePath(path) {
        if (disposed) {
          throw new SandboxPathError(
            "Scenario sandbox has already been disposed",
            "ERR_SANDBOX_DISPOSED",
          );
        }
        return resolveContainedWritablePath(cwd, path);
      },
      async dispose() {
        if (!disposePromise) {
          disposed = true;
          disposePromise = rm(canonicalScenarioRoot, { force: true, recursive: true });
        }
        return disposePromise;
      },
    };
    return Object.freeze(sandbox);
  } catch (error) {
    await rm(canonicalScenarioRoot, { force: true, recursive: true });
    throw error;
  }
}
