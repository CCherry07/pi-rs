# `pi-plugin-feishu` 纯 Rust 原生飞书触点插件架构设计（Phase 2）

## 1. 背景与意图（Intent & Why）

Phase 1 已在 `pi-rs` 核心仓内交付了单主 Always-On 守护进程（`crates/pi-daemon`）、五大原语闭环（Durable Inbox、Global Timers & Bounded `follow_up`、Worktree 隔离与 48h 防唠叨记忆、Unattended Permissions & 0-Token 审批挂起、Durable Outbox & Silent Runs）、轻量 `pi attach` 控制台及领域中立的 `ChannelPlugin` / `ChannelPluginDriver`（Native ABI v45）。

Phase 2 的目标是在 `plugins/channels/pi-plugin-feishu` 落地首个生产级外部 IM 触点插件——**纯 Rust、单二进制、零 Node/`tmux` 依赖的原生飞书 `ChannelPlugin`**，将软件工程师手机/桌面端的飞书消息、话题群与交互卡片直接接入 `pi-daemon`，完整释放 Phase 1 的 0-Token 休眠审批、隔离 Worktree 编码与白名单群 `GuestOncall` 沙箱能力。

---

## 2. 目标、非目标与反目标（Goals, Non-Goals & Anti-Goals）

### Goals（本期必须达成）
- **纯出站 WebSocket 长连接**：通过 `POST /callback/ws/endpoint` + 无 `protoc` 依赖的 `pbbp2` 二进制帧编解码接入飞书（支持国内 `open.feishu.cn`、国际 `open.larksuite.com` 及自定义 mock URL），零公网 IP/域名/内网穿透。
- **官方推荐的流式卡片体验 + 自动降级**：默认采用飞书官方推荐的 **CardKit v1（JSON 2.0 `streaming_mode: true`）** 实现原生打字机进度卡片，运行结束/中断/报错时原位收口为终态卡片并显式关闭 `streaming_mode: false`；缺 `cardkit:card:write` 权限或显式配置时自动平滑降级为 `PATCH /im/v1/messages/:id`。
- **3 秒同步卡片审批与控制回调**：支持 `card.action.trigger` 回调处理审批卡片的 `[批准执行]`、`[拒绝]`、`[修改意见 Form]` 以及进度卡的 `[⏹ 中断]` 按钮，3 秒内同步返回 `{ toast, card }` 锁死终态；非 Owner 点击命中宿主 `receipt.ignored == true` 时仅弹警告 toast，不破坏原卡片。
- **精准线程路由（1A + 2A）**：私聊默认进主会话、回复引用消息/告警卡自动按 `root_id` 分叉独立会话；群聊顶层及话题楼内默认按 `bot_open_id` 校验 `@Bot`（可配置 `followUpWithoutMention`），统一 `reply_in_thread: true` 映射到 `ThreadKey(feishu, chat_id, root_id ?? message_id)`。
- **双向附件与多图支持**：
  - **入站（人 → Agent）**：支持单图（`image`）、富文本多图混排（`post`）与文件（`file`）下载到 `0700` 暂存目录，图片经 `pi-media` 注入 `SessionInput.images` 供多模态模型直看，Owner 文件附件提供只读路径；
  - **出站（Agent → 人）**：扩展 `OutboundDelivery.attachments` 与 `OutboxSendTool`，带严格路径防外泄围栏；图片上传后直接内嵌进回复卡片 `img` 组件，文件上传后在同话题紧随补发 `file` 消息。
- **话题上下文回溯**：实现 `ChannelPlugin::read_thread_context` 供会话内标准工具 `channel_thread_context` 读取飞书话题前文。
- **离线 100% 确定性 CI 验证**：内置本地 Mock Feishu Open Platform Server（`axum` + `tokio-tungstenite`），无网覆盖全部协议与业务闭环。

