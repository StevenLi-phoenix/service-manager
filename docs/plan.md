# 迁移策略与分阶段计划

本文回答需求文档 §20 的第 12–14 项。现状见 [assessment.md](./assessment.md)，目标架构见 [architecture.md](./architecture.md)。

## 1. 迁移策略

按功能、按节点、按服务渐进替换（strangler），新旧并存，每一步都能单独回退：

1. **先观察，后管理。** 监控、事件、告警是零风险的增量：只读系统、只加进程，不碰现有服务。服务管理（改变谁监管服务）放在后面。
2. **告警先影子运行。** sm 的告警先只写本地日志，与现有链路（escalation journal、journal-gate、disk-watch、`warn@`、`health.sh`）对照至少 7 天，确认覆盖且噪音不更多，才接到 DSH 并退役旧链路。
3. **服务逐个从 AMS 搬到 launchd。** 低风险的先搬，烤肉 daemon 最后；每个服务一条可自动执行、可回退的切换流程。AMS 在最后一个服务搬走后才退役。
4. **Linux 的 Docker 管理最后做。** server 上现有的容器都属于 DSH，DSH 有自己的部署与续跑机制，sm 只观察；托管能力先用一个新的或简单的容器验证。

开工前提：mini 的"dsh-runtime → 单账号"迁移先收尾（`~/single-account-finish.sh` 由用户执行：把 AMS 启动器切到 `~/srv/.local/libexec/ams-fda-launcher/ams-fda-launcher` 并授予 FDA、卸载旧 LaunchDaemon、删除 dsh-runtime）。sm 在 Phase 4 之前不碰 AMS，该脚本照原计划执行即可；sm 之后为每个需要 FDA 的服务复用同一个启动器路径。

## 2. 现有组件的去向

| 现有组件 | 替代 | 阶段 | 退役条件 |
|---|---|---|---|
| AMS harness（mini） | 每服务一个 LaunchAgent + sm agent | 4 | harness 下已无服务 |
| `ams intake`（:18090）与各机 `warn` 的 URL | hub 的 `/escalate` 兼容入口；改 `~/.config/warn/url` | 3 | 所有发送端改指向 hub，intake 7 天无流量 |
| journal-gate（`ams watch journal`） | hub 告警规则 + DSH sink | 3 | 影子对照通过 |
| ams-watch（AMS 服务） | 健康检查、磁盘规则、`command` 源（烤肉/autocut 卡住的任务做成队列年龄指标） | 3 | 影子对照通过 |
| ams-watch（LaunchAgent） | `launchd` 观察源（chrome-cookie-proxy 等）、`tailscale` 源 | 3 | 同上；它现在还盯着过时的 `system/app.lishuyu.ams` |
| ams-log-rotate | agent 对 sm 托管服务的日志轮转 | 4 | AMS 退役 |
| service-ops（mini :18091） | 先查清用途；推断可由 sm 的操作 API 替代 | 4 | 用途确认后再定 |
| disk-watch（server 容器、mini 规则） | 磁盘告警规则 | 3 | 影子对照通过；server 上的容器属于 DSH 的 compose，删除走 DSH 的部署流程 |
| `warn@` OnFailure（phm） | `systemd` 观察源 | 3 | 影子对照通过后删 drop-in |
| `health.sh` / dsh-event-alert（server） | 保留 | — | DSH 自己的健康逻辑（感知回合、续跑），不在替换范围 |
| corectl（phm） | 保留；sm 用 `command` 源读它的状态 | — | — |
| UptimeFlare | 保留（外部视角）；可选经 `webhook` 源接入 | 6 | — |
| do-agent（phm，12 MB） | 与 sm 无关 | — | 可选移除，见待决事项 |
| `tcc-host` | 保留；sm 生成 allowlist 条目 | 4 | — |
| colima（mini，VM 空转 5 周） | 无（napcat 容器 5 周前已退出） | 任意时间 | 见待决事项 |
| openwrt-dsh-watch、focus-watch、displayservice-report | 不替换（它们是给 DSH 的应用级事件源）；可作为普通服务搬进 sm 托管 | 4 | — |

## 3. 分阶段计划

每个阶段结束时：改动在远端、CI 绿、验收标准逐条有命令输出或测试作证据，记进 `CHANGELOG.md` 和 `docs/evidence/`。

### Phase 0 — 仓库骨架与验证性实验（不碰生产）

做什么：

