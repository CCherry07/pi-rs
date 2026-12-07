import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  BorderedLoader,
  DEFAULT_MAX_BYTES,
  DEFAULT_MAX_LINES,
  DynamicBorder,
  ExtensionEditorComponent,
  ExtensionInputComponent,
  ExtensionSelectorComponent,
  VisualLinePreview,
  calculateContextTokens,
  calculateCost,
  contentText,
  convertToLlm,
  createAssistantMessageEventStream,
  createBashTool,
  createCodingTools,
  createEditTool,
  createFindTool,
  createGrepTool,
  createLsTool,
  createReadOnlyTools,
  createReadTool,
  createWriteTool,
  detectSupportedImageMimeType,
  detectSupportedImageMimeTypeFromFile,
  estimateContextTokens,
  estimateTokens,
  formatReadLineRange,
  formatSize,
  formatSkillsForPrompt,
  generateDiffString,
  generateUnifiedPatch,
  getDocsPath,
  getExamplesPath,
  getLanguageFromPath,
  getLastAssistantUsage,
  getPackageDir,
  getReadmePath,
  getShellConfig,
  highlightCode,
  isPowerShellToolResult,
  parseFrontmatter,
  parseSkillBlock,
  renderDiff,
  serializeConversation,
  shouldCompact,
  stripFrontmatter,
  truncateHead,
  truncateLine,
  truncateTail,
  truncateToVisualLines,
  uuidv7,
  withFileMutationQueue,
} from "../src/compat/index.js";
import { ExtensionHost } from "../src/runtime/extension-host.js";
import { parseGenerationManifest } from "../src/protocol/extension.js";
import { piTheme } from "../src/ui/component-adapter.js";