### Non-Goals（本期不做）
- **HTTP Webhook 回调入口与 Cipher AES 解密**：已选定纯出站长连接方案，不做公网 HTTP Webhook 监听与验签/解密。
- **飞书应用商店（ISV）多租户分发**：严格坚持单主企业自建应用模型（1 个 `pi-daemon` 实例对应 1 个独立自建应用 `App ID`）。
- **合并转发消息（`merge_forward`）递归抓取与表情包（`emoticon`）下载**：飞书资源接口对两类消息不支持（返回 `234043`），首版跳过并给出清晰文本提示。
- **OS 开机自启托管（`launchd` / `systemd`）**：留待后续独立打包与运维迭代。

### Anti-Goals（红线）
- **绝不向核心 crate 渗透任何飞书逻辑**：`crates/pi-core`、`crates/pi-plugin`、`crates/pi-daemon` 必须保持 100% 厂商中立，仅允许领域中立的通用契约扩展。
- **绝不在 3 秒 WS ACK 链路上阻塞等待 LLM 或慢速大文件下载**：超时触发飞书重推与 `200340` 卡片报错视为缺陷。
- **绝不将图片/文件二进制或 base64 存入 SQLite `state.db`**：只存 `0700` 本地暂存文件路径引用。
- **绝不放任 CardKit `streaming_mode: true` 泄露未关闭**：正常结束、审批挂起、用户中断、运行报错四条退出路径均必须兜底关闭流式态。
- **绝不允许 `GuestOncall` 或 Prompt 注入诱导外泄宿主机敏感文件**：访客模式硬禁出站本地文件上传，Owner 模式严格校验规范化路径白名单与敏感路径黑名单。
- **绝不在日志、SQLite 或错误信息中打印 `app_secret` 或 `tenant_access_token`**。

---

## 3. 方案比选（Approaches Considered）

### 3.1 总体实现形态
| 方案 | 核心做法 | 优势 | 劣势 / 代价 |
| --- | --- | --- | --- |
| **方案 C（选定）：纯 Rust 原生 `plugins/channels/pi-plugin-feishu`（复用 `botmux` MIT 卡片/交互经验）** | 在主仓新增 first-party 触点 crate（默认 `rlib` 随 `pi` 单二进制装配，同时支持 `#[pi_plugin::channel]` 编译为外部 `cdylib`），复用工作区已有的 `reqwest` + `tokio-tungstenite` + `rustls` | 单二进制零 Node/`tmux` 依赖；与 `pi-daemon` 五大原语和 `pi daemon reload` 100% 原生契合；长期维护成本最低 | 需自行封装 ~300 行 `pbbp2` 二进制帧与 WS 状态机 |
| 方案 A：直接用 Node 版 `botmux` 包裹 `pi-cli` | 保持 `botmux` 的 PTY/`tmux` 进程桥接 | 零开发即可聊天 | 彻底绕开 `pi-daemon` 五大原语、0-Token 休眠审批、托管 Worktree 与 `GuestOncall` 沙箱 |
| 方案 B：抽 `@larksuiteoapi/node-sdk` 做薄 Node Sidecar 桥接 `pi-daemon` | 独立 Node 进程收飞书 WS，通过自定义双向 IPC 桥接 `pi-daemon` | 省掉 ~150 行 `pbbp2` 编解码 | 双常驻进程运维复杂，双向出站卡片与 3 秒同步回调桥接协议本身工作量并不省 |

### 3.2 传输层接入方式
- **方案 1（选定，飞书官方推荐）：纯出站 WebSocket 长连接** — 企业自建应用免公网 IP/域名/内网穿透，内置通道加密与鉴权，事件与卡片回调走同一条连接。
- 方案 2：WebSocket + 可选 HTTP Webhook 双模式 — 增加公网暴露面与 AES-256-CBC/签名配置复杂度，已排除。

### 3.3 飞书流式卡片策略
- **CardKit v1 默认 + 自动降级 `PATCH`（选定，对齐飞书开放平台 AI 机器人官方推荐）** — `CardKit v1`（`schema: "2.0"`, `streaming_mode: true`, 300ms 局部元素更新）规避了旧版 `PATCH /im/v1/messages` 单条消息 5 QPS 硬限与每次全量重传 30KB JSON 的瓶颈；同时在缺 `cardkit:card:write` 权限或 `cardMode: "patch"` 时自动无缝退回 1s 节流 `PATCH`，消除权限阻塞风险。

