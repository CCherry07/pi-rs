# `pi-rs` Always-On Personal Agent 底座与触点插件系统设计（Phase 1）

## 1. 背景与意图（Intent & Why）

`pi-rs` 目前已经具备成熟的交互式终端 Coding Agent 内核（`crates/pi` 领域中立 SDK、Generation 原子热重载、Pi v4 JSONL 会话持久化、MCP、Codemode 沙箱、`pi-plugin-memory-hermes` 长期记忆与 Skill 自演进、`pi-plugin-schedule` 定时账本，以及 `pi-plugin-workspace` 目录围栏与多工作区预设）。但它的运行生命周期仍绑定在打开的终端进程上——工程师一旦关掉终端窗口或离开工位，监控盯盘、故障排查、Bug 修复和长周期需求推进就会停摆。

本设计的目标是为软件开发工程师构建 **Always-On 研发个人分身（Developer Personal Agent）** 的核心底座与可插拔触点插件系统（Phase 1），融合三项经验证的工程范式：

1. **William Hu《Building Always-On Agents》（Anthropic, 2026.11）的离散休眠生命周期与五大原语**：Always-On 是用户体验而非持续烧 Token 的死循环。系统 99% 时间处于 **0-Token 休眠态（Sleep）**，仅在外部事件或闹钟到达时按 `Sleep → Inbox 唤醒 → 短周期离散 Run → 状态落盘 & 写入 Outbox → Sleep` 循环运行，围绕 **Event Inbox、Timers、Memory、Unattended Permissions、Outbox** 五个原语组织。
2. **上游 `legacy/pi` `p4` 的单主归属取舍（"One Pi per person"）**：拒绝把核心污染成多租户重型 SaaS 平台。每个 `pi-daemon` 实例对应一个 `0700` 私有数据目录和唯一 `owner`（以 OS 用户为本机信任边界），既可跑在工程师个人电脑上，也可零改造常驻在每位工程师专属的云开发机（Cloud Devbox）上实现 24 小时在线；空闲会话自动从内存卸载。
3. **`deepcoldy/botmux` 验证的研发 IM 交互与风控范式（作为触点插件 SDK 的首要检验标准）**：外部触点支持“私聊 / 群 `@` / 话题线程 → 独立隔离会话”映射、流式进度卡片与审批按钮回调、终端与 IM 会话双向接力（`pi attach` / `adopt`），以及“已审计只读默认放行、写入与未登记命令走个人授权审批”的读写分离原则。外部触点通过独立的 **`ChannelPlugin` 插件系统** 接入，不在核心运行时硬编码任何具体 IM 厂商协议。

> **阶段划分**：整体工作拆为两个独立阶段。**Phase 1（本文档范围）** 交付 `pi-rs` 核心仓内的 `pi-daemon` 守护进程、五大原语闭环、`ChannelPlugin` 伴生插件 SDK（含原生 `cdylib` ABI）、本地 `pi attach` 终端接力以及内置的本地 Socket/HTTP Webhook 参考触点；**Phase 2（后续独立文档）** 基于该 SDK 实现首个外部 IM 触点插件 `pi-plugin-feishu`（飞书出站 WebSocket 长连接、话题群路由与交互卡片）。

---

## 2. 目标、非目标与反目标（Goals, Non-Goals & Anti-Goals）

### Goals（本期必须达成）
- **0-Token 休眠的常驻单主守护进程（`pi daemon`）**：脱离打开的 TUI 窗口独立运行，无活跃 Run 时不消耗任何模型 Token，内存仅保留轻量调度器与已挂载触点监听器；闲置会话到期自动释放内存句柄。
- **五大原语完整闭环**：
  1. **Durable Event Inbox**：持久化入站事件队列，支持幂等去重、防抖合并（Coalescing）、按会话键严格单活跃 Run 串行执行，以及对运行中会话的打断/追加（Interrupt / Steer）。
  2. **Dual-Mode Timers**：保留固定例行 Cron/周期任务，并为后台无人值守子会话开放受 `max_chain_depth` 与最小间隔约束的一次性自设跟进闹钟（`follow_up`），让 Agent 能在等待 CI/发布时设好闹钟立刻休眠。
  3. **Layered Memory & Anti-Nagging**：复用 `pi-plugin-memory-hermes` 沉淀跨会话事实与 `SKILL.md`，新增任务进度便签（Task Checkpoint）与近期已通知滚动摘要（Rolling Notification Ledger），抑制重复报警轰炸。
  4. **Unattended Permissions & 0-Token Deferral + Worktree Isolation**：实现工具/命令读写风险分级；后台改代码默认在独立托管 Git Worktree 中隔离执行；命中需人工审批的操作时，通过现有 `ToolCallBlock { terminate: true }` 落盘待审批记录、向 Outbox 写入审批请求并**立刻结束当前 Run 退回 0-Token 休眠**，待人工批准事件进入 Inbox 后恢复该 Pi v4 会话继续执行。
  5. **Durable Outbox & Silent Runs**：解耦推理循环与外部通知投递；支持后台巡检无异常时**静默结束（Silent Run）**，有输出时按 `urgent` / `approval_request` / `progress` / `digest` 分级持久化投递，由 Outbox Dispatcher 统一处理失败退避重试、流式限频与免打扰时段（Quiet Hours）合并。
- **一等公民 `ChannelPlugin` 插件系统与 `ChannelPluginDriver`**：与 `Plugin`（`PluginDriver`）及 `ProviderPlugin`（`ProviderPluginDriver`）并列，在 `pi-plugin` 提供零网络/零厂商依赖的 `ChannelPlugin` 契约，支持静态注册与独立 `cdylib` 原生插件（`#[pi_plugin::channel]`，`NativePluginKind::Channel`）加载，由守护进程级 `ChannelPluginDriver` 独占单实例构造、驱动与原子热重载。
- **终端与后台双向接力（`pi attach`）**：工程师回到电脑前可通过 `pi-cli` 连接 `pi-daemon` 上的任意活跃或历史会话（包括外部触点创建的会话与待审批会话），实时查看输出、直接审批、打断或接手继续编码。