test("truncation, formatting, and file-mutation-queue helpers match legacy Pi semantics", async () => {
  assert.equal(DEFAULT_MAX_LINES, 2000);
  assert.equal(DEFAULT_MAX_BYTES, 50 * 1024);
  assert.equal(formatSize(512), "512B");
  assert.equal(formatSize(2048), "2.0KB");
  assert.equal(formatSize(2 * 1024 * 1024), "2.0MB");
  assert.equal(formatReadLineRange(undefined, undefined), "");
  assert.equal(formatReadLineRange(10, undefined), ":10");
  assert.equal(formatReadLineRange(10, 5), ":10-14");
  assert.equal(formatReadLineRange(undefined, 20), ":1-20");
  assert.equal(isPowerShellToolResult({ toolName: "powershell" }), true);
  assert.equal(isPowerShellToolResult({ toolName: "bash" }), false);

  const head = truncateHead("line1\nline2\nline3\nline4", { maxLines: 2 });
  assert.equal(head.truncated, true);
  assert.equal(head.truncatedBy, "lines");
  assert.equal(head.content, "line1\nline2");
  assert.equal(head.totalLines, 4);
  assert.equal(head.outputLines, 2);

  const headFirstOversize = truncateHead("abcdefghij", { maxBytes: 4 });
  assert.equal(headFirstOversize.firstLineExceedsLimit, true);
  assert.equal(headFirstOversize.content, "");

  const tail = truncateTail("a\nb\nc\nd", { maxLines: 2 });
  assert.equal(tail.truncated, true);
  assert.equal(tail.content, "c\nd");

  const lineTrunc = truncateLine("abcdefghij", 4);
  assert.equal(lineTrunc.wasTruncated, true);
  assert.equal(lineTrunc.text, "abcd... [truncated]");

  const dir = await mkdtemp(join(tmpdir(), "pi-compat-queue-"));
  try {
    const file = join(dir, "serial.txt");
    const order: string[] = [];
    await Promise.all([
      withFileMutationQueue(file, async () => {
        order.push("start-1");
        await new Promise(resolve => setTimeout(resolve, 25));
        order.push("end-1");
      }),
      withFileMutationQueue(file, async () => {
        order.push("start-2");
        order.push("end-2");
      }),
    ]);
    assert.deepEqual(order, ["start-1", "end-1", "start-2", "end-2"]);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("diff, highlighting, and frontmatter helpers work without external dependencies", () => {
  const oldText = "alpha\nbeta\ngamma\ndelta\n";
  const newText = "alpha\nbeta updated\ngamma\ndelta\n";
  const { diff, firstChangedLine } = generateDiffString(oldText, newText);
  assert.equal(firstChangedLine, 2);
  assert.match(diff, /-2 beta/);
  assert.match(diff, /\+2 beta updated/);

  const patch = generateUnifiedPatch("demo.txt", oldText, newText);
  assert.match(patch, /^--- demo\.txt\n\+\+\+ demo\.txt\n@@ -1,4 \+1,4 @@/m);
  assert.match(patch, /-beta\n\+beta updated/);

  const rendered = renderDiff(diff);
  assert.ok(rendered.includes("\x1b["), "renderDiff should emit ANSI color sequences");
  assert.ok(rendered.includes("\x1b[7m"), "1-to-1 line replacement should highlight intra-line diff with inverse");

  assert.equal(getLanguageFromPath("src/index.tsx"), "typescript");
  assert.equal(getLanguageFromPath("Dockerfile"), "dockerfile");
  assert.equal(getLanguageFromPath("Makefile"), "makefile");
  assert.equal(getLanguageFromPath("noext"), undefined);

  const highlighted = highlightCode("const x = 42; // hi", "typescript");
  assert.equal(highlighted.length, 1);
  assert.ok(highlighted[0]?.includes("const"));
  assert.ok(highlighted[0]?.includes("\x1b["));

  const md = [
    "\uFEFF---",
    "name: my-skill",
    "disable-model-invocation: true",
    "tags: [alpha, beta]",
    "items:",
    "  - first",
    "  - second",
    "nested:",
    "  count: 3",
    "---",
    "",
    "# Body",
    "Hello world",
  ].join("\r\n");
  const parsed = parseFrontmatter<{
    name: string;
    "disable-model-invocation": boolean;
    tags: string[];
    items: string[];
    nested: { count: number };
  }>(md);
  assert.equal(parsed.frontmatter.name, "my-skill");
  assert.equal(parsed.frontmatter["disable-model-invocation"], true);
  assert.deepEqual(parsed.frontmatter.tags, ["alpha", "beta"]);
  assert.deepEqual(parsed.frontmatter.items, ["first", "second"]);
  assert.equal(parsed.frontmatter.nested.count, 3);
  assert.equal(parsed.body, "# Body\nHello world");
  assert.equal(stripFrontmatter(md), "# Body\nHello world");
});

test("message conversion, compaction, skills, and pi-ai helpers match legacy Pi", async () => {
  const id1 = uuidv7(1700000000000);
  const id2 = uuidv7(1700000000000);
  assert.match(id1, /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.ok(id2 > id1, "uuidv7 sequence should stay strictly monotonic");

  assert.equal(
    contentText([{ type: "text", text: "a" }, { type: "thinking", thinking: "ignored" }, { type: "text", text: "b" }]),
    "a\nb",
  );

  const usage = {
    input: 1000,
    output: 500,
    cacheRead: 2000,
    cacheWrite: 1000,
    cacheWrite1h: 500,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  calculateCost(
    { cost: { input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75 } },
    usage,
  );
  assert.ok(Math.abs(usage.cost.input - 0.003) < 1e-9);
  assert.ok(Math.abs(usage.cost.output - 0.0075) < 1e-9);
  assert.ok(Math.abs(usage.cost.cacheRead - 0.0006) < 1e-9);
  // 500 * 3.75 / 1e6 + 500 * (3 * 2) / 1e6 = 0.001875 + 0.003 = 0.004875
  assert.ok(Math.abs(usage.cost.cacheWrite - 0.004875) < 1e-9);

  const stream = createAssistantMessageEventStream();
  stream.push({ type: "text_delta", delta: "hi" });
  stream.push({
    type: "done",
    reason: "stop",
    message: { role: "assistant", content: [{ type: "text", text: "hi" }] },
  });
  const seen: string[] = [];
  for await (const event of stream) seen.push(event.type);
  assert.deepEqual(seen, ["text_delta", "done"]);
  const finalMsg = await stream.result();
  assert.equal(typeof finalMsg.durationMs, "number");

  const llm = convertToLlm([
    { role: "user", content: "hello", timestamp: 1 },
    { role: "bashExecution", command: "ls", output: "a.txt", exitCode: 0, excludeFromContext: false, timestamp: 2 },
    { role: "bashExecution", command: "secret", output: "x", excludeFromContext: true, timestamp: 3 },
    { role: "custom", customType: "note", content: "custom note", display: true, timestamp: 4 },
    {
      role: "assistant",
      content: [
        { type: "text", text: "checking" },
        { type: "toolCall", name: "read", arguments: { path: "a.txt" } },
      ],
      usage: { input: 100, output: 50, cacheRead: 0, cacheWrite: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
      stopReason: "stop",
      timestamp: 5,
    },
    { role: "toolResult", content: [{ type: "text", text: "file body" }], timestamp: 6 },
  ]);
  assert.equal(llm.length, 5);
  const serialized = serializeConversation(llm);
  assert.match(serialized, /\[User\]: hello/);
  assert.match(serialized, /Ran `ls`/);
  assert.match(serialized, /\[Assistant tool calls\]: read\(path="a\.txt"\)/);
  assert.match(serialized, /\[Tool result\]: file body/);

  assert.equal(calculateContextTokens({ input: 100, output: 50, cacheRead: 25, cacheWrite: 0 }), 175);
  assert.equal(
    getLastAssistantUsage([{ type: "message", message: llm[3] }])?.input,
    100,
  );
  assert.ok(estimateTokens({ role: "user", content: "abcd1234" }) === 2);
  assert.ok(estimateContextTokens(llm).usageTokens === 150);
  assert.equal(shouldCompact(190_000, 200_000, { enabled: true, reserveTokens: 16_384, keepRecentTokens: 20_000 }), true);

  const skillPrompt = formatSkillsForPrompt([
    { name: "alpha", description: "Does <things> & more", filePath: "/tmp/alpha/SKILL.md" },
    { name: "hidden", description: "Hidden", filePath: "/tmp/h/SKILL.md", disableModelInvocation: true },
  ]);
  assert.match(skillPrompt, /<name>alpha<\/name>/);
  assert.match(skillPrompt, /Does &lt;things&gt; &amp; more/);
  assert.ok(!skillPrompt.includes("hidden"));

  const parsedSkill = parseSkillBlock(
    '<skill name="alpha" location="/tmp/alpha/SKILL.md">\nDo step 1\n</skill>\n\nExtra prompt',
  );
  assert.deepEqual(parsedSkill, {
    name: "alpha",
    location: "/tmp/alpha/SKILL.md",
    content: "Do step 1",
    userMessage: "Extra prompt",
  });
});

test("UI components, image MIME detection, package paths, and coding tool factories work end to end", async () => {
  const border = new DynamicBorder();
  assert.equal(border.render(5).length, 1);
  assert.ok(border.render(5)[0]?.includes("─────"));

  const fakeTui = {
    requestRender() {},
    terminal: { columns: 80, rows: 24 },
  } as never;
  const loader = new BorderedLoader(fakeTui, piTheme, "Loading...");
  const loaderLines = loader.render(40);
  assert.ok(loaderLines.length >= 3);
  loader.dispose();

  const visual = truncateToVisualLines("one\ntwo\nthree\nfour", 2, 20, 0, "end");
  assert.equal(visual.skippedCount, 2);
  assert.equal(visual.visualLines.length, 2);

  const preview = new VisualLinePreview({
    text: "one\ntwo\nthree",
    maxVisualLines: 2,
    keep: "start",
    formatHint: hidden => `+${hidden} more`,
  });
  assert.equal(preview.render(20).at(-1)?.trim(), "+1 more");

  let selectedOption: string | undefined;
  const selector = new ExtensionSelectorComponent(
    "Pick one",
    ["alpha", "beta"],
    value => { selectedOption = value; },
    () => {},
  );
  selector.handleInput("j");
  selector.handleInput("\n");
  assert.equal(selectedOption, "beta");
  selector.dispose();

  let submittedInput: string | undefined;
  const inputComp = new ExtensionInputComponent(
    "Enter name",
    undefined,
    value => { submittedInput = value; },
    () => {},
    { initialValue: "pi-rs" },
  );
  inputComp.handleInput("\n");
  assert.equal(submittedInput, "pi-rs");
  inputComp.dispose();

  let cancelledEditor = false;
  const editorComp = new ExtensionEditorComponent(
    fakeTui,
    { matches: () => false } as never,
    "Edit note",
    "hello",
    () => {},
    () => { cancelledEditor = true; },
  );
  assert.ok(editorComp.render(50).length >= 5);
  editorComp.handleInput("\x1b");
  assert.equal(cancelledEditor, true);

  assert.ok(getPackageDir().endsWith("packages/pi") || getPackageDir().length > 0);
  assert.ok(getReadmePath().endsWith("README.md"));
  assert.ok(getDocsPath().endsWith("docs"));
  assert.ok(getExamplesPath().endsWith("examples"));
  assert.ok(getShellConfig().shell.length > 0);

  const dir = await mkdtemp(join(tmpdir(), "pi-compat-tools-"));
  try {
    const pngHeader = Buffer.from([
      0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
      0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    ]);
    assert.equal(detectSupportedImageMimeType(pngHeader), "image/png");
    const pngPath = join(dir, "sample.png");
    await writeFile(pngPath, pngHeader);
    assert.equal(await detectSupportedImageMimeTypeFromFile(pngPath), "image/png");

    const writeTool = createWriteTool(dir);
    const readTool = createReadTool(dir);
    const editTool = createEditTool(dir);
    const lsTool = createLsTool(dir);
    const findTool = createFindTool(dir);
    const grepTool = createGrepTool(dir);
    const bashTool = createBashTool(dir, {
      spawnHook: ({ command, cwd, env }) => ({
        command,
        cwd,
        env: { ...env, COMPAT_HOOK_FLAG: "yes" },
      }),
    });

    await writeTool.execute("w1", { path: "sub/hello.txt", content: "line 1\nhello world\nline 3\n" });
    const readRes = await readTool.execute("r1", { path: "sub/hello.txt", offset: 2, limit: 1 });
    assert.match(contentText(readRes.content as never), /^hello world/);

    const editRes = await editTool.execute("e1", {
      path: "sub/hello.txt",
      edits: [{ oldText: "hello world", newText: "hello pi-rs" }],
    });
    assert.equal(editRes.details?.firstChangedLine, 2);
    assert.match(await readFile(join(dir, "sub/hello.txt"), "utf8"), /hello pi-rs/);

    const lsRes = await lsTool.execute("l1", {});
    assert.match(contentText(lsRes.content as never), /sub\//);

    const findRes = await findTool.execute("f1", { pattern: "*.txt" });
    assert.match(contentText(findRes.content as never), /sub\/hello\.txt/);

    const grepRes = await grepTool.execute("g1", { pattern: "pi-rs" });
    assert.match(contentText(grepRes.content as never), /sub\/hello\.txt:2: hello pi-rs/);

    const bashRes = await bashTool.execute("b1", { command: "printf '%s' \"$COMPAT_HOOK_FLAG\"" });
    assert.equal(contentText(bashRes.content as never), "yes");

    assert.deepEqual(
      createCodingTools(dir).map(t => t.name),
      ["read", "bash", "edit", "write"],
    );
    assert.deepEqual(
      createReadOnlyTools(dir).map(t => t.name),
      ["read", "grep", "find", "ls"],
    );
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("loaded JS extension can import compat-api helpers from both Pi package scopes", async () => {
  const dir = await mkdtemp(join(tmpdir(), "pi-compat-ext-"));
  try {
    const extPath = join(dir, "compat-helpers-ext.ts");
    await writeFile(
      extPath,
      [
        'import { uuidv7, createAssistantMessageEventStream } from "@earendil-works/pi-ai";',
        'import {',
        '  BorderedLoader,',
        '  DynamicBorder,',
        '  createBashTool,',
        '  formatSize,',
        '  generateDiffString,',
        '  parseFrontmatter,',
        '  truncateHead,',
        '  withFileMutationQueue,',
        '} from "@mariozechner/pi-coding-agent";',
        'export default function (pi: any) {',
        '  const id = uuidv7();',
        '  const stream = createAssistantMessageEventStream();',
        '  const diff = generateDiffString("a\\n", "b\\n");',
        '  const fm = parseFrontmatter("---\\ntitle: ok\\n---\\nbody");',
        '  const trunc = truncateHead("x\\ny\\nz", { maxLines: 2 });',
        '  const bash = createBashTool(process.cwd());',
        '  if (!id || !stream || !diff.diff || fm.frontmatter.title !== "ok" || !trunc.truncated || bash.name !== "bash") {',
        '    throw new Error("compat helper check failed");',
        '  }',
        '  if (typeof BorderedLoader !== "function" || typeof DynamicBorder !== "function" || typeof withFileMutationQueue !== "function" || formatSize(1024) !== "1.0KB") {',
        '    throw new Error("compat class/fn check failed");',
        '  }',
        '  pi.registerCommand("compat-ok", { description: "ok", handler: async () => {} });',
        '}',
      ].join("\n"),
    );

    const host = new ExtensionHost();
    const manifest = parseGenerationManifest(
      await host.dispatch(
        JSON.stringify({
          type: "prepareGeneration",
          request: {
            projectTrusted: true,
            extensionPaths: [extPath],
            mode: "tui",
          },
        }),
      ),
    );
    assert.equal(
      manifest.agentPlugins.flatMap(plugin => plugin.commands).some(c => c.name === "compat-ok"),
      true,
    );
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