---

## 4. 整体架构与数据流

```text
飞书开放平台 (open.feishu.cn / open.larksuite.com)
  │  ▲
  │  │ 1. WSS pbbp2 (method=0 ping/pong; method=1 event & card.action.trigger; ≤3s ACK)
  │  │ 2. HTTPS REST (tenant_access_token / bot info / CardKit v1 / im messages & resources)
  ▼  │
┌─────────────────────────────────────────────────────────────────────────────┐
│              plugins/channels/pi-plugin-feishu (ChannelPlugin)              │
│  auth.rs ─▶ ws_proto.rs + ws_client.rs ─▶ inbound.rs ─▶ attachments.rs      │
│  thread_context.rs ◀── outbound.rs + cards.rs (CardKit v1 / PATCH fallback) │
└──────────────┬────────────────────────────────────────────────▲─────────────┘
               │ InboundEnvelope (admit ≤ ms)                   │ deliver() & update_live_progress()
               ▼                                                │
┌───────────────────────────────────────────────────────────────┴─────────────┐
│                      crates/pi-daemon (领域中立宿主)                         │
│  DurableInbox (24h dedupe / 6位配对核销+回执 / Owner & GuestOncall 准入)     │
│  DaemonEngine (live_events_tx ──[300ms 节流桥]──▶ ChannelPluginDriver)       │
│  DurableOutbox (attachments_json / Quiet Hours / 48h 防唠叨 / 退避重试)       │
└──────────────┬────────────────────────────────────────────────▲─────────────┘
               │ InboxClaim + 本地附件路径                       │ DaemonLiveEvent + OutboxSendTool
               ▼                                                │
┌───────────────────────────────────────────────────────────────┴─────────────┐
│            domains/coding (CodingDaemonSessionRunner + pi-media)            │
│  图片经 pi-media → SessionInput.images; 托管 Worktree; GuestOncall 沙箱      │
└─────────────────────────────────────────────────────────────────────────────┘
```

---

## 5. 详细模块设计

### 5.1 Crate 结构与依赖边界

```text
plugins/channels/pi-plugin-feishu/
├── Cargo.toml               # rlib; 可选 feature "native" 导出 #[pi_plugin::channel] cdylib
└── src/
    ├── lib.rs               # FeishuChannelPlugin (impl ChannelPlugin), FeishuOptions
    ├── auth.rs              # TenantTokenCache + bot_open_id 探测
    ├── ws_proto.rs          # 无 protoc pbbp2.Frame / Header 编解码 + 多帧分片重组
    ├── ws_client.rs         # /callback/ws/endpoint 握手 + WSS 循环 + ping/pong + 3s ACK + 僵死重连
    ├── inbound.rs           # im.message.receive_v1 (1A+2A 路由、去重、/stop /adopt) & card.action.trigger
    ├── attachments.rs       # 入站资源下载落盘 (0700) + 7天 GC + 出站 im/v1/images & im/v1/files 上传
    ├── cards.rs             # Schema 2.0 卡片构建 (流式进度卡 / 终态回复卡 / 审批+修改Form卡 / 长文分片)
    ├── outbound.rs          # CardKit v1 主路径 + PATCH 自动降级 + 错误码 Retryable/Permanent 映射
    └── thread_context.rs    # GET /im/v1/messages 话题/私聊历史回溯
```

- **依赖约束**：`plugins/channels/pi-plugin-feishu/Cargo.toml` 仅依赖 `pi-plugin`（`features = ["channel"]`）、`reqwest`（开启 `multipart` + `json` + `rustls-no-provider`）、`tokio-tungstenite`（`rustls-tls-native-roots` / 复用工作区 `rustls`）、`serde`/`serde_json`/`tokio`/`futures`/`thiserror`/`uuid`/`schemars`。在 `apps/pi-cli` 装配进 `ChannelDiscoveryConfig`，确保 `crates/pi/tests/dependency_graph.rs` 全绿。

