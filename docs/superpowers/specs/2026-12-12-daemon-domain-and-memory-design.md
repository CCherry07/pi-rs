# `domains/daemon` 独立领域重整与极简唤醒记忆（Lean Wakeup Memory & Dreaming）设计规范

## 1. 背景与意图（Intent & Why）

当前 `pi-rs` 的常驻智能体（Always-On Agent）实现存在两处明显的结构与能力缺口：

1. **包边界错位与代码臃肿**：
   - 本应只放领域无关底层框架的 `crates/` 目录中驻留了 `crates/pi-daemon`（含 SQLite `state.db`、`axum` 本地网关、`daemon.sock` IPC、带 `git push`/`rm -rf` 规则的权限分级器与免打扰策略），而 `crates/*` 中没有任何包依赖它；
   - 与此同时，另外 2,442 行会话宿主、Git Worktree 托管与 `workspace_enter` 代码又寄居在 `domains/coding/src/daemon_host/`，导致 `domains/coding` 反向依赖 `pi-daemon`（纯嵌入式 Coding SDK 用户也被迫编译守护进程依赖）；
   - 两处代码合计 **26,279 行**，存在多个 2,400～3,500 行的巨型单文件（`approval_gate.rs`、`ipc.rs`、`permissions.rs`、`outbox.rs`、`daemon_host/mod.rs`），且无法在不产生 Cargo 循环依赖的前提下扩展 `domains/daemon/plugins/*` 专属子插件。
2. **五大原语中的第 3 原语（Memory）尚未按《Building Always-On Agents》闭环**：
   - 对照 William Hu《Building Always-On Agents》（Anthropic, 2026.11）的 **「极简唤醒三件套（`instructions.md` + `index.md` + `reported`）+ 本地 `notes/` 文件目录导航 + 定期 Dreaming（做梦整理）」** 设计，`pi-daemon` 目前仅实现了 SQLite 版的 48h `reported` 防打扰流水；
   - `<agent_dir>/daemon/home/` 目前只是空目录：缺少开箱可编辑的 `instructions.md`、缺少作为按需路由表的 `index.md` 与 `notes/*.md` 笔记树、缺少模型在入睡前主动留交接便签的 `checkpoint_save` 工具，也缺少面向碎片化短唤醒的 **24h 空闲 Dreaming 整理机制**。

本设计的目标是：
1. 将 Daemon 正式提升为与 `domains/coding` 平级的独立领域 **`domains/daemon/`**，采用 **`kernel` + 根包 `daemon` + `plugins/`** 双子包结构，彻底解除 `domains/coding` 对 Daemon 的依赖，并按文章五大原语将 2.6 万行代码拆分为职责单一、单向无环的清晰模块；
2. 在 `domains/daemon` 内完整落地文章的 **极简唤醒三件套（保留 SQLite 升级版 `reported`）+ `notes/` 文件系统导航 + 默认开启的 24h 空闲 Dreaming 整理**。

---

## 2. 目标、非目标与反目标（Goals, Non-Goals & Anti-Goals）

### Goals
- **独立 `domains/daemon/` 领域与双子包架构**：
  - `domains/daemon/kernel`（包名 `pi-daemon-kernel`）：零 `pi-coding` 依赖，承载五大原语内核、`state.db`、`DaemonEngine` 与 IPC DTO，作为后续 `domains/daemon/plugins/*` 子插件的共享底座；
  - `domains/daemon`（包名 `pi-daemon`）：重导出 `pi-daemon-kernel` 并承载 `host/`（组合 `pi-coding` 会话池、`workspace_enter`、托管 Git Worktree、唤醒上下文装配与 Dreaming 会话执行器）；
  - `domains/coding` 彻底移除 `pi-daemon` 依赖与 `src/daemon_host/`；`crates/pi/tests/dependency_graph.rs` 严禁任何 `crates/*` 包依赖 `pi-daemon` 或 `pi-daemon-kernel`。
