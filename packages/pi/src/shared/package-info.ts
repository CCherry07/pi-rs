import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

interface PackageInfo {
  readonly dir: string;
  readonly version: string;
}

function resolvePackageInfo(): PackageInfo {
  let directory = dirname(fileURLToPath(import.meta.url));
  for (;;) {
    const parent = dirname(directory);
    const manifestPath = join(directory, "package.json");
    try {
      const manifest = JSON.parse(readFileSync(manifestPath, "utf8")) as {
        name?: unknown;
        version?: unknown;
      };
      if (manifest.name === "@pi-rs/cli" && typeof manifest.version === "string") {
        return { dir: directory, version: manifest.version };
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    if (parent === directory) return { dir: directory, version: "0.0.0" };
    directory = parent;
  }
}

const PACKAGE_INFO = resolvePackageInfo();

export const PACKAGE_DIR = PACKAGE_INFO.dir;
export const PACKAGE_VERSION = PACKAGE_INFO.version;
export const WORKSPACE_DIR = resolve(PACKAGE_INFO.dir, "../..");