### 5.2 鉴权与身份探测（`auth.rs`）
- `TenantTokenCache`：调 `POST <base_url>/open-apis/auth/v3/tenant_access_token/internal` 获取 `tenant_access_token` 及 `expire`（通常 7200s），使用 `tokio::sync::RwLock` + 单飞锁在到期前 **5 分钟**提前刷新；任一 REST 调用返回 HTTP `401` 或飞书业务码 `99991663` / `99991668` 时立即失效并单次重刷重试。
- `BotIdentity`：连接初始化时调用 `GET <base_url>/open-apis/bot/v3/info` 缓存自身 `bot_open_id`（`ou_xxx`），用于准确判定群消息 `mentions[]` 是否真正 `@` 了本机器人。
- 域名解析：`domain = "feishu"` → `https://open.feishu.cn`；`"lark"` → `https://open.larksuite.com`；以 `http://` 或 `https://` 开头直接作为自定义 `base_url`（便于本地 Mock Server 测试与企业内网代理）。

### 5.3 WebSocket 长连接与 `pbbp2` 协议（`ws_proto.rs` & `ws_client.rs`）
- **端点握手**：`POST <base_url>/callback/ws/endpoint`（JSON body `{"AppID": ..., "AppSecret": ...}`，header `locale: zh`），解析返回的动态 `URL` 与 `ClientConfig`（`ReconnectCount`、`ReconnectInterval`、`ReconnectNonce`、`PingInterval`）。
- **`pbbp2` 编解码（零 `protoc` 依赖）**：手写标准 Protobuf v3 wire 编解码覆盖 `Header { key = 1, value = 2 }` 与 `Frame { seq_id = 1 (uint64), log_id = 2 (uint64), service = 3 (int32), method = 4 (int32), headers = 5 (repeated Header), payload_encoding = 6 (string), payload_type = 7 (string), payload = 8 (bytes), log_id_new = 9 (string) }`。
- **控制帧（`method = 0`）与僵死连接检测**：
  - 定时按 `PingInterval` 发送 `type = "ping"` 控制帧；收到 `pong` 时解析 payload 中的最新 `ClientConfig` 并刷新 `last_pong_at`；
  - 任一时刻超过 `2 × PingInterval` 未收到服务端响应（如 Mac 休眠或网络切换造成的半开 TCP 僵死连接），主动关闭旧连接，按 `ReconnectInterval + jitter` 退避并**重新调用 `/callback/ws/endpoint` 申请新 WSS URL** 建连（绝不复用过期 URL）。
- **数据帧（`method = 1`）与 3 秒 ACK 红线**：
  - 依据 `headers` 中的 `message_id`、`sum`、`seq` 完成多帧分片缓存重组（带 TTL 过期清理防内存泄漏）；
  - 显式检查 `type` header，分别派发 **`"event"`**（事件订阅）与 **`"card"`**（卡片回传交互，规避社区 SDK 漏分发导致 `200340` 的经典缺陷）；
  - 处理完毕后构造响应 `Frame`（回填原 `seq_id`/`log_id`/`service`/`method`/`headers` 并附加 `biz_rt` 耗时毫秒），payload 为 JSON `{"code": 200, "data": "<base64_json>"}`（卡片回调时 `data` 承载 `{ toast, card }`），确保整个收帧到 ACK 耗时远低于 **3 秒**。
- **优雅重载**：`start(runtime, cancel)` 监听 `cancel.wait()`，触发时发送 WebSocket Close 帧并排空正在进行中的短回调协程，确保 `ChannelPluginDriver::swap_generation` 切换前后严格维持单连接不与新代抢事件。