- **按五大原语重整模块清晰度**：将现有 >2,000 行的巨型单文件按 `storage/`、`inbox/`、`timers/`、`memory/`、`permissions/`、`outbox/`、`runtime/`、`host/` 拆分为高内聚子模块（单测独立至 `tests.rs`，生产代码单文件控制在合理篇幅，内部单向依赖无环）。
- **落地极简唤醒三件套 + 文件系统笔记导航**：
  - 自动初始化 `<agent_dir>/daemon/home/{instructions.md, index.md, notes/}`（目录 `0700`、文件 `0600`）；
  - 共享全局只读个人画像（`SOUL.md` / `USER.md`）+ 冻结 `instructions.md` 进入会话系统提示词前缀（吃满 Prefix Cache），同时在 Daemon 会话内关闭 `pi-plugin-memory-hermes` 的写入工具与 10 轮自动复盘，杜绝两套记忆工具打架；
  - 每次唤醒在 `before_agent_start` 注入有界 `index.md` 目录索引 + SQLite 48h `reported` 防打扰流水与 `TaskCheckpoint`；
  - 提供 `checkpoint_save` 工具供模型在设 `follow_up` 闹钟或结束阶段性巡检前主动写入/清理任务交接便签；
  - 在 `host/tool_fence` 中对 `<agent_dir>/daemon/home/{index.md, notes/}` 开放安全读写豁免（即使当前会话通过 `workspace_enter` 以 `read_only` 模式进入了某个代码仓，仍允许读写自己的笔记本）。
- **默认开启的 24h 空闲 Dreaming 整理**：
  - 当距上次 Dreaming 满 24 小时、系统处于空闲且期间确实产生过新的非 Dreaming 会话活动时，自动触发一次后台 Dreaming Run（无新会话则 0-Token 跳过；受 `pi-plugin-budget` 预算闸口严格保护；同时支持 `pi daemon dream` 手动触发），回顾增量会话轨迹、清理过期 `task_checkpoints`、整合 `notes/*.md` 并同步更新 `index.md`。

### Non-Goals
- 不引入外部向量数据库、Embedding 模型或图数据库（坚持文章的本地 Markdown 文件系统导航 + FTS/grep 路线）。
- 不改动 `crates/pi-*`（ABI 45）核心契约与 `ChannelPlugin` ABI（现有 `plugins/channels/pi-plugin-feishu` 保持在 `plugins/channels/` 原位，仅测试依赖随 `pi-daemon` 路径更新）。
- 不改变交互式终端 `pi`（非 Daemon 模式）现有的 `pi-plugin-memory-hermes` 行为。

### Anti-Goals
- **禁止只搬目录不拆大泥球**：不得把 `approval_gate.rs`、`permissions.rs`、`outbox.rs`、`ipc.rs`、`daemon_host/mod.rs` 原封不动塞进新目录了事。
- **禁止双轨记忆打架**：Daemon 会话内不得同时暴露 `memory-hermes` 的 `memory` 写入工具与 `daemon/home/notes/` 笔记指令。
- **禁止空转烧钱**：24 小时内没有任何新会话活动时，Dreaming 绝对不得发起任何 LLM 请求。

---

## 3. 架构约束（Constraints）

1. **向内依赖铁律（由 `crates/pi/tests/dependency_graph.rs` 强制守护）**：
   - `crates/*` -> 零 `domains/*`、`apps/*`、`plugins/*` 依赖（将 `pi-daemon` 与 `pi-daemon-kernel` 一并加入领域产物校验列表）；
   - `domains/daemon/kernel` (`pi-daemon-kernel`) -> 仅依赖 `pi-core`、`pi-plugin` (`features = ["channel"]`)、`pi-utils` 及基础存储/网络库（`rusqlite`、`fs2`、`axum`、`chrono`、`tokio`），**严禁依赖 `pi-coding` 或 `pi-workspace`**；
   - `domains/daemon/plugins/*` -> 依赖 `pi-core`、`pi-plugin`、`pi-daemon-kernel`（绝不依赖外层 `pi-daemon`）；
   - `domains/coding` (`pi-coding`) -> **零 `pi-daemon` / `pi-daemon-kernel` 依赖**；
   - `domains/daemon` (`pi-daemon`) -> 依赖 `pi-daemon-kernel` + `pi` + `pi-coding` + `domains/daemon/plugins/*`；
   - `apps/pi-cli` -> 薄外壳，交互模式调 `pi-coding`，`pi daemon` / `pi attach` / `pi approve` / `pi reject` 调 `pi-daemon`。
2. **两阶段无损实施约束**：
   - **Stage 1（结构迁移与文件拆解）** 必须在不改变现有任何外部行为与 CLI/IPC 协议的前提下，先让现有全部 Daemon、Coding 与 Feishu E2E 测试 100% 跑绿并独立提交；
   - **Stage 2（三件套记忆与 Dreaming）** 再在干净的 `domains/daemon` 模块上增量开发并以 TDD 验证。
