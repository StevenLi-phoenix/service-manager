# 切换计划与分阶段实现

本文回答需求文档 §20 的第 12–14 项。现状见 [assessment.md](./assessment.md)，目标架构见 [architecture.md](./architecture.md)。

## 1. 策略：一次切换

用户定的迁移方式是**直接切换**：在一个时间窗里把 mini 从 AMS 整体切到 service-manager，出问题现场修，但要尽量不需要现场修。因此：

- **切换前做到行为对齐。** AMS、两份 ams-watch、intake、journal-gate、service-ops 在 mini 上做的每一件事，都在 service-manager 里有对应物或明确退役，并在切换前逐条验证（§2）。
- **切换前完整预演。** hub 和四个节点的 controller 先以只读方式上线（纯增量，不影响 AMS 和任何服务），告警只写本地日志，跑 24–48 h；切换脚本先在 mini 上用替身服务（测试标签）完整走一遍，包括回退。
- **切换由脚本执行、逐个过健康门禁。** 某个服务过不了门禁，就单独退回 AMS，其余继续切；现场修只针对这一个服务。
- **AMS 切换后即停用，代码保留 14 天。** 切换完成时 AMS 全部停止、LaunchAgent 卸载，14 天内不再运行，也不和 service-manager 并行。AMS 的代码、plist、声明、secret、tcc-host 启动器、allowlist 与它的 FDA 授权原样留在磁盘上，`service-manager cutover-from-ams --rollback` 可一键恢复。
- **service-manager 自己是 TCC/FDA 宿主。** 安装时给 `~/srv/bin/service-manager` 授一次 FDA，服务全部继承；升级不需要重新授权（[architecture.md §2.3](./architecture.md#23-tccfdaservice-manager-自己是授权宿主仅-macos)）。tcc-host 启动器在切换后退役。

mini 上的"dsh-runtime → 单账号"迁移由另一个会话进行：AMS 在切换前仍需要一个有 FDA 的 tcc-host 启动器，`~/single-account-finish.sh` 对 AMS 启动器的处理只需撑到切换为止。

## 2. 行为对齐清单

切换后由 service-manager 托管的 11 个服务：asr、autocut-worker、bili-svc、digest-llm、kaorou-api、kaorou-cookies、kaorou-daemon、kaorou-potoken、meme-wiki、openwrt-dsh-watch、orm-tile-cache。退役的 5 个：intake、journal-gate、ams-watch、ams-log-rotate、service-ops。

| 现在谁做 | 做什么 | 切换后 | 切换前怎么验证 |
|---|---|---|---|
| AMS harness | 拉起 11 个业务服务：argv、workdir、env、secret、FDA | 每服务一个 LaunchAgent，直接拉起 `service-manager launch <id>`，服务作为它的子进程继承 FDA | `service-manager import-ams` 转换全部声明并给出 diff；在暂存目录生成全部 plist 并 `plutil -lint`；`service-manager launch <id> --print` 展示解析后的 argv、env 名和 secret 名（不显示值）；`service-manager doctor` 显示 FDA 已授予 |
| AMS secret store | `~/srv/.ams/secrets/<id>/<NAME>` | 逐个文件复制到 service-manager 的 secret 目录（0600，值不经过任何输出） | `service-manager secret check <id>`：每个声明的名字都有值 |
| AMS 重启策略 | `always`，退避 5–600 s，最多 20 次后放弃并升级 | `KeepAlive`，`ThrottleInterval` 取原 `backoff_s`；launchd 不放弃，改由"崩溃循环"告警报告 | 预演时让替身服务连续崩溃，确认告警一次、launchd 持续拉起 |
| AMS 停止 | SIGTERM + 超时（bili-svc 330 s、kaorou-daemon 14400 s） | `ExitTimeOut` + `launch` 的 `stop_timeout_s`（到时 SIGKILL 整个子进程组）；重启走 `launchctl kill SIGTERM` | Phase 0 已实测（[evidence/phase0-launchd.md](./evidence/phase0-launchd.md)）；预演时对 bili-svc 的替身验证 330 s 超时 |
| AMS 健康探测 | http 检查，`start_period` | `http` 健康检查，同 URL，`start_grace_s` = 原 `start_period_s` | 预演期 24–48 h 内与 `ams ctl status` 的健康结论一致 |
| AMS 日志 | 全部汇入 `~/srv/logs/ams.err.log`，按严重度升级 | 每服务 `~/srv/logs/<id>/{stdout,stderr}.log`；`log` 源分级 + LogGate → `log.error` | 用 mini 上真实的 escalation journal（8,982 条 + 上一代）离线重放 LogGate，输出与 journal-gate 历史逐条对得上 |
| ams-log-rotate | 每 6 h、128 MiB × 3 copytruncate | controller 轮转每服务日志 | Phase 0 实测 launchd 日志在截断后续写 |
| journal-gate → DSH | 新出现 / 复发 / 抖动的原因推给 DSH（`host.ams.finding`） | 告警规则 + `dsh` sink（kind `service-manager.*`） | 预演期 `log` sink 的输出与 journal-gate 同期推送对照 |
| intake :18090 | 收 phm、mini、n8、laptop 的 `warn` | hub 的 `/escalate`（同载荷）→ `external.warn` 事件 | 预演期从 phm 发一条测试 warn 到 hub |
| ams-watch（AMS 服务） | 不健康时自动重启 orm-tile-cache、openwrt-dsh-watch；重复告警；陈旧 escalation；磁盘 < 15 GiB 或 < 5%（MiniSSD、`~/srv`）；烤肉 / autocut 卡住的任务 | 不自动重启：只产生 `health.failed` 事件，修复以后由 DSH 做；LogGate；告警的重复提醒策略；磁盘规则用同样阈值；`command` 源把队列年龄做成指标 + 阈值规则（移植 `watch.py` 的判定） | 预演期两边结论对照 |
| ams-watch（LaunchAgent） | chrome-cookie-proxy 观察 + kickstart；tcc-host 日志；Tailscale Services 广播 | `launchd` 观察源 + socket 检查，异常只发事件；Tailscale Services 缺失发 `node.tailscale_service_missing` | 预演期对照；它对已过时的 `system/app.lishuyu.ams` 与已退役 dsh-events 的观察不迁移 |
| service-ops（DSH 操作 mini 服务的入口） | status / logs / restart / deploy，后端是 `ams ctl` 和 AMS 日志 | 退役。DSH 改用 `service-manager` CLI（DSH 容器里放一份静态二进制，token 带 `read`、`events`、`logs` 和对 service-ops 现有 allowlist 里那些服务的 `operate`/`deploy`） | 预演时 DSH 用 CLI 对替身服务做一遍 status / logs / restart / deploy |
| openwrt-dsh-watch 的 `ams escalate` | 写进 journal（没有读者） | 去掉这次调用 | — |
| AMS 的 LaunchAgent `app.lishuyu.ams`、tcc-host 启动器 | 拉起 harness；持有 FDA | 卸载，plist 与启动器存档 14 天 | — |

## 3. 分阶段计划

每个阶段结束时：改动在远端、CI 绿、验收标准逐条有命令输出或测试作证据，记进 `CHANGELOG.md`（带 hh:mm）和 `docs/evidence/`。

### Phase 0 — 仓库骨架与验证性实验

做什么：

- Cargo 项目（单 crate，模块按 controller / hub / runtime / collect / store / api / cli 分），release profile（`opt-level="z"`、LTO、strip、`panic="abort"`），GitHub Actions 出四个目标的产物与 `SHA256SUMS`。macOS 产物在本机用钥匙串里的 Developer ID（`88U7V98QAC`）签名，固定 identifier `app.lishuyu.service-manager`、hardened runtime。
- 实验（每个写一页结论 + 数字，放 `docs/evidence/`）：
  1. launchd：用测试标签实测 bootstrap / bootout / enable / disable / `kill` / `kickstart -k` 的实际信号、`ExitTimeOut`、`KeepAlive` 三种映射；日志文件截断后是否续写；kqueue `NOTE_EXIT`；`launchctl print` / `list` 单次耗时。
  2. TCC：把签名后的二进制装到 mini 的 `~/srv/bin/service-manager`，用户在系统设置里给它授 FDA（这就是生产用的那一次授权）。用测试 LaunchAgent 跑 `service-manager launch probe`，确认子进程能读 MiniSSD 上的一个文件；原子替换为新版本（同身份签名）后仍能读；杀掉 `launch` 进程，确认 launchd 清掉子进程、不留孤儿；测 `launch` 的 footprint。只加测试标签，不碰现有服务。
  3. 采集开销：macOS、Linux（CI runner）、OpenWrt（N1 本机）各测每 tick 的 CPU 时间与 RSS。
  4. Docker：在 CI runner 上验证事件流、256 条缓冲、对账补事件、cgroup 读取；在 openwrt 上临时启动 dockerd（data-root 指向 USB 盘的临时目录），量 dockerd + containerd 的常驻内存，测完停掉。
  5. 存储：按 4 节点 × 150 列快进生成 30 天的帧，在 openwrt 的 USB 盘上量文件大小、写入量和查询延迟。
- 验收：
  - CI 产出 4 个目标，每个 ≤ 6 MB（实测数写进 evidence）。
  - 实验 2 给出"子进程继承 FDA：是 / 否"和"升级后授权仍在：是 / 否"，各附证据；任一为否，本阶段内改定方案。
  - 存储实测与 [architecture.md §7.1](./architecture.md#71-指标按节点存帧) 的模型误差 ≤ 30%，openwrt 上 24 h 单序列查询 p95 ≤ 300 ms；否则修正模型、默认保留或分辨率选择。
  - 实验 4 给出 openwrt 上用 Docker 还是加 procd 运行时的结论。

### Phase 1 — 做齐切换所需的一切，并预演

做什么：

- controller：系统采集（macOS、Linux、OpenWrt）、能力清单与 TCC 授权检测、批次推送与 spool、launchd 运行时（plist 生成、生命周期、状态观察、日志轮转、每服务指标）、`service-manager launch` 与 secret；源：`http`、`tcp`、`command`、`log`（LogGate）、`launchd` 观察、`docker` 观察、`systemd`、`procd`、`cert`、`caddy`、`tailscale`。
- hub：节点清单、帧存储与降采样、保留、事件存储与长轮询 / SSE / 410 缺口、告警规则与静默 / 分组 / ack、sink（`log`、`dsh`、`notify`）、`/escalate`、查询与操作端点（幂等键、排空前置条件）、token 与权限范围。
- CLI（全部命令带 `--json`；`events --follow --after`；`doctor`）、`import-ams`、`cutover-from-ams`（含 `--dry-run`、`--rollback`）。
- DSH 侧：改用 `service-manager` CLI 代替 service-ops（deepseek-harness fork 里的改动，切换前合入并构建好镜像）。
- 上线（纯增量）：hub 部署到 openwrt（procd，数据在 USB 盘），controller 部署到 mini、server、phm、openwrt，只读运行；tailnet ACL 加一条放行各节点 → openwrt 的 hub 端口；DSH 侧配 ingest 来源 `service-manager` 与订阅；铸一个 audience 为 `notificationservice` 的窄权限 PAT 给 `notify` 兜底。
- 预演：只读运行 24–48 h（sink 只写日志），按 §2 逐条对照；在 mini 上用替身服务把 `cutover-from-ams` 与 `--rollback` 完整走一遍。

验收：

- 四个节点都在 `service-manager state` 里，能力清单如实列出各自不可用的指标及原因（mini 无 `available_bytes`；server 无 GPU 利用率；phm、openwrt 无温度或 GPU 的项）；macOS 内存以 pressure、compressed、swap 速率表示；mini 报告 FDA 已授予。
- 停 hub 30 min 再启：各节点数据无缺口，重放不产生重复行；停某个 controller：60 s 内出现 `node.offline`，这段时间查询返回 `null` 而不是 0。
- 健康失败 / 恢复各恰好一条事件；`events --follow --after n` 断线续传，恰好收到期间的事件，无重无漏（自动化测试）。
- 一个源 panic、一个源超时，其他源不中断；phm 的证书源报出 `mail.lishuyu.app` 已过期（2026-12-04）。
- 合成负载：CPU 满载 10 min 只告警一次、恢复一次，12 h 内不重复提醒；5 s 尖峰不触发；重复注入同一事件不多计数。
- 停 openwrt 上的 hub 15 min：phm 的看门狗经 `notify` 发出"hub 不可达"与恢复。
- §2 的每一行"切换前怎么验证"都有证据；替身服务的切换与回退各成功一次。
- 资源实测：每个节点 controller 的空闲 RSS 与 CPU、hub 的 RSS、每日存储增长，对照 [architecture.md §15](./architecture.md#15-资源预算)。

### 切换（一个时间窗，mini）

`service-manager cutover-from-ams` 按顺序执行，每步自动校验，失败即停在可回退的状态：

1. 前置检查（任一不通过就不开始）：`service-manager doctor` 显示 FDA 已授予；hub 与四个 controller 正常；DSH 来源 token 与订阅可用（发一条测试事件得到 202）；`notify` 兜底凭据可用；DSH 侧 CLI 改动的镜像已构建；11 个服务的 plist 已暂存并校验；secret 齐全；kaorou-daemon 没有在跑的任务。
2. 给 mini 加 30 min 维护静默；停 service-ops（DSH 在窗口期内不能操作 mini 服务）。
3. 逐个切换：`ams ctl stop <id>` → 等退出 → `launchctl bootstrap` → 健康门禁（宽限期 + 连续 3 次成功）。顺序：orm-tile-cache、meme-wiki、openwrt-dsh-watch、kaorou-cookies、kaorou-potoken、digest-llm、asr、bili-svc、autocut-worker、kaorou-api、kaorou-daemon。某个服务过不了门禁：`bootout` 它、`ams ctl start` 它退回 AMS，继续下一个，结束时列出待现场修的服务。
4. 告警链路：phm、mini 的 `warn` URL 改指 hub（n8、laptop 在线就改，不在线时它们的 spool 保留 7 天，上线后补改）；停 journal-gate、ams-watch、ams-log-rotate、intake。
5. 卸载 AMS 的 LaunchAgent 与 LaunchAgent 版 ams-watch，plist 改名存档；部署 DSH 侧的 CLI 改动。
6. 收尾校验：11 个服务在 launchd 下运行且健康；`kill -9` controller 后服务不受影响、重启计数不变；从 phm 发一条测试 warn，DSH 收到对应告警；DSH 用 CLI 查询 mini 服务成功；hub 看到四个节点。

预计 15–30 min，另加 kaorou-daemon 排空所需时间。

验收：

- 11 个服务全部在 launchd 下运行且健康，AMS harness 已卸载。
- `kill -9` controller：服务继续运行，重启计数不变；controller 重启后状态自动对上。
- 在用户确认的时间窗重启 mini：所有服务由 launchd 带回，不依赖 service-manager controller。
- mini 的管理面常驻内存比切换前少 ≥ 200 MB（前后各测一次）。
- 14 天后无回退需要：删除 AMS 存档的代码、plist、声明、secret、tcc-host 启动器与 allowlist，撤销启动器的 FDA 授权（用户本人在系统设置里操作）；AMS 仓库归档。

### Phase 2 — Linux 与 OpenWrt 上的托管

做什么：Docker 运行时（声明策略、按 digest 部署、健康门禁、回滚、日志代理）与 compose 项目后端（`deploy.command`、`stop.pre`）。纳入顺序：一个新服务或 searxng 级别的简单容器先验证 → server 的 DSH compose 项目（部署走它自己的 `upgrade.sh request <sha>`，停止前等回合）→ openwrt 的服务（llmgateway 等，按 Phase 0 实验 4 的结论走 Docker 或 procd）。server 开 `live-restore`。phm 按用户届时的决定。

验收：

- 同一条 `service-manager restart <id>` 对 launchd 服务、Docker 服务和 compose 项目都可用。
- 部署一个健康检查必然失败的版本：自动回滚到上一个 digest，产生 `deployment.failed` 与 `deployment.rolled_back`。
- 声明策略测试：privileged、宿主根目录 bind、host 网络、`seccomp=unconfined` 都被拒绝；声明里由 `admin` 批准的例外（DSH 的 seccomp 与 GPU 设备）放行。
- DSH 经 `service-manager deploy dsh-event --rev <sha>` 升级成功，正在进行的回合不被打断。
- dockerd 重启（测试机上）后，controller 通过对账补出错过的 die / start 事件。

### Phase 3 — 界面、导出、分发、更多节点

做什么：浏览器界面（[architecture.md §11](./architecture.md#11-管理界面)）、可选 `/metrics` 导出、`service-manager upgrade`（下载并校验发布产物，macOS 上保持签名身份与安装路径不变）、UptimeFlare 经 webhook 接入、完整基准报告；可选节点 racknerd、pi（aarch64 musl）、n8（NVIDIA 经 `nvidia-smi`）。Windows 机器（laptop、n8）按有没有 Docker 定：有 Docker 就在它的 WSL 发行版里跑 Linux controller（x86_64 musl，systemd 或开机任务拉起），经 Docker 的 socket 管理容器，节点名用用户对它的叫法（laptop 已上线：WSL Ubuntu + systemd，节点名 `laptop`，见 [deploy/README.md](../deploy/README.md#windows-机器wsl)）；没有 Docker 就不管，只用 `warn` → `/escalate`。不出 Windows 原生二进制。

验收：

- 界面每次操作在 100 ms 内有反馈（数据请求 p95 ≤ 300 ms，首屏资源 < 150 KB）。
- 基准报告覆盖需求 §18 的全部 12 项。

## 4. 基准方法（需求 §18）

| 基准 | 方法 |
|---|---|
| 二进制大小 | CI 产物 stripped 大小，每个目标 |
| 启动延迟 | `hyperfine` 测 `service-manager controller --once`（采一帧即退出）；常驻启动测"进程启动 → 第一批推送"时间 |
| 空闲 RSS / CPU | 运行 1 h 后每 10 s 采样 `ps -o rss,time`，取稳态 RSS 与 CPU 时间斜率 |
| 系统采集开销 | controller 自身 `controller.collect_seconds{collector}` 指标，取 p50 / p99 |
| 服务监控开销 | 托管 N = 0、10、50 个测试服务（macOS 用 `sleep` 作业，Linux 用 busybox 容器），测 RSS 与每 tick CPU |
| 随服务数的内存 | 同上，拟合每服务增量；macOS 另计每服务一个 `launch` 父进程的 footprint |
| 随源数的内存 | N = 0、10、50 个 HTTP 检查指向本地测试服务器 |
| 事件吞吐 | 批量 `POST /v1/ingest/events` 压测，测持续条 / s 与 hub RSS（在 openwrt 上） |
| 指标存储增长 | Phase 0 快进模拟 + Phase 1 真实 7 天的每日增长 |
| 断网期间资源 | 停 hub 24 h，测 controller RSS 与 spool 大小曲线 |
| 事件缓冲期间资源 | 断网时注入事件洪峰，测 spool 上限与 `data.gap` 行为 |
| 查询延迟 | 24 h / 7 d / 90 d 单序列查询 p50 / p95（在 openwrt 上） |

## 5. 规模估计

Rust 约 9–10k 行（测试另计）：macOS 采集 ~1k、Linux/OpenWrt 采集 ~0.6k、launchd 运行时与 `launch` ~0.8k、Docker 与 compose 运行时 ~0.9k、源与健康检查 ~1.1k、hub 存储 ~0.8k、事件与 API ~1.1k、告警 ~0.8k、CLI 与切换工具 ~0.9k、controller/hub 协议与 spool ~0.6k；界面原生 JS ~1.5k。切换只需要 Phase 0–1 的部分（不含 Docker 托管与界面）。

## 待决事项

已定：

| 事项 | 结论 |
|---|---|
| 名字 | 一律写全称 `service-manager`，不用缩写 |
| 定位 | 不花哨的 k8s：声明式、显式指定节点、任何节点都能部署；不做调度、跨节点迁移和自动修复 |
| TCC/FDA | service-manager 自己是授权宿主：授一次给 `~/srv/bin/service-manager`，服务继承，升级不重新授权；tcc-host 切换后退役 |
| 迁移方式 | 直接切换，切换前预演；切换后 AMS 停用，代码保留 14 天供一键回退 |
| Windows 机器 | 有 Docker 才管：controller 跑在 WSL 里管容器；没有 Docker 只发 `warn` |
| 命名与兼容 | 节点组件叫 controller，“agent”只指 AI agent；协议、配置、CLI、命名变更一次切换，hub 与所有 controller 一起升级，不做别名、旧字段兼容和混合版本，只在安装时清掉旧产物 |
| hub 放哪 | NY 的 openwrt（N1）；数据在其 eMMC 数据分区 `/mnt/mmcblk2p4/service-manager/`（不放 USB 盘，约 4.5 GB）；phm 做 hub 看门狗 |
| 托管范围 | 全部由 service-manager 托管：mini 在切换时；server 的 DSH compose 项目与 openwrt 的服务在 Phase 2；phm 待定 |
| 修复 | service-manager 不自动修复，状态变化只作为事件交出；以后由 DSH 订阅事件、经 CLI 修复 |
| AI agent 接口 | 只有 CLI（`--json`），不做 MCP |
| DSH 的操作权限 | DSH 改用 CLI，权限范围等于 service-ops 现在的 allowlist |
| mini 的登录设置 | 维持自动登录 + FileVault 关闭（LaunchAgent 无人值守重启依赖它） |

需要用户本人或拍板的：

1. **在 mini 上给 `~/srv/bin/service-manager` 授 FDA**（Phase 0 实验 2，系统设置 → 隐私与安全性 → 完全磁盘访问 → **+**，需要用户本人，可经屏幕共享）。这就是生产用的那一次授权。
2. **tailnet ACL**：加一条放行 mini、server、phm（及以后的节点）→ openwrt 的 hub 端口。现在 mini、server 到 openwrt 只通 22（实测 80 不通，phm 通）。用 `~/.env` 的 `TAILSCALE_API_KEY`（全权限 API access token，90 天过期，到期轮换）经 Tailscale API 改 policy file。Phase 1 上线前完成。
3. **phm 怎么用**：默认先只做信息源，由用户届时决定是否托管。
4. **停掉 mini 上的 colima**：napcat 两个容器 5 周前已退出（server 上有 `.retired-qq-20261205/`，推断 QQ 接入已退役），VM 空转约 0.25 GB，随时可 `colima start` 恢复。默认：切换时一并停掉并禁用其 LaunchAgent。
5. **mini 断电后自动开机**：`sudo pmset -a autorestart 1`，需要用户本人 sudo 一次。现在是 0，断电恢复后 mini 不会自己开机。
6. **server 的 Docker 开 `live-restore`**：dockerd 重启时容器不停；改 `daemon.json` 后需 reload。默认：Phase 2 开始前、对齐 DSH 维护窗口时做。
7. **phm 的 do-agent**（12 MB，DigitalOcean 监控，service-manager 上线后数据重复）。默认：保留。