- Cargo 项目（单 crate `sm`，模块按 agent / hub / runtime / collect / store / api 分），release profile（`opt-level="z"`、LTO、strip、`panic="abort"`），GitHub Actions 出四个目标的产物与 `SHA256SUMS`。
- 实验（每个写一页结论 + 数字，放 `docs/evidence/`），全部在本机或一次性测试标签/容器上做：
  1. launchd：生成 plist 的 bootstrap / bootout / enable / disable / kill / `kickstart -k` 的实际信号与 `ExitTimeOut` 行为；`KeepAlive` 三种映射；launchd 写日志是否 `O_APPEND`、copytruncate 轮转后是否续写；kqueue `NOTE_EXIT`；`launchctl print`/`list` 单次耗时。
  2. FDA 继承：已授权的签名启动器 → `sm exec` → `execve` 的服务能否读受保护路径（先在本机用一个测试启动器验证，不动 mini）。
  3. 采集开销：macOS 与 Linux（CI runner）各跑一版系统采集，测每 tick CPU 时间与 RSS。
  4. Docker：在 CI runner 上验证事件流、256 条缓冲、对账补事件、cgroup 读取。
  5. 存储模拟：按 3 节点 × 150 列快进生成 30 天帧，量文件大小、写入量、查询延迟。
