const EXTENDED_THINKING_LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;

export function getSupportedThinkingLevels(model?: {
  reasoning?: boolean;
  thinkingLevelMap?: Record<string, string | null | undefined>;
} | null): string[] {
  if (!model?.reasoning) return ["off"];
  return EXTENDED_THINKING_LEVELS.filter((level) => {
    const mapped = model.thinkingLevelMap?.[level];
    if (mapped === null) return false;
    if (level === "xhigh" || level === "max") return mapped !== undefined;
    return true;
  });
}

export function clampThinkingLevel(
  model: {
    reasoning?: boolean;
    thinkingLevelMap?: Record<string, string | null | undefined>;
  } | null | undefined,
  level: string,
): string {
  const availableLevels = getSupportedThinkingLevels(model);
  if (availableLevels.includes(level)) return level;
  const requestedIndex = EXTENDED_THINKING_LEVELS.indexOf(level as (typeof EXTENDED_THINKING_LEVELS)[number]);
  if (requestedIndex === -1) return availableLevels[0] ?? "off";
  for (let index = requestedIndex; index < EXTENDED_THINKING_LEVELS.length; index += 1) {
    const candidate = EXTENDED_THINKING_LEVELS[index];
    if (candidate !== undefined && availableLevels.includes(candidate)) return candidate;
  }
  for (let index = requestedIndex - 1; index >= 0; index -= 1) {
    const candidate = EXTENDED_THINKING_LEVELS[index];
    if (candidate !== undefined && availableLevels.includes(candidate)) return candidate;
  }
  return availableLevels[0] ?? "off";
}

export interface AgentSessionBridge {
  getContextUsage(): { tokens: number | null; contextWindow: number; percent: number | null } | undefined;
  getAvailableThinkingLevels(): string[];
  getThinkingLevel(): string | undefined;
  setThinkingLevel(level: string): void;
  getPendingMessages(): { steering: string[]; followUp: string[] };
  prompt?(text: string): Promise<void>;
}

/**
 * Compatibility session facade for Pi extensions that inspect or prototype-wrap
 * `AgentSession` methods (such as `getContextUsage`, thinking levels, or message queues).
 */
export class AgentSession {
  readonly #bridge: AgentSessionBridge;

  constructor(bridge: AgentSessionBridge) {
    this.#bridge = bridge;
  }

  get thinkingLevel(): string {
    return this.#bridge.getThinkingLevel() ?? "off";
  }

  get pendingMessageCount(): number {
    const pending = this.#bridge.getPendingMessages();
    return pending.steering.length + pending.followUp.length;
  }

  getContextUsage(): { tokens: number | null; contextWindow: number; percent: number | null } | undefined {
    return this.#bridge.getContextUsage();
  }

  getAvailableThinkingLevels(): string[] {
    return this.#bridge.getAvailableThinkingLevels();
  }

  setThinkingLevel(level: string): void {
    this.#bridge.setThinkingLevel(level);
  }

  getSteeringMessages(): readonly string[] {
    return this.#bridge.getPendingMessages().steering;
  }

  getFollowUpMessages(): readonly string[] {
    return this.#bridge.getPendingMessages().followUp;
  }

  async prompt(text: string): Promise<void> {
    await this.#bridge.prompt?.(text);
  }
}