### Non-Goals（本期不做）
- **飞书开放平台具体协议实现（`pi-plugin-feishu`）**：留待 Phase 2 作为首个独立 `ChannelPlugin` 落地；但本期 `ChannelPlugin` 接口必须完整覆盖飞书私聊/话题群会话键、流式卡片更新（基于消息句柄原位编辑）、交互按钮审批回调及配对码认领 `owner` 所需的能力。
- **多租户中心化云平台与动态容器池调度**：不构建跨用户的账号隔离后台或 Kubernetes 容器池；单人多机执行环境（远程 SSH / Gondolin VM `ExecutionEnv`）留作后续独立扩展。
- **重型 Web 管理控制台（Web Dashboard）**：本期所有状态查询、任务管理、审批与配对均通过 CLI（`pi daemon ...`）及触点插件消息/卡片完成。

### Anti-Goals（即使技术上跑通也视为失败的红线）
- **绝不破坏工程师当前正在手改的工作目录**：后台无人值守的写代码/修 Bug 任务严禁直接修改主仓库当前 checkout 的未提交工作树（必须走独立托管 Git Worktree，或显式拒绝非 Git 目录的后台自动写操作）。
- **绝不在无人审批时对外产生不可逆高危副作用**：无人值守模式下严禁自动执行 `git push` 到受保护分支、合并 PR/MR、修改线上生产环境，或在未授权的公共群聊自动公开发言。
- **绝不退化为挂起长连接烧钱或刷屏噪音机**：等待人工审批或等待外部流水线期间严禁挂起长寿命推理协程或循环空转调模型；巡检一切正常时严禁向用户推送“我检查过了没问题”的废话通知。
- **绝不在通用运行时硬编码触点渠道逻辑**：`pi-core`、`pi-plugin`、`pi-runtime`、`pi-session` 与 `pi-daemon` 核心中不得出现任何特定 IM 厂商字段或开关。

---

## 3. 架构约束（Constraints）

遵循仓库 [`AGENTS.md`](../../AGENTS.md) 既定架构不变量：
1. **依赖向内指**：`pi-core` 仅放基础值类型；`pi-plugin` 的 `channel` 模块（opt-in feature `channel`，默认关闭，零 HTTP/WebSocket 客户端依赖）只定义可执行 trait 与纯数据契约；持久化存储、进程锁、Unix Socket 服务与调度循环归属宿主层。
2. **Generation 原子热重载**：所有插件（含 `ChannelPlugin`）必须通过工厂构建下一代 Generation 并完整校验后再原子切换；重载失败必须完整保留上一代运行状态，严禁原地可变修改已发布的 `FrozenRegistries`。
3. **Pi v4 会话兼容性**：所有后台会话与挂起审批会话均使用标准 Pi v4 JSONL 存储；拦截高危工具退出休眠时，必须保证每个 `AssistantMessage` 的 `ToolCall` 都有匹配的 `ToolResultMessage` 落盘，严禁产生悬空（dangling）tool call。
4. **单主 OS 信任边界**：守护进程状态目录（`<agent_dir>/daemon/`）与本地控制 Socket（`daemon.sock`）强制 `0700`/`0600` 权限检查（对齐 `p4` 的私密目录校验），拒绝任何组或其他用户可写的路径。
5. **向后兼容独立 CLI 模式**：未启动 `pi-daemon` 时，`pi`（交互 TUI、`--print`、`--json`、`--mode rpc`、`--acp`）保持与现有行为 100% 一致，零额外后台常驻进程。

---

## 4. 方案比选（Approaches Considered）

在前期调研中，我们首先排除了**“纯用外部 `botmux` 通过 PTY/`tmux` 包裹现有 `pi-cli`”**的弱方案——该方案把每个聊天话题绑死在持续驻留的终端进程上，无法实现 Inbox 跨事件防抖合并、Outbox 静默运行/免打扰时段抑制，也无法利用 `terminate: true` 实现零资源占用的落盘审批休眠。

针对剩余三种可行架构路线进行了比选：

| 方案 | 核心做法 | 优势 | 劣势 / 代价 |
| --- | --- | --- | --- |
| **路线 A（选定方案）：通道中立的 `pi-daemon` 五大原语底座 + `ChannelPlugin` / `ChannelPluginDriver` 插件系统** | 在 `pi-rs` 实现拥有五大原语的薄守护进程宿主，并在 `pi-plugin` 定义与 `ProviderPlugin` 平级的 `ChannelPlugin` 契约及 `ChannelPluginDriver`（支持内置与外部 `cdylib` 原生插件）；Phase 1 自带本地 Socket/Webhook 参考触点与 `pi attach`，Phase 2 以独立插件交付飞书等 IM 触点 | 1. 单 Rust 二进制即可跑通完整 0-Token Sleep-Run 闭环，零 Node/`tmux` 依赖；<br>2. 核心仓完全保持厂商中立，飞书、企微乃至公司内部私有鉴权触点可作为独立原生插件开发分发；<br>3. `ChannelPlugin` 由守护进程级 `ChannelPluginDriver` 全局单实例驱动，不掺合单会话 `AgentHook` 并发重入，五大原语策略与访客隔离统一收归宿主 | 需要在 `pi-plugin` / `pi-plugin-manager` 扩展一套独立的 `ChannelPlugin` ABI 与守护进程级 Generation 切换驱动 |
| **路线 B：`pi-daemon` 仅暴露扩展 RPC/HTTP，触点层完全依赖外部 `botmux` 适配** | `pi-rs` 只做守护进程与五大原语 RPC 接口，不设计内部触点插件系统；IM 侧靠改造 Node 版 `botmux` 对接 | 可直接复用 `botmux` 现成的扫码向导与多 IM 生态 | 部署分裂为 Node + Rust 双运行时；`Outbox` 的静默巡检与免打扰摘要模式同 `botmux` 即时聊天卡片模型冲突，状态跨越两套系统难以对齐 |
| **路线 C：不起独立 `pi-daemon`，仅给 `pi-cli` 增加单工作区无界面常驻模式** | 每个项目目录起一个 `pi --headless` 进程直接跑现有 `SchedulePlugin` 并挂接单个 Bot | 短期代码改动最小 | 一个 Bot 实例只能绑死单个 `cwd`，无法像 `botmux` 那样在不同话题间跨多个服务仓库路由任务；管多个服务需起多个进程配多个 Bot，后期仍需推倒重拆 |

