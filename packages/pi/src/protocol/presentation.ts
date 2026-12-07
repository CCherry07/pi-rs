import { z } from "zod";

/** Built-in semantic theme colors mapped by each frontend to its active palette. */
export const semanticColorSchema = z.enum([
  "text",
  "muted",
  "dim",
  "accent",
  "info",
  "success",
  "warning",
  "error",
  "border",
  "borderAccent",
  "borderMuted",
  "thinkingText",
  "toolTitle",
  "toolOutput",
  "customMessageLabel",
  "customMessageText",
  "toolPendingBg",
  "toolSuccessBg",
  "toolErrorBg",
  "customMessageBg",
  "selectedBg",
  "bashMode",
  "mdHeading",
  "mdLink",
  "mdLinkUrl",
  "mdCode",
  "mdCodeBlock",
  "mdQuote",
  "mdListBullet",
  "toolDiffAdded",
  "toolDiffRemoved",
  "toolDiffContext",
  "syntaxComment",
  "syntaxKeyword",
  "syntaxFunction",
  "syntaxVariable",
  "syntaxString",
  "syntaxNumber",
  "syntaxType",
  "syntaxOperator",
  "syntaxPunctuation",
]);
export type SemanticColor = z.infer<typeof semanticColorSchema>;

/** Color reference supporting semantic tokens, theme-customizable slots, and explicit RGB. */
export const styleColorSchema = z.discriminatedUnion("type", [
  z.strictObject({ type: z.literal("semantic"), color: semanticColorSchema }),
  z.strictObject({ type: z.literal("slot"), key: z.string().min(1), fallback: semanticColorSchema }),
  z.strictObject({
    type: z.literal("rgb"),
    r: z.number().int().min(0).max(255),
    g: z.number().int().min(0).max(255),
    b: z.number().int().min(0).max(255),
  }),
]);
export type StyleColor = z.infer<typeof styleColorSchema>;

export const styleModifiersSchema = z.strictObject({
  bold: z.boolean().default(false),
  italic: z.boolean().default(false),
  dim: z.boolean().default(false),
  underline: z.boolean().default(false),
  strikethrough: z.boolean().default(false),
});
export type StyleModifiers = z.infer<typeof styleModifiersSchema>;

export const viewStyleSchema = z.strictObject({
  fg: styleColorSchema.optional(),
  bg: styleColorSchema.optional(),
  modifiers: styleModifiersSchema.optional(),
});
export type ViewStyle = z.input<typeof viewStyleSchema>;

export const viewSpanSchema = z.strictObject({
  text: z.string(),
  style: viewStyleSchema.optional(),
});
export type ViewSpan = z.input<typeof viewSpanSchema>;

export const viewLineSchema = z.strictObject({
  spans: z.array(viewSpanSchema),
});
export type ViewLine = z.input<typeof viewLineSchema>;

export const statusIconSchema = z.discriminatedUnion("kind", [
  z.strictObject({ kind: z.literal("spinner"), style: viewStyleSchema.optional() }),
  z.strictObject({ kind: z.literal("symbol"), glyph: z.string(), style: viewStyleSchema.optional() }),
]);
export type StatusIcon = z.input<typeof statusIconSchema>;

export const frameStyleSchema = z.discriminatedUnion("kind", [
  z.strictObject({ kind: z.literal("plain") }),
  z.strictObject({ kind: z.literal("boxed"), bg: styleColorSchema.optional() }),
  z.strictObject({ kind: z.literal("rail"), color: styleColorSchema }),
  z.strictObject({ kind: z.literal("bordered"), title: z.string().optional(), color: styleColorSchema }),
]);
export type FrameStyle = z.input<typeof frameStyleSchema>;

export interface TreeNode {
  icon?: StatusIcon;
  label: ViewLine;
  body?: ViewBlock[];
  children?: TreeNode[];
}

export type ViewBlock =
  | { type: "line"; spans: ViewSpan[] }
  | { type: "paragraph"; text: string; style?: ViewStyle; maxLines?: number; tail?: boolean }
  | { type: "markdown"; text: string; maxLines?: number }
  | { type: "code"; code: string; language?: string; startLine?: number; maxLines?: number }
  | {
      type: "diff";
      diff: string;
      firstChangedLine?: number;
      filePath?: string;
      maxLines?: number;
      contextLines?: number;
      split?: boolean;
      splitMinWidth?: number;
      showExpandHint?: boolean;
    }
  | { type: "tree"; nodes: TreeNode[] }
  | { type: "image"; mimeType: string; data: string; alt?: string }
  | { type: "keyValues"; entries: [string, string][] };