### 5.4 入站事件映射与路由策略（`inbound.rs`）
1. **`im.message.receive_v1`**：
   - **过滤非机器人消息与重复事件**：忽略 `sender.sender_type == "app"`（防自回环）；`dedupe_key = header.event_id`；`external_message_id = message.message_id`；`sender = ChannelPrincipal::new(sender.sender_id.open_id)`（`is_verified_owner` 始终置 `false`，完全交由宿主 `PairingService` 权威裁决）。
   - **1A 私聊路由（`chat_type == "p2p"`）**：
     - 顶层普通消息 → `ThreadKey::new("feishu", chat_id)`；
     - 显式回复/引用某条历史消息或告警卡（`message.root_id` 非空）→ `ThreadKey::thread("feishu", chat_id, root_id)`，自动隔离出独立会话与 Worktree。
   - **2A 群聊路由（`chat_type == "group"`）**：
     - 校验 `message.mentions` 是否包含缓存的 `bot_open_id`；未 `@Bot` 且（未开启 `followUpWithoutMention` 或 `root_id` 不在机器人活跃话题集合中）时直接静默忽略；
     - 路由键：`ThreadKey::thread("feishu", chat_id, root_id.unwrap_or(message_id))`。
   - **内容解析与快捷控制**：
     - `text`：剔除 `mentions` 对应的 `@_user_N` 占位符并 trim；
     - `post`：递归提取各段文字与所有 `tag == "img"` 的 `image_key`；
     - `image` / `file`：提取 `image_key` / `file_key` + `file_name` 交由 `attachments.rs`；
     - 快捷控制指令：`/stop` → `InboundKind::Control { action: ControlAction::Interrupt }`；`/adopt <session_id>` → `InboundKind::Control { action: ControlAction::AdoptSession { session_id } }`；6 位纯数字配对码照常作为 `InboundKind::Prompt` 交由宿主 `DurableInbox::admit` 核销。
2. **`card.action.trigger`**：
   - 严格要求按钮 `action.value` 为结构化 JSON Object：
     - 审批操作：`{"kind":"approval","approval_id":"...","decision":"approve"|"reject"|"revise"}`；当 `decision == "revise"` 时从 `action.form_value["revise_instruction"]` 读取用户填写的修改指令（为空则直接同步返回警告 toast 不入队）；
     - 进度中断：`{"kind":"interrupt","channel_id":"feishu","conversation_id":"...","thread_id":...}` → 构造 `InboundKind::Control { action: ControlAction::Interrupt }`。
   - 调用 `runtime.admit(envelope).await` 后根据 `InboxReceipt` 立刻在 3 秒内同步构造卡片响应：
     - `receipt.ignored == true`（非 Owner 点击或非法状态）→ 返回 `{ "toast": { "type": "warning", "content": "仅 Owner 可操作该按钮" } }` 且**不返回 `card` 字段**（保留原卡片给 Owner 操作）；
     - `receipt.deduplicated == true` → 返回 `{ "toast": { "type": "info", "content": "已提交处理，请稍候" } }`；
     - 正常入队 → 返回 `{ "toast": { "type": "success", ... }, "card": { "type": "raw", "data": <终态锁定卡片 JSON 2.0> } }`，立即移除/禁用审批按钮防重复点击。

### 5.5 卡片渲染与流式更新（`cards.rs` & `outbound.rs`）
- **活跃进度卡状态表**：插件内维护 `Mutex<HashMap<ThreadKey, ActiveProgressCard>>`（因 `pi-daemon` 严格保证单 `ThreadKey` 至多 1 个活跃 Run）。
- **CardKit v1 主路径（`cardMode = "auto" | "cardkit"`）**：
  1. 首次收到 `update_live_progress(target, snapshot)`：调用 `POST /open-apis/cardkit/v1/cards` 创建 `schema: "2.0"`、`update_multi: true`、`streaming_mode: true` 的卡片实体（含固定 `element_id`: `"progress_status"` 与 `"assistant_body"`，底栏带 `[⏹ 中断]` 按钮），拿到 `card_id` 后通过 `POST /im/v1/messages/:reply_to/reply`（`reply_in_thread: true`）或 `POST /im/v1/messages?receive_id_type=chat_id` 发送 `msg_type: "interactive"`, `content: {"type":"card","data":{"card_id": card_id}}`。
  2. 运行中刷新：每次调用严格递增 `sequence += 1` + 新 `uuid`，调用 `PUT /open-apis/cardkit/v1/cards/:card_id/elements/:element_id/content` 仅局部更新变动元素（受宿主 300ms 节流控制，远低于平台 50 QPS 限制）。
  3. 终态收口（`deliver(DirectReply)` 到达，或 `RunProgressStage::{Completed, Failed, Interrupted, AwaitingApproval}`）：
     - 若为 `deliver(DirectReply)` 且该 `ThreadKey` 存在活跃进度卡：直接用最终 Markdown 正文（及内嵌的出站 `img_key` 图片）调用 `PUT /open-apis/cardkit/v1/cards/:card_id` 整卡替换为无中断按钮的终态卡片，并在 `finally` 兜底调用 `PATCH /open-apis/cardkit/v1/cards/:card_id/settings` 关闭 `streaming_mode: false`；
     - 若为 `AwaitingApproval`：更新进度卡状态为「⏸ 等待审批」并关闭 `streaming_mode: false`，同时另发独立的 Schema 2.0 审批交互卡片（包含 `[批准执行]`、`[拒绝]` 按钮及内嵌 `form` 容器的修改意见输入框 + 提交按钮）；
     - 超过 ~28KB 的超长 Markdown 回复自动按段落切分为首卡 + 同话题后续卡片（`reply_in_thread: true`）。