- 验收：
  - CI 产出 4 个目标，每个 ≤ 6 MB（实测数写进 evidence）。
  - 五个实验各有结论；FDA 继承有明确的"可以 / 不可以"和证据；若不可以，Phase 4 的方案在本阶段内改定。
  - 存储模拟的稳态大小与 [architecture.md §7.1](./architecture.md#71-指标按节点存帧) 的模型误差 ≤ 30%，否则修正模型与默认保留。

### Phase 1 — 节点指标与 hub 存储（只观察）

做什么：agent 的 `system` 源与能力清单、批次推送与 spool、本地 `sm status --local`；hub 的节点清单、帧存储与降采样、保留、`/v1/state`、`/v1/metrics/*`、在线/离线与新鲜度、`sm.node.*` 事件；部署 hub 到 server（systemd，用户 `sm`），agent 到三台节点（mini 是 LaunchAgent，Linux 是 systemd）。纯增量，不改任何现有组件。

验收：

- 三台节点都在 `/v1/state` 里，能力清单如实列出每台不可用的指标及原因（mini 无 `available_bytes`；server 无 GPU 利用率；phm 无温度）。
- `sm metrics mini node.memory.pressure --since 24h` 等查询可用；macOS 内存以 pressure、compressed、swap 速率表示，没有套用 Linux 语义。
- 停 hub 30 min 再启：三台节点的数据在查询里无缺口（spool 重放），重放不产生重复行。
- 停某个 agent：60 s 内出现 `sm.node.offline`；这段时间查询返回 `null`，不是 0。
- 资源实测写进 evidence：每个节点 agent 的空闲 RSS 与 CPU、hub RSS、每日存储增长，与 [architecture.md §15](./architecture.md#15-资源预算) 对照。

### Phase 2 — 信息源、健康检查、事件 API

做什么：`http`/`tcp`/`command` 检查、`launchd` 观察（mini 上未托管的作业，以及迁移前 AMS 托管服务的进程与端口）、`docker` 观察（server 的 DSH compose）、`systemd` 观察（phm）、`cert`、`caddy`、`tailscale`、`log` 源与门禁；事件存储、长轮询、SSE、过滤、410 缺口、保留。

验收：

- 一个测试服务失败 → 恰好一条 `sm.health.failed`，恢复 → 恰好一条 `sm.health.recovered`；阈值与启动宽限期按声明生效（自动化测试）。
- 消费者续传：读到 `seq = n` 后断开，期间产生 100 条事件，用 `after=n` 重连恰好收到这 100 条，无重无漏（自动化测试）。
- phm 作为只有信息源的节点上报证书到期；对现状跑一次能报出 `mail.lishuyu.app` 已于 2026-12-04 过期。
- 故障注入：让一个源 panic、一个源超时，其他源的数据与事件不中断，出错的源报 failing 并自动恢复。
- 服务数与源数的内存曲线：每增加 10 个检查 / 10 个观察对象，agent RSS 的增量在预算内。

### Phase 3 — 告警、sink、退役重复的告警链路

做什么：规则引擎与默认规则、滞回、静默、分组、ack、告警历史；sink：`log`（影子）、`dsh`、`notify` 兜底；hub 的 `/escalate` 兼容入口；mini agent 的 hub 看门狗。DSH 侧加 ingest 来源 `sm` 与订阅（经 DSH 自己的部署流程）；为兜底路径铸一个 audience 为 `notificationservice` 的窄权限 PAT。

验收：

- 影子运行 ≥ 7 天：现有链路的每条真实告警，sm 都有对应告警；sm 发出的通知条数不多于现有链路。对照表写进 evidence。
- 合成负载：CPU 满载 10 min 只触发一次、恢复一次，12 h 内不重复提醒；5 s 尖峰不触发。
- 重复注入同一事件不会多计数；静默期间告警记录为 `silenced`、不通知。
- 停掉一个 agent：触发节点离线告警，不发生任何迁移或重启动作。
- 停 hub 15 min：看门狗经 `notify` 兜底发出"hub 不可达"，恢复时发出恢复。
- 切换：warn 发送端改指向 hub、journal-gate 与 intake 停止（保留可重新启用 14 天）。

### Phase 4 — macOS 服务管理，把服务搬出 AMS

做什么：服务声明与 `sm apply`、plist 生成、`sm exec` 与 secret、`tcc-host` allowlist 生成、生命周期操作、日志查询/尾随/轮转、每服务指标、重启次数与退出码、发布目录式部署与回滚、操作策略（冷却、上限、排空前置条件）。迁移助手 `sm adopt ams <id>`：读 AMS 的 `service.toml` 生成 sm 声明（先给出 diff），`ams ctl stop` → `sm apply` → 健康门禁 → 失败自动 `sm remove` + `ams ctl start`。

顺序：一个测试服务 → orm-tile-cache、meme-wiki、openwrt-dsh-watch → asr、digest-llm（推理服务，`ProcessType=Standard`，验证 Metal 正常）、kaorou-potoken、bili-svc、autocut-worker → kaorou-api → kaorou-daemon（排空停止、`ExitTimeOut` 14400、不用 `kickstart -k`）。intake、journal-gate、ams-watch、ams-log-rotate 在 Phase 3 已被替代，直接退役；最后卸载 AMS 的 LaunchAgent，plist 改名存档。

验收：

- `kill -9` sm agent：所有服务继续运行，重启计数不变；agent 重启后状态自动对上。
- 在用户确认的时间窗重启 mini：所有服务由 launchd 带回，不依赖 sm；agent 起来后报告完整状态。
- 同一条 `sm restart <id>` 对 launchd 服务和（Phase 5 的）Docker 服务都可用。
- 每个服务的 footprint、CPU、磁盘 IO 可查；能力表里不可用的项（限额、网络 IO）在界面上显示为不可用。
- AMS harness 下 0 个服务并已卸载；mini 的管理面常驻内存比迁移前少 ≥ 200 MB（前后各测一次）。

### Phase 5 — Linux Docker 管理

做什么：Docker 运行时（声明策略、按 digest 部署、健康门禁、回滚、日志代理），compose 项目的观察归组。用一个新服务或 searxng 级别的简单容器验证托管；DSH 保持只观察。

验收：

- 部署一个健康检查必然失败的版本：自动回滚到上一个 digest，产生 `sm.deployment.failed` 与 `rolled_back`。
- 声明策略测试：privileged、宿主根目录 bind、host 网络、`seccomp=unconfined` 都被拒绝。
- dockerd 重启（测试机上）后，agent 重连并通过对账补出错过的 die/start 事件。

### Phase 6 — 界面、导出与分发

做什么：浏览器界面（§11 的页面）、可选 `/metrics` 导出、`sm upgrade`（下载并校验发布产物）、UptimeFlare 的 webhook 接入、完整基准套件。

验收：

- 界面每次操作在 100 ms 内有反馈（数据请求 p95 ≤ 200 ms，首屏资源 < 150 KB）。
- 基准报告覆盖需求 §18 的全部 12 项，数字写进 evidence。

### Phase 7（可选）— 更多节点

racknerd（只做信息源）、pi（aarch64 musl）、n8（唤醒时上报，NVIDIA 经 `nvidia-smi`）。Windows laptop 不在目标平台内，继续用 `warn` → `/escalate`。

## 4. 基准方法（需求 §18）

| 基准 | 方法 |
|---|---|
| 二进制大小 | CI 产物 stripped 大小，每个目标 |
| 启动延迟 | `hyperfine` 测 `sm agent --once`（采一帧即退出）；常驻启动测"进程启动 → 第一批推送"时间 |
| 空闲 RSS / CPU | 运行 1 h 后每 10 s 采样 `ps -o rss,time`，取稳态 RSS 与 CPU 时间斜率 |
| 系统采集开销 | agent 自身 `sm.agent.collect_seconds{collector}` 指标，取 p50/p99 |
| 服务监控开销 | 托管 N = 0、10、50 个测试服务（macOS 用 `sleep` 作业，Linux 用 busybox 容器），测 RSS 与每 tick CPU |
| 随服务数的内存 | 同上，拟合每服务增量 |
| 随源数的内存 | N = 0、10、50 个 HTTP 检查指向本地测试服务器 |
| 事件吞吐 | 批量 `POST /v1/ingest/events` 压测，测持续条/s 与 hub RSS |
| 指标存储增长 | Phase 0 快进模拟 + Phase 1 真实 7 天的每日增长 |
| 断网期间资源 | 停 hub 24 h，测 agent RSS 与 spool 大小曲线 |
| 事件缓冲期间资源 | 断网时注入事件洪峰，测 spool 上限与 `sm.data.gap` 行为 |
| 查询延迟 | 24 h / 7 d / 90 d 单序列查询 p50/p95 |

## 5. 规模估计

Rust 约 9–10k 行（含测试另计）：macOS 采集 ~1k、Linux 采集 ~0.6k、launchd 运行时 ~0.8k、Docker 运行时 ~0.8k、源与健康检查 ~1.2k、hub 存储 ~0.8k、事件与 API ~1.2k、告警 ~0.8k、CLI ~0.6k、agent/hub 协议与 spool ~0.6k；界面原生 JS ~1.5k。

## 待决事项

已按默认做法写进架构的取舍（不同意时改这里即可）：

| 事项 | 默认 | 理由 |
|---|---|---|
| hub 放哪 | server | 8 GB 内存、不面向公网、与 DSH 同机；mini 内存紧，phm 只有 1 GB 且是公网边缘。经 `svc:sm` 发布，以后挪机只改服务宿主 |
| DSH 的 compose 项目 | 只观察，不托管 | DSH 有自己的部署、热替换与续跑机制 |
| phm 的 core | 只观察 | 由 systemd + 自带 deployer/corectl 管理；phm 不装 Docker |
| mini 的登录设置 | 维持自动登录 + FileVault 关闭 | LaunchAgent 无人值守重启依赖它；sm 不引入特权 daemon |
| 新仓库 | `service-manager` 独立仓库；AMS 仓库在 Phase 4 完成后归档 | — |
| 自动修复 | sm 不自动修复；本地重启交给 launchd/Docker，其他修复由 DSH 或人经授权的操作 API 执行 | 需求 §12/§13 |

需要用户拍板的：

1. **审阅本计划，同意后开始 Phase 0。** Phase 0 只建仓库和做实验，不碰生产。
2. **DSH 的操作权限。** 默认给 DSH 只读 + 订阅；建议另给 `operate`（只含 restart）于 orm-tile-cache、openwrt-dsh-watch——与现在 ams-watch 允许自动重启的名单一致（现名单里的 disk-watch 已不在 mini 上运行）。选错的代价：给多了，一个被注入的 agent 能反复重启服务（受冷却与每日上限约束）；给少了，DSH 发现问题后只能找用户。
3. **停掉 mini 上的 colima。** napcat 两个容器 5 周前已退出（server 上有 `.retired-qq-20261205/`，推断 QQ 接入已退役），VM 空转约占 0.25 GB。可随时 `colima start` 恢复。默认：Phase 1 开始时停掉并禁用它的 LaunchAgent。
4. **mini 断电后自动开机**（`pmset -a autorestart 1`，需要用户本人 sudo 一次）。现在是 0：断电恢复后 mini 不会自己开机，所有服务都回不来。
5. **server 的 Docker 开 `live-restore`。** dockerd 升级或重启时容器不停；改 `daemon.json` 后需 reload dockerd。默认 Phase 5 开始前做，时间与 DSH 的维护窗口对齐。
6. **phm 的 do-agent**（DigitalOcean 监控，12 MB）。sm 上线后它的数据重复；默认保留，若要给 1 GB 主机省内存可以移除。
