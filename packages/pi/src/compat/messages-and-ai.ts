import { sliceHead } from "./truncate.js";

// ============================================================================
// UUIDv7, Content Text, Usage Cost & EventStream (pi-ai helpers)
// ============================================================================

const MAX_UUID_V7_TIMESTAMP = 0xffffffffffff;
const MAX_SEQUENCE = (1n << 41n) - 1n;

let lastOrdinaryTimestamp = -1;
let sequence: bigint | undefined;

/** Generate a time-ordered UUIDv7 matching `@earendil-works/pi-ai`. */
export function uuidv7(timestampMs?: number): string {
  const requestedTimestamp = timestampMs ?? Date.now();
  if (!Number.isInteger(requestedTimestamp) || requestedTimestamp < 0 || requestedTimestamp > MAX_UUID_V7_TIMESTAMP) {
    throw new RangeError(`UUIDv7 timestamp must be an integer between 0 and ${MAX_UUID_V7_TIMESTAMP}`);
  }

  const effectiveTimestamp =
    timestampMs === undefined ? Math.max(requestedTimestamp, lastOrdinaryTimestamp) : timestampMs;
  if (timestampMs === undefined) lastOrdinaryTimestamp = effectiveTimestamp;

  const bytes = new Uint8Array(16);
  globalThis.crypto.getRandomValues(bytes);
  if (sequence === undefined) {
    sequence =
      (BigInt(bytes[1] ?? 0) << 32n)
      | (BigInt(bytes[2] ?? 0) << 24n)
      | (BigInt(bytes[3] ?? 0) << 16n)
      | (BigInt(bytes[4] ?? 0) << 8n)
      | BigInt(bytes[5] ?? 0);
  } else {
    if (sequence === MAX_SEQUENCE) throw new RangeError("UUIDv7 generator sequence exhausted");
    sequence += 1n;
  }

  const timestamp = BigInt(effectiveTimestamp);
  for (let index = 5; index >= 0; index -= 1) {
    bytes[index] = Number(timestamp >> BigInt((5 - index) * 8)) & 0xff;
  }
  bytes[6] = 0x70 | Number((sequence >> 37n) & 0x0fn);
  bytes[7] = Number((sequence >> 29n) & 0xffn);
  bytes[8] = 0x80 | Number((sequence >> 23n) & 0x3fn);
  bytes[9] = Number((sequence >> 15n) & 0xffn);
  bytes[10] = Number((sequence >> 7n) & 0xffn);
  bytes[11] = Number((sequence & 0x7fn) << 1n) | ((bytes[11] ?? 0) & 0x01);

  const hex = Array.from(bytes, byte => byte.toString(16).padStart(2, "0"));
  return `${hex.slice(0, 4).join("")}-${hex.slice(4, 6).join("")}-${hex.slice(6, 8).join("")}-${hex.slice(8, 10).join("")}-${hex.slice(10).join("")}`;
}

export interface ContentBlockLike {
  type: string;
  text?: string;
  thinking?: string;
  name?: string;
  arguments?: Record<string, unknown>;
}

/** Extract and join text from message content blocks or plain strings. */
export function contentText(content: string | readonly ContentBlockLike[], separator = "\n"): string {
  if (typeof content === "string") return content;
  return content
    .filter((block): block is ContentBlockLike & { text: string } => block.type === "text" && typeof block.text === "string")
    .map(block => block.text)
    .join(separator);
}

export interface ModelCostRates {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  imageOutput?: number;
  tiers?: ReadonlyArray<{
    inputTokensAbove: number;
    input: number;
    output: number;
    cacheRead: number;
    cacheWrite: number;
    imageOutput?: number;
  }>;
}

export interface UsageLike {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  cacheWrite1h?: number;
  imageOutput?: number;
  totalTokens?: number;
  cost: {
    input: number;
    output: number;
    cacheRead: number;
    cacheWrite: number;
    total: number;
  };
}