**选择理由**：用户明确确定将外部触点设计为插件系统，由守护进程级 `ChannelPluginDriver` 全局单实例驱动，并先敲定核心底座与触点插件契约（路线 A）。该路线与 `pi-rs` 现有的 `PluginDriver` / `ProviderPluginDriver` 架构命名及职责边界完全对齐，既保住了单二进制极简部署和五大原语的完整性，又把具体 IM 协议与企业内部定制干净地隔离在插件边界之外。

---

## 5. 核心架构与详细设计

```text
  External Touchpoints (ChannelPlugin: built-in Webhook / cdylib Feishu, WeCom, Slack...)
         │ InboundEnvelope (Prompt / Alert / ApprovalDecision / Interrupt)     ▲ OutboundDelivery & LiveProgress
         ▼                                                                     │
┌──────────────────────────────────────────────────────────────────────────────┴───────────┐
│                                 pi-daemon (Single-Owner Host)                            │
│                                                                                          │
│  ┌──────────────────────┐    ┌──────────────────────┐    ┌────────────────────────────┐  │
│  │ 1. Durable Inbox     │◄───│ 2. Global Timers     │    │ 5. Durable Outbox          │  │
│  │ - Dedupe & Coalesce  │    │ - Standing Crons     │    │ - Silent Run default       │  │
│  │ - Per-Session Lease  │    │ - Bounded Follow-ups │    │ - Quiet Hours & Retries    │  │
│  └──────────┬───────────┘    └──────────▲───────────┘    └──────────────▲─────────────┘  │
│             │ Wake (0-token while idle) │ follow_up(depth<=N)           │ outbox_send /  │
│             ▼                           │                               │ reply / defer  │
│  ┌──────────────────────────────────────┴───────────────────────────────┴─────────────┐  │
│  │                     Discrete Session Run (PiSession + Pi v4 JSONL)                 │  │
│  │  - Workspace Router & Managed Git Worktree Isolation (ReadOnly vs Isolated Write)  │  │
│  │  - 3. Memory: memory-hermes + Task Checkpoint + 48h Rolling Notification Summary   │  │
│  │  - 4. Unattended Permission Gate: Read/Write Split + ToolCallBlock{terminate:true} │  │
│  └──────────────────────────────────────▲─────────────────────────────────────────────┘  │
│                                         │ Unix Socket (daemon.sock, 0600, OS user auth)  │
└─────────────────────────────────────────┼────────────────────────────────────────────────┘
                                          ▼
                         pi-cli (`pi attach` / `pi daemon ...`)
```

### 5.1 宿主拓扑与生命周期（Host Topology & `pi daemon`）

- **入口形态** `[Builder call]`：不新建重复打包逻辑的胖二进制，直接在 `apps/pi-cli` 增加 `pi daemon <start|run|status|stop|reload|pair|handoff|worktree>`、`pi attach [session-or-thread]`、`pi approve <approval-id>` / `pi reject <approval-id> [--reason ...]` 子命令，而把可复用的常驻编排内核放在独立工作区 crate **`crates/pi-daemon`**（领域中立的 Inbox/Outbox/Approval/`ChannelPluginDriver` 引擎）并在 `domains/coding` 完成与 `workspaces.json`、Git Worktree、`memory-hermes`、`schedule` 的装配。理由：既复用 `pi` 单一发布二进制，又保持 `crates/pi-daemon` 不反向依赖 Coding 细节。
- **私有目录与单实例锁**：
  - 状态位于 `<agent_dir>/daemon/`（目录权限 `0700`，文件 `0600`）：包含 `daemon.sock`（Unix Domain Socket，兼具进程互斥文件锁与本机 CLI 控制/接力通道，采用与 `p4` 相同的临时路径监听 + 锁保护原子 rename 机制）以及持久化状态库 `state.db` `[Builder call]`（采用 SQLite WAL 单文件存储 `inbox`、`outbox`、`thread_routes`、`pending_approvals` 与 `notification_log`，避免高频并发入队/出队时对大 JSON 文件整表重写；会话正文仍 100% 保持原生的 Pi v4 JSONL 文件不变，以便 `pi --resume` 无缝互通）。
  - `[Builder call]` 后台守护采用内置轻量 `supervisor` 子模式（`pi daemon start` 拉起后台 supervisor 看护 worker 进程，连续崩溃按 1s→30s 指数退避重启；存储层损坏类致命错误直接退出不盲目死循环重启，对齐 `p4`）。
- **会话内存驻留与 0-Token 休眠**：
  - 平时 `pi-daemon` 中没有任何活跃 `PiSession` 实例驻留内存。
  - 当 `Inbox` 弹出某会话的可执行事件时，宿主按路由表打开或恢复对应的 Pi v4 JSONL `PiSession`，执行一次离散 Run；Run 结束后保留热句柄一段可配置空闲窗口（`[Builder call]` 默认 `idle_ttl = 5 分钟`，与 `p4` 一致，方便飞书连续追问秒回），超时无新事件且无本地 `pi attach` 连接时自动 `shutdown` 卸载出内存，彻底回到 0-Token 静默态。