3. **文件权限与路径安全**：
   - `<agent_dir>/daemon/` 与 `<agent_dir>/daemon/home/`、`notes/` 目录强制 `0700`，`instructions.md`、`index.md`、`notes/*.md` 强制 `0600`（Unix），且拒绝任何指向 `daemon/home/` 外部的软链接逃逸（`canonicalize` 校验）。

---

## 4. 备选方案对比（Approaches Considered）

### 方案 A：单包 `domains/daemon`（内部靠模块与 Cargo feature 区分内核与 Coding 宿主）
- **做法**：只建一个 `domains/daemon` crate，把原 `crates/pi-daemon` 和 `domains/coding/src/daemon_host` 放进同一个包的 `src/` 子模块中。
- **取舍**：初期少一个 `Cargo.toml`；但一旦后续在 `domains/daemon/plugins/*` 下新增依赖 Daemon 公共类型（如 `RunOutboxContext`、`TaskCheckpoint`、`UnattendedPolicy`、`DaemonStore`）的独立子插件 crate，外层 `pi-daemon` 就无法再汇总依赖这些子插件（Cargo 循环依赖）。

### 方案 B：`domains/daemon` 与 `domains/coding` 平行零依赖，在 `apps/pi-cli` 拼装
- **做法**：`domains/daemon` 完全不认识 `pi-coding`，2,400 行会话宿主与 Worktree 胶水全部挪进 `apps/pi-cli`。
- **取舍**：违背 `AGENTS.md` 中“`apps/pi-cli` 保持薄终端外壳”的不变量，且外部触点插件（如 `pi-plugin-feishu`）无法在集成测试中直接实例化完整宿主。

### 方案 C（已选定）：`domains/daemon/kernel` + `domains/daemon` 双子包（对称 `domains/coding/` 架构）
- **做法**：与 `domains/coding/`（拥有 `workspace/`、`settings/`、`tool-support/` 底层子包 + `plugins/` + 顶层组合包 `pi-coding`）保持完全一致的领域工程结构：底层 `domains/daemon/kernel`（`pi-daemon-kernel`）提供零 Coding 耦合的五大原语内核与插件共享类型；顶层 `domains/daemon`（`pi-daemon`）组合 `pi-daemon-kernel`、`pi-coding` 与未来的 `domains/daemon/plugins/*`。
- **选定理由**：既让 `domains/coding` 彻底卸载守护进程代码、保持 `apps/pi-cli` 薄壳，又从根源上消除了后续扩展大量 Daemon 专属插件时的循环依赖障碍，同时还能把非 Coding 常驻底座能力清晰沉淀在 `kernel` 中。

---

## 5. 详细设计（Detailed Design）

### 5.1 `domains/daemon/` 目录与模块拆解蓝图

将现有 26,279 行代码按五大原语拆解为如下无环模块树（所有内联大单测拆入同目录 `tests.rs`）：

