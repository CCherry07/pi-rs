import { z } from "zod";
import { uiNodeSchema, type UiNode, type UiSnapshot } from "./extension-ui-frame.js";
import { PiComponentAdapter, piTheme, withPiTheme, type PiComponent, type PiTheme } from "./pi-component-adapter.js";
import {
  presentationPreferencesSchema,
  presentationSchema,
  type MessagePresentationContext,
  type MessagePresenter,
  type Presentation,
  type PresentationPreferences,
  type ToolPresentationContext,
  type ToolPresentFn,
  type ToolPresenter,
} from "./presentation.js";

export interface PresentationContext {
  expanded: boolean;
  outputPad: number;
}
export type MessageRenderer = (entry: Record<string, unknown>, context: PresentationContext, theme: PiTheme) => UiNode | PiComponent | undefined;
export type EntryRenderer = MessageRenderer;
export type MarkdownTransformer = (
  text: string,
  context: { messageType: "user" | "assistant" | "assistant-thinking"; isStreaming: boolean },
) => string;
export interface ToolRenderContext extends PresentationContext {
  args: Record<string, unknown>;
  toolCallId: string;
  invalidate(): void;
  lastComponent: PiComponent | undefined;
  state: unknown;
  cwd: string;
  executionStarted: boolean;
  argsComplete: boolean;
  isPartial: boolean;
  showImages: boolean;
  isError: boolean;
  durationMs: number | undefined;
}
export interface ToolRenderers {
  renderCall?(args: Record<string, unknown>, theme: PiTheme & ToolRenderContext, context: ToolRenderContext): UiNode | PiComponent | undefined;
  renderResult?(result: Record<string, unknown>, options: ToolRenderContext, theme: PiTheme, context: ToolRenderContext): UiNode | PiComponent | undefined;
  present?: ToolPresentFn;
}
export type ToolRendererResolver = (name: string, next: () => ToolRenderers | undefined) => ToolRenderers | undefined;
export interface TranscriptRenderItem {
  index: number;
  fingerprint: string;
  root?: UiNode;
  presentation?: Presentation;
}

const callback = z.custom<(...args: never[]) => unknown>((value) => typeof value === "function", "expected a presentation function");
const toolsSchema = z.object({
  renderCall: callback.optional(),
  renderResult: callback.optional(),
  present: callback.optional(),
});
const matcherSchema = z.union([
  z.string().min(1),
  z.array(z.string().min(1)).min(1),
  callback,
]);
const presenterSchema = z.object({
  matches: matcherSchema,
  present: callback,
});

const record = (value: unknown): Record<string, unknown> => value !== null && typeof value === "object" ? value as Record<string, unknown> : {};
const optionalRecord = (value: unknown): Record<string, unknown> | undefined =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : undefined;
const text = (value: unknown): string => typeof value === "string" ? value : "";
const optionalText = (value: unknown): string | undefined => typeof value === "string" ? value : undefined;

function compileMatcher(matches: ToolPresenter["matches"]): (name: string) => boolean {
  if (typeof matches === "function") return matches;
  if (typeof matches === "string") return matches === "*" ? () => true : (name) => name === matches;
  const set = new Set(matches);
  return set.has("*") ? () => true : (name) => set.has(name);
}

function clonePresentation(value: unknown): Presentation | undefined {
  if (value === null || value === undefined) return undefined;
  return structuredClone(value) as Presentation;
}

interface CompiledToolPresenter {
  matches: (toolName: string) => boolean;
  present: ToolPresentFn;
}
interface CompiledMessagePresenter {
  matches: (customType: string) => boolean;
  present: MessagePresenter["present"];
}
interface Row {
  state: unknown;
  revision: number;
  signature?: string;
  node?: UiNode;
  presentation?: Presentation;
  components: Map<string, PiComponentAdapter>;
}
function disposeRow(row: Row) {
  for (const component of row.components.values()) {
    try { component.dispose(); } catch { /* A faulty cleanup must not keep other components alive. */ }
  }
  row.components.clear();
}