- **纯原生 Rust 运行时与 JS/TS 扩展兼容策略** `[Builder call]`：
  - 为确保单 Rust 二进制零 Node 依赖及多并发后台会话的稳定性，`pi-daemon` 以纯原生模式运行（不挂载 `JsPluginHost`）。若用户的全局或项目 `settings.json` 中配置了 JS/TS 扩展，`ProductSessionFactory` 在 daemon 模式下发射一条一次性诊断告警并跳过 JS 扩展加载（绝不因缺少 Node Host 而导致后台唤醒报错失败），所有内置工具、Rust 原生 `cdylib` 插件与 MCP 服务照常工作。
  - 当用户通过 `@pi-rs/cli` npm 包装入口执行 `pi daemon ...` 时，启动器直接解析并调用随包分发的底层原生 `pi` 二进制，保证 `supervisor` 与子进程派生不绑定 `node` 可执行文件。

### 5.2 `ChannelPlugin` 插件契约与 `ChannelPluginDriver`（用户决策）

与 `Plugin`（由会话级 `PluginDriver` 驱动）及 `ProviderPlugin`（由 `ProviderPluginDriver` 驱动）并列，`ChannelPlugin` 是跨越 `0..N` 个会话休眠/唤醒周期的**守护进程级全局单实例插件**，由 **`ChannelPluginDriver`** 独占实例化与驱动：

1. **包边界、原生 ABI 与驱动生命周期**：
   - 在 `crates/pi-plugin` 新增可选 feature `channel`（默认关闭，零网络 I/O 依赖），导出 `pi_plugin::channel::{ChannelPlugin, ChannelPluginDriver, ...}` 与静态标注宏 `#[pi_plugin::channel_plugin]`；开启 `native` + `channel` 时导出原生导出宏 `#[pi_plugin::channel]`（对应 `NativePluginKind::Channel = 3` 及导出符号 `pi_channel_plugin_create_v45`）。
   - **单一职责与全局单例**：`ChannelPlugin` **不挂入单会话 `PiRuntime` 的 `AgentHook` 循环**（普通单机 `pi-cli` 发现 `NativePluginKind::Channel` 直接跳过不加载，零网络副作用；`pi-plugin-manager` 现有的 `pi plugin new/package/verify/install`、Manifest 发现、项目 Trust 门禁、`Options` JSON Schema 校验与 `PinnedLibrary` 生命周期则 100% 共享复用）。
   - **`ChannelPluginDriver` 三条驱动链路**：
     1. **Daemon Generation 生命周期与原子重载**：`pi-daemon` 启动或执行 `pi daemon reload` 时，先构建并完整校验新一代 `ChannelPluginDriver`（任一插件配置非法或重复 `channel_id` 则构建失败，保留旧驱动与旧连接不断）；校验通过后，先取消并排空旧一代 `ChannelPluginDriver` 的所有活跃连接，再并行调用新一代每个插件的 `start(runtime_ctx, cancel_signal)`；
     2. **入站链路**：插件内部网络循环将外部消息/按钮回调封装为 `InboundEnvelope` 调用 `InboxSink::admit` 落盘，唤醒守护进程按需拉起或恢复目标 `PiSession`；
     3. **出站、实时卡片与宿主标准工具桥接**：Outbox 投递器与实时进度桥统一经 `ChannelPluginDriver` 按 `channel_id` 分发 `deliver` 与 `update_live_progress`；若会话内模型需要发通知或读取当前聊天话题上下文前文，统一由宿主向会话注入标准工具（`outbox_send` 及可选只读工具 `channel_thread_context`，内部经 `ChannelPluginDriver` 转发调用 `ChannelPlugin::read_thread_context`），避免插件作者处理多会话并发重入 `AgentHook`。