```text
domains/daemon/
├── Cargo.toml                      # 包名: `pi-daemon`（重导出 `pi_daemon_kernel::*` + `host`）
├── README.md
├── plugins/                        # 预留 Daemon 专属插件目录（子插件依赖 `pi-daemon-kernel`）
├── kernel/
│   ├── Cargo.toml                  # 包名: `pi-daemon-kernel`（零 `pi-coding` 依赖）
│   └── src/
│       ├── lib.rs
│       ├── storage/                # 存储与私密目录层
│       │   ├── mod.rs              # DaemonStore 连接池与事务辅助
│       │   ├── schema.rs           # SQLite WAL 表结构与幂等迁移（含 dreaming_state 表）
│       │   └── fs_guard.rs         # PrivateDaemonDir (0700/0600 校验与 daemon.lock 排他锁)
│       ├── inbox/                  # [原语 1: Event Inbox]
│       │   ├── mod.rs              # DurableInbox 准入、24h 去重、15s 合并、单线程串行租约
│       │   └── pairing.rs          # PairingService 6 位一次性配对码与严格单 Owner 校验
│       ├── timers/                 # [原语 2: Timers]
│       │   └── mod.rs              # GlobalTimerTicker、DueTimerSource trait、follow_up 链深度契约
│       ├── memory/                 # [原语 3: Lean Wakeup Memory & Dreaming 内核]
│       │   ├── mod.rs
│       │   ├── home_layout.rs      # daemon/home/{instructions.md, index.md, notes/} 初始化与安全读取
│       │   ├── reported.rs         # 48h notification_log + task_checkpoints 查询与提示词渲染
│       │   ├── checkpoint_tool.rs  # `checkpoint_save` 标准 Tool 实现
│       │   └── dreaming.rs         # DreamingConfig、dreaming_state 表读写、24h 空闲触发判定与增量会话扫描
│       ├── permissions/            # [原语 4: Unattended Permissions]
│       │   ├── mod.rs              # AccessProfile、OwnerPermissionMode、PermissionRuleSet
│       │   ├── shell_classifier.rs # 复合 bash 命令分词、只读白名单与高危命令（rm -rf/git push/sudo）静态分级
│       │   ├── policy.rs           # UnattendedPolicy 与 RiskClassifier 扩展点
│       │   ├── service.rs          # ApprovalService、pending_approvals 表与 15m 单次 ApprovalGrant
│       │   └── gate_plugin.rs      # ApprovalGatePlugin (0-Token 延迟挂起与同批次并发工具终止)
│       ├── outbox/                 # [原语 5: Durable Outbox]
│       │   ├── mod.rs              # DurableOutbox 入队、Silent Run 结算、LocalRetained 兜底
│       │   ├── quiet_hours.rs      # QuietHoursConfig 免打扰时段暂存与早间 Digest 合并
│       │   ├── dispatcher.rs       # OutboxDispatcher 租约退避重试与 dead_letter 流转
│       │   └── tools.rs            # OutboxSendTool（含附件安全围栏）与 ChannelThreadContextTool
│       └── runtime/                # 守护进程引擎与管理通道
│           ├── mod.rs              # DaemonEngine 主循环与 DaemonSessionHost 抽象端口
│           ├── supervisor.rs       # 指数退避崩溃守护进程
│           ├── ipc/                # daemon.sock NDJSON 协议（拆分为 protocol.rs + server.rs + client.rs）
│           └── webhook_channel.rs  # 内置 LocalWebhookChannelPlugin
└── src/
    ├── lib.rs                      # `pub use pi_daemon_kernel::*;` + 导出 `DaemonSessionRunner` 等宿主类型
    └── host/                       # Coding 组合宿主（原 `domains/coding/src/daemon_host` 拆解升级）
        ├── mod.rs                  # DaemonSessionRunner（保留 `pub type CodingDaemonSessionRunner = DaemonSessionRunner` 兼容别名）
        ├── host_impl.rs            # DaemonSessionHost 实现与实时流式卡片事件转发
        ├── timer_source.rs         # CodingTimerSource（扫描全局与已信任工作区 schedule 账本）
        ├── tool_fence.rs           # DaemonBoundTool（工作区路径围栏 + `daemon/home` 笔记写豁免 + `instructions.md` 写保护）
        ├── wakeup_prompt.rs        # DaemonSessionPlugin（极简唤醒上下文装配 + `checkpoint_save` 注册）
        ├── dreaming_runner.rs      # Dreaming 后台整理会话提示词构造与执行结算
        ├── worktrees.rs            # ManagedWorktreeService 懒创建与干净闲置回收
        └── workspace_tool.rs       # WorkspaceEnterTool
```

---

### 5.2 原语 3：极简唤醒三件套与个人笔记目录规范（用户已拍板决策）

#### 1. `<agent_dir>/daemon/home/` 磁盘布局与首次初始化

`DaemonHomeMemory::ensure_initialized(&daemon_root)` 在守护进程启动时幂等确保以下 `0700`/`0600` 结构存在（已存在的文件**绝不覆盖**，完全尊重用户的手工编辑）：

```text
<agent_dir>/daemon/home/
├── instructions.md    # [静态守则] 注入会话系统提示词前缀（吃 Prefix Cache）
├── index.md           # [轻量目录索引] 每次唤醒按需截断注入（<= 4KB），指向 notes/ 下的专题笔记
└── notes/             # [深层专题笔记] 模型用 read / write / edit / grep / find / ls 按需翻阅与维护
```