- **自动降级兜底（`PATCH /im/v1/messages/:message_id`）**：
  - 当 `cardMode == "auto"` 且 `POST /cardkit/v1/cards` 返回权限缺失码（如缺少 `cardkit:card:write`），自动记录一次诊断告警并无缝切换至 `PATCH` 模式（按 1s 节流全量更新 `update_multi: true` 交互卡片，终态同样原位 PATCH 替换）。
- **限流与错误映射**：HTTP `429` 或飞书限频码（`99991400` / `230020`）映射为 `ChannelDeliveryError::Retryable { retry_after_ms }` 交由 `DurableOutbox` 持久化退避重试；无权限/会话不存在/无效消息 ID（如 `230002`、`230011`）映射为 `ChannelDeliveryError::Permanent`。

### 5.6 双向附件与多图设计（`attachments.rs` + 宿主安全围栏）
1. **入站（人 → Agent）**：
   - 下载接口：`GET /open-apis/im/v1/messages/:message_id/resources/:file_key?type=image|file`（复用 `im:message:readonly` 权限）。
   - **3 秒 ACK 保护**：无附件直接同步 `admit()` + 回 ACK；含附件时给 **1.2 秒**快路径预算并发下载到 `<agent_dir>/daemon/attachments/feishu/<message_id>/`（`0700` 目录、`0600` 文件）；若超过 1.2s 仍未下完，先立即回 `pbbp2` ACK 避免飞书超时重推，由有界后台协程下完后调用 `runtime.admit()`。
   - **限额与清理**：单图 ≤ 10MB、单文件 ≤ 20MB、单条消息最多 8 个附件；不支持类型（表情包 / 合并转发 `234043`）跳过并在消息文本内附可读说明；启动及每日空闲维护自动清理超过 7 天的暂存附件。
   - **多模态喂入（`domains/coding/src/daemon_host/mod.rs`）**：将本地 `image/*` 附件经 `pi-media` 校验缩放后装入 `SessionInput` 的 `images: Option<Vec<ImageContent>>` 直接送给多模态模型；非图片文件仅对 `Owner` 提供暂存只读路径（`GuestOncall` 仅放行图片看图，屏蔽非图片文件落盘读取）。
