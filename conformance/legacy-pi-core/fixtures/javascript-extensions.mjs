import { fileURLToPath } from "node:url";

export { ExtensionControlServer, hashPayload } from "./extensions/control.mjs";

export const EXTENSION_FIXTURES = Object.freeze({
  basic: fileURLToPath(new URL("./extensions/basic.ts", import.meta.url)),
  patches: fileURLToPath(new URL("./extensions/patches.ts", import.meta.url)),
  ui: fileURLToPath(new URL("./extensions/ui.ts", import.meta.url)),
  lifecycle: fileURLToPath(new URL("./extensions/lifecycle.ts", import.meta.url)),
  provider: fileURLToPath(new URL("./extensions/provider.ts", import.meta.url)),
});