- **默认 `instructions.md` 初始模板**：简明定义常驻分身的行为准则（何时保持 Silent Run 不打扰主人、如何先查 `index.md` 再按需 `read` `notes/*.md`、积累新经验时如何更新 `notes/<topic>.md` 并同步维护 `index.md` 一行摘要索引、入睡或设 `follow_up` 闹钟前如何用 `checkpoint_save` 留交接便签、进入代码仓前如何用 `workspace_enter`）。
- **默认 `index.md` 初始模板**：带简洁注释头的空目录表（例如 `# Personal Notes Index` 及格式示例 `- [notes/topic.md]: 一句话说明包含什么`）。

#### 2. 与 `pi-plugin-memory-hermes` 的分工（方式 A，用户拍板）

- **关闭双轨写入**：`DaemonSessionRunner` 构建 `ProductSessionFactory` 时强制将 `config.features.memory = false`（不在 Daemon 会话中挂载 `HermesMemoryPlugin`，不暴露 `memory` / `skill_manage` 工具，也不触发 10 轮自动复盘）。
- **共享只读个人画像（`SOUL.md` & `USER.md`）**：
  - 会话代构建时，宿主以只读方式按现有优先级探测全局 `SOUL.md`（`<agent_dir>/SOUL.md` → `<agent_dir>/pi-hermes-memory/SOUL.md`）与 `<agent_dir>/pi-hermes-memory/USER.md`；
  - 若存在非空内容，经相同的威胁/注入清洗器（提取或复用纯文本安全扫描）后，连同 `<agent_dir>/daemon/home/instructions.md` 一起拼入**会话级静态系统提示词前缀**（`append_system_prompts`），确保在同一会话多次唤醒间字节完全不变、100% 命中模型供应商的 Prompt Prefix Cache。

#### 3. 每次唤醒的动态上下文装配（Lean Wakeup）

在 `DaemonSessionPlugin::before_agent_start`（每轮唤醒运行，不污染静态前缀）中，按严格字节上限拼装动态后缀：

1. **当前已进入的代码工作区现场**（仅当调用过 `workspace_enter` 时注入：工作目录、隔离 Worktree 分支、目标仓库 `AGENTS.md`）；
2. **`## Memory Index (<agent_dir>/daemon/home/index.md)`**：
   - 实时读取最新的 `index.md`（上限 `4,096` UTF-8 字节，按字符边界安全截断并附截断提示，引导模型保持索引精简）；
   - 附上 `notes/` 绝对路径说明，提醒模型需要详情时直接用 `read` / `grep` 读取 `<agent_dir>/daemon/home/notes/...`，不要凭猜测回答。
3. **`## Recent Outbox & Checkpoint Context (48h Reported Ledger)`**（来自 SQLite `state.db`，上限 `< 3,500` 字节，用户已确认保留 SQLite 升级版）：
   - 当前工作区（以及全局 scope）的最新 `TaskCheckpoint`（`summary` + `waiting_for` + 更新时间）；
   - 最近 48 小时通过 `Outbox` 已发出的 `notification_log`（时间、级别、`topic_key`、结论摘要；`dead_letter` 除外），指示已通知且未恶化的事项直接静默结束。

#### 4. 主动任务交接便签工具：`checkpoint_save`

在 `DaemonSessionPlugin` 中新增内置轻量只读级放行工具 `checkpoint_save`（在 `UnattendedPolicy` 中默认归入自动放行，无需人工审批）：
- **参数 Schema**：
  - `action`: `"set" | "clear"`（默认 `"set"`）
  - `summary`: `Option<String>`（`"set"` 时必填，上限 1,000 字符：记录当前查到了哪一步、关键中间结论）
  - `waiting_for`: `Option<String>`（可选：正在等待什么外部条件或下次 `follow_up` 闹钟检查什么）
  - `scope`: `"current" | "global"`（默认 `"current"`：若当前已进入命名工作区则存为该工作区 checkpoint，否则存为 `"global"`）
- **用途**：补齐过去只有卡人工审批才能写 `task_checkpoints` 的缺口，让模型在设好 `follow_up` 闹钟退回 0-Token 休眠前能主动留下一张结构化交接便签，下次唤醒立刻接上思路。

#### 5. 跨工作区笔记本写豁免与 `instructions.md` 保护栅栏 `[Builder call]`