const treeNodeSchema: z.ZodType<TreeNode, TreeNode> = z.lazy(() =>
  z.strictObject({
    icon: statusIconSchema.optional(),
    label: viewLineSchema,
    body: z.array(viewBlockSchema).optional(),
    children: z.array(treeNodeSchema).optional(),
  }),
);

export const viewBlockSchema: z.ZodType<ViewBlock, ViewBlock> = z.lazy(() =>
  z.discriminatedUnion("type", [
    z.strictObject({ type: z.literal("line"), spans: z.array(viewSpanSchema) }),
    z.strictObject({
      type: z.literal("paragraph"),
      text: z.string(),
      style: viewStyleSchema.optional(),
      maxLines: z.number().int().nonnegative().optional(),
      tail: z.boolean().optional(),
    }),
    z.strictObject({
      type: z.literal("markdown"),
      text: z.string(),
      maxLines: z.number().int().nonnegative().optional(),
    }),
    z.strictObject({
      type: z.literal("code"),
      code: z.string(),
      language: z.string().optional(),
      startLine: z.number().int().nonnegative().optional(),
      maxLines: z.number().int().nonnegative().optional(),
    }),
    z.strictObject({
      type: z.literal("diff"),
      diff: z.string(),
      firstChangedLine: z.number().int().nonnegative().optional(),
      filePath: z.string().optional(),
      maxLines: z.number().int().nonnegative().optional(),
      contextLines: z.number().int().nonnegative().optional(),
      split: z.boolean().optional(),
      splitMinWidth: z.number().int().nonnegative().optional(),
      showExpandHint: z.boolean().optional(),
    }),
    z.strictObject({ type: z.literal("tree"), nodes: z.array(treeNodeSchema) }),
    z.strictObject({
      type: z.literal("image"),
      mimeType: z.string(),
      data: z.string(),
      alt: z.string().optional(),
    }),
    z.strictObject({
      type: z.literal("keyValues"),
      entries: z.array(z.tuple([z.string(), z.string()])),
    }),
  ]),
);

export const presentationSchema = z.strictObject({
  frame: frameStyleSchema,
  icon: statusIconSchema.optional(),
  header: viewLineSchema,
  body: z.array(viewBlockSchema).optional(),
  footer: viewLineSchema.optional(),
  collapsible: z.boolean().optional(),
});
export type Presentation = z.input<typeof presentationSchema>;

export const presentationDensitySchema = z.enum(["compact", "comfortable"]);
export type PresentationDensity = z.infer<typeof presentationDensitySchema>;

export const presentationIconSetSchema = z.enum(["unicode", "ascii", "nerd"]);
export type PresentationIconSet = z.infer<typeof presentationIconSetSchema>;

export const presentationPreferencesSchema = z.object({
  density: presentationDensitySchema.default("comfortable"),
  iconSet: presentationIconSetSchema.default("unicode"),
});
export type PresentationPreferences = z.infer<typeof presentationPreferencesSchema>;

export interface ToolPresentationContext {
  toolCallId: string;
  toolName: string;
  args: Record<string, unknown>;
  fallbackDetail?: string;
  fallbackOutput?: string;
  renderResult?: Record<string, unknown>;
  preview?: Record<string, unknown>;
  isPending: boolean;
  isRunning: boolean;
  isPartial: boolean;
  isError: boolean;
  errorMessage?: string;
  durationMs?: number;
  cwd: string;
  expanded: boolean;
  expandHint: string;
  width: number;
  activity?: Record<string, unknown>;
  preferences: PresentationPreferences;
}

export interface MessagePresentationContext {
  customType: string;
  entry: Record<string, unknown>;
  fallback: string;
  expanded: boolean;
  expandHint: string;
  width: number;
  preferences: PresentationPreferences;
}

export type ToolPresentFn = (
  ctx: ToolPresentationContext,
  next: () => Presentation | undefined,
) => Presentation | undefined;

export type MessagePresentFn = (
  ctx: MessagePresentationContext,
  next: () => Presentation | undefined,
) => Presentation | undefined;

/** Middleware-style JS tool presenter participating in Pi's Presentation IR chain. */
export interface ToolPresenter {
  /** Tool names to match, `"*"` for all tools, or a predicate function. */
  matches: string | readonly string[] | ((toolName: string) => boolean);
  present: ToolPresentFn;
}

/** Middleware-style JS custom-message presenter participating in Pi's Presentation IR chain. */
export interface MessagePresenter {
  /** Custom message types to match, `"*"` for all custom messages, or a predicate function. */
  matches: string | readonly string[] | ((customType: string) => boolean);
  present: MessagePresentFn;
}