2. **核心协议抽象（满足飞书/企微/Slack/Webhook 共性需求）**：
   - **线程与会话寻址（`ThreadKey`）**：
     `ThreadKey { channel_id: String, conversation_id: String, thread_id: Option<String> }`。
     覆盖私聊（`conversation_id = open_id`）、普通群聊、以及飞书话题群/Slack Thread（`thread_id = Some(root_id)`），天然实现 `botmux` 的“一私聊 / 一话题一隔离会话”。
   - **入站投递接口（`InboxSink`，由宿主注入给 `ChannelPlugin`）**：
     触点插件收到外部信号后构造 `InboundEnvelope` 调用 `sink.admit(envelope)` 持久化入队（持久化成功返回收据后插件再向外部平台回 ACK，保证崩溃不丢消息）：
     - `InboundKind::Prompt { text, attachments, workspace_hint, reply_policy }`（用户私聊或群 `@` 派活；`reply_policy = Conversational` 表示本次人类直接提问期望收到回答）；
     - `InboundKind::Alert { title, body, dedupe_key, coalesce_key, workspace_hint }`（监控/CI 机器信号；默认 `reply_policy = SilentUnlessActionable`，防抖合并后唤醒）；
     - `InboundKind::ApprovalDecision { approval_id, decision: Approve | Reject { reason } | Revise { instruction }, actor_id }`（用户在飞书卡片点击批准/拒绝按钮）；
     - `InboundKind::Control { action: Interrupt | Steer { text } | AdoptSession { session_id } }`（手机端打断正在跑的任务、插话转向，或把本机某已有 `session_id` 绑定到当前聊天话题接力）。
   - **授权主体校验与白名单群共享 Oncall 访客隔离（Owner Pairing & Guest Oncall Sandbox，用户决策）**：
     `InboundEnvelope` 携带 `sender: ChannelPrincipal { external_user_id, display_name, is_verified_owner: bool }`。`[Builder call]` 宿主内置一套通用的**一次性配对码绑定表**（`pi daemon pair <channel-id>` 在本地终端打印 10 分钟有效的 6 位一次性配对码，用户在对应 IM 私聊发送该码即完成 `external_user_id -> owner` 绑定，并同时将该私聊 `ThreadKey` 设为 `default_owner_route`）：
     - **已验证 `owner`**：拥有完整个人记忆（`memory-hermes`）、按需切换工作区与托管 Git Worktree 编码权限，且仅 `owner` 可点击 `ApprovalDecision` 审批按钮；
     - **非 `owner` 群聊 `@`（白名单共享 Oncall 模式，用户选定）**：
       1. **默认静默忽略未授权群**：非 `owner` 发送的任何私聊或未在配置中显式加白名单的群聊 `@` 消息，在 `Inbox` 准入层直接丢弃（绝不在未授权公共群自动发言）；
       2. **访客降级装配（Guest Oncall Profile）**：当白名单值班群（显式绑定目标工作区）中的非 `owner` 同事 `@` 机器人排查问题时，`domains/coding` 为该会话构建严格受限的访客 Generation——**强制卸载 `pi-plugin-memory-hermes`（物理隔绝 `USER.md`、`MEMORY.md` 及跨私人会话的 `session_search`）、强制禁用 `bash`（隔绝宿主机 `~/.ssh`、`gh` 与环境变量凭据）、将绑定工作区锁死在 `ReadOnly`（`confine_to_roots = true`），且仅挂载配置中显式标记 `shared_oncall: true` 的团队只读 MCP 服务（排除个人 OAuth `mcp-auth.json` 凭据）**；任何写操作一律硬拒绝（`Deny`），不向 owner 弹审批骚扰。
   - **出站投递与实时流式卡片接口（`ChannelPlugin` 实现，由宿主调用）**：
     - `async fn start(&self, runtime: ChannelRuntimeContext, cancel: CancellationToken) -> Result<()>`：Generation 激活后启动外部连接（如飞书 WebSocket）；重载切换 Generation 时，宿主先完成新 Generation 构建校验，再先 `cancel` 并等待旧连接排空（带超时兜底）后启动新连接，避免双消费者抢消息。
     - `async fn deliver(&self, item: OutboundDelivery, signal: AbortSignal) -> Result<OutboundReceipt, ChannelDeliveryError>`：投递 Outbox 中的正式消息（文本/结构化摘要/带 `approval_id` 动作按钮的审批请求），返回外部平台 `external_message_id` 供后续原位更新或线程回复关联；错误显式区分 `Retryable { retry_after_ms }` 与 `Permanent`。
     - `async fn update_live_progress(&self, target: &LiveProgressTarget, snapshot: &RunProgressView, signal: AbortSignal) -> Result<(), ChannelDeliveryError>`（可选能力，插件通过 `capabilities()` 声明是否支持流式卡片原位刷新）：宿主将活跃 Run 的事件流节流（如 500ms–1s 合并一次）并基于 `pi-plugin` 现有的前端无关语义 `Presentation` IR 投影为 `RunProgressView`（当前阶段、最近工具卡片摘要、累计耗时/Token、可点击的中断动作标识），让飞书插件能原位刷新“实时进度卡片”，而无需解析任何 ANSI 终端字符流。
3. **Phase 1 内置参考触点**：
   - `local-webhook` 触点插件（内置）：可选开启 `127.0.0.1:<port>` HTTP 接口（强制 Bearer/HMAC 密钥认证），接收本机脚本、Git Hook 或开发机转发网关推入的 JSON 告警/Webhook 事件，并支持把 Outbox 结果回调到指定本地命令或 Webhook，确保 Phase 1 不依赖外部飞书网络即可做 100% 确定性的端到端集成测试。

### 5.3 原语 1：Durable Event Inbox（去重、防抖合并与单会话租约）

- **入队幂等去重**：每条 `InboundEnvelope` 可带 `dedupe_key`（如飞书 `event_id` 或 Webhook `delivery_id`），在幂等窗口（`[Builder call]` 默认 24 小时）内重复投递直接幂等返回已入队收据，不重复触发。
- **防抖与批量合并（Coalescing）**：
  - `Alert` 类事件可带 `coalesce_key`（例如 `ci:repo-a:pr-482`）与防抖窗口（默认 `15s`，可配置）。窗口期内到达的同键事件自动折叠合并为单个批次负载喂给同一次唤醒 Run，避免一次流水线里 5 个子任务接连失败触发 5 次并发推理。
  - 人类直接发送的 `Prompt` 与 `ApprovalDecision` 默认 `debounce = 0ms` 立即调度；若目标会话正在运行：
    - `Control::Interrupt` 立即触发该活跃 Run 的 `AbortHandle`；
    - `Control::Steer` 或同线程追问直接投递进该活跃 `PiSession` 的 `steer` / `follow_up` 实时队列，实现在手机上边看进度边插话纠偏。
- **单会话串行租约（Single-Active-Run Lease）**：同一个 `SessionId`（或同一个 `ThreadKey`）在任意时刻严格最多只有 **1 个活跃 Run**。不同话题/不同工作区的会话可在全局并发上限（`[Builder call]` 默认 `max_concurrent_runs = 4`）内并行执行。

### 5.4 原语 2：Timers（全局例行调度 + 受限深度的动态自设 `follow_up`）

在保留并复用 `pi-plugin-schedule` 现有文件锁账本语义的基础上做两项关键演进：

1. **脱离 TUI 的全局多工作区调度**：
   - `pi-daemon` 启动全局定时器循环，统一扫描 `<agent_dir>/schedule/jobs.json` 以及 `<agent_dir>/workspaces.json` 中已信任项目工作区的 `.pi/schedule/jobs.json`。
   - 到期任务不再直接裸调 isolated session，而是**统一生成一条 `TimerWake` 事件写入 `Durable Event Inbox`**，从而自动复用 Inbox 的单会话并发租约、工作区路由和 Outbox 投递管线。
   - **防双跑兼容**：保留 `pi-plugin-schedule` 现有的单次执行 OS 文件锁（`Claim` 文件锁）；当 `pi-daemon` 在跑时，交互式 `pi-cli` 检测到活跃 `daemon.sock` 后自动停用进程内重复的 `Scheduler` 轮询，仅保留 `/schedule` 命令与工具对共享账本的读写。