修改 `host/tool_fence.rs`（`DaemonBoundTool`）与 `kernel/src/permissions/`（`UnattendedPolicy` / `shell_classifier`）的路径校验与优先级规则：
- **个人笔记本写豁免（`<agent_dir>/daemon/home/{index.md, notes/**}`）**：
  - 当结构化文件工具（`read` / `grep` / `find` / `ls` / `write` / `edit` / `hashline_edit`）访问的目标路径经符号链接安全解析（已存在路径或最近已存在祖先目录 `canonicalize`）后严格位于 `<agent_dir>/daemon/home/index.md` 或 `<agent_dir>/daemon/home/notes/**` 时：
    1. 在 `host/tool_fence.rs` 中豁免 `workspace_enter` 的 `read_only` 与 `isolated_worktree`（`confine_to_roots = true`）工作区路径围栏；
    2. 在 `UnattendedPolicy::evaluate` 中：仍优先尊重用户显式配置的 `permissions.deny` / `permissions.ask` 以及 `OwnerPermissionMode::Plan` 的全局严格只读语义；在其余模式（`Default`、`AcceptEdits`、`Auto`、`DontAsk`、`Bypass` 及后台唤醒，含强制以 `Auto` 运行的 Dreaming）下自动放行读写，不弹人工审批。
- **`instructions.md` 宪章级防篡改保护（覆盖文件工具与 `bash`/`powershell`）**：
  - **后台唤醒（`is_background_wake == true`，含 `TimerWake`、`Alert` 与 Dreaming）**：在 `tool_fence.rs` 与 `UnattendedPolicy::evaluate` 顶层无条件硬拒绝（`Deny`）对 `<agent_dir>/daemon/home/instructions.md` 的任何结构化写操作，并在 `shell_classifier` 中将引用 `instructions.md` 的写/重定向/命令执行拦截，防止后台提示词自注入持久化；
  - **主人直接对话（`Prompt`，`is_background_wake == false`）**：修改 `instructions.md` 归入内置高危目标（同 `detect_builtin_high_risk` 层级——在 `Default`/`AcceptEdits`/`Auto` 下逐次走 `ask` 人工审批，禁止生成 `"Always allow"` 持久化规则，`Plan`/`DontAsk` 下拒绝，仅在主人显式开启 `Bypass` 模式时直接放行）。

---

### 5.3 默认开启的 24h 空闲 Dreaming（做梦整理）机制（用户选定选项 1）

#### 1. 状态持久化（`state.db` 新增 `dreaming_state` 单行表） `[Builder call]`

在 `storage/schema.rs` 中幂等建表（独立记录 `last_dream_at_ms` 最近一次**成功完成**时间与 `cooldown_until_ms` 下次自动尝试冷却截止时间，避免预算跳过或空转检查篡改 `pi daemon status` 展示的真实上次整理时间）：
```sql
CREATE TABLE IF NOT EXISTS dreaming_state (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    last_dream_at_ms INTEGER NOT NULL DEFAULT 0,
    cooldown_until_ms INTEGER NOT NULL DEFAULT 0,
    last_dream_session_id TEXT,
    last_reviewed_mtime_ms INTEGER NOT NULL DEFAULT 0,
    last_status TEXT NOT NULL DEFAULT 'never',
    last_summary TEXT
);
```

#### 2. 配置落盘位置、热重载与默认值 `[Builder call]`

为保持 `domains/coding/settings`（`pi-settings`）与 `domains/daemon` 彻底解耦，`DreamingConfig` 放在现有的 `<agent_dir>/channels.json` 顶层 `"daemon"` 段下（扩展 `DaemonSectionConfig`：`"daemon": { "permissionMode": ..., "dreaming": { ... } }`；当 `channels.json` 不存在或省略 `"dreaming"` 时使用默认值），并通过 `Arc<RwLock<DreamingConfig>>` 在 `pi daemon reload` 时原子热更新（与 `shared_permission_config` 一致）：
- `enabled: bool` —— **默认 `true`**；
- `interval_ms: i64` —— **默认 `86_400_000`（24 小时）**；
- `min_idle_ms: i64` —— **默认 `300_000`（5 分钟无任何活跃/待处理普通 Inbox 任务）**；
- `stale_checkpoint_ttl_ms: i64` —— **默认 `7 * 86_400_000`（自动清理超过 7 天未更新的陈旧 `task_checkpoints`）**；
- `max_transcript_excerpt_bytes: usize` —— **默认 `24_576`（24KB 有界会话摘录，防止单次 Dreaming 输入过大）**。

#### 3. 0-Token 空转短路与自动触发条件 `[Builder call]`