2. **出站（Agent → 人）**：
   - **契约与存储扩展**：
     - `crates/pi-plugin/src/channel/types.rs`：新增 `OutboundAttachmentKind { Image, File }`、`OutboundAttachment { name, path, mime_type, kind }`，在 `OutboundDelivery` 增加 `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub attachments: Vec<OutboundAttachment>`；
     - `crates/pi-daemon/src/tools.rs`：`OutboxAttachmentRef` 增加可选 `path: Option<String>`；
     - `crates/pi-daemon/src/store.rs`：`outbox_items` 表增加 `attachments_json TEXT NOT NULL DEFAULT '[]'`（兼容旧库自动迁移）。
   - **宿主安全围栏（强制在 `OutboxSendTool` / `DurableOutbox` 入口校验）**：
     - `GuestOncall` 会话硬拒绝任何带 `path` 的出站附件；
     - `Owner` 会话对 `path` 执行 `fs::canonicalize`：仅允许位于**当前绑定工作区/托管 Worktree 根目录、`<agent_dir>/daemon/attachments/`、或系统临时目录**内的非空普通文件；显式黑名单拦截 `~/.ssh`、`~/.aws`、`~/.pi/agent/{auth.json,mcp-auth.json,channels.json,daemon/state.db}` 及 `.env*`；
     - 严格对齐飞书上限：单图 ≤ **10 MB**、单文件 ≤ **30 MB**、单条消息最多 8 个附件。
   - **飞书上传与发送**：
     - 图片：`POST /open-apis/im/v1/images`（`multipart/form-data`, `image_type=message`）换 `image_key` → 直接作为 `img` 元素内嵌至同一张回答卡片正文下方；
     - 文件：`POST /open-apis/im/v1/files`（`multipart/form-data`, `file_type=stream`）换 `file_key` → 主卡片发出后在同话题（`reply_in_thread: true`）紧随补发 `msg_type: "file"` 消息。

### 5.7 宿主侧极小配套改动（全领域中立）
1. **流式进度节流桥**（`crates/pi-daemon/src/engine.rs`）：后台任务订阅已有的 `state.live_events_tx`，按 `ThreadKey` 聚合并以可配置间隔（默认 **300ms**）投影为 `RunProgressView` 调 `ChannelPluginDriver::update_live_progress`；在 `RunFinished` / `ApprovalRequested` 时立即 flush 终态，确保插件执行收口与关闭 `streaming_mode`。同时将当前触发 Claim 的 `external_message_id` 填进 `LiveProgressTarget.external_message_id` 以便首张进度卡精准回复进原话题。
2. **配对成功自动回执**（`crates/pi-daemon/src/engine.rs`）：`NotifyingInboxSink::admit` 检测到 `AdmitOutcome::Paired` 时，自动向 `DurableOutbox` 写入一条 `DirectReply` 确认消息（告知用户配对成功及常用指令 `/stop`、`/adopt`），解决发完 6 位配对码无反馈的问题。
3. **配置读取与热重载**（`apps/pi-cli/src/commands/daemon.rs`）：在 `ChannelDiscoveryConfig::build_factories` 中读取 `0600` 的 `<agent_dir>/channels.json`（及环境变量 `FEISHU_APP_ID` / `FEISHU_APP_SECRET` / `FEISHU_DOMAIN` 兜底）装配 `FeishuChannelPlugin`，随 `pi daemon reload` 原子切换新代。

---

## 6. 配置形态与飞书开发者后台最小清单

### 6.1 `<agent_dir>/channels.json`（强制 `0600` 权限）
```json
{
  "feishu": {
    "enabled": true,
    "domain": "feishu",
    "appId": "cli_xxxxxxxxxxxx",
    "appSecretEnv": "FEISHU_APP_SECRET",
    "cardMode": "auto",
    "followUpWithoutMention": false,
    "throttleMs": 300,
    "maxInboundImageBytes": 10485760,
    "maxInboundFileBytes": 20971520
  }
}
```
*(若未提供 `appSecretEnv`，兼容在 `0600` 文件内直接配置 `appSecret`；若 `channels.json` 权限过宽如组/其他用户可读，则直接拒绝加载报 `InvalidInput`。)*

### 6.2 飞书开放平台自建应用配置清单（一次性配齐，共 7 项权限）
1. 创建**企业自建应用** → 开启「机器人」能力；
2. 事件订阅与卡片回调均选择 **「使用长连接接收事件」**：
   - 订阅事件：`im.message.receive_v1`
   - 订阅回调：`card.action.trigger`
3. 开通权限（共 7 项）：
   - `im:message`
   - `im:message:send_as_bot`
   - `im:message.p2p_msg:readonly`
   - `im:message.group_at_msg:readonly`
   - `im:message:readonly`
   - `im:resource`（出站传图 / 传文件）
   - `cardkit:card:write`（CardKit v1 流式打字机；若暂未开通自动降级 `PATCH`）