2. **向后台 Run 开放有界自设跟进闹钟（Bounded Dynamic Follow-up）**：
   - 解除目前后台子会话完全移除 `schedule` 工具的一刀切限制，按会话执行来源区分权限：
     - 人类交互会话（`User`）：拥有完整的 `create / list / pause / resume / remove / run_now / history` 能力；
     - 后台唤醒会话（`Scheduled` 或 `Alert` 触发）：**禁止创建周期性 Cron / `every` 任务**，但暴露受控的一次性自设跟进动作（`schedule` 的 `follow_up` 模式，仅允许 `in Ns/Nm/Nh` 或未来单次时间戳），用于“刚触发构建/刚重启服务，15 分钟后叫醒我复查结果，现在立刻退出休眠”。
   - **防失控护栏** `[Builder call]`：每条自设 `follow_up` 自动继承并递增当前事件链的 `chain_depth`；强制最小间隔 `min_followup_delay = 30s`、默认最大连续自唤醒深度 `max_chain_depth = 8`（人类在同会话发新消息或点击审批后重置计数）。触达深度上限时拒绝继续自设闹钟，并提示模型通过 `Outbox` 向工程师汇报当前卡点。

### 5.5 原语 3：工作区路由、托管 Git Worktree 隔离与分层记忆

1. **跨仓库工作区动态路由与 Git Worktree 按需懒升级** `[Builder call]`：
   - 宿主读取 `<agent_dir>/workspaces.json` 中的命名工作区目录。未携带 `workspace_hint` 的 `owner` 对话默认启动在无仓库个人总控目录 `<agent_dir>/personal-home/`（纯 MCP 查询或跨仓分诊零目录开销），并向 `owner` 会话暴露内置工具 `workspace_enter { workspace, mode: "read_only" | "isolated_worktree" }`：
     - **只读诊断模式（`ReadOnly`）**：初次告警分诊、读代码查问题或白名单群访客 Oncall 会话，挂载 `WorkspacePlugin` 的 `ReadOnly` 工具集（零分支创建开销）；
     - **按需懒升级至隔离编码模式（`IsolatedWorktree`）**：仅当 `owner` 会话确需修改代码或跑构建测试时，调用 `workspace_enter(..., mode: "isolated_worktree")`（或带显式编码意图启动），宿主在 `<agent_dir>/daemon/worktrees/<workspace-name>/<session-short-id>/` 下创建（并在该会话后续唤醒中复用）独立的 `git worktree`（分支命名 `pi/<topic-or-id>`），原子更新会话工作区绑定并在下一轮切换为锁定在该 worktree 围栏内（`confine_to_roots = true`）的 `ReadWrite` 工具集。工程师自己的主开发目录完全不受干扰。
     - **基准分支与回收策略** `[Builder call]`：新建托管 Worktree 的基准 ref 按 `workspaces.json` 显式配置的 `baseRef` → `origin/HEAD` → 本地默认分支（`main`/`master`）→ 当前 `HEAD` 顺序兜底；凡含未合并提交或未提交修改的托管 Worktree 永久保留绝不自动删除，干净无变更且关联会话闲置超过 7 天的空 Worktree 由后台定期自动回收（同时提供 `pi daemon worktree <list|prune>` 手动管理）。
     - 若目标目录不是 Git 仓库且处于后台无人值守模式，默认保持 `ReadOnly` 并在需要写文件时触发第 4 原语的延迟审批。
2. **分层记忆与防重复打扰（Anti-Nagging）**：
   - **长期记忆与技能沉淀**：继续由 `pi-plugin-memory-hermes` 负责跨会话用户偏好、项目排坑事实检索与后台 `SKILL.md` 提炼。
   - **任务进度便签与近期已通知滚动摘要** `[Builder call]`：在后台唤醒 Run 的系统提示词贡献（`BeforeAgentStartPatch`）中自动注入两小段有界结构化上下文（总计控制在 1,000 tokens 以内）：
     1. 当前会话/跟进链最近一次持久化的 `TaskCheckpoint`（上次查到了什么、在等什么条件）；
     2. 该工作区最近 **48 小时** 内已通过 `Outbox` 发送过的通知摘要列表（时间、主题指纹、级别、当时结论），明确指示模型：**若本次巡检发现的问题与近期已通知项实质相同且无状态恶化，不得重复调用 `outbox_send` 打扰用户，直接更新检查时间并静默结束**。

### 5.6 原语 4：Unattended Permissions（读写分级与 0-Token 延迟审批挂起）

融合 William Hu 的 **Deferred Tool Hooks** 与 `botmux` 的**读写身份分离**：

1. **工具与命令三级风险策略（`UnattendedPolicy`）**：
   - **`Allow`（预授权自动放行）**：内置只读工具（`read`、`grep`、`find`、`ls`、`tool_search`、内存检索、`outbox_send`、有界 `follow_up`）、显式标记为只读的 MCP 工具，以及匹配只读白名单的本地诊断命令 `[Builder call]`（如 `git status/diff/log/show`、`cargo check/test/clippy` 在隔离 worktree 内执行等；含管道写重定向、网络上传或未登记子命令的一律不归入只读白名单）。
   - **`AllowInIsolatedWorktree`（隔离沙箱内编码放行）**：当会话已绑定托管 Git Worktree 且触发人为已验证 `owner` 时，允许在该 worktree 围栏内执行 `write`、`edit`、`hashline_edit` 及项目配置允许的本地构建/单测命令，使 Agent 能在人离开后真正把 Bug 修完并跑绿单测。
   - **`DeferForApproval`（无人值守延迟审批）**：所有超出上述范围的操作——包括 `git push`、`gh pr create/merge`、修改工作区外的宿主机文件、调用具有写副作用的 MCP 工具（发公共群消息、改工单状态、触发部署）、未在白名单内的任意 `bash` 命令，或无 Git Worktree 保护下的文件修改。
   - **`Deny`（硬拒绝）**：非 `owner` 触发的会话试图执行任何写操作或敏感凭据命令时直接拒绝（不弹审批骚扰 owner，除非显式请求升级）。
