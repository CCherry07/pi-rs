import { createProductDriver } from "./product.mjs";

export async function createRustStandaloneDriver({ repositoryRoot, rustCli }) {
  return createProductDriver({
    endpoint: "rust-standalone",
    sourceRoot: repositoryRoot,
    launch: "direct",
    artifact: rustCli,
    publicArgvPrefix: ["<rust-cli>"],
  });
}
