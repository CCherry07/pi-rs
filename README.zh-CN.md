# pi-rs

[English](README.md) | **简体中文**

`pi-rs` 是 Pi 终端 coding agent 面向生产的 Rust 实现。它以当前 TypeScript Pi 为行为
参照，提供可实际使用的全屏 TUI、模型与 Provider 配置、工具调用、Skills、项目 Trust，
以及可恢复的 Pi v4 会话。

这不是只有 agent loop 的库移植：交互 TUI、单次输出、Pi 兼容 NDJSON、stdin/stdout RPC、
会话恢复、上下文压缩和插件热重载共享同一套产品运行时。

> 当前状态：已经形成可运行的产品基线，仍在持续补齐 current-Pi conformance、中断操作的
> 显式安全重放，以及具备发布者认证的原生插件分发。

## 致敬

没有 [Pi](https://pi.dev)，就不会有 `pi-rs`。这个项目首先是一份用 Rust 写给 Pi 的致敬：
Pi 清晰的产品理念、克制的核心设计与 extension-first 架构，正是我们愿意重新实现它的
原因。谨向 Mario Zechner、Earendil Works，以及
[Pi 原项目](https://github.com/earendil-works/pi)的每一位贡献者致以最深的感谢。

`pi-rs` 是独立实现，并非 Pi 官方发行版。我们希望用认真对待兼容性的方式表达敬意：始终
阅读当前上游源码、保留 Pi 有意设计的行为，并在 Rust 产品需要分歧时明确说明。

## 主要能力

- **终端产品**：基于 Ratatui、Crossterm 和 Tokio 的全屏 TUI，支持 Markdown、代码高亮、
  中文 IME、复制选择、历史记录、滚动和命令选择器。
- **五种运行模式**：交互 TUI、`--print` 单次输出、`--json` Pi 兼容 NDJSON、
  `--mode rpc` 双向 stdin/stdout RPC，以及 `--acp` ACP stable v1。
- **插件优先**：`pi-plugin::Plugin` 统一 Agent 与 Session 回调，`ProviderPlugin` 保持独立；插件按
  generation 构建并原子 reload，失败时保留上一代。
- **原生插件**：版本锁定的 Rust `cdylib` 可从全局 manifest、可信项目 manifest 或重复
  `--plugin` 路径加载；本地/HTTP/GitHub package 与静态 Registry 通过精确 lock 和内容
  寻址仓库安装。
- **Pi JS/TS extensions**：可选的 Node 20 + NAPI-RS 启动层负责发现和 reload Pi 风格
  extension，包括托管的本地/npm/git package；Rust runtime 与 Ratatui 产品仍是唯一权威
  实现。
- **模型与 Provider**：内置 OpenAI-compatible、OpenAI Codex、Anthropic/Claude Code、
  Google Gemini/Vertex、xAI Grok、Mistral、Azure OpenAI Responses、Amazon Bedrock、
  OpenRouter 和 GitHub Copilot；`models.json` 统一管理自定义模型、endpoint、请求参数、
  headers 和凭据解析。
- **凭据管理**：`/login`、`/logout` 与 `pi auth` 管理 Pi 兼容的 API key 和 OAuth 凭据，
  不会在 TUI 中回显 secret。
- **内置工具**：`read`、`write`、`edit`、`hashline_edit`、`bash`、`grep`、`find`、`ls`，
  以及基于可复用隔离会话、支持 Markdown 角色定义的动态 agent tree 协作。
- **图片输入**：TUI、print、JSON 模式启动时支持 `@file` 图片附件，TUI 支持 `Ctrl+V`
  粘贴本机剪贴板图片；图片校验、缩放和格式转换由共享模块处理。
- **Skills 与 prompt templates**：自动发现全局和项目 Skills、注册 `/skill:<name>`，并从
  Markdown prompt template 注册 slash command（支持 `--prompt-template <PATH>`、`--no-prompt-templates` /
  `-np`、`settings.prompts` 的 `+`/`-`/`!` 过滤以及 TUI `[p]`/`[u]`/`[t]` 补全来源标签），在每次
  agent run 生成系统 prompt
  contribution。
- **Hermes 记忆与 Curator**：持久化用户事实、后台学习，以及全局和可信项目 Skills 的
  分 Scope 维护，包含托管权限检查、归档、备份和回滚。
- **定时 Prompt**：通过 `schedule` 工具和 `/schedule` 管理持久化的单次、周期与 cron
  任务；对应工作目录的主会话保持打开时，由独立子会话执行。
- **Pi v4 会话**：支持延迟首次落盘、`/resume`、队列、分支/树语义、压缩、上下文修复、
  recovery reduction，以及非破坏式导入 Pi coding-agent v1/v2/v3 会话。
- **项目 Trust**：使用 `<agent-dir>/trust.json` 保存最近祖先决策，统一控制项目 settings、
  prompt、skills、extensions 和原生插件的加载。

## 快速开始

### 通过 npm 安装

发布到 npm 的 package 是完整产品的推荐入口。它要求 Node.js 20 或更新版本，会同时安装
`pi` 与 `pi-rs` 命令，并自动选择当前平台对应的 native package。

```bash
npm install --global @pi-rs/cli
npm list --global @pi-rs/cli --depth=0
pi --version
pi
```

首次使用时，在 TUI 中配置凭据并选择模型：

```text
/login
/model
```

### 从源码运行

仓库开发要求 Rust 1.98 或更新版本以及 Node.js 20 或更新版本。仓库通过
`rust-toolchain.toml` 固定使用 Rust 1.98.0。

```bash
git clone https://github.com/pi-rs-community/pi-rs.git
cd pi-rs
npm install --prefix packages/pi
./scripts/pi-dev
```

下面的示例使用已安装的 `pi` 命令；从源码运行时，可将 `pi` 替换为 `./scripts/pi-dev`。

全屏 alternate screen 是默认模式。如果希望保留在终端主屏幕中：

```bash
pi --no-fullscreen
```

其他常用方式：

```bash
# 单次请求，只输出最终 assistant 文本
pi --print "summarize this repository"

# 输出 NDJSON 产品事件
pi --json "list the Rust crates"

# 随 prompt 附加图片
pi --print @before.png @after.png "Compare these screenshots"

# 启动双向 Pi stdin/stdout RPC adapter
pi --mode rpc

# 为 Zed 或其他 ACP client 启动 ACP stable v1
pi --acp --no-extensions

# 从 stdin 读取 prompt
printf 'explain this project' | pi --print

# Shell shorthand；无需模型凭据
pi --print '!git status --short'
pi --print '!!git status --short'

# 在指定项目目录启动
pi --cwd /path/to/project
```

图片附件支持 PNG、JPEG、GIF、WebP 和 BMP，BMP 会转换为 PNG。TUI 中的 `Ctrl+V`
会把本机剪贴板图片保存为临时 PNG，并将路径插入输入框供 Agent 读取。SSH 环境不能读取
本机原生剪贴板，可改用启动参数 `@file` 或粘贴文件路径。图片设置及输入行为见
[CLI 使用说明](apps/pi-cli/README.md#interactive-workflow)；暂不支持音频和视频附件。

查看全部 CLI 参数：

```bash
pi --help
```

直接运行 `cargo run -p pi-cli -- --no-extensions` 是有意使用 native-only adapter 的方式；
完整的 JavaScript/TypeScript extension 支持应使用 npm launcher 或源码脚本：

```bash
npm install --prefix packages/pi
./scripts/pi-dev --cwd /path/to/project

# 或加载明确的 extension 路径
./scripts/pi-dev --no-extensions -e /path/to/extension.ts
```

它按 Pi 顺序发现可信项目的 `.pi/extensions`、全局 `<agent-dir>/extensions` 与显式 `-e`
路径。`/reload` 会在同一个产品 generation 事务中一起重建 JavaScript callbacks、Rust
插件、模型、资源和 session plugins。支持范围与明确未支持项见
[packages/pi/README.md](packages/pi/README.md)。

## 凭据管理

`/login` 与 `/logout` 使用和命令行相同的 Pi 兼容 `<agent-dir>/auth.json`。写入过程使用隐藏
输入、文件锁、原子替换，并在 Unix 上设置为 `0600`：

```bash
# 交互选择 Provider 与认证方式
pi auth login

# 启动内置 Provider 的浏览器或 device OAuth
pi auth login anthropic --oauth
pi auth login openai-codex --oauth
pi auth login github-copilot --oauth
pi auth login openrouter --oauth
pi auth login xai --oauth

# 配置云厂商 credential chain
pi auth login amazon-bedrock
pi auth login google-vertex

# 不回显地输入 API key
pi auth login anthropic --api-key
pi auth login google --api-key

# 只查看凭据类型和状态，不输出 secret
pi auth status
pi auth logout anthropic
```

也可以使用 `OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`GEMINI_API_KEY`、
`GOOGLE_CLOUD_API_KEY`、`XAI_API_KEY`、`MISTRAL_API_KEY`、`AZURE_OPENAI_API_KEY`、
`OPENROUTER_API_KEY` 和 `COPILOT_GITHUB_TOKEN` 等环境变量。Vertex 支持 ADC/服务账号，
Bedrock 支持 AWS profile/静态凭据链和 bearer token。显式 `--api-key` 优先于已保存凭据与
Provider 环境变量；Anthropic、Codex、Copilot 和 xAI 的 OAuth 凭据会在临近过期时刷新。

## JavaScript extension package

Node launcher 把 Pi 兼容的 extension 发现和 package 状态交给 Rust package manager，支持
用户级或可信项目级的本地、npm 与 git source：

```bash
pi install npm:example-extension
pi install --local git:github.com/example/project-extension@v1 --approve
pi list
pi update --extensions
pi update npm:example-extension
pi remove npm:example-extension
```

默认操作用户级配置；`--local` 写入可信项目的 `.pi/settings.json`。精确 npm 版本保持
锁定，range、未指定版本的 npm package 和 git package 可以更新。裸 `pi update` 预留给
产品自更新，目前尚未实现。详细的发现顺序、filter、offline 行为和 settings 格式见
[packages/pi/README.md](packages/pi/README.md#pi-javascripttypescript-extensions)。

## 配置模型

默认 agent 目录为 `~/.pi/agent`，也可以通过 `PI_AGENT_DIR` 或 `--agent-dir` 修改。
推荐在 `<agent-dir>/models.json` 中注册模型：

```jsonc
{
  // models.json 支持注释
  "providers": {
    "openai-compatible": {
      "api": "openai-completions",
      "baseUrl": "https://api.openai.com/v1",
      "apiKey": "$OPENAI_API_KEY",
      "models": [
        {
          "id": "gpt-4o-mini",
          "name": "GPT-4o mini",
          "reasoning": false,
          "input": ["text", "image"],
          "contextWindow": 128000,
          "maxTokens": 16384
        }
      ]
    }
  }
}
```

`apiKey`、headers 和其他字符串配置在请求发送时才解析环境变量；以 `!` 开头的
shell command value 会在每次解析时重新执行，不跨请求缓存凭据或失败结果。凭据不会
进入公开的模型目录。外部凭据助手的使用方式与超时行为见
[命令式凭据说明](plugins/providers/pi-plugin-models/README.md)。

自定义路由支持 `openai-completions`、`openai-responses`、`azure-openai-responses`、
`mistral-conversations`、`anthropic-messages`、`google-generative-ai`、`google-vertex` 和
`bedrock-converse-stream` 八种 wire API，并保留各协议自己的 endpoint、认证、thinking、
图片、工具调用和流式语义。

模型选择优先级为：

1. CLI 显式指定的 `--model` / `--provider`；
2. 恢复会话中仍然有效的模型；
3. `models.json` 目录中的第一个模型；
4. `OPENAI_MODEL` 或 CLI fallback。

TUI 中使用 `/model` 查看和切换当前 generation 注册的模型。修改 `models.json` 后可用
`/reload` 原子重建插件、模型和资源；配置错误不会替换正在使用的 generation。

## Agent 目录与项目资源

默认目录布局：

```text
~/.pi/agent/
├── auth.json            # Pi 兼容的 API key 与 OAuth 凭据
├── models.json          # Provider 与模型目录
├── settings.json        # 全局产品设置
├── memory.json          # 记忆 Provider 选择与配置（可选）
├── trust.json           # 项目 Trust 决策
├── SYSTEM.md            # 全局系统 prompt（可选）
├── APPEND_SYSTEM.md     # 全局追加 prompt（可选）
├── skills/              # 全局 Skills
├── pi-hermes-memory/    # 默认 Hermes 记忆目录
│   ├── MEMORY.md        # 持久化事实和笔记
│   ├── USER.md          # 用户偏好和信息
│   └── skills/          # 记忆插件创建的全局 Skills
├── schedule/            # 持久化定时 Prompt 与执行历史
├── prompts/             # 全局 Markdown prompt templates
├── extensions/          # 全局 JS/TS extensions
├── plugins.json         # 有序的原生插件意图
├── plugins.lock         # 当前 target 的精确解析与安装记录
├── plugins/
│   ├── store/sha256/    # 以 digest 命名的不可变 CAS blob
│   └── installed/       # 当前有序的原生插件激活视图
├── plugin-data/         # 插件持久数据
└── sessions/            # Pi v4 JSONL 会话

~/.agents/skills/        # 始终可信的用户 Skills 根目录
```

项目可提供：

```text
project/
├── AGENTS.md            # 项目上下文；不受 Trust gating
├── CLAUDE.md            # 项目上下文；不受 Trust gating
├── .agents/skills/      # 从 cwd 向 git root 搜索
├── .hermes/skills/      # 可信 Git 根目录下的 Hermes 记忆插件 Skills（启用 memory 时自动发现）
└── .pi/
    ├── settings.json    # 项目 extensions 与 packages
    ├── schedule/        # 可信 cwd 下的项目定时 Prompt
    ├── SYSTEM.md
    ├── APPEND_SYSTEM.md
    ├── prompts/         # 项目 Markdown prompt templates
    ├── extensions/      # 项目 JS/TS extensions
    ├── plugins.json      # 可共享的项目插件意图
    ├── plugins.lock      # 项目精确解析结果
    ├── plugins/
    │   ├── store/sha256/ # 本地不可变 CAS blob，应忽略于版本控制
    │   └── installed/    # 当前有序的项目插件激活视图
    └── skills/
```

项目 `.pi` settings、prompt、extensions、Skills 和原生插件只会在项目被信任后加载；
`AGENTS.md` 与 `CLAUDE.md` 上下文发现不受 Trust 决策影响。交互模式会展示 Trust 选择器；
非交互模式默认不信任，可通过 `--approve` / `-a` 或 `--no-approve` 显式决定。

全局 `settings.json` 可以配置默认行为：

```json
{
  "defaultProjectTrust": "ask"
}
```

可选值为 `ask`、`always`、`never`。

> Project Trust 不是文件系统沙箱。与 Pi 一样，文件工具支持 cwd 相对路径、绝对路径、
> `~`、`file://` 和越过 cwd 的父级路径；实际边界是运行进程的操作系统权限。

## 功能开关

全局 `~/.pi/agent/settings.json` 和可信项目的 `.pi/settings.json` 支持 `features` 对象，
包含布尔字段 `hashline`、`memory`、`subagents`、`schedule`、`skills`、`promptTemplates` 和
`sessionTransfer`。前四项默认关闭，后三项默认开启，项目配置按字段覆盖全局配置。例如
`{"features":{"schedule":true}}` 会开启内置定时任务。修改后在 TUI 执行 `/reload`
或创建新会话生效，关闭功能会保留已有数据。完整示例见[功能配置](apps/pi-cli/README.md#runtime-feature-switches)。

## 记忆与 Skill 整理

Hermes 是默认记忆 Provider。`<agent-dir>/pi-hermes-memory/` 下的 `MEMORY.md` 和
`USER.md` 保存持久化事实和用户偏好，同时支持全局 `SOUL.md`（按 `soulPath` →
`<agent-dir>/SOUL.md` → `<global-dir>/SOUL.md` 顺序发现，不扫描项目目录）与可选
`STANDING.md`，每个会话启动时读取冻结的 prompt 快照。写入成功后立即持久化，但不会替换当前
会话的快照。默认启用 `backgroundDeleteGate`，后台 review 的 `replace`/`remove` 变更会暂存
等待 `/memory [pending|approve|reject|status]` 审批，而纯 `add` 直接落盘（设置
`writeApproval: true` 可对所有写入启用审批）。`session_search` 支持 Browse、Discovery
（FTS5 含工具参数/结果与谱系去重）、Read 与 Scroll 四种检索形态，并支持通过 `externalProvider`
可选挂载外部 HTTP 记忆服务。后台 review 可以保存已验证的经验，也可通过 `/refine [focus]`
显式触发。这些是受 Hermes 启发的 pi-rs 产品能力，不属于 Pi 内置行为的兼容性承诺。

可复用流程仍保留 Skill Scope。`skill_manage` 可以把通用流程写到全局 Hermes Skill
目录，或通过 `scope=project` 把仓库专属流程写到 `<git-root>/.hermes/skills`；项目访问
需要已有的 Trust 决策。Curator 独立维护这两个库，不扫描其他项目、`.agents/skills`，
也不整理 bundled 或外部 Skill 根目录。

只有具备有效 `curator.json`、标记为托管、未 pin 且内容与最后记录的哈希一致的 Skill
才会被自动整理。后台创建的 Skill 默认托管，前台创建的 Skill 保持用户管理。旧 metadata
不做迁移，也不会自动接管；只有确定要授予 Curator 管理权限时，才使用
`/curator adopt <skill-id>`。

```text
/curator status
/curator run --scope project --dry-run
/curator run --scope project --consolidate
/curator pin project:my-repo:release
/curator backup --scope project
/curator rollback --scope project --list
/curator rollback --scope project
```

查看状态和执行整理默认覆盖两个可用 Scope，可用 `--scope global|project|all` 选择范围。
裸 Skill 名称和裸 rollback 默认指向全局；`project:<repo-name>:<skill-name>` 标识当前
项目的 Skill。活动记录、暂停状态、归档、备份和回滚均按根目录隔离，合并不会跨 Scope。
创建、归档、恢复或回滚 Skill 后，用 `/reload` 刷新 Skill 目录。

自动 Curator 仅在保持打开且空闲的用户会话中检查：默认每七天整理一次，要求至少空闲
两小时；连续 30 天无活动的 Skill 标记为 stale，90 天后可归档。模型辅助合并默认关闭。
可在 `<agent-dir>/memory.json` 中配置，例如：

```json
{
  "version": 1,
  "provider": "hermes",
  "providers": {
    "hermes": {
      "curator": {
        "enabled": true,
        "intervalHours": 168,
        "minIdleHours": 2,
        "consolidate": false
      }
    }
  }
}
```

如果 Agent 目录中存在 `hermes-memory-config.json`，它优先于上述 Hermes Provider
配置；`memoryDir` 可以修改全局记忆目录。在 `memory.json` 顶层设置 `enabled: false`
可禁用记忆 Provider。原 `local` Provider 及其评测 crate 已移除；仍选择 `local` 的旧配置
需要改为 `hermes` 或禁用。

独立的 `pi curator ...` 支持相同维护参数。检查、本地整理和备份/恢复不需要模型，
`--consolidate` 则使用正常的 Provider 配置。命令行显式预览指定项目：

```bash
pi --cwd /path/to/project --approve curator run --scope project --dry-run
```

Review 策略和安全边界详见[记忆系统架构](docs/architecture.md#memory-systems)。

## 定时 Prompt

通过 `schedule` 工具或 `/schedule` 创建自包含 Prompt，支持相对延迟、周期、RFC3339
时间戳和五字段 cron 表达式：

```text
/schedule create {"name":"Repository summary","schedule":"every 30m","scope":"project","prompt":"Summarize commits from the last 30 minutes in this repository.","max_runs":3}
/schedule list project
/schedule history <job-id> project
/schedule pause <job-id> project
```

需要在任务的工作目录中保持一个 Pi 主会话打开；会话空闲且无排队输入时才调度。每次任务
运行在全新的隔离会话中，不继承父会话历史。默认使用全局存储，项目存储需要 Trust，
但两种 Scope 都只运行与当前打开 cwd 匹配的任务。关闭所有匹配会话后停止执行，它不是
操作系统后台服务。错过的周期合并执行一次，不补跑积压任务；无法确认结果的中断尝试
不会自动重试。时区、限制、存储和恢复机制见[定时任务说明](plugins/features/pi-plugin-schedule/README.md)。

## Native Plugin Package

```bash
pi plugin install ./path/to/package
pi plugin install https://example.com/pi-plugin-release.json
pi plugin install registry:frontend-check@^1 \
  --registry https://plugins.example/index.json
pi plugin list
pi plugin sync --registry https://plugins.example/index.json
pi plugin remove frontend-check
```

传入 `-l` 会管理可信当前项目的 `.pi/plugins.json` 与 `.pi/plugins.lock`，否则管理全局
Agent 状态。Manager 会选择准确的 host target、保留声明顺序、校验 artifact SHA-256、
写入 lock，并把不可变 CAS package 激活给现有 native loader。发布清单与静态 Registry 格式见
[crates/pi-plugin-manager/README.md](crates/pi-plugin-manager/README.md)。当前 SHA-256 只提供
完整性，不证明发布者身份；签名与 OCI source 仍是后续里程碑。

正常启动会自动同步全局 intent 与可信项目 intent，运行中的 session 可通过 `/reload` 做
同样的同步。已锁定版本保持不变；修改后的 options 与重新编译的本地 artifact 会以事务
方式生效，如果下一代 generation 加载失败则恢复原状态。

## TUI 命令

内置命令包括：

```text
/new [path]                 新建会话
/resume [query|path]        列出、过滤或恢复会话
/reload                     重建插件、模型和资源 generation
/trust                      修改当前项目 Trust
/login [provider]           配置 OAuth 或 API key 认证
/logout                     删除已保存的 Provider 凭据
/model [provider/model|id]  查看或切换模型
/thinking <level>           设置 thinking level
/compact [instructions]     压缩上下文，可附带指导
/fork                       从之前的 user message 创建分支
/clone                      在当前位置克隆会话
/tree                       浏览当前会话树
/name [name]                查看或设置会话名称
/session                    查看会话路径、用量与成本
/copy                       复制最近完成的 assistant 回复
/clear                      清空当前显示
/help                       显示命令
/quit                       退出
/skill:<name> [task]        显式调用已发现 Skill
/memory [subcommand]       查看/审批待确认的记忆变更与记忆系统状态
/refine [focus]            回顾对话并提炼可复用经验（Hermes）
/curator [arguments]       检查和维护不同 Scope 的 Hermes Skills
/schedule [action]         管理持久化定时 Prompt
```

输入 `/` 后可用上下键选择命令，`Tab` 补全。完整快捷键见
[apps/pi-cli/README.md](apps/pi-cli/README.md)。

## 会话行为

- 新会话先存在于内存中，只有收到第一个 assistant `message_end` 后才创建 JSONL 文件。
- 启动后直接退出、首个响应前中断、仅执行 shell shorthand 都不会污染 `/resume` 列表。
- 每个 assistant tool call 都会在下一次 Provider 请求前保存对应 tool result，避免恢复后
  出现 dangling tool call。
- `/resume` 会恢复会话 cwd、模型、消息树、队列和压缩状态；插件代码与资源始终从当前
  generation 重新构建，不从会话文件反序列化。
- 打开中断会话时会协调已接受的 deferred write 与未投递输入，并将中断操作关闭为
  aborted；打开过程不会发起 Provider I/O，也不会盲目重放外部副作用未知的工具。

## 架构

| 目录                                       | 职责                                                                         |
| ------------------------------------------ | ---------------------------------------------------------------------------- |
| `apps/pi-cli`                              | CLI、TUI 和终端生命周期 Adapter                                              |
| `crates/pi`                                | 单入口 Rig 风格纯可编程 SDK（`providers::*`、`#[pi::tool]`、`Agent`、`AgentHarness`） |
| `crates/pi-provider`                       | 厂商无关 HTTP/SSE 传输层、`CredentialRepository` 与单飞 OAuth 刷新           |
| `plugins/providers/pi-provider-catalog`    | 领域无关的内置 LLM 模型目录、可编程路由、目录刷新与鉴权探测                  |
| `plugins/features/pi-plugin-mcp-session`   | 会话级 MCP 连接池监督、凭据快照与动态挂载覆盖                                |
| `plugins/features/pi-plugin-tool-images`   | 工具返回图片的多模态格式转换与模型规格缩放                                   |
| `domains/coding`                           | Coding 默认配置、项目资源、工具与产品 generation 装配                        |
| `crates/pi-eval`                           | 通用评测执行、评分、产物和对比报告                                           |
| `domains/coding/eval`                      | Coding 评测配置与隔离产品环境准备（`pi-coding-eval`）                        |
| `apps/pi-eval`                             | 评测 CLI、用例目录与结果展示                                                 |
| `examples/order-agent`                     | 使用通用 SDK 的确定性订单查询示例                                            |
| `crates/pi-plugin`                         | 统一 Plugin 接口、准备、强类型 context、generation driver 与可选 native 导出 |
| `crates/pi-core`                           | 消息、模型、工具数据与会话共享 wire 类型                                     |
| `crates/pi-media`                          | 共享图片校验、缩放和格式转换                                                 |
| `crates/pi-agent`                          | Agent façade、agent loop、stream assembly 和工具调度                         |
| `crates/pi-runtime`                        | generation 构建、prompt 装配和原子 reload                                    |
| `crates/pi-session`                        | Pi v4 JSONL、树/分支、压缩、恢复 reducer 和 session runtime                  |
| `crates/pi-rpc`                            | Pi JSON 投影与 stdin/stdout RPC                                              |
| `crates/pi-acp`                            | ACP stable-v1 会话适配器                                                     |
| `plugins/features/pi-plugin-mcp`           | MCP 客户端与工具、本地配置管理和 `/mcp` 命令                                 |
| `crates/pi-telemetry`                      | 强类型 Provider/harness span schema 与 sink adapter                          |
| `crates/pi-provider`                       | Provider-neutral HTTP transport 与 SSE                                       |
| `domains/coding/src/prompt`                | Coding 内部的系统 prompt 组装与项目上下文发现                                |
| `domains/coding/settings`                  | 独立的 Coding 设置格式与持久化 crate（`pi-settings`）                        |
| `apps/pi-cli/src/markdown`                 | TUI 所有的 Markdown 解析、streaming mend、语法高亮和 Ratatui 渲染            |
| `crates/pi-plugin-macros`                  | 静态与 native 插件过程宏                                                     |
| `crates/pi-plugin-manager`                 | Native 加载、安装与同步，以及可选的构建发布工具                              |
| `crates/pi-js-package-manager`             | Pi 兼容的 JS/TS 发现与本地/npm/git package 管理                              |
| `crates/pi-js-plugin` / `bindings/pi-napi` | 强类型 JS lifecycle adapter 与 Node/NAPI 边界                                |
| `packages/pi`                              | Node 启动层、Pi extension 发现、Jiti loader 和 callback generations          |
| `plugins/`                                 | 跨领域通用 Provider（`providers/*`）与通用编排能力（`skills`、`prompts`、`subagents`、`mcp`） |
| `domains/coding/plugins/`                  | Coding 专属插件：基础插件 `core/`（本地文件与终端工具）与特性插件 `features/`（`workspace`/Project、`hashline-edit`、`codemode`、`memory-hermes`、`schedule`、`session-transfer`） |
| `legacy/pi`                                | 当前 TypeScript Pi 行为参照                                                  |
| `e2e`                                      | runtime acceptance、黑盒产品 E2E 与示例项目                                  |

依赖保持向内：核心 contracts 不拥有终端、文件发现、会话存储或厂商路由策略。详细设计、
hook 顺序和持久化不变量见 [docs/architecture.md](docs/architecture.md)。

## 开发与验证

Pi 核心行为的测试子集及其与 TypeScript oracle 的映射见
[docs/pi-core-test-matrix.md](docs/pi-core-test-matrix.md)。聚焦运行入口是：

```bash
./scripts/test-core.sh
```

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
git diff --check
```

Workspace 测试包含进程内 runtime 验收。Node host 和原生 bridge 检查单独运行：

```bash
npm ci --prefix packages/pi
npm --prefix packages/pi run check
npm --prefix packages/pi test
npm --prefix packages/pi run build:native
npm --prefix packages/pi run test:native
```

独立的 CLI/Node 黑盒产品测试套件已移除；上述聚焦测试不提供完整的进程到 Provider 工具循环覆盖。

真实 Provider 测试不要把 API key 写入源码、日志或 fixtures。默认验证路径使用
`pi-test-support` 中的 deterministic scripted provider。

## 多平台打包

安装发布工具后，在与 target 匹配的宿主机上生成 standalone archive 与 NAPI artifact：

```bash
cd packages/pi && npm install && cd ../..
./scripts/package-target.sh aarch64-apple-darwin
```

macOS 与 Linux 可安装 `dist/release/` 中匹配当前宿主的最新 archive：

```bash
./scripts/install-package.sh
```

发布矩阵覆盖 macOS arm64/x64、Linux glibc 2.36+ arm64/x64 与 Windows MSVC arm64/x64。GitHub
archive 是纯 Rust standalone 版本；npm 使用一个 JavaScript 根包和一个按 OS/CPU/libc 选择的
NAPI 可选包。Release Please 维护版本/changelog PR，npm Trusted Publishing 使用短期 OIDC
身份并自动生成 provenance，不保存长期 npm token。当前产物已有 checksum 和 native smoke
test，但尚未签名或 notarize。发布 Interface 与产物布局见
[apps/pi-cli/README.md](apps/pi-cli/README.md#multi-platform-packaging)。

## 尚未完成的边界

- 增加显式的 safe-tool/deferred replay adapter，且打开会话时不重放副作用；
- 为原生插件分发增加发布者签名、Git/OCI source、update/rollback 与 CAS 垃圾回收；
- 继续以 `legacy/pi` 为 oracle 补齐用户可见行为和跨平台终端兼容。