2. **基于 `ToolCallBlock { terminate: true }` 的 0-Token 延迟挂起与恢复闭环**：
   - **挂起休眠（0 Token 等待）**：当后台无人值守 Run（无活跃交互式 `pi attach` 终端在场）命中 `DeferForApproval` 时，宿主的 `ApprovalGatePlugin` 在 `tool_call` 钩子中：
     1. 事务性写入 `pending_approvals` 表（记录 `approval_id`、`session_id`、`thread_key`、`tool_name`、`validated_args`、可读风险摘要/文件 Diff 预览、过期时间）；
     2. 向 `Outbox` 写入一条 `ApprovalRequest` 消息（由触点插件渲染为带「批准执行 / 拒绝 / 附言修改」按钮的交互卡片）；
     3. 返回 `ToolCallPatch { block: Some(ToolCallBlock { reason: "Paused pending human approval (<approval_id>): ...", terminate: true }) }`。
     4. `pi-agent` 自动将该合法的拦截 `ToolResultMessage` 落盘到 Pi v4 JSONL，并**立刻终止本次 Run（不再发起下一次 LLM 请求，直接退回 0-Token 休眠）**！即使随后机器重启或等待数天，现场也完好保存在磁盘上。
   - **同一批次并列工具调用细节** `[Builder call]`：根据 `pi-agent` 现有语义（`a_tool_batch_terminates_only_when_every_result_terminates`），若模型在同一次回复中并发发出了 1 个只读调用和 1 个需审批写调用，`ApprovalGatePlugin` 在 `tool_result` 钩子中对同批次已完成的其他工具结果统一补标 `terminate: Some(true)`，确保当前批次落盘后整轮循环必定干净停下休眠，绝不带着半截被拦的结果多跑一轮无效 LLM 请求。
   - **批准后唤醒恢复**：当 owner 在飞书点「批准」（或终端执行 `pi approve <approval_id>`）后，`ApprovalDecision` 事件进入 `Inbox`：
     - 若为 `Approve`：宿主为该 `session_id` 签发一张**仅绑定该 `(tool_name, canonical_args_hash)`、单次有效且带短过期时间的一次性放行票据（One-time Approval Grant）**，并唤醒该 `PiSession` 执行跟进回合（提示模型“审批 `<approval_id>` 已通过，可立即执行或继续后续收尾”）；若为确定性单工具动作，模型重发该调用时由单次票据校验放行并立即核销（若参数被篡改则哈希不匹配重新拦截）。
     - 若为 `Reject { reason }` 或 `Revise { instruction }`：将人类意见作为用户跟进消息注入该 `PiSession` 唤醒，让模型按新指示调整方案或放弃操作。
   - **在线直通优化**：若此时工程师恰好正通过 `pi attach` 连在该会话的交互式 TUI 上，则优先直接弹出 TUI 原生确认框实时拍板，无需中断休眠绕一圈。

### 5.7 原语 5：Durable Outbox、静默运行（Silent Run）与免打扰投递

- **显式 `outbox_send` 工具与默认回执策略**：
  - 后台会话挂载 `outbox_send` 工具，参数包含 `level`（`urgent` | `digest`）、`title`、`body`（Markdown）、可选结构化附件引用（如 worktree 分支 diff 摘要）与 `topic_key`（用于写入 48 小时通知账本防重复打扰）。
  - **两类默认出口行为**：
    1. **机器/定时触发（`Alert` / `TimerWake`）—— 默认静默（Silent Run）**：如果模型检查完监控/流水线发现一切正常、未调用 `outbox_send` 也未触发 `DeferForApproval` 或运行异常，Run 结束时**Outbox 不产生任何外部消息**，仅记录本地调度历史，彻底告别废话刷屏。
    2. **人类对话触发（`Prompt`，如飞书私聊或群 `@`）—— 默认兜底回复**：若模型在运行中未显式调用 `outbox_send`，Run 正常结束时宿主自动提取最终 `AssistantMessage` 写入 `Outbox` 回复原 `ThreadKey`，保证像 `botmux` 一样自然的对话体验；若模型已显式调用了 `outbox_send` 则不重复发送。
- **默认目标路由与纯本地未配对兜底** `[Builder call]`：
  - 人类对话（`Prompt`）的回复与审批固定路由回源 `InboundEnvelope` 的 `ThreadKey`。
  - 无源聊天上下文的后台唤醒（如共享 `jobs.json` 触发的 `TimerWake` 或 `local-webhook` 推入的机器 `Alert`），在不破坏现有 `jobs.json` 独立 CLI schema 的前提下，按 **任务/工作区可选绑定目标 → 配对时记录的 `default_owner_route`（owner 默认私聊通道）** 路由投递。
  - 若当前尚未配对任何外部触点（如 Phase 1 纯本机使用且未配置 webhook 回调地址），Outbox 条目直接落为 `LocalRetained` 本地已留存状态（可通过 `pi daemon status`、`pi attach`、`pi approve` 查看与处理），不视作投递失败打入 `dead_letter`。
- **Outbox Dispatcher 投递策略**：
  - 独立异步投递协程消费 `outbox` 表，调用目标 `ChannelPlugin::deliver`。
  - **可靠重试**：遇网络抖动或 IM 平台 `429` 限流（`ChannelDeliveryError::Retryable`），按指数退避（及平台返回的 `retry_after_ms`）持久化重试，超过最大次数转入 `dead_letter` 供 `pi daemon status` 告警可见。
  - **免打扰时段（Quiet Hours）** `[Builder call]`：支持在设置中配置个人免打扰窗口（如 `23:00–08:30 Asia/Shanghai`，默认关闭或可一键开启）。窗口期内：`digest` 级消息状态置为 `HeldForQuietHours`，待窗口结束时按工作区合并成一条早间简报投递；`urgent`、`approval_request` 以及人类主动发起对话的直接回复**不受免打扰拦截**，始终实时送达。