在 `DaemonEngine` 的周期循环中调用 `DreamingScheduler::poll_if_due(now_ms)`（内部带 `60s` 内存节流时间戳，避免在 `50ms` `idle_check_interval` 上高频扫描磁盘目录），**必须同时满足以下全部条件**才触发自动 Dreaming：
1. `config.enabled == true`；
2. `now_ms >= state.cooldown_until_ms`，且 `now_ms - state.last_dream_at_ms >= config.interval_ms`；
3. 当前 `active_runs == 0`，且 `DurableInbox` 中无任何 `pending` / `claimed` 任务，距离最近一次普通任务结束已超过 `min_idle_ms`；
4. **存在增量会话活动（0-Token 短路核心）**：扫描 `<agent_dir>/daemon/sessions/*.jsonl`（排除 Dreaming 自身的专属会话文件 `dreaming.jsonl`），至少存在 1 个 `.jsonl` 文件的修改时间 `mtime_ms > state.last_reviewed_mtime_ms` 且包含至少 1 条用户/助手实质消息。**若过去 24 小时没有任何新会话活动，保持 `last_dream_at_ms` 不变、仅靠 `60s` 内存节流静默跳过（一旦后续产生了真实会话并静置满 `min_idle_ms`，即可及时触发整理，无需再等下一个 24 小时），全程消耗 0 Token！**

#### 4. Dreaming 执行流程、单次全新会话生命周期与 `pi daemon dream` `[Builder call]`

- **零 ABI 45 侵入的入队编码**：不修改 `crates/pi-plugin` 的 `InboundKind` 枚举；Dreaming 复用 `InboundKind::TimerWake { job_id: "__daemon_dream__".into(), ... }` 投递到保留内部线程 `ThreadKey::new("daemon:dream", "maintenance")`（天然获得 `is_background_wake = true`、`OutboxTarget::DefaultOwner` 与 `ReplyPolicy::SilentUnlessActionable`，且权限模式强制按 `Auto` 运行而非 `Plan`）。
- **单次全新会话生命周期（避免历史摘录滚雪球计费）**：
  - 每次 Dreaming 运行都在 `<agent_dir>/daemon/sessions/dreaming.jsonl` 上**重新创建全新的单轮会话**（覆盖上一轮 `dreaming.jsonl`，不写 `.thread.json`，并从 `ListSessions` / `pi attach` 列表与 Dreaming 自身的 `.jsonl` 增量扫描中排除），确保每次整理只为当次 `<= 24KB` 的增量轨迹付费，绝不把往期 Dreaming 摘录累加在会话历史里反复计费。
- **输入准备（`host/dreaming_runner.rs`）**：
  1. 先在 Rust 侧确定性清理 `task_checkpoints` 中超过 `stale_checkpoint_ttl_ms` 且无关联 `PendingApproval` 的过期僵死便签；
  2. 提取自 `last_reviewed_mtime_ms` 以来所有有变更的非 Dreaming `.jsonl` 会话的精简轨迹摘要（会话线程标识、工作区、用户请求、关键工具结论与最终回复，总长截断在 `max_transcript_excerpt_bytes` 以内）；
  3. 构造专门的 Dreaming 维护提示词，在 `<agent_dir>/daemon/home/` 下执行单次维护回合：
     - 阅读当前 `index.md` 及相关 `notes/*.md`；
     - 将近期会话中值得跨天保留的排障规律、环境事实、跟进结论合并写入或更新到 `notes/<topic>.md`（过时事实直接原地修订，不无限堆砌流水账）；
     - 同步保持 `index.md` 简洁准确（只保留一行一主题的路由索引，控制在 4KB 以内）；
     - 默认静默结束（**不调用 `outbox_send` 打扰主人**）。
