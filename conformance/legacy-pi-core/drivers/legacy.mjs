import { join } from "node:path";

import { createProductDriver } from "./product.mjs";

export async function createLegacyDriver({ legacyDir }) {
  const scriptPath = join(
    legacyDir,
    "packages",
    "coding-agent",
    "dist",
    "bundle",
    "cli.js",
  );
  return createProductDriver({
    endpoint: "legacy-node",
    sourceRoot: legacyDir,
    launch: "node",
    script: { path: scriptPath, root: legacyDir },
    publicArgvPrefix: ["<node>", "packages/coding-agent/dist/bundle/cli.js"],
  });
}
