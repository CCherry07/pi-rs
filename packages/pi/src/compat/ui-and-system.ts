import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { accessSync, constants, unlinkSync, writeFileSync } from "node:fs";
import { access, open } from "node:fs/promises";
import { homedir, platform, release, tmpdir } from "node:os";
import { isAbsolute, join, resolve, win32 } from "node:path";
import { fileURLToPath } from "node:url";

import {
  CancellableLoader,
  Container,
  Loader,
  Spacer,
  Text,
  getNativeClipboard,
  truncateToWidth,
  type Component,
  type TUI,
} from "@earendil-works/pi-tui";

import { keyHint } from "../ui/custom-editor.js";
import { piTheme, type PiTheme } from "../ui/component-adapter.js";

// ============================================================================
// UI Helper Components (`DynamicBorder`, `BorderedLoader`, `truncateToVisualLines`)
// ============================================================================

/** Dynamic horizontal divider line sized to viewport width. */
export class DynamicBorder implements Component {
  #color: (str: string) => string;

  constructor(color: (str: string) => string = str => piTheme.fg("border", str)) {
    this.#color = color;
  }

  invalidate(): void {}

  render(width: number): string[] {
    return [this.#color("─".repeat(Math.max(1, width)))];
  }
}

/** Loader component framed by top/bottom `DynamicBorder` lines for extension UI. */
export class BorderedLoader extends Container {
  #loader: CancellableLoader | Loader;
  #cancellable: boolean;
  #signalController?: AbortController;

  constructor(tui: TUI, theme: PiTheme = piTheme, message: string = "Working...", options?: { cancellable?: boolean }) {
    super();
    this.#cancellable = options?.cancellable ?? true;
    const borderColor = (s: string) => theme.fg("border", s);
    this.addChild(new DynamicBorder(borderColor));
    if (this.#cancellable) {
      this.#loader = new CancellableLoader(
        tui,
        s => theme.fg("accent", s),
        s => theme.fg("muted", s),
        message,
      );
    } else {
      this.#signalController = new AbortController();
      this.#loader = new Loader(
        tui,
        s => theme.fg("accent", s),
        s => theme.fg("muted", s),
        message,
      );
    }
    this.addChild(this.#loader);
    if (this.#cancellable) {
      this.addChild(new Spacer(1));
      this.addChild(new Text(keyHint("tui.select.cancel", "cancel"), 1, 0));
    }
    this.addChild(new Spacer(1));
    this.addChild(new DynamicBorder(borderColor));
  }