- **预算闸口联动、冷却落盘与 `pi daemon dream [--force]` CLI/IPC 契约**：
  - Dreaming 会话同样由 `DaemonSessionRunner` 经 `ProductSessionFactory` 创建，**100% 经过 `pi-plugin-budget` 预算闸口**：若预算已满 100%，`turn_start` 在 0 HTTP 请求处直接中止，此时保持 `last_dream_at_ms` 与 `last_reviewed_mtime_ms` 不变，记录 `last_status = "skipped_budget"` 并设置 `cooldown_until_ms = now_ms + config.interval_ms`（推迟至下一周期，彻底杜绝 50ms 死循环重试）；
  - 成功完成后更新 `dreaming_state`（`last_dream_at_ms = now_ms`、`cooldown_until_ms = 0`、`last_reviewed_mtime_ms = max_seen_mtime_ms`、`last_status = "completed"`），并在 `pi daemon status` 输出中展示最近一次 Dreaming 时间与状态；
  - **手动触发 `pi daemon dream [--force]`**：通过 `daemon.sock` 发送新增的 `IpcRequest::TriggerDream { force: bool }` 请求并等待该轮整理完成返回结构化结果（`completed` / `skipped_no_activity` / `skipped_budget`）。手动触发无视 `enabled == false`、`interval_ms`、`min_idle_ms` 与 `cooldown_until_ms`；未传 `--force` 且无新增 `.jsonl` 活动时仍 0-Token 返回 `skipped_no_activity`，传 `--force` 时即使无新会话也强制对现有 `notes/` 与 `index.md` 执行一次巡检整理。

---

## 6. 留给实现者决定的细节（Left to the Builder）

- `domains/daemon/kernel` 与 `domains/daemon` 内部各子模块的具体私有辅助函数签名与 `tests.rs` 拆分粒度（前提是彻底消除 >1,500 行的生产代码大单文件，且保持原公开类型在 `pi_daemon::*` 下的重导出兼容）；
- `instructions.md` 与 Dreaming 维护提示词的具体英文/中文措辞润色；
- `.jsonl` 增量摘录器的具体裁剪启发式（例如单条超长工具输出中间截断保留首尾）；
- `pi daemon status` 中展示 `last_dream_at` 与 `notes/` 文件计数的具体终端排版样式。

---

## 7. 验收标准（Acceptance Criteria）

1. **领域边界与依赖图干净通过**：
   - `crates/pi-daemon` 已移除，新增 `domains/daemon/kernel` (`pi-daemon-kernel`) 与 `domains/daemon` (`pi-daemon`)；
   - `domains/coding/Cargo.toml` 无任何 `pi-daemon*` 依赖，`domains/coding/src/daemon_host` 已迁入 `domains/daemon/src/host/`；
   - `cargo test -p pi --test dependency_graph` 通过（验证 `crates/*` 零 `pi-daemon` / `pi-daemon-kernel` 依赖，`pi-daemon-kernel` 零 `pi-coding` 依赖）。
2. **代码清晰度达标**：
   - 原五大原语与宿主按 `storage/`、`inbox/`、`timers/`、`memory/`、`permissions/`、`outbox/`、`runtime/`、`host/` 分目录就位，原全部 Daemon 单元/集成测试与 `pi-plugin-feishu` 模拟端到端测试 100% 通过。
3. **极简唤醒三件套与跨仓写笔记闭环**：
   - 首次启动 `DaemonSessionRunner` 自动生成 `0700`/`0600` 的 `<agent_dir>/daemon/home/{instructions.md, index.md, notes/}`（已有文件不覆盖）；
   - `instructions.md` 与全局只读 `SOUL.md`/`USER.md` 冻结在系统提示词前缀，Daemon 会话内不出现 `memory-hermes` 的 `memory` 工具；
   - 每次唤醒自动注入 `index.md`（超 4KB 安全截断）与 48h SQLite `reported` 账本 + `TaskCheckpoint`；
   - 会话调用 `checkpoint_save` 写入的进度便签在会话卸载后下次唤醒能准确出现在系统提示词中；
   - 即使会话通过 `workspace_enter` 以 `read_only` 进入某代码仓，对代码仓写文件仍被拦截，但对 `<agent_dir>/daemon/home/notes/*.md` 与 `index.md` 的读写自动放行；后台唤醒尝试写 `instructions.md` 被硬拦截。
4. **24h 空闲 Dreaming 与 0-Token 短路闭环**：
   - 满 24h 但期间无新非空 Daemon 会话时，Dreaming 轮询发起 **0 次** LLM 请求；
   - 期间有新 Daemon 会话完成且满 24h 空闲（或执行 `pi daemon dream`）时，自动回顾增量会话、清理过期 `task_checkpoints`、更新 `notes/*.md` 与 `index.md`，且不向 Outbox 发骚扰通知；
   - 当 `<agent_dir>/budget.json` 预算耗尽时，Dreaming 被 `pi-plugin-budget` 在 0 HTTP 请求处安全拦截并记录状态，不触发死循环重试。