4. 部署约定：1 个常驻 `pi-daemon` 实例对应 1 个独立 `App ID`（避免飞书长连接集群随机投递导致跨机抢消息）；本地配对执行 `pi daemon pair feishu` 后，在飞书私聊向机器人发送 6 位配对码即可完成 Owner 绑定。

---

## 7. 留给实现者自行决定的工程细节（Left to the Builder）
- `pbbp2` wire codec 的内部辅助类型组织与单元测试样例字节构造；
- Schema 2.0 卡片具体的 Markdown 排版样式、色条主题色映射（`DirectReply` / `Urgent` / `ApprovalRequest` / `Digest` / `Progress`）及 >28KB 段落切分算法；
- 宿主 300ms 进度节流桥在 `DaemonEngine` 内部的 channel/timer 调度结构；
- `outbox_items` 表新增 `attachments_json` 列的 SQLite `SCHEMA_VERSION` 迁移细节；
- 纯图片无配文消息是否默认启用短防抖（如 1.5s）以合并紧随其后的文字说明（可通过 `FeishuOptions` 暴露开关）。

---

## 8. 验收标准（Acceptance Criteria）

通过内置离线 **Mock Feishu Open Platform Server**（`axum` + `tokio-tungstenite` 监听 `127.0.0.1:0`）完成以下 9 项确定性端到端回归，再做真机冒烟验证：
1. **长连接协议闭环**：握手 `/callback/ws/endpoint`、定期 `ping`/`pong` 保活、多帧 `pbbp2` 分片重组、`2 × PingInterval` 僵死检测触发重新握手、事件与 `CARD` 帧 3 秒内回 ACK。
2. **6 位配对码闭环**：未配对用户私聊发普通消息被静默丢弃；发送 `pi daemon pair feishu` 生成的 6 位码后绑定为 Owner 并自动收到飞书配对成功确认卡片。
3. **1A + 2A 线程路由**：私聊顶层消息共用主会话、带 `root_id` 回复自动隔离新会话；群聊未 `@Bot` 静默忽略，`@Bot`（按 `bot_open_id` 校验）自动 `reply_in_thread: true` 建话题会话；白名单 Oncall 群非 Owner 触发 `GuestOncall` 受限沙箱。
4. **CardKit v1 流式卡片 + 终态收口**：运行期间通过 300ms 节流桥按严格递增 `sequence` 局部更新进度与正文，结束后原位替换为终态卡片并调用 `PATCH /cards/:id/settings` 关闭 `streaming_mode: false`；中断/报错路径同样必关 `streaming_mode`。
5. **自动降级 `PATCH` 模式**：Mock Server 对 `POST /cardkit/v1/cards` 返回权限不足时，无缝降级为 `PATCH /im/v1/messages/:id` 完成进度更新与终态收口。
6. **审批卡片 3 秒同步回包**：触发写操作后推送带 `[批准]`、`[拒绝]` 与「修改意见」Form 的独立卡片；非 Owner 点击同步返回警告 toast 且不修改原卡片；Owner 点击批准/拒绝/提交修改意见在 3 秒内同步锁死卡片终态并唤醒会话继续执行。
7. **入站单图 / `post` 多图 / 文件附件**：单图与多图 `post` 并发下载到 `0700` 暂存目录，经 `pi-media` 注入 `SessionInput.images` 传入多模态模型请求体（SQLite `state.db` 不存图片二进制）；慢速下载超过 1.2s 先回 ACK 不触发重推；`GuestOncall` 仅放行图片看图。
8. **出站传图 / 传文件与安全围栏**：`outbox_send` 传工作区图片调 `POST /im/v1/images` 并内嵌进卡片 `img` 组件；传文件调 `POST /im/v1/files` 并在同话题补发 `file` 消息；尝试外泄 `~/.ssh` / `auth.json` 或在 `GuestOncall` 传文件被硬拒绝。
9. **话题上下文与原子热重载**：`channel_thread_context` 调 `GET /im/v1/messages` 返回飞书话题前文；`pi daemon reload` 排空关闭旧 WS 后建立新 WS，配置非法时回滚保留旧连接不断。
