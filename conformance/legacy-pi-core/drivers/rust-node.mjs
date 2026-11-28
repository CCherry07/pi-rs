import { join } from "node:path";

import { createProductDriver } from "./product.mjs";

export async function createRustNodeDriver({ repositoryRoot, nodeCli, nativeBinding }) {
  return createProductDriver({
    endpoint: "rust-node",
    sourceRoot: repositoryRoot,
    launch: "node",
    script: {
      ...nodeCli,
      root: join(repositoryRoot, "packages", "pi"),
    },
    binding: nativeBinding,
    publicArgvPrefix: ["<node>", "packages/pi/dist/bin/pi.js"],
  });
}