### 5.8 终端与触点双向接力（轻量 `pi attach` 控制台 + 本地满血 `--resume` 接管，用户决策）

对齐 `botmux` 的 `/adopt` 与 `p4` 的本地 Socket 通道，同时避免在 Phase 1 将现有 2 万行进程内 TUI（及直接绘制内存 Buffer 的 `ratatui` 插件）强行改造成跨进程瘦客户端：
- **轻量远程接力控制台（`pi attach [session-or-thread]`）**：
  - 通过 `daemon.sock` 连接 `pi-daemon`：不带参数时打开后台会话选择器（展示活跃中、停在 `PendingApproval` 待审批、以及近期后台会话）；
  - 挂载后聚焦提供 5 项核心接力能力：**完整历史与实时流式输出查看**、**顶部托管 Git Worktree 路径与分支状态栏**、**原生弹窗一键批准/拒绝/附言修改待审操作**、**实时发送追问/Steer 插话/Ctrl-C 打断当前后台 Run**，以及随时无损 Detach 离开。
- **一键移交本地满血 TUI（Local Takeover）**：
  - 当工程师希望亲自进入深水区重度手改代码（使用完整的 `/tree`、`/fork`、`/model`、`!` Shell 及进程内 `ratatui` 原生插件）时，可在 `pi attach` 内触发接管（或执行 `pi attach --takeover <session>`）：`pi-daemon` 等待或中断当前活跃 Run、释放该会话租约，随即在会话对应的托管 Git Worktree 目录下直接原位启动本地满血 `pi --resume <session-jsonl-path>`。
- **把本机已有终端会话移交后台/触点继续盯**：工程师下班离开工位前，对本地已经聊了一半的 Pi v4 JSONL 会话，可通过 `pi daemon handoff <session-id> [--follow-up "in 15m" ...]`（或在 Phase 2 飞书里发指令绑定该 `session-id`）交由 `pi-daemon` 接管后续跟进并把结果推往指定触点线程。

---

## 6. 留给实现者自行决定的工程细节（Left to the Builder）

以下细节不改变产品行为边界，由实现者在编写具体实施计划与代码时择优敲定：
- `state.db`（SQLite）的具体表字段命名、索引细节与 schema migration 版本号组织方式；
- `daemon.sock` 本地 IPC 的具体帧格式（可复用或精简扩展 `crates/pi-rpc` 现有的 NDJSON 信封，无需发明二进制私有协议）；
- `pi daemon` 各 CLI 子命令的具体 flag 命名与帮助文案排版、默认心跳/退避常数微调；
- `UnattendedPolicy` 默认只读 `bash` 命令解析器的具体 AST/分词白名单实现细节（原则是 **Fail-closed**：任何含无法静态确认无副作用语法如子 shell、重定向写、管道执行器的命令一律落入 `DeferForApproval`）。

---

## 7. Phase 1 验收标准（Acceptance Criteria）

1. **0-Token 休眠与唤醒闭环**：启动 `pi daemon` 后无外部事件时不发起任何 Provider 请求；通过内置 `local-webhook` 触点投递多条同 `coalesce_key` 告警事件时，在防抖窗口后合并为 1 次 Run 唤醒，同一 `ThreadKey` 并发投递严格串行不竞态。
2. **有界动态 `follow_up` 闹钟**：后台唤醒会话可成功调用 `schedule` 设置 `in 1m` 的自设跟进闹钟并立即退出休眠，到期自动通过 Inbox 再次唤醒；后台会话尝试创建周期 Cron 被拒绝，且连续自唤醒超过 `max_chain_depth` 时被可靠拦截。
3. **托管 Worktree 隔离与 0-Token 延迟审批恢复**：
   - 后台编码会话的所有文件编辑均落在 `<agent_dir>/daemon/worktrees/...` 独立分支内，主仓库当前工作树 `git status` 保持零污染；
   - 遇到未预授权操作（如 `git push` 或未加白 `bash`）时，Run 立即通过 `terminate: true` 落盘合法的 Pi v4 JSONL（无悬空 tool call）、生成 `PendingApproval` + `Outbox` 审批项并退出休眠；哪怕重启 `pi daemon` 进程，随后通过 `pi approve <id>`（或触点 `ApprovalDecision` 事件）仍能准确恢复该会话并凭单次票据完成该操作。
4. **Silent Run 与 Outbox 投递控制**：监控/定时巡检未调用 `outbox_send` 时外部触点收到 0 条通知；免打扰窗口内 `digest` 消息被暂存合并，而 `urgent`、`approval_request` 与直接对话回复实时投递；模拟触点返回 `Retryable` 错误时 Outbox 持久化退避重试直至送达。
5. **`ChannelPlugin` 原生加载与 `ChannelPluginDriver` 热重载**：编写一个最小独立 `cdylib` 测试触点插件（`#[pi_plugin::channel]`），验证其能通过 manifest 加载、在单机 `pi-cli` 下被安全跳过、在 `pi-daemon` 下经 `ChannelPluginDriver` 收发 Inbox/Outbox/流式进度与 `channel_thread_context`，并在 `pi daemon reload` 时平滑排空旧连接切换至新 Generation（失败重载不中断旧连接）。
6. **本地 `pi attach` 接力与满血接管**：对后台触点创建的会话与停在 `PendingApproval` 的会话，终端 `pi attach` 能挂载查看完整历史、实时审批、插话/打断，并支持 `--takeover` 释放守护进程租约后在对应托管 Worktree 内无缝唤起本地满血 `pi --resume`。
7. **白名单群共享 Oncall 访客沙箱隔离**：未加白名单群的非 `owner` `@` 消息被直接丢弃；已加白名单群的非 `owner` 触发会话中，`memory-hermes`（私人记忆与历史搜索）、`bash` 与非共享个人 MCP 均不可见且无法调用，所有写操作均被硬拒绝。