/** Compute token costs in-place on `usage.cost` matching `@earendil-works/pi-ai`. */
export function calculateCost(
  model: { cost: ModelCostRates },
  usage: UsageLike,
): UsageLike["cost"] {
  const inputTokens = usage.input + usage.cacheRead + usage.cacheWrite;
  let rates: ModelCostRates = model.cost;
  let matchedThreshold = -1;
  for (const tier of model.cost.tiers ?? []) {
    if (inputTokens > tier.inputTokensAbove && tier.inputTokensAbove > matchedThreshold) {
      rates = tier;
      matchedThreshold = tier.inputTokensAbove;
    }
  }

  const longWrite = usage.cacheWrite1h ?? 0;
  const shortWrite = usage.cacheWrite - longWrite;
  const imageRate = model.cost.imageOutput;
  const imageTokens = imageRate === undefined ? 0 : Math.min(usage.output, usage.imageOutput ?? usage.output);
  usage.cost.input = (rates.input / 1_000_000) * usage.input;
  usage.cost.output = (rates.output * (usage.output - imageTokens) + (imageRate ?? 0) * imageTokens) / 1_000_000;
  usage.cost.cacheRead = (rates.cacheRead / 1_000_000) * usage.cacheRead;
  usage.cost.cacheWrite = (rates.cacheWrite * shortWrite + rates.input * 2 * longWrite) / 1_000_000;
  usage.cost.total = usage.cost.input + usage.cost.output + usage.cost.cacheRead + usage.cost.cacheWrite;
  return usage.cost;
}

class FifoQueue<T> {
  #incoming: T[] = [];
  #outgoing: T[] = [];

  get length(): number {
    return this.#incoming.length + this.#outgoing.length;
  }

  enqueue(value: T): void {
    this.#incoming.push(value);
  }

  dequeue(): T | undefined {
    if (this.#outgoing.length === 0) {
      while (this.#incoming.length > 0) {
        const next = this.#incoming.pop();
        if (next !== undefined) this.#outgoing.push(next);
      }
    }
    return this.#outgoing.pop();
  }
}

/** Async iterable event stream matching `@earendil-works/pi-ai`. */
export class EventStream<T, R = T> implements AsyncIterable<T> {
  #queue = new FifoQueue<T>();
  #waiting = new FifoQueue<(value: IteratorResult<T>) => void>();
  protected done = false;
  #finalResultPromise: Promise<R>;
  #resolveFinalResult!: (result: R) => void;
  #isComplete: (event: T) => boolean;
  #extractResult: (event: T) => R;

  constructor(isComplete: (event: T) => boolean, extractResult: (event: T) => R) {
    this.#isComplete = isComplete;
    this.#extractResult = extractResult;
    this.#finalResultPromise = new Promise(resolve => {
      this.#resolveFinalResult = resolve;
    });
  }

  push(event: T): void {
    if (this.done) return;
    if (this.#isComplete(event)) {
      this.done = true;
      this.#resolveFinalResult(this.#extractResult(event));
    }
    const waiter = this.#waiting.dequeue();
    if (waiter) {
      waiter({ value: event, done: false });
    } else {
      this.#queue.enqueue(event);
    }
  }

  end(result?: R): void {
    this.done = true;
    if (result !== undefined) {
      this.#resolveFinalResult(result);
    }
    while (this.#waiting.length > 0) {
      const waiter = this.#waiting.dequeue();
      waiter?.({ value: undefined as never, done: true });
    }
  }

  async *[Symbol.asyncIterator](): AsyncIterator<T> {
    while (true) {
      if (this.#queue.length > 0) {
        const next = this.#queue.dequeue();
        if (next !== undefined) yield next;
      } else if (this.done) {
        return;
      } else {
        const result = await new Promise<IteratorResult<T>>(resolve => this.#waiting.enqueue(resolve));
        if (result.done) return;
        yield result.value;
      }
    }
  }

  result(): Promise<R> {
    return this.#finalResultPromise;
  }
}

export interface AssistantMessageLike {
  role: "assistant";
  content: readonly ContentBlockLike[];
  timestamp?: number;
  durationMs?: number;
  stopReason?: string;
  usage?: UsageLike;
  [key: string]: unknown;
}

export type AssistantMessageEventLike =
  | { type: "done"; message: AssistantMessageLike; reason?: string }
  | { type: "error"; error: AssistantMessageLike; reason?: string }
  | { type: string; [key: string]: unknown };

/** Timed event stream for one assistant response, used by custom JS providers. */
export class AssistantMessageEventStream extends EventStream<AssistantMessageEventLike, AssistantMessageLike> {
  readonly #startedAt = Date.now();
  readonly #startedAtMonotonic = performance.now();

  constructor() {
    super(
      event => event.type === "done" || event.type === "error",
      event => {
        if (event.type === "done" && "message" in event) return event.message as AssistantMessageLike;
        if (event.type === "error" && "error" in event) return event.error as AssistantMessageLike;
        throw new Error("Unexpected event type for final result");
      },
    );
  }

