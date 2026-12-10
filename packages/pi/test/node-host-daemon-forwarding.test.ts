import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { PiNodeHost } from "../src/index.js";
import type { NativeBinding } from "../src/host/native-binding.js";
import { ExtensionHost } from "../src/runtime/extension-host.js";

test("forwards daemon, attach, approve, and reject directly to native binary without booting ExtensionHost", async () => {
  if (process.platform === "win32") return;

  const dir = mkdtempSync(join(tmpdir(), "pi-node-daemon-forward-"));
  const markerPath = join(dir, "forwarded-args.json");
  const fakeBin = join(dir, "fake-pi");
  writeFileSync(
    fakeBin,
    `#!/bin/sh\nprintf '%s\\n' "$@" > "${markerPath}"\nexit 0\n`,
    "utf8",
  );
  chmodSync(fakeBin, 0o755);

  const prevBin = process.env.PI_RS_NATIVE_BIN;
  process.env.PI_RS_NATIVE_BIN = fakeBin;
  try {
    for (const args of [
      ["daemon", "status", "--json"],
      ["--agent-dir", "/tmp/pi-agent", "attach", "sess-1"],
      ["approve", "appr-123"],
      ["reject", "appr-456", "--reason", "not now"],
    ]) {
      let bindingCalled = false;
      let extensionDispatched = false;
      const customExtHost = new ExtensionHost();
      const origDispatch = customExtHost.dispatch.bind(customExtHost);
      customExtHost.dispatch = async (op, ctx) => {
        extensionDispatched = true;
        return origDispatch(op, ctx);
      };
      const mockBinding: NativeBinding = {
        runPi: async () => {
          bindingCalled = true;
          return 99;
        },
      };

      const host = new PiNodeHost({
        arguments: args,
        extensionHost: customExtHost,
        nativeBinding: mockBinding,
      });
      const code = await host.runWithExitCode();
      assert.equal(code, 0);
      assert.equal(
        bindingCalled,
        false,
        `expected native binary forwarding instead of NAPI runPi for ${args.join(" ")}`,
      );
      assert.equal(extensionDispatched, false);
    }
  } finally {
    if (prevBin === undefined) delete process.env.PI_RS_NATIVE_BIN;
    else process.env.PI_RS_NATIVE_BIN = prevBin;
    rmSync(dir, { recursive: true, force: true });
  }
});

test("falls back to NAPI runPi without initializing ExtensionHost when no standalone native binary exists", async () => {
  const prevBin = process.env.PI_RS_NATIVE_BIN;
  const prevScript = process.env.PI_CLI_SCRIPT_ENTRYPOINT;
  process.env.PI_RS_NATIVE_BIN = "";
  delete process.env.PI_CLI_SCRIPT_ENTRYPOINT;
  try {
    let seenArgs: string[] = [];
    let seenScriptEntrypoint: string | undefined;
    const mockBinding: NativeBinding = {
      runPi: async (args) => {
        seenArgs = args;
        seenScriptEntrypoint = process.env.PI_CLI_SCRIPT_ENTRYPOINT;
        return 0;
      },
    };
    const host = new PiNodeHost({
      arguments: ["daemon", "status"],
      nativeBinding: mockBinding,
    });
    const code = await host.runWithExitCode();
    assert.equal(code, 0);
    assert.deepEqual(seenArgs, ["daemon", "status"]);
    if (process.argv[1]) {
      assert.equal(seenScriptEntrypoint, process.argv[1]);
    }
  } finally {
    if (prevBin === undefined) delete process.env.PI_RS_NATIVE_BIN;
    else process.env.PI_RS_NATIVE_BIN = prevBin;
    if (prevScript === undefined) delete process.env.PI_CLI_SCRIPT_ENTRYPOINT;
    else process.env.PI_CLI_SCRIPT_ENTRYPOINT = prevScript;
  }
});

test("keeps ExtensionHost available for in-process attach --takeover resume", async () => {
  if (process.platform === "win32") return;

  const dir = mkdtempSync(join(tmpdir(), "pi-node-attach-takeover-"));
  const fakeBin = join(dir, "fake-pi");
  writeFileSync(fakeBin, "#!/bin/sh\nexit 42\n", "utf8");
  chmodSync(fakeBin, 0o755);

  const prevBin = process.env.PI_RS_NATIVE_BIN;
  process.env.PI_RS_NATIVE_BIN = fakeBin;
  try {
    let seenArgs: string[] = [];
    const mockBinding: NativeBinding = {
      runPi: async (args) => {
        seenArgs = args;
        return 0;
      },
    };
    const host = new PiNodeHost({
      arguments: ["attach", "sess-1", "--takeover"],
      nativeBinding: mockBinding,
    });
    const code = await host.runWithExitCode();
    assert.equal(code, 0);
    assert.deepEqual(seenArgs, ["attach", "sess-1", "--takeover"]);
  } finally {
    if (prevBin === undefined) delete process.env.PI_RS_NATIVE_BIN;
    else process.env.PI_RS_NATIVE_BIN = prevBin;
    rmSync(dir, { recursive: true, force: true });
  }
});
