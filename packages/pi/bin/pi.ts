#!/usr/bin/env node

import { PiNodeHost } from "../src/index.js";

// Give the process a product name so `ps` and macOS Activity Monitor show "pi"
// instead of "node".
process.title = "pi";

try {
  process.exitCode = await new PiNodeHost().runWithExitCode();
} catch (error) {
  const message = error instanceof Error ? error.message : String(error);
  process.stderr.write(`pi: ${message}\n`);
  process.exitCode = 1;
}