  override push(event: AssistantMessageEventLike): void {
    if (event.type === "done" && "message" in event) this.#time(event.message as AssistantMessageLike);
    else if (event.type === "error" && "error" in event) this.#time(event.error as AssistantMessageLike);
    super.push(event);
  }

  override end(result?: AssistantMessageLike): void {
    if (result !== undefined) this.#time(result);
    super.end(result);
  }

  #time(message: AssistantMessageLike): void {
    if (
      this.done
      || message.durationMs !== undefined
      || (typeof message.timestamp === "number" && message.timestamp < this.#startedAt)
    ) {
      return;
    }
    message.durationMs = Math.max(0, Math.round(performance.now() - this.#startedAtMonotonic));
  }
}

/** Factory for `AssistantMessageEventStream`. */
export function createAssistantMessageEventStream(): AssistantMessageEventStream {
  return new AssistantMessageEventStream();
}

// ============================================================================
// Message Conversion, Compaction & Serialization Helpers
// ============================================================================

export const COMPACTION_SUMMARY_PREFIX = `The conversation history before this point was compacted into the following summary:

<summary>
`;

export const COMPACTION_SUMMARY_SUFFIX = `
</summary>`;

export const BRANCH_SUMMARY_PREFIX = `The following is a summary of a branch that this conversation came back from:

<summary>
`;

export const BRANCH_SUMMARY_SUFFIX = `</summary>`;

export interface BashExecutionMessageLike {
  role: "bashExecution";
  command: string;
  output: string;
  exitCode?: number | null;
  cancelled?: boolean;
  truncated?: boolean;
  fullOutputPath?: string;
  fullOutputError?: string;
  timestamp?: number;
  excludeFromContext?: boolean;
}

export function bashTruncationNote(
  msg: Pick<BashExecutionMessageLike, "fullOutputPath" | "fullOutputError">,
): string {
  if (msg.fullOutputPath) return `Output truncated. Full output: ${msg.fullOutputPath}`;
  if (msg.fullOutputError) return `Output truncated. Could not save the full output: ${msg.fullOutputError}`;
  return "Output truncated";
}

export function bashExecutionToText(msg: BashExecutionMessageLike): string {
  let text = `Ran \`${msg.command}\`\n`;
  if (msg.output) text += `\`\`\`\n${msg.output}\n\`\`\``;
  else text += "(no output)";
  if (msg.cancelled) {
    text += "\n\n(command cancelled)";
  } else if (msg.exitCode !== null && msg.exitCode !== undefined && msg.exitCode !== 0) {
    text += `\n\nCommand exited with code ${msg.exitCode}`;
  }
  if (msg.truncated) {
    text += `\n\n[${bashTruncationNote(msg)}]`;
  }
  return text;
}

export type AgentMessageLike = Record<string, unknown> & { role: string };

/** Convert Pi `AgentMessage[]` (including custom/bash/summary types) to LLM messages. */
export function convertToLlm(messages: readonly AgentMessageLike[]): AgentMessageLike[] {
  const result: AgentMessageLike[] = [];
  for (const m of messages) {
    switch (m.role) {
      case "bashExecution": {
        const bash = m as unknown as BashExecutionMessageLike;
        if (bash.excludeFromContext) continue;
        result.push({
          role: "user",
          content: [{ type: "text", text: bashExecutionToText(bash) }],
          timestamp: bash.timestamp,
        });
        break;
      }
      case "custom": {
        const content = typeof m.content === "string" ? [{ type: "text", text: m.content }] : m.content;
        result.push({
          role: "user",
          content,
          timestamp: m.timestamp,
        });
        break;
      }
      case "branchSummary":
        result.push({
          role: "user",
          content: [{ type: "text", text: BRANCH_SUMMARY_PREFIX + String(m.summary ?? "") + BRANCH_SUMMARY_SUFFIX }],
          timestamp: m.timestamp,
        });
        break;
      case "compactionSummary":
        result.push({
          role: "user",
          content: [
            {
              type: "text",
              text: COMPACTION_SUMMARY_PREFIX + String(m.summary ?? "") + COMPACTION_SUMMARY_SUFFIX,
            },
          ],
          timestamp: m.timestamp,
        });
        break;
      case "system":
      case "user":
      case "assistant":
      case "toolResult":
        result.push(m);
        break;
      default:
        break;
    }
  }
  return result;
}

const TOOL_RESULT_MAX_CHARS = 2000;

function truncateForSummary(text: string, maxChars: number): string {
  if (text.length <= maxChars) return text;
  const truncatedChars = text.length - maxChars;
  return `${sliceHead(text, maxChars)}\n\n[... ${truncatedChars} more characters truncated]`;
}

/** Serialize LLM messages into plain transcript text for compaction or handoff prompts. */
export function serializeConversation(messages: readonly AgentMessageLike[]): string {
  const parts: string[] = [];

  for (const msg of messages) {
    if (msg.role === "user") {
      const content = contentText(msg.content as string | readonly ContentBlockLike[], "");
      if (content) parts.push(`[User]: ${content}`);
    } else if (msg.role === "assistant") {
      const blocks = Array.isArray(msg.content) ? (msg.content as readonly ContentBlockLike[]) : [];
      const toolCalls: string[] = [];
      for (const block of blocks) {
        if (block.type === "toolCall") {
          const args = (block.arguments ?? {}) as Record<string, unknown>;
          const argsStr = Object.entries(args)
            .map(([k, v]) => `${k}=${JSON.stringify(v)}`)
            .join(", ");
          toolCalls.push(`${block.name ?? ""}(${argsStr})`);
        }
      }
      if (blocks.some(block => block.type === "text")) {
        parts.push(`[Assistant]: ${contentText(blocks)}`);
      }
      if (toolCalls.length > 0) {
        parts.push(`[Assistant tool calls]: ${toolCalls.join("; ")}`);
      }
    } else if (msg.role === "toolResult") {
      const content = contentText(msg.content as string | readonly ContentBlockLike[], "");
      if (content) {
        parts.push(`[Tool result]: ${truncateForSummary(content, TOOL_RESULT_MAX_CHARS)}`);
      }
    }
  }

  return parts.join("\n\n");
}

export interface CompactionSettings {
  enabled: boolean;
  reserveTokens: number;
  keepRecentTokens: number;
}

export const DEFAULT_COMPACTION_SETTINGS: CompactionSettings = {
  enabled: true,
  reserveTokens: 16384,
  keepRecentTokens: 20000,
};

export function calculateContextTokens(
  usage: Pick<UsageLike, "input" | "output" | "cacheRead" | "cacheWrite" | "totalTokens">,
): number {
  return usage.totalTokens || usage.input + usage.output + usage.cacheRead + usage.cacheWrite;
}

function getAssistantUsage(msg: AgentMessageLike | undefined): UsageLike | undefined {
  if (!msg || msg.role !== "assistant" || !("usage" in msg)) return undefined;
  const assistant = msg as unknown as AssistantMessageLike;
  if (
    assistant.stopReason !== "aborted"
    && assistant.stopReason !== "error"
    && assistant.usage
    && calculateContextTokens(assistant.usage) > 0
  ) {
    return assistant.usage;
  }
  return undefined;
}

export function getLastAssistantUsage(
  entries: ReadonlyArray<{ type?: string; message?: AgentMessageLike }>,
): UsageLike | undefined {
  for (let i = entries.length - 1; i >= 0; i -= 1) {
    const entry = entries[i];
    if (entry?.type === "message") {
      const usage = getAssistantUsage(entry.message);
      if (usage) return usage;
    }
  }
  return undefined;
}

export function shouldCompact(
  contextTokens: number,
  contextWindow: number,
  settings: CompactionSettings,
): boolean {
  if (!settings.enabled) return false;
  return contextTokens > contextWindow - settings.reserveTokens;
}

const ESTIMATED_IMAGE_CHARS = 4800;

function estimateTextAndImageContentChars(content: unknown): number {
  if (typeof content === "string") return content.length;
  if (!Array.isArray(content)) return 0;
  let chars = 0;
  for (const block of content as readonly ContentBlockLike[]) {
    if (block.type === "text" && typeof block.text === "string") chars += block.text.length;
    else if (block.type === "image") chars += ESTIMATED_IMAGE_CHARS;
  }
  return chars;
}

/** Conservative `chars / 4` token estimator matching legacy Pi compaction. */
export function estimateTokens(message: AgentMessageLike): number {
  let chars = 0;
  switch (message.role) {
    case "system": {
      chars = estimateTextAndImageContentChars(message.content);
      if (message.sections && typeof message.sections === "object") {
        for (const section of Object.values(message.sections as Record<string, unknown>)) {
          if (typeof section === "string") chars += section.length;
        }
      }
      if (message.toolsAdded) chars += JSON.stringify(message.toolsAdded).length;
      return Math.ceil(chars / 4);
    }
    case "user":
    case "custom":
    case "toolResult":
      return Math.ceil(estimateTextAndImageContentChars(message.content) / 4);
    case "assistant": {
      const blocks = Array.isArray(message.content) ? (message.content as readonly ContentBlockLike[]) : [];
      for (const block of blocks) {
        if (block.type === "text" && typeof block.text === "string") chars += block.text.length;
        else if (block.type === "thinking" && typeof block.thinking === "string") chars += block.thinking.length;
        else if (block.type === "toolCall") {
          chars += (block.name?.length ?? 0) + JSON.stringify(block.arguments ?? {}).length;
        }
      }
      return Math.ceil(chars / 4);
    }
    case "bashExecution": {
      if (message.excludeFromContext) return 0;
      chars = String(message.command ?? "").length + String(message.output ?? "").length;
      return Math.ceil(chars / 4);
    }
    case "branchSummary":
    case "compactionSummary":
      return Math.ceil(String(message.summary ?? "").length / 4);
    default:
      return 0;
  }
}

export interface ContextUsageEstimate {
  tokens: number;
  usageTokens: number;
  trailingTokens: number;
  lastUsageIndex: number | null;
}

export function estimateContextTokens(messages: readonly AgentMessageLike[]): ContextUsageEstimate {
  let usageInfo: { usage: UsageLike; index: number } | undefined;
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const usage = getAssistantUsage(messages[i]);
    if (usage) {
      usageInfo = { usage, index: i };
      break;
    }
  }

  if (!usageInfo) {
    let estimated = 0;
    for (const message of messages) estimated += estimateTokens(message);
    return { tokens: estimated, usageTokens: 0, trailingTokens: estimated, lastUsageIndex: null };
  }

  const usageTokens = calculateContextTokens(usageInfo.usage);
  let trailingTokens = 0;
  for (let i = usageInfo.index + 1; i < messages.length; i += 1) {
    const msg = messages[i];
    if (msg) trailingTokens += estimateTokens(msg);
  }
  return {
    tokens: usageTokens + trailingTokens,
    usageTokens,
    trailingTokens,
    lastUsageIndex: usageInfo.index,
  };
}

// ============================================================================
// Skills Formatting & Block Parsing
// ============================================================================

export interface SkillLike {
  name: string;
  description: string;
  filePath: string;
  disableModelInvocation?: boolean;
}

function escapeXml(str: string): string {
  return str
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&apos;");
}

/** Format visible skills into Pi's XML `<available_skills>` prompt section. */
export function formatSkillsForPrompt(
  skills: readonly SkillLike[],
  fileReadTool: "read" | "bash" | "indirect" = "read",
): string {
  const visibleSkills = skills.filter(s => !s.disableModelInvocation);
  if (visibleSkills.length === 0) return "";

  const lines = [
    "\n\nThe following skills provide specialized instructions for specific tasks.",
    fileReadTool === "read"
      ? "Use the read tool to load a skill's file when the task matches its description."
      : fileReadTool === "bash"
        ? "Use bash to load a skill's file when the task matches its description."
        : "Load a skill's file when the task matches its description.",
    "Resolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls.",
    "",
    "<available_skills>",
  ];

  for (const skill of visibleSkills) {
    lines.push("  <skill>");
    lines.push(`    <name>${escapeXml(skill.name)}</name>`);
    lines.push(`    <description>${escapeXml(skill.description)}</description>`);
    lines.push(`    <location>${escapeXml(skill.filePath)}</location>`);
    lines.push("  </skill>");
  }

  lines.push("</available_skills>");
  return lines.join("\n");
}

export interface ParsedSkillBlock {
  name: string;
  location: string;
  content: string;
  userMessage?: string;
}

/** Parse a `<skill name="..." location="...">...</skill>` prompt block. */
export function parseSkillBlock(text: string): ParsedSkillBlock | null {
  const match = text.match(/^<skill name="([^"]+)" location="([^"]+)">\n([\s\S]*?)\n<\/skill>(?:\n\n([\s\S]+))?$/);
  if (!match) return null;
  return {
    name: match[1] ?? "",
    location: match[2] ?? "",
    content: match[3] ?? "",
    userMessage: match[4]?.trim() || undefined,
  };
}