/** Rows retain callback state and Pi components; Rust owns transcript composition and rendering. */
export class ExtensionTranscript {
  readonly #messages = new Map<string, MessageRenderer>();
  readonly #entries = new Map<string, EntryRenderer>();
  readonly #tools = new Map<string, ToolRenderers>();
  readonly #resolvers: ToolRendererResolver[] = [];
  readonly #toolPresenters: CompiledToolPresenter[] = [];
  readonly #messagePresenters: CompiledMessagePresenter[] = [];
  readonly #markdown: MarkdownTransformer[] = [];
  readonly #rows = new Map<string, Row>();
  #revision = 0;
  #thinkingLabel: string | undefined;
  #retired = false;

  constructor(private readonly wake: () => void, private readonly outputPad = 1, private readonly showImages = true) {}
  get active() {
    return Boolean(
      this.#messages.size
      || this.#entries.size
      || this.#tools.size
      || this.#resolvers.length
      || this.#toolPresenters.length
      || this.#messagePresenters.length
      || this.#markdown.length
      || this.#thinkingLabel !== undefined,
    );
  }
  invalidate() { if (!this.#retired) { this.#revision++; this.wake(); } }
  registerMessage(type: string, renderer: unknown) { this.#messages.set(type, callback.parse(renderer) as MessageRenderer); this.invalidate(); }
  registerEntry(type: string, renderer: unknown) { this.#entries.set(type, callback.parse(renderer) as EntryRenderer); this.invalidate(); }
  registerMarkdown(transformer: unknown) { this.#markdown.push(callback.parse(transformer) as MarkdownTransformer); this.invalidate(); }
  registerTool(name: string, value: ToolRenderers) {
    const parsed = toolsSchema.parse(value) as ToolRenderers;
    if (parsed.renderCall || parsed.renderResult) {
      this.#tools.set(name, parsed);
      this.invalidate();
    }
    if (parsed.present) {
      this.#toolPresenters.push({ matches: (toolName) => toolName === name, present: parsed.present });
      this.invalidate();
    }
  }
  registerResolver(resolver: unknown) { this.#resolvers.push(callback.parse(resolver) as ToolRendererResolver); this.invalidate(); }
  registerToolPresenter(presenter: ToolPresenter) {
    const parsed = presenterSchema.parse(presenter) as ToolPresenter;
    this.#toolPresenters.push({ matches: compileMatcher(parsed.matches), present: parsed.present });
    this.invalidate();
  }
  registerMessagePresenter(presenter: MessagePresenter) {
    const parsed = presenterSchema.parse(presenter) as MessagePresenter;
    this.#messagePresenters.push({ matches: compileMatcher(parsed.matches), present: parsed.present });
    this.invalidate();
  }
  setHiddenThinkingLabel(label = "Thinking...") { this.#thinkingLabel = label; this.invalidate(); }
  #resolve(name: string, index = 0): ToolRenderers | undefined {
    const resolver = this.#resolvers[index];
    return resolver ? resolver(name, () => this.#resolve(name, index + 1)) : this.#tools.get(name);
  }
  #markdownNode(value: string, messageType: "user" | "assistant" | "assistant-thinking", isStreaming: boolean): UiNode {
    for (const transformer of this.#markdown) value = transformer(value, { messageType, isStreaming });
    return { id: messageType, type: "markdown", text: value };
  }
  #message(payload: Record<string, unknown>, kind: "user" | "assistant"): UiNode | undefined {
    if (!this.#markdown.length && this.#thinkingLabel === undefined) return undefined;
    const children: UiNode[] = [];
    if (payload.thinking) children.push({ id: "thinking", type: "text", text: this.#thinkingLabel ?? "Thinking...", tone: "muted" });
    if (payload.text) children.push(this.#markdownNode(text(payload.text), kind, Boolean(payload.streaming)));
    if (payload.error) children.push({ id: "error", type: "text", text: text(payload.error), tone: "error" });
    return { id: "content", type: "column", children };
  }
  #presentation(row: Row, slot: string, value: unknown, width: number): UiNode | undefined {
    let component = row.components.get(slot);
    if (!component) { component = new PiComponentAdapter(slot); row.components.set(slot, component); }
    return component.present(value, width);
  }
  #preferences(payload: Record<string, unknown>, snapshot: UiSnapshot): PresentationPreferences {
    const raw = payload.preferences ?? snapshot.presentationPreferences;
    const parsed = presentationPreferencesSchema.safeParse(raw);
    return parsed.success ? parsed.data : { density: "comfortable", iconSet: "unicode" };
  }
  #presentToolIr(payload: Record<string, unknown>, expanded: boolean, width: number, snapshot: UiSnapshot): Presentation | undefined {
    const toolName = text(payload.name);
    const chain = this.#toolPresenters.filter((entry) => entry.matches(toolName));
    if (chain.length === 0) return undefined;
    const result = optionalRecord(payload.result);
    const isPending = typeof payload.isPending === "boolean" ? payload.isPending : !payload.executionStarted;
    const isRunning = typeof payload.isRunning === "boolean" ? payload.isRunning : Boolean(payload.isPartial) && !isPending;
    const durationMs = typeof payload.durationMs === "number"
      ? payload.durationMs
      : (result && typeof result.durationMs === "number" ? result.durationMs : undefined);
    const ctx: ToolPresentationContext = {
      toolCallId: text(payload.toolCallId),
      toolName,
      args: record(payload.args),
      fallbackDetail: optionalText(payload.fallbackDetail),
      fallbackOutput: optionalText(payload.fallbackOutput),
      renderResult: result,
      preview: optionalRecord(payload.preview),
      isPending,
      isRunning,
      isPartial: Boolean(payload.isPartial),
      isError: Boolean(payload.isError),
      errorMessage: optionalText(payload.errorMessage),
      durationMs,
      cwd: text(payload.cwd),
      expanded: typeof payload.expanded === "boolean" ? payload.expanded : expanded,
      expandHint: optionalText(payload.expandHint) ?? "ctrl+o",
      width,
      activity: optionalRecord(payload.activity),
      preferences: this.#preferences(payload, snapshot),
    };
    const invoke = (index: number): Presentation | undefined => {
      if (index < 0) return clonePresentation(payload.basePresentation);
      const presenter = chain[index];
      if (!presenter) return clonePresentation(payload.basePresentation);
      return presenter.present(ctx, () => invoke(index - 1));
    };
    return invoke(chain.length - 1);
  }
  #presentMessageIr(payload: Record<string, unknown>, expanded: boolean, width: number, snapshot: UiSnapshot): Presentation | undefined {
    const entry = record(payload.entry);
    const customType = optionalText(payload.customType) ?? text(entry.customType);
    const chain = this.#messagePresenters.filter((item) => item.matches(customType));
    if (chain.length === 0) return undefined;
    const ctx: MessagePresentationContext = {
      customType,
      entry,
      fallback: optionalText(payload.fallback) ?? "",
      expanded: typeof payload.expanded === "boolean" ? payload.expanded : expanded,
      expandHint: optionalText(payload.expandHint) ?? "ctrl+o",
      width,
      preferences: this.#preferences(payload, snapshot),
    };
    const invoke = (index: number): Presentation | undefined => {
      if (index < 0) return clonePresentation(payload.basePresentation);
      const presenter = chain[index];
      if (!presenter) return clonePresentation(payload.basePresentation);
      return presenter.present(ctx, () => invoke(index - 1));
    };
    return invoke(chain.length - 1);
  }
  #tool(payload: Record<string, unknown>, row: Row, expanded: boolean, width: number): UiNode | undefined {
    const renderers = this.#resolve(text(payload.name));
    if (!renderers) return undefined;
    const args = record(payload.args);
    const result = record(payload.result);
    const context = withPiTheme<ToolRenderContext>({
      args, toolCallId: text(payload.toolCallId), state: row.state, cwd: text(payload.cwd),
      lastComponent: row.components.get("call")?.component,
      invalidate: () => {
        if (this.#retired) return;
        for (const component of row.components.values()) component.invalidate();
        row.revision++; this.wake();
      },
      executionStarted: Boolean(payload.executionStarted), argsComplete: Boolean(payload.argsComplete),
      isPartial: Boolean(payload.isPartial), expanded, showImages: this.showImages,
      isError: Boolean(payload.isError), outputPad: this.outputPad,
      durationMs: !payload.isPartial && typeof result.durationMs === "number" ? result.durationMs : undefined,
    });
    const call = renderers.renderCall?.(args, context, context);
    const children: UiNode[] = [this.#presentation(row, "call", call, width) ?? { id: "call", type: "text", text: `${text(payload.name)} ${JSON.stringify(args)}`, tone: "accent" }];
    row.state = context.state;
    if (payload.result) {
      const fallback = Array.isArray(result.content) ? result.content.map((block) => text(record(block).text)).filter(Boolean).join("\n") : "";
      const resultContext: ToolRenderContext = { ...context, lastComponent: row.components.get("result")?.component };
      const rendered = renderers.renderResult?.(result, resultContext, piTheme, resultContext);
      children.push(this.#presentation(row, "result", rendered, width) ?? { id: "result", type: "text", text: expanded ? fallback : fallback.split("\n").slice(0, 10).join("\n") });
      row.state = resultContext.state;
    }
    return { id: "content", type: "column", children };
  }
  #present(payload: Record<string, unknown>, row: Row, expanded: boolean, width: number, snapshot: UiSnapshot): { node?: UiNode; presentation?: Presentation } {
    const kind = text(payload.kind);
    if (kind === "tool") {
      const presentation = this.#presentToolIr(payload, expanded, width, snapshot);
      if (presentation !== undefined) return { presentation };
      return { node: this.#tool(payload, row, expanded, width) };
    }
    if (kind === "customMessage") {
      const presentation = this.#presentMessageIr(payload, expanded, width, snapshot);
      if (presentation !== undefined) return { presentation };
      const entry = record(payload.entry);
      const renderer = this.#messages.get(text(entry.customType));
      const rendered = renderer?.(entry, { expanded, outputPad: this.outputPad }, piTheme);
      return { node: this.#presentation(row, "content", rendered, width) };
    }
    if (kind === "customEntry") {
      const entry = record(payload.entry);
      const renderer = this.#entries.get(text(entry.customType));
      const rendered = renderer?.(entry, { expanded, outputPad: this.outputPad }, piTheme);
      return { node: this.#presentation(row, "content", rendered, width) };
    }
    if (kind === "user" || kind === "assistant") return { node: this.#message(payload, kind) };
    return {};
  }
  render(snapshot: UiSnapshot): TranscriptRenderItem[] {
    if (this.#retired) return [];
    const alive = new Set<string>();
    const output: TranscriptRenderItem[] = [];
    const prefs = snapshot.presentationPreferences ?? { density: "comfortable", iconSet: "unicode" };
    for (const item of snapshot.transcript) {
      const kind = text(item.payload.kind);
      const entry = record(item.payload.entry);
      const identity = kind === "tool" ? `tool:${text(item.payload.toolCallId)}` : `${kind}:${text(entry.id) || item.index}`;
      alive.add(identity);
      let row = this.#rows.get(identity);
      if (!row) { row = { state: {}, revision: 0, components: new Map() }; this.#rows.set(identity, row); }
      const width = snapshot.transcriptWidth || snapshot.columns;
      const signature = [item.fingerprint, snapshot.toolsExpanded, width, prefs.density, prefs.iconSet, this.#revision, row.revision].join(":");
      if (row.signature !== signature) {
        const rendered = this.#present(item.payload, row, snapshot.toolsExpanded, width, snapshot);
        row.presentation = rendered.presentation === undefined ? undefined : presentationSchema.parse(rendered.presentation);
        row.node = rendered.node === undefined ? undefined : uiNodeSchema.parse(rendered.node);
        row.signature = signature;
      }
      if (row.presentation) {
        output.push({ index: item.index, fingerprint: item.fingerprint, presentation: row.presentation });
      } else if (row.node) {
        output.push({ index: item.index, fingerprint: item.fingerprint, root: row.node });
      }
    }
    for (const [identity, row] of this.#rows) if (!alive.has(identity)) { this.#rows.delete(identity); disposeRow(row); }
    return output;
  }
  dispose() {
    if (this.#retired) return;
    this.#retired = true;
    for (const row of this.#rows.values()) disposeRow(row);
    this.#rows.clear();
  }
}