  get signal(): AbortSignal {
    if (this.#cancellable) {
      return (this.#loader as CancellableLoader).signal;
    }
    return this.#signalController?.signal ?? new AbortController().signal;
  }

  set onAbort(fn: (() => void) | undefined) {
    if (this.#cancellable) {
      (this.#loader as CancellableLoader).onAbort = fn;
    }
  }

  handleInput(data: string): void {
    if (this.#cancellable) {
      (this.#loader as CancellableLoader).handleInput(data);
    }
  }

  dispose(): void {
    const loader = this.#loader as { dispose?: () => void; stop?: () => void };
    if (typeof loader.dispose === "function") loader.dispose();
    else if (typeof loader.stop === "function") loader.stop();
  }
}

export interface VisualTruncateResult {
  visualLines: readonly string[];
  skippedCount: number;
}

/** Truncate styled text to a maximum number of wrapped visual lines. */
export function truncateToVisualLines(
  text: string,
  maxVisualLines: number,
  width: number,
  paddingX: number = 0,
  keep: "start" | "end" = "end",
): VisualTruncateResult {
  if (!text) return { visualLines: [], skippedCount: 0 };
  const tempText = new Text(text, paddingX, 0);
  const allVisualLines = tempText.render(Math.max(1, width));
  if (allVisualLines.length <= maxVisualLines) {
    return { visualLines: allVisualLines, skippedCount: 0 };
  }
  const truncatedLines =
    keep === "start" ? allVisualLines.slice(0, maxVisualLines) : allVisualLines.slice(-maxVisualLines);
  return { visualLines: truncatedLines, skippedCount: allVisualLines.length - maxVisualLines };
}

export interface VisualLinePreviewOptions {
  text: string;
  maxVisualLines: number;
  keep: "start" | "end";
  formatHint: (hidden: number) => string;
}

/** Cached visual-line preview component matching legacy Pi. */
export class VisualLinePreview implements Component {
  #options: VisualLinePreviewOptions;
  #cachedWidth: number | undefined;
  #cachedLines: readonly string[] | undefined;

  constructor(options: VisualLinePreviewOptions) {
    this.#options = options;
  }

  render(width: number): string[] {
    if (this.#cachedLines === undefined || this.#cachedWidth !== width) {
      const { text, maxVisualLines, keep, formatHint } = this.#options;
      const preview = truncateToVisualLines(text, maxVisualLines, width, 0, keep);
      const lines = [...preview.visualLines];
      if (preview.skippedCount > 0) {
        const hint = truncateToWidth(formatHint(preview.skippedCount), width, "...");
        this.#cachedLines = keep === "start" ? [...lines, hint] : [hint, ...lines];
      } else {
        this.#cachedLines = lines;
      }
      this.#cachedWidth = width;
    }
    return [...this.#cachedLines];
  }

  invalidate(): void {
    this.#cachedWidth = undefined;
    this.#cachedLines = undefined;
  }
}

// ============================================================================
// Image MIME Sniffing
// ============================================================================

const IMAGE_TYPE_SNIFF_BYTES = 4100;
const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

function startsWithBytes(buffer: Uint8Array, bytes: readonly number[]): boolean {
  if (buffer.length < bytes.length) return false;
  return bytes.every((byte, index) => buffer[index] === byte);
}

function startsWithAscii(buffer: Uint8Array, offset: number, text: string): boolean {
  if (buffer.length < offset + text.length) return false;
  for (let index = 0; index < text.length; index += 1) {
    if (buffer[offset + index] !== text.charCodeAt(index)) return false;
  }
  return true;
}

function readUint16LE(buffer: Uint8Array, offset: number): number {
  return (buffer[offset] ?? 0) + ((buffer[offset + 1] ?? 0) << 8);
}

function readUint32BE(buffer: Uint8Array, offset: number): number {
  return (
    (buffer[offset] ?? 0) * 0x1000000
    + ((buffer[offset + 1] ?? 0) << 16)
    + ((buffer[offset + 2] ?? 0) << 8)
    + (buffer[offset + 3] ?? 0)
  );
}

function readUint32LE(buffer: Uint8Array, offset: number): number {
  return (
    (buffer[offset] ?? 0)
    + ((buffer[offset + 1] ?? 0) << 8)
    + ((buffer[offset + 2] ?? 0) << 16)
    + (buffer[offset + 3] ?? 0) * 0x1000000
  );
}

function isPng(buffer: Uint8Array): boolean {
  return (
    buffer.length >= 16
    && readUint32BE(buffer, PNG_SIGNATURE.length) === 13
    && startsWithAscii(buffer, 12, "IHDR")
  );
}

function isAnimatedPng(buffer: Uint8Array): boolean {
  let offset = PNG_SIGNATURE.length;
  while (offset + 8 <= buffer.length) {
    const chunkLength = readUint32BE(buffer, offset);
    const chunkTypeOffset = offset + 4;
    if (startsWithAscii(buffer, chunkTypeOffset, "acTL")) return true;
    if (startsWithAscii(buffer, chunkTypeOffset, "IDAT")) return false;
    const nextOffset = offset + 8 + chunkLength + 4;
    if (nextOffset <= offset || nextOffset > buffer.length) return false;
    offset = nextOffset;
  }
  return false;
}

function isBmp(buffer: Uint8Array): boolean {
  if (buffer.length < 26) return false;
  const declaredFileSize = readUint32LE(buffer, 2);
  const pixelDataOffset = readUint32LE(buffer, 10);
  const dibHeaderSize = readUint32LE(buffer, 14);
  if (declaredFileSize !== 0 && declaredFileSize < 26) return false;
  if (pixelDataOffset < 14 + dibHeaderSize) return false;
  if (declaredFileSize !== 0 && pixelDataOffset >= declaredFileSize) return false;

  let colorPlanes: number;
  let bitsPerPixel: number;
  if (dibHeaderSize === 12) {
    colorPlanes = readUint16LE(buffer, 22);
    bitsPerPixel = readUint16LE(buffer, 24);
  } else if (dibHeaderSize >= 40 && dibHeaderSize <= 124) {
    if (buffer.length < 30) return false;
    colorPlanes = readUint16LE(buffer, 26);
    bitsPerPixel = readUint16LE(buffer, 28);
  } else {
    return false;
  }
  return colorPlanes === 1 && [1, 4, 8, 16, 24, 32].includes(bitsPerPixel);
}

/** Detect supported static image MIME types from raw header bytes. */
export function detectSupportedImageMimeType(buffer: Uint8Array): string | null {
  if (startsWithBytes(buffer, [0xff, 0xd8, 0xff])) {
    return buffer[3] === 0xf7 ? null : "image/jpeg";
  }
  if (startsWithBytes(buffer, PNG_SIGNATURE)) {
    return isPng(buffer) && !isAnimatedPng(buffer) ? "image/png" : null;
  }
  if (startsWithAscii(buffer, 0, "GIF87a") || startsWithAscii(buffer, 0, "GIF89a")) {
    return "image/gif";
  }
  if (startsWithAscii(buffer, 0, "RIFF") && startsWithAscii(buffer, 8, "WEBP")) {
    return "image/webp";
  }
  if (startsWithAscii(buffer, 0, "BM") && isBmp(buffer)) {
    return "image/bmp";
  }
  return null;
}

/** Sniff a file's magic bytes and return its supported image MIME type, or `null`. */
export async function detectSupportedImageMimeTypeFromFile(filePath: string): Promise<string | null> {
  const fileHandle = await open(filePath, "r");
  try {
    const buffer = Buffer.alloc(IMAGE_TYPE_SNIFF_BYTES);
    const { bytesRead } = await fileHandle.read(buffer, 0, IMAGE_TYPE_SNIFF_BYTES, 0);
    return detectSupportedImageMimeType(buffer.subarray(0, bytesRead));
  } finally {
    await fileHandle.close();
  }
}

// ============================================================================
// Clipboard Helpers
// ============================================================================

const MAX_OSC52_ENCODED_LENGTH = 100_000;

function runClipboardCommand(
  command: string,
  args: readonly string[],
  options?: { input?: string; timeoutMs?: number; maxBufferBytes?: number },
): Promise<Buffer | undefined> {
  return new Promise(resolvePromise => {
    const child = spawn(command, args, {
      stdio: ["pipe", options?.input === undefined ? "pipe" : "ignore", "ignore"],
      cwd: "/",
      detached: process.platform !== "win32",
      windowsHide: true,
    });
    const chunks: Buffer[] = [];
    let length = 0;
    let settled = false;
    const finish = (result: Buffer | undefined): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolvePromise(result);
    };
    const abort = (): void => {
      child.kill("SIGKILL");
      child.stdout?.destroy();
      child.stdin?.destroy();
      finish(undefined);
    };
    const timer = setTimeout(abort, options?.timeoutMs ?? 3000);
    child.on("error", () => finish(undefined));
    child.on("close", code => {
      if (!settled) finish(code === 0 ? Buffer.concat(chunks, length) : undefined);
    });
    child.stdout?.on("data", (chunk: Buffer) => {
      if (settled) return;
      length += chunk.length;
      if (length > (options?.maxBufferBytes ?? 50 * 1024 * 1024)) abort();
      else chunks.push(chunk);
    });
    child.stdin?.on("error", () => {});
    child.stdin?.end(options?.input);
  });
}

function isWSL(p: NodeJS.Platform, env: NodeJS.ProcessEnv): boolean {
  if (p !== "linux") return false;
  if (env.WSL_DISTRO_NAME || env.WSL_INTEROP) return true;
  return /microsoft|wsl/i.test(release());
}

function isRemoteSession(env: NodeJS.ProcessEnv): boolean {
  return Boolean(env.SSH_CONNECTION || env.SSH_CLIENT || env.MOSH_CONNECTION || env.PI_CLIPBOARD_OSC52 === "1");
}

function emitOsc52(text: string): boolean {
  const encoded = Buffer.from(text).toString("base64");
  if (encoded.length > MAX_OSC52_ENCODED_LENGTH) return false;
  process.stdout.write(`\x1b]52;c;${encoded}\x07`);
  return true;
}

async function copyViaWindowsClipboard(text: string): Promise<boolean> {
  const tmpFile = join(tmpdir(), `pi-wsl-clip-${randomUUID()}.txt`);
  try {
    writeFileSync(tmpFile, text, { encoding: "utf8", mode: 0o600 });
    const winPath = (await runClipboardCommand("wslpath", ["-w", tmpFile], { timeoutMs: 1000 }))
      ?.toString("utf8")
      .trim();
    if (!winPath) return false;
    const script = `Set-Clipboard -Value ([System.IO.File]::ReadAllText('${winPath.replaceAll("'", "''")}', [System.Text.Encoding]::UTF8))`;
    return (await runClipboardCommand("powershell.exe", ["-NoProfile", "-Command", script], { timeoutMs: 5000 })) !== undefined;
  } catch {
    return false;
  } finally {
    try {
      unlinkSync(tmpFile);
    } catch {}
  }
}

/** Copy plain text to the system clipboard (with platform & OSC 52 fallbacks). */
export async function copyToClipboard(text: string): Promise<void> {
  const p = platform();
  const env = process.env;
  let copied = false;

  if (p !== "linux") {
    try {
      const clipboard = getNativeClipboard();
      if (clipboard?.setText) {
        await clipboard.setText(text);
        copied = true;
      }
    } catch {}
  }

  if (!copied) {
    const commands: [string, string[]][] = [];
    if (p === "darwin") commands.push(["pbcopy", []]);
    else if (p === "win32") commands.push(["clip", []]);
    else {
      if (env.TERMUX_VERSION) commands.push(["termux-clipboard-set", []]);
      if (env.WAYLAND_DISPLAY) commands.push(["wl-copy", ["-t", "text/plain"]]);
      if (env.DISPLAY) {
        commands.push(["xclip", ["-selection", "clipboard"]], ["xsel", ["--clipboard", "--input"]]);
      }
    }
    for (const [command, args] of commands) {
      if ((await runClipboardCommand(command, args, { input: text, timeoutMs: 5000 })) !== undefined) {
        copied = true;
        break;
      }
    }
  }

  let osc52Emitted = false;
  if (!copied && isWSL(p, env)) {
    if (env.WT_SESSION) osc52Emitted = emitOsc52(text);
    copied = osc52Emitted || (await copyViaWindowsClipboard(text));
  }

  const headless = p === "linux" && !env.DISPLAY && !env.WAYLAND_DISPLAY && !env.TERMUX_VERSION;
  let oversized = false;
  if (!osc52Emitted && (isRemoteSession(env) || (!copied && headless))) {
    if (emitOsc52(text)) copied = true;
    else oversized = true;
  }
  if (copied) return;
  if (oversized) throw new Error("Clipboard unavailable: text exceeds the OSC 52 size limit");
  throw new Error("Clipboard unavailable");
}

/** Read plain text from the system clipboard. */
export async function readClipboardText(): Promise<string | null> {
  const commands: [string, string[]][] = [];
  if (process.env.TERMUX_VERSION) commands.push(["termux-clipboard-get", []]);
  if (platform() === "linux") {
    if (process.env.WAYLAND_DISPLAY) commands.push(["wl-paste", ["--no-newline", "--type", "text"]]);
    if (process.env.DISPLAY) {
      commands.push(["xclip", ["-selection", "clipboard", "-out"]], ["xsel", ["--clipboard", "--output"]]);
    }
  }
  for (const [command, args] of commands) {
    const bytes = await runClipboardCommand(command, args, { timeoutMs: 5000 });
    if (bytes !== undefined) return bytes.toString("utf8") || null;
  }
  try {
    return (await getNativeClipboard()?.getText()) || null;
  } catch {
    return null;
  }
}

// ============================================================================
// Path & Shell Utilities
// ============================================================================

const UNICODE_SPACES = /[\u00A0\u2000-\u200A\u202F\u205F\u3000]/g;
const NARROW_NO_BREAK_SPACE = "\u202F";

/** Expand `~`, strip leading `@` and file URLs, and normalize unicode whitespace. */
export function expandPath(filePath: string): string {
  let value = filePath.replace(UNICODE_SPACES, " ");
  if (value.startsWith("@")) value = value.slice(1);
  if (value.startsWith("file://")) {
    try {
      value = fileURLToPath(value);
    } catch {}
  }
  if (value === "~") return homedir();
  if (value.startsWith("~/") || value.startsWith("~\\")) {
    return join(homedir(), value.slice(2));
  }
  return value;
}

/** Resolve a path relative to `cwd`, expanding `~` and honoring absolute paths. */
export function resolveToCwd(filePath: string, cwd: string): string {
  const expanded = expandPath(filePath);
  return isAbsolute(expanded) ? expanded : resolve(cwd, expanded);
}

function fileExistsSync(filePath: string): boolean {
  try {
    accessSync(filePath, constants.F_OK);
    return true;
  } catch {
    return false;
  }
}

async function pathExistsAsync(filePath: string): Promise<boolean> {
  try {
    await access(filePath, constants.F_OK);
    return true;
  } catch {
    return false;
  }
}

function macReadPathVariants(resolved: string): string[] {
  const amPm = resolved.replace(/ (AM|PM)\./gi, `${NARROW_NO_BREAK_SPACE}$1.`);
  const nfd = resolved.normalize("NFD");
  const curly = resolved.replace(/'/g, "\u2019");
  const nfdCurly = nfd.replace(/'/g, "\u2019");
  return [amPm, nfd, curly, nfdCurly].filter(v => v !== resolved);
}

/** Resolve a read path relative to `cwd`, probing macOS NFD / curly-quote / screenshot variants. */
export function resolveReadPath(filePath: string, cwd: string): string {
  const resolved = resolveToCwd(filePath, cwd);
  if (fileExistsSync(resolved)) return resolved;
  for (const variant of macReadPathVariants(resolved)) {
    if (fileExistsSync(variant)) return variant;
  }
  return resolved;
}

/** Async variant of `resolveReadPath`. */
export async function resolveReadPathAsync(filePath: string, cwd: string): Promise<string> {
  const resolved = resolveToCwd(filePath, cwd);
  if (await pathExistsAsync(resolved)) return resolved;
  for (const variant of macReadPathVariants(resolved)) {
    if (await pathExistsAsync(variant)) return variant;
  }
  return resolved;
}

export interface ShellConfig {
  shell: string;
  args: string[];
  commandTransport?: "argv" | "stdin" | "env";
}

export const SHELL_COMMAND_ENV_VAR = "PI_BASH_COMMAND";

function findExecutableOnPath(executable: string): string | null {
  try {
    const cmd = process.platform === "win32" ? "where" : "which";
    const result = spawnSync(cmd, [executable], { encoding: "utf-8", timeout: 5000, windowsHide: true });
    if (result.status === 0 && result.stdout) {
      const first = result.stdout.trim().split(/\r?\n/)[0];
      if (first) return first;
    }
  } catch {}
  return null;
}

/** Resolve the platform Bash/POSIX shell configuration matching legacy Pi. */
export function getShellConfig(customShellPath?: string): ShellConfig {
  if (customShellPath) {
    if (!fileExistsSync(customShellPath)) {
      throw new Error(`Custom shell path not found: ${customShellPath}`);
    }
    return { shell: customShellPath, args: ["-c"] };
  }
  if (process.platform === "win32") {
    const candidates = [
      process.env.ProgramFiles ? win32.join(process.env.ProgramFiles, "Git", "bin", "bash.exe") : "",
      process.env["ProgramFiles(x86)"] ? win32.join(process.env["ProgramFiles(x86)"], "Git", "bin", "bash.exe") : "",
    ].filter(Boolean);
    for (const candidate of candidates) {
      if (fileExistsSync(candidate)) return { shell: candidate, args: ["-c"] };
    }
    const found = findExecutableOnPath("bash.exe") ?? findExecutableOnPath("bash");
    if (found) return { shell: found, args: ["-c"] };
    throw new Error("No bash shell found on Windows");
  }
  if (fileExistsSync("/bin/bash")) return { shell: "/bin/bash", args: ["-c"] };
  const bashOnPath = findExecutableOnPath("bash");
  if (bashOnPath) return { shell: bashOnPath, args: ["-c"] };
  return { shell: "sh", args: ["-c"] };
}

/** Resolve PowerShell (`pwsh` or Windows PowerShell) configuration. */
export function getPowerShellConfig(customShellPath?: string): ShellConfig {
  if (customShellPath) {
    if (!fileExistsSync(customShellPath)) {
      throw new Error(`Custom PowerShell path not found: ${customShellPath}`);
    }
    return { shell: customShellPath, args: ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"] };
  }
  const found = findExecutableOnPath("pwsh") ?? (process.platform === "win32" ? findExecutableOnPath("powershell.exe") : null);
  if (found) return { shell: found, args: ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"] };
  throw new Error("PowerShell (pwsh) not found on PATH");
}
