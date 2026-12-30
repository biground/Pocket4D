<div align="center">

<img src="./crates/app/assets/p4d-icon-512.png" width="88" height="88" alt="Pocket4D">

<h1>哆啦A梦的四次元口袋 · Pocket4D</h1>

<p><strong>四次元口袋里，总有刚好趁手的工具。</strong></p>

<p>原生 Rust + GPUI 开放式多 Harness 桌面平台（原 SchrodingerBox）。<br>在一个工作区里并行驱动不同 Coding Agent，统一委派、审批与结果回收。</p>

<p>
  <a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.17"><img alt="Latest Release · v0.1.17" src="https://img.shields.io/badge/Release-v0.1.17-0D9488?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.17/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/tree/v0.1.17/third_party/gpui-pre"><img alt="GPUI 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.17/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
  <a href="./LICENSE"><img alt="License · MITNC-1.0" src="https://img.shields.io/badge/License-MITNC--1.0-0F766E?style=flat-square"></a>
</p>

<p>
  <strong>简体中文</strong> · <a href="./README.en.md">English</a> · <a href="./CHANGELOG.md">更新日志</a>
</p>

<p>
  <a href="#核心能力">核心能力</a> ·
  <a href="#架构">架构</a> ·
  <a href="#安装">安装</a> ·
  <a href="#从源码构建">从源码构建</a> ·
  <a href="#路线图">路线图</a>
</p>

</div>

<p align="center">
  <img src="./docs/assets/hero-showcase.png" alt="Pocket4D 多引擎并行委派树、一体式磁吸输入坞与跨主机协同桌面界面预览" width="100%">
</p>

---

Pocket4D（哆啦A梦的四次元口袋，`p4d`）是多引擎桌面工作台，通过各引擎的官方 CLI 协议调度 Coding Agent，不拦截或改写 Harness 发往模型服务的请求。每条会话可独立选择引擎，共用会话树、子会话委派、人工审批与本地索引。

| Harness | 接入协议 | 适配器 | 状态 |
| --- | --- | --- | --- |
| **Codex** | `app-server` | [`codex.rs`](./crates/core/src/harness/codex.rs) | 首批内置 |
| **Antigravity**（`agy`） | `ACP` | [`agy.rs`](./crates/core/src/harness/agy.rs) | 首批内置 |
| **Pi** | `RPC` | [`pi.rs`](./crates/core/src/harness/pi.rs) | 首批内置 |
| **更多主流 Harness** | 开放适配层 | [`crates/core/src/harness`](./crates/core/src/harness) | 持续接入中（见[路线图](#路线图)） |

## 核心能力

- **跨引擎原地无缝接力** — 遇到限流卡可一键切至备用引擎重试，也可在对话中途原地切换 Codex / Pi / Agy 并保留旧引擎原生会话随时切回；侧栏以「一链一行」展示接力链路，顶部标签页原地换标。
- **并行委派、跨会话通信与无超时 Watch** — 子会话可继续派发任务，侧栏展示完整委派层级，Git worktree 可隔离并发改动；支持同级与跨工作区主会话间通过 `thread send` 互通协作（仅禁子会话主动向父/祖先发消息、自发与只读审阅外发）。持久化 [Watch](./crates/core/src/watch) 移除墙钟超时限制并补齐三引擎全部异常终态结算，主监督在侧栏拥有独立的「监听中」状态；三引擎「从此处分叉」统一截断边界，不再泄漏后续消息。
- **系统级定时任务、多引擎回退与 CLI CRUD** — 基于 Windows Task Scheduler、macOS `launchd` 与 Linux `systemd` / `crontab`（[`crates/core/src/schedule`](./crates/core/src/schedule)），应用关闭或系统重启后仍可按计划独立触发；支持多引擎回退链（按触发条件自动切备用引擎/模型/思考档位）、极简自适应创建/编辑弹窗（含保存确认防误操作守卫与回执归因）以及完整的 `p4d-cli schedule` 命令行 CRUD（`create` / `update` / `delete` / `list` / `status` / `trigger` / `sync`）；侧栏提供「定时任务」独立分区，正常运行静默、失败态强提示。
- **桌面原生待办与通知直达** — 窗口失焦时弹出系统原生通知，任务栏实时显示待办角标计数；点击 `p4d-notify://` 通知即可直达对应主机、会话或审批卡片。
- **桌面布局与置顶排序** — 设置窗口默认大小为 1200×800，可拖动边缘调整；置顶主会话保持固定顺序，支持侧栏手动拖拽重排并持久化。侧栏运行摘要与悬停提示各限一行，工具卡保留完整命令。
- **统一输入坞、原位 Skill 胶囊与全量思考档位** — 切换引擎与模型、按模型实际能力展示并透传 Pi 与 Antigravity（`agy`）支持的全部思考档位（含 `xhigh` / `max` / `ultra` 等），新会话初始权限模式在首轮进程启动前即刻生效；Antigravity（`agy`）支持按模型族独立规则目录隔离（`~/.p4d-rules/gemini` + 原生 `additionalDirectories` / `--add-dir`，跨族切换自动重建干净原生会话且零 `systemPrompt` 改动）。输入框内置原位原子 `InlineToken` 玉青 Skill 胶囊（配 Zap 闪电图标，不再抽离附件栏，防双空格、不破 Undo，按三引擎原位展开并在用户气泡同源高亮）；支持编辑排队消息或拖入其他会话引用上下文，只有批注时也可按 `Enter` 提交，按 `Ctrl+Enter`（macOS 用 `Cmd+Enter`）可跳过队列立即发送或向运行中的任务追加纠偏指令（Steer）。
- **[输入框智能预测](#输入框智能预测)** — 采用 `dsh-predict` 风格超轻旁路单轮调用在空闲主会话预测下一句指令（零工具、关闭思考、绝不向主会话注入 `[SB1]` 或拿历史输入充当假灰字）；可在「设置 → 引擎与模板」自由指定 Harness（自动优先 Pi / Pi / Codex / agy）与模型，并在「诊断 → 用量统计」独立列账查看预测 Token 与费用。
- **右栏会话媒体库与全局草稿纸** — 「审阅」「文件」「会话」「草稿纸」四个标签常驻右栏；会话媒体库通过非阻塞异步探测自动隐藏缺失本机媒体文件，图片缩略图采用原比例 `scale-down`（480 px Lanczos3，绝不放大）配明暗透明棋盘格、整卡点击调用系统默认应用打开并保留内置灯箱小图标，顶部路径单行截断且占位态紧凑；草稿纸可跨会话保存和复用正文与附件，调入草稿前若输入框已有内容可先另存再替换。
- **聊天文件定位** — 点击聊天中的本地路径或 `file:///` 链接，右栏会展开「文件」并高亮目标，不再自动启动系统默认程序。即使 `dist/` 被 Git 忽略，也能定位其中的 `.apk` 等构建产物。工作区外的文件仅提供手动定位或打开操作。
- **引用、批注、固定事实与侧栏解释** — 选中正文或嵌套表格内容即可稳定弹出悬浮批注浮条完成引用、批注、一键固定为「固定事实」（已固定事实支持原地编辑并于下一轮同步生效），或用 `/btw` 在独立的只读会话中追问。侧栏对话不写入主会话历史，可按需将结论引用回主会话。
- **对话区右侧「同高实景回溯」** — 对话区右侧提示词导航支持悬停零延迟进入实景回溯，配备对话区隐形右侧 1/3 宽度宽容退场区、单击锁定、`↩` 原处书签与 `Esc` 秒回，并按「正文 → Skill → 批注 → 附件名」智能兜底摘要，彻底消除「（无文本提问）」。
- **纯 Rust 富媒体与中英混排真 LaTeX 公式渲染** — 零 WebView 原生渲染体系：真 LaTeX 行内/块级公式在保留 STIX Two Math 2x HiDPI `RenderImage` 纯 ASCII 零开销快路径（128 条 LRU 与 GPU 纹理回收）的同时，复用 `latex-rust` SVG + `resvg` 系统 CJK 字体实现中文 CJK 公式原生混合渲染；完整支持 Mermaid 中文架构图（含灯箱放大与源码切换）、SVG 矢量块、GitHub Callouts、脚注防吞解析、Diff 语义着色与窄视口表格横向滚动防截断，并保持与流式输出、选区复制和批注定位兼容。
- **本地检索与用量账本** — 内置 SQLite FTS5 全文索引，覆盖用户消息与助手最终回复；本地用量账本按时间窗口汇总 Token 与估算费用，支持导出 CSV。
- **额度面板与消耗预测** — 480 px 图标化额度浮层统一展示 Antigravity 与 Codex 窗口卡片，带 2 px 时间基线刻度、按当前速率计算的耗尽倒计时或重置余量、本地费用反推，以及单行上下文、费用与真实活动流窗口 TPS 遥测；会话回收或重启后持久化保留最后采样与快照。
- **后台看门狗巡检** — 默认以非终结停滞提醒方式自动发现长时间无进展的会话，并可调用模型二次复核；正在等待人工审批的会话不会计入超时。
- **远程访问与一键自建中继** — 在「设置 → 远程访问」中共享本机、连接远程主机或配置 MCP 网关。提供 [`scripts/install-relay.sh`](./scripts/install-relay.sh) 与 [`Dockerfile`](./crates/relay/Dockerfile) / [`docker-compose.yml`](./crates/relay/docker-compose.yml) 一键自建中继方案，通过 `p4d-relay link` 生成 `p4d-relay://` 链接并在桌面设置页一键粘贴导入；桌面端消费 `p4dpair2:` 分权限配对码支持经 Relay 隧道与直连 mTLS 异步远端握手、`issuer_fp` 证书固定与 `grant_digest` 常量时间核验、本地事务写库与信任同步及无 `ListThreads` 权限时的独立在线探测，完整兼容旧版 `p4dpair1:` 与双桌面互配；基于 SQLite Schema v25（`allow_all_workspaces`），开启全工作区授权的远程配对可动态自动纳入新建工作区（新工作区以 `INSERT OR IGNORE` 自动共享且不覆盖显式关闭），已配对设备的权限也可随时在线调整并立即生效。
- **Android 客户端 v2** — 扫描桌面端二维码或粘贴 `p4dpair2:`（兼容旧版 `sbpair2:` / `wbpair2:`）配对码，即可查看流式输出、发送消息和处理审批。前台服务维持后台连接，点击完成或审批通知可直达会话。
- **Android 主题与会话列表** — 深色哑光石墨与浅色暖纸两套主题沿用桌面配色。首页默认只列主会话，在会话内展开「子会话」抽屉可查看委派层级、筛选「待处理」或查看当前工作区的「定时与自动」任务。
- **Android 文件预览与下载** — 经[桌面端授权](#远程访问)后，可在应用内预览并下载图片、PDF、文本（含代码和 Markdown）及 HTML 文件。HTML 在禁用脚本和网络访问的沙箱中显示。
- **外部 MCP 网关** — 通过 Streamable HTTP 接入 ChatGPT Dot、Claude Desktop、Cursor、n8n 等客户端。支持 MCP Events 的客户端可订阅消息、任务完成和待审批事件，无需轮询。
- **远端会话与文件** — 在侧栏点击远端工作区旁的 `+` 新建会话，实时查看输出、停止当前任务或调整该会话的模型与思考强度；左侧栏主机 Tab 自动隐藏手机端与不可控入站客户端（设置页保留完整管理）。右栏可在授权目录内只读浏览文件、预览内容并查看已确认的变更。
- **会话上下文注入与超长会话优化** — 本地会话默认关闭，点击输入框底部用量条最右侧的「超长会话优化」即可为当前会话开启。统一 Codex / Pi / Agy 三引擎上下文注入与真原生压缩，提供 Antigravity 1x 额度保护、两阶段投递回执、跨引擎接力恢复、「固定事实 / 凭证指引」主动审批卡、选区悬浮批注浮条一键固定与已固定事实原地编辑下一轮同步生效、同一事件时间线去重取最新、宿主委派双路由与 Codex 严格只读审阅隔离、Live 凭证扫描脱敏及极简三入口上下文 UI；点击 `?` 可查看当前阈值并进入设置。
- **长运行资源治理** — 桌面端限制视口外 Markdown 实体缓存，并将已完工的工具大载荷卸载至匿名临时文件；空闲子委派会话可自动提前回收，Antigravity 后台任务、双队列出队与跨轮执行计划均结合原生状态校验，避免长时间运行下的内存滞留与假运行积压。
- **安全的应用内更新** — 启动时可自动检查新版本，下载安装包后强制对照发布清单校验 SHA-256。

## 架构

[GPUI 桌面端](./crates/app)与[核心运行时](./crates/core)运行在同一原生进程中。[Harness 适配层](./crates/core/src/harness)将各引擎的原生协议映射为统一的会话命令与事件流，接入新 Harness 时可直接复用现有的会话树、输入坞与审批界面。

```mermaid
flowchart LR
    subgraph Local["本地进程"]
        UI["p4d · GPUI"] <-->|"UiCommand / CoreEvent"| Core["CoreRuntime"]
    end

    CLI["p4d-cli"] <-->|"本地控制管道"| Core
    MCP["MCP 客户端"] <-->|"Streamable HTTP"| Core
    Core <--> DB[("SQLite · FTS5")]

    subgraph Adapters["Harness 适配层"]
        A["统一适配层"]
        A <-->|"app-server"| Codex["Codex"]
        A <-->|"ACP"| Agy["Antigravity"]
        A <-->|"RPC"| Pi["Pi"]
        A -.-> More["更多 Harness"]
    end
    Core <--> A

    subgraph Mesh["多主机协同"]
        Peer["对端主机或 Android 设备"]
        Relay["p4d-relay"]
    end
    Core <-->|"直连 · mTLS 1.3"| Peer
    Core <-->|"WSS 加密帧"| Relay
    Relay <--> Peer

    classDef core fill:#0f766e,stroke:#14b8a6,color:#ffffff,stroke-width:2px
    classDef future stroke-dasharray: 4 4
    class Core core
    class More future
```

托管会话通过 [`p4d-cli`](./crates/cli) 访问本地控制接口，完成子会话委派、状态读取、Watch 注册与定时任务管理。

配对设备可经局域网、Tailscale 或自定义公网地址直连，也可通过独立部署的 [`p4d-relay`](./crates/relay) 中转（详见[自建中继部署指南](./docs/selfhost-relay.md)）。首次配对使用 `sb-pair/1` 握手，后续通信使用双向认证的 TLS 1.3（mTLS）。中转服务仅通过 WSS 转发加密帧。

[Android 客户端](./mobile/android)使用 Jetpack Compose，通过 JNI 调用 Rust 通信库 [`p4d-mobile-peer-client`](./mobile/peer-client)，复用桌面端的配对与会话协议。流式对话以 60 fps 为渲染目标。

## 安装

> **v0.1.17 亮点**：重构会话媒体库卡片视觉与交互，支持原比例 `scale-down` 不放大、480 px Lanczos3 缩略图、明暗透明棋盘格、整卡点击系统默认应用打开、内置灯箱小图标与单行路径截断（WO-171）；新增 LaTeX 中文 CJK 公式原生混合渲染（复用 `latex-rust` SVG + `resvg` 系统 CJK 字体，纯 ASCII 公式零开销快路径不变，WO-172）；输入框上线原位原子 `InlineToken` 玉青 Skill 胶囊，配 Zap 闪电图标、不再抽离附件栏、防双空格不破 Undo、三引擎原位展开与用户气泡同源高亮（WO-173）；对话区右侧升级为「同高实景回溯」并配隐形右侧 1/3 宽度宽容退出、零延迟进入、单击锁定 + `↩` 原处书签 + `Esc` 秒回及按正文→Skill→批注→附件名智能兜底（WO-174）；Antigravity（`agy`）落地按模型族独立规则目录隔离（`~/.p4d-rules/gemini` + 原生 `additionalDirectories` / `--add-dir`，跨族切换自动重建干净原生会话且零 `systemPrompt` 改动，WO-175）；「必留」全面升级为「固定事实」，固定按钮从消息底部迁入选区悬浮批注浮条且已固定事实原地编辑后下一轮同步生效（WO-176）；远程配对升级至 Schema v25（`allow_all_workspaces`），完全动态自动纳入新建工作区（`INSERT OR IGNORE` 自动共享不覆盖显式关闭）并支持已配对设备权限随时在线调整立即生效（WO-177）。从旧版 SchrodingerBox（`v0.1.11` 及更早版本）原地升级时，桌面端与 Android 端仍会自动保留并平滑迁移本地 SQLite 数据库（`~/.sb` → `~/.p4d`）、Ed25519 设备身份、配对主机与偏好设置。

| 平台 | [v0.1.17 预构建包](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.17) | 安装方式 |
| --- | --- | --- |
| Windows x64 | [安装程序](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-windows-x64-v0.1.17-setup.exe) · [便携包](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-windows-x64-v0.1.17.zip) | 运行安装程序，或完整解压便携包。 |
| Ubuntu / Debian x64 | [Debian 包](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d_0.1.17_amd64.deb) | `sudo apt install ./p4d_0.1.17_amd64.deb` |
| Linux x64 | [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-linux-x64-v0.1.17.tar.gz) | 解压后在目录内运行 `./install.sh`。 |
| macOS · Apple Silicon (arm64) | [App ZIP](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-macos-arm64-v0.1.17.zip) · [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-macos-arm64-v0.1.17.tar.gz) | 解压 ZIP，将 `Pocket4D.app` 拖入「应用程序」。命令行工具和便携版请下载 tar.gz。 |
| Android · ARM64 | [APK 安装包](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-android-arm64-v0.1.17.apk) | 下载 APK 直接安装（兼容旧版 `applicationId` 原地升级），或在本地运行 [`./scripts/build-android.ps1`](./scripts/build-android.ps1) 构建。 |

下载后可用 [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/SHA256SUMS.txt) 校验文件完整性。

若 macOS 拦截未签名的应用，确认下载来源并校验文件后，可执行以下命令。

```sh
xattr -dr com.apple.quarantine /Applications/Pocket4D.app
```

### 快速开始

1. 在本机安装并登录至少一个受支持的引擎 CLI（`codex`、`agy` 或 `pi`）。
2. 启动 Pocket4D（`p4d`），点击 **添加工作区**，选择本地项目目录。
3. 在 **新建会话** 旁的菜单中选择目标 Harness，即可开始并行协作。

### 输入框智能预测

在 **设置 → 外观与动效 → 输入框** 或 **设置 → 引擎与模板** 中可按需开启「输入框下一句预测」（默认关闭）。该能力采用 `dsh-predict` 风格超轻旁路单轮调用，仅在空闲主会话中摘要近期上下文生成下一句建议：无工具、关闭思考、20 秒硬超时，并带 64 条 60 秒 LRU 缓存，输入、提交、切换会话或按 `Esc` 立即取消；不再向主会话注入 `[SB1]` 提示词后缀，也不再用历史输入充当假灰字（灰字仅展示真实模型预测，历史输入请使用 `↑` / `↓` 浏览；旧会话历史中残留的 `[SB1]` 标记仍会自动清洗）。

- **自由指定引擎与模型** — 在 **设置 → 引擎与模板** 可自由指定预测所用的 Harness（`自动（优先 Pi）` / `Pi` / `Codex` / `agy`），并通过可搜索下拉或自定义输入绑定任意轻量模型。
- **独立用量列账** — 预测产生的 Token 与费用写入独立的 `composer_prediction_usage` 表，并在 **设置 → 诊断 → 用量统计** 单独列账展示，不与主会话账单混淆。
- **切换、接受与撤回** — 有多个候选时，点击 `1/3 ›` 或按 `Alt+[`、`Alt+]` 前后切换；模型候选按会话缓存，输入一半再全部删除可立即恢复本轮预测。按 `Tab` 接受灰字，按一次 `Ctrl+Z` 撤回整次补全；输入法组词与 `@`、`/` 菜单优先；按 `Esc` 隐藏当前轮预测直至下一轮对话。

### 远程访问

在 **设置 → 远程访问** 中，按用途选择标签页。

- **共享本机** — 可选择自建加密中转、同一 Wi-Fi、Tailscale 或自定义公网地址。自建中转支持使用 [`scripts/install-relay.sh`](./scripts/install-relay.sh) 或 Docker Compose 一键部署，通过 `p4d-relay link` 输出 `p4d-relay://` 链接并在设置页一键粘贴导入（也可复制 AI 部署 Prompt）。新配对默认开启全工作区动态授权（`allow_all_workspaces`），自动纳入后续新建工作区（新建工作区通过 `INSERT OR IGNORE` 自动共享且不覆盖显式关闭）并开放全部引擎、模型与基础操作；生成配对码前可限定范围，配对后也可随时在线调整已配对设备权限并立即生效。设备访问总开关同时控制直连与中继。
- **读取文件原件** — 此权限（`allow_read_file_bytes`）独立授权，默认关闭。要在 Android 上读取原件，请在「共享本机」中启用「限制访问范围」，展开细粒度权限，勾选「读取文件原件」。传输仅限授权工作区，每块最多 192 KiB，单个文件上限 16 MiB，并校验 SHA-256。
- **远程主机** — 在另一台桌面设备上粘贴 `p4dpair2:` 配对码，核对权限摘要后确认连接。桌面端内置零依赖二维码生成器，供手机扫码。新版桌面端生成 `p4dpair2:` 和 `p4dpair1:`，仍完全兼容旧版 `sbpair2:`、`sbpair1:`、`wbpair2:` 和 `wbpair1:`。
- **MCP 网关** — 网关默认关闭。启用后，将本机地址（默认 `http://127.0.0.1:41235/mcp`）和 Bearer Token 填入客户端。页面提供通用 MCP 配置和 ChatGPT Dot 订阅 Prompt。云端客户端可通过 Tailscale Funnel 访问公开的 HTTPS 端点。

网关通过 MCP Events（SEP-3415）向订阅方推送事件。HTTPS 回调采用 Standard Webhooks 的 HMAC-SHA256 签名，并对目标地址执行 SSRF 检查。默认的 `external_reply` 模式将回复写回原会话，不会启动本地引擎或再次触发 `p4d.message.created`，避免循环回复。

## 从源码构建

构建环境需提前安装 Git 与 rustup，[工具链配置](./rust-toolchain.toml)固定为 Rust `1.100.0`。Windows 需安装 MSVC C++ 生成工具与 Windows SDK；Ubuntu 可在仓库根目录执行 [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh) 检查系统依赖。

```sh
git clone https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox

# 仅构建桌面端
cargo build --release --bin p4d

# 同时构建桌面端、CLI 与中继（产物位于 target/release/）
cargo build --release --workspace --bins --locked
```

macOS 在完成全量构建后，可运行 [`bash scripts/package-macos.sh --arch arm64`](./scripts/package-macos.sh) 生成 `Pocket4D.app` 应用包。

Android 客户端支持 Android 9 及以上的 ARM64 设备。在 Windows 上准备好 JDK 17、Android SDK 35、NDK 和 Rust 的 `aarch64-linux-android` 目标后，运行 [`./scripts/build-android.ps1`](./scripts/build-android.ps1) 可生成调试 APK。

### 命令与环境变量

- **可执行文件**：`p4d`、`p4d-cli`、`p4d-relay`（Windows 对应 `p4d.exe`、`p4d-cli.exe`、`p4d-relay.exe`）
- **会话控制变量**：`P4D_CLI_PATH`、`P4D_CONTROL_PIPE`、`P4D_SESSION_TOKEN`、`P4D_PARENT_PID`（读取时向后兼容旧版 `SB_*` 与 `WORKBENCH_*`）
- **用户数据目录**：`~/.p4d/` 与平台数据目录 `p4d/`（首次启动时自动从旧版平滑迁移，保留 `peer_identity/`、SQLite/WAL、附件与配置）

## 路线图

- **多 Harness 生态** — 在 Codex、Antigravity 与 Pi 之外，计划陆续接入更多主流 Coding Agent Harness，候选包括 Claude Code、Gemini CLI、OpenCode、Cursor 与 Aider。
- **Diff 审查与提交** — 在内置 Diff 视图中直接完成代码审阅与 Git 提交。
- **批量并行监听** — 提供 `watch-all`，统一追踪并汇总一组并行子任务。
- **跨 Harness 深度上下文摘要交接** — 在已落地的原地跨引擎接力之上，进一步支持在不同引擎间自动提炼并传递最高 16 KiB 的结构化上下文。
- **轻量 IM 控制通道** — 在已落地的桌面原生待办通知之上，继续接入轻量 IM 控制通道。

---

详细版本记录见 [CHANGELOG.md](./CHANGELOG.md)。本项目采用 [MIT + NO CLAUDE License（MITNC-1.0）](./LICENSE)。除第 2 条定义的排除方外，个人和组织可依照许可条款使用、修改、分发和销售本项目。
