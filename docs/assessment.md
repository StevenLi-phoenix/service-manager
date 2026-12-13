# 现状评估：AMS 与三台主机

本文回答需求文档 §20 的第 1–4 项：现有 AMS 的能力、依赖、部署方式、架构问题与平台假设，三台主机上现有的监控与告警组件，以及哪些部件复用、替换或移除。目标架构见 [architecture.md](./architecture.md)，迁移与分阶段计划见 [plan.md](./plan.md)。

## 0. 依据

| 来源 | 内容 | 时间 |
|---|---|---|
| AMS 仓库 `StevenLi-phoenix/agent-managed-services` | `main` @ `ec9baac`（2.1.0 之后），README、`docs/`、`docs/design/DECISIONS.md` D1–D39、`src/ams/`、`tools/warn/` | 2026-12-13 克隆 |
| mini 只读盘点 | [survey/mini.md](./survey/mini.md) | 2026-12-13 02:35 UTC |
| server 只读盘点 | [survey/server.md](./survey/server.md) | 2026-12-13 02:35 UTC |
| phm 只读盘点 | [survey/phm.md](./survey/phm.md) | 2026-12-13 02:30 UTC |
| 平台能力调研 | [research/macos.md](./research/macos.md)、[research/linux.md](./research/linux.md)、[research/stack.md](./research/stack.md) | 2026-12-12 |

盘点全程只读，没有改动任何主机。标"推断"的结论没有实测。

## 1. 三台主机

| | mini | server | phm |
|---|---|---|---|
| 硬件 | Mac mini M4，10 核（4P+6E），16 GiB | Dell OptiPlex 7040，i7-6700T 8 线程，7.3 GiB | DigitalOcean 1 vCPU，961 MiB |
| 系统 | macOS 27.2.1 | Ubuntu 26.04，kernel 7.0，cgroup v2 | Ubuntu 24.04，kernel 6.8，cgroup v2 |
| 内存余量 | swap 已用 2.35 / 3 GB，压缩区 1.0 GiB，pressure normal | 可用 3.4 GiB，swap 已用 171 MiB | 可用 423 MiB，swap 已用 336 MiB / 2 GiB |
| 磁盘 | `/` 剩 64 GiB；MiniSSD 剩 3.1 TiB | `/` 用 77%，剩 25 GB | `/` 用 48%，剩 13 GB |
| 角色 | 16 个常驻服务（烤肉流水线、ASR、本地 LLM 摘要、bili、autocut…） | DSH（agent 大脑，node + headless Chromium，3.7 GiB） | 公网入口：Caddy + API 平台 core（Node，24 个插件） |
| 进程管理 | AMS（Python）LaunchAgent `gui/501`，经签名启动器 `tcc-host` 拉起，16 个服务都是它的子进程；另有 9 个独立 LaunchAgent | Docker 29.1.3（rootful，systemd cgroup driver，未开 live-restore）+ compose 项目 `dsh-event`，由 systemd `dsh-event.service` 拉起 | systemd 直接拉起 `core.service`；没有 Docker |
| 现有监控 | AMS escalation journal、intake、journal-gate、两份 ams-watch、disk-watch 规则 | `health.sh`（1 min timer）、disk-watch 容器、host-services-tick（inactive）、fan-curve | `warn@` OnFailure（core/caddy/tailscaled/tinyproxy）、corectl 插件健康、do-agent |
| 登录/重启 | 自动登录 lishuyu，FileVault 关闭，`pmset autorestart 0` | 开机自启 | 开机自启 |

另有 NY 的 OpenWrt 路由器 `openwrt`（Phicomm N1，4 × A53，1.8 GiB，可用 1.3 GiB，已运行 277 天，负载 0.0x，外接 115 GB USB 盘），现在只跑 dnsmasq、hostapd、Tailscale exit node，并正在部署 llmgateway；它是 hub 的落点，盘点见 [survey/openwrt.md](./survey/openwrt.md)。

两点盘点时正在发生的事，影响迁移时机：

- mini 处在"dsh-runtime → 单账号"迁移中途：`system/app.lishuyu.ams`（dsh-runtime，空 harness）与 `gui/501/app.lishuyu.ams`（16 个服务）同时在跑；旧 LaunchDaemon plist 还在；LaunchAgent 版 `ams-watch` 仍监视已过时的 `system/app.lishuyu.ams`。
- server 上 DSH 主容器从 02:18 UTC 起处于 `Paused`，`dsh-event-health.timer` 同时停止（没有下次触发），DSH 宕机告警链路在这段时间不工作。看起来是人为操作，原因未查。

## 2. AMS 是什么

AMS 是一个 Python 3.12、纯标准库的 rootless 监管器（supervisor），2.1.0。代码约 38k 行（含测试），其中：

| 层 | 规模 | 做什么 | 生产中是否在用 |
|---|---|---|---|
| supervisor 核心 | ~8.6k 行 | 声明（`service.toml`）→ 子进程；单线程 `selectors` 循环；逐行读服务 stdout/stderr 并分类；重启策略、依赖顺序、非阻塞健康探测；只写 secrets；控制 socket（`ams ctl`） | 是，只在 mini，`--no-isolation` |
| Linux 隔离 | ~1.6k 行 | 每服务 user namespace + subuid 段 + 委托 cgroup v2（`memory.max`/`cpu.max`/`pids.max`），AppArmor profile | 否（mini 是 macOS；server、phm 都不用 AMS） |
| 运行时供应 | runtime.py 1.4k 行 | venv/uv/pnpm/bun，托管 Node 工具链（sha256 校验） | 否（mini 上 16 个服务全是 `runtime.kind="none"`） |
| platform core mode | ~6.8k 行 | 托管 `api` 的 Cordis core：按 commit 发布、按内容键 ship 插件、Caddy 渲染、R2 备份 | 否（phm 的 core 由 systemd + 自带 deployer/corectl 管，"ams 从不连接 phm"） |
| escalation journal | escalations.py | `escalations.jsonl`（0600，8 MiB 一代轮转）+ 按出现次 ack（D39） | 是（mini：5.6 MB / 8982 行 + 8.4 MB 上一代） |
| intake + `warn` | intake.py、tools/warn | HTTP `POST /escalate`（单一 bearer token）把其他主机的告警写进 journal；`warn` 是单文件 Python 发送端，带 spool | 是（mini :18090，`0.0.0.0`；phm、mini、n8、laptop 装了 `warn`） |
| `ams watch` | ops/ ~2k 行 | 主机级 watcher：launchd 作业、探针、日志、Tailscale Services；规则选择的有限修复（cooldown、日/小时上限、freeze、烤肉 daemon 永不 kickstart） | 是，两份并存（见 §3） |
| `ams watch journal` | ops/journal.py | journal 的门禁：按 `(level,msg,src)` 签名，新出现 / 12 h 后复发 / 抖动才输出一行 | 是，经 journal-gate（node 包装）推到 DSH `/hooks/events` |

mini 上 16 个 AMS 服务的明细（argv、端口、健康检查、重启策略、停止超时、是否要读 MiniSSD）见 [survey/mini.md §2](./survey/mini.md)。要点：全部裸进程，无 cgroup、无限额、无 `depends_on`；合计约 0.9 GB RSS；7 个服务要读外置盘 MiniSSD（靠 `tcc-host` 持有的完全磁盘访问）；`kaorou-daemon` 停止要排空，超时 14400 s。

## 3. 现有监控与告警组件

三台主机加外部，一共 16 个各自独立的监控或告警组件：

| 组件 | 位置 | 观察什么 | 去向 |
|---|---|---|---|
| AMS DecisionPolicy | mini harness 内 | 服务日志行（WARNING+）、退出、重启耗尽 | escalation journal |
| `ams intake` | mini :18090 | 其他主机 `warn` 推来的告警 | escalation journal |
| journal-gate（`ams watch journal`） | mini，AMS 服务 | journal 的新/复发/抖动 | DSH `/hooks/events`（`host.ams.finding`） |
| ams-watch（AMS 服务，`~/srv/ams-watch`） | mini | 服务不健康（3 个服务可自动重启）、日志重复告警、陈旧 escalation、磁盘、烤肉/autocut 卡住的任务 | DSH（`host.dsh.finding`） |
| ams-watch（LaunchAgent，`app.lishuyu.ams-watch`） | mini | chrome-cookie-proxy、tcc-host、dsh-events、ams（已过时的 system 域）、Tailscale Services 广播 | intake |
| openwrt-dsh-watch | mini，AMS 服务 | openwrt 主机（600 s 轮询） | DSH |
| focus-watch | mini，LaunchAgent | 前台专注状态 | DSH |
| service-ops | mini，AMS 服务 :18091 | 用途未查清（推断：DSH 远程操作 mini 服务的入口） | — |
| displayservice-report | mini，LaunchAgent（30 min） | AI 用量上报 | 未查 |
| `health.sh`（dsh-event-health/alert） | server，systemd timer | compose 健康、OOM、heap；DSH 宕 600 s | DSH 自身故障走 `api.lishuyu.app/notify/send`，其他走 DSH |
| disk-watch 容器 | server | dsh-home 所在文件系统 | DSH `host.disk.full` |
| host-services-tick | server，systemd timer（inactive） | host-services 项目 | DSH `host.services.finding` |
| `warn@` OnFailure | phm | core、caddy、tailscaled、tinyproxy 单元失败 | mini intake |
| corectl | phm，core 内 | 插件 desired/observed/live、回滚、失败证据 | 自身状态，`corectl failures` |
| do-agent | phm | DigitalOcean 主机指标 | DigitalOcean |
| UptimeFlare | Cloudflare Worker | 每分钟探测 14 个公网端点 | 状态页 |

没有任何节点级指标历史：CPU、内存、swap、网络、温度都没有时间序列；服务级资源（每服务 CPU/内存）也没有。现有的资源告警只有两个磁盘阈值脚本和 ams-watch 的磁盘规则。

## 4. 架构问题

**P1. 管理层就是进程监管者。** 16 个服务都是 harness 的子进程，stdout/stderr 是 harness 持有的管道。服务各自 `setsid`，所以 harness 被杀时服务不会被连带杀死，但（推断）：harness 不在时管道读端关闭，服务下一次写日志拿到 `EPIPE`/`SIGPIPE`，Node 和部分 Python 日志配置会因此退出；harness 卡住时管道缓冲（64 KiB）写满，服务在 `write` 上阻塞；launchd 重拉 harness 后会再起一份服务，与孤儿抢端口。需求 §9/§15 要求"Service Manager 崩溃时负载继续运行"，现结构做不到。

**P2. 日志只经过一处。** 所有服务输出汇进一个 `~/srv/logs/ams.err.log`，由另一个服务 `ams-log-rotate` 每 6 h copytruncate；没有按服务分开的日志文件，按服务查日志要靠 grep 标签。

**P3. 需要 Python 运行时。** harness 跑在 uv 装的 Python 上（未签名、换补丁版路径会变），TCC 授权因此要靠签名启动器 `tcc-host` 兜底。需求 §3 要求预编译原生二进制、不需要语言运行时。

**P4. 没有指标子系统。** 没有节点指标历史，没有服务资源指标，没有按时间范围的查询与降采样。资源类告警是零散脚本。

**P5. escalation 把日志、事件和告警混成一种东西。** journal 里是"任何不对劲的行"（一个服务 8 天写了 13,900 条），门禁在下游（journal-gate）。没有告警生命周期（触发 → 恢复）、没有严重度升级、没有维护静默（只有 ams-watch 的 freeze），ack 针对单条出现而不是针对一个告警。

**P6. 平行的 watcher 越长越多。** 见 §3：mini 上两份 ams-watch 并存且一份已过时，磁盘监视在 mini 的规则和 server 的容器里各写一遍，phm 用 `warn@` 而 server 没装 `warn`。每个新来源都要再写一个推送脚本。

**P7. 设计中心是 Linux 隔离，而生产没用到它。** user namespace、subuid、cgroup 委托、AppArmor，以及"单线程、绝不加线程"（因为要裸 `fork` 进 user namespace，D9/D33）这条硬约束，都是为 Linux 隔离付的成本；生产只有 macOS 的 `--no-isolation`。platform core mode 6.8k 行也没有生产使用者。

**P8. 没有多节点模型。** intake 只是一个写进 mini 本地文件的入口：没有节点清单、在线/离线、数据新鲜度，也看不到另外两台机器的服务。

**P9. 暴露面偏宽。** intake 监听 `0.0.0.0:18090`，所有发送端共用一个 token，任何发送端都能冒充任何 origin。mini 上 8099、8110、4416、3000 监听在所有接口。

**P10. mini 无人值守重启依赖当前登录设置。** LaunchAgent 只在 GUI 登录会话里运行；mini 能无人值守回来是因为开了自动登录且 FileVault 关闭。`autorestart 0` 意味着断电后 mini 不会自己开机。Tailscale 在 mini 重启后有掉线前科（GUI 启动时踢掉隧道）。

## 5. 平台相关假设

| 假设 | 出处 | 新系统里的处理 |
|---|---|---|
| Linux + systemd + 委托 cgroup v2 + subuid + AppArmor | AMS 隔离层、`install-host.sh` | 不再需要：Linux 托管负载交给 Docker |
| 服务是监管者的直接子进程、日志走管道 | AMS 核心（D5/D7） | 改为 launchd / dockerd 监管，日志由它们落盘 |
| 单线程 selector 循环 | D9/D33（裸 fork 进 userns） | 约束随隔离层消失；新系统用 tokio 单线程运行时，原因是省内存而不是 fork |
| macOS 上 FDA 由启动器持有 | tcc-host（`ams-fda-launcher`） | 由 service-manager 自己承担：它是签名的 TCC/FDA 宿主，授一次，服务作为 `service-manager launch` 的子进程继承 |
| 用 `launchctl print` 文本解析作业状态 | `ams watch`（launchd 观察） | 保留，但只在 kqueue 退出事件后与低频对账时调用（Apple 明确说该格式不是 API） |
| 告警只发给 DSH | 用户规则、journal-gate | 保留：DSH 是唯一对外出口；DSH 自身不可用时走现有的 notify 兜底 |

## 6. 复用、替换、移除

AMS 的代码是 Python，不能直接复用；能复用的是经过生产检验的语义和算法。

| AMS 部件 | 结论 | 去向 |
|---|---|---|
| `service.toml` 声明（argv、env、secret 名、端口、健康检查、停止信号与超时、重启策略、日志格式提示） | 复用语义 | 新的服务声明保留这些字段，按运行时映射到 launchd plist 或 Docker 容器 spec（[architecture.md §5](./architecture.md#5-服务运行时)） |
| 只写 secrets（`secret set` 从 stdin，0600，按名注入） | 复用语义 | 节点本地的只写 secret 存储；macOS 由 `service-manager launch` 注入后把服务启动为子进程，Docker 在创建容器时注入 |
| 日志行分级（level-prefix / json / plain）与原因签名（数字、id、时间戳折叠） | 移植算法 | `log` source 的分级与 `LogGate`（新出现 / 复发 / 抖动） |
| escalation 的 ack 语义（按出现、不可批量盲 ack） | 复用语义 | 告警 ack 与事件消费游标 |
| `warn` 载荷与 `POST /escalate` | 保留线路兼容 | hub 提供 `/escalate` 兼容入口，现有 `warn` 发送端改个 URL 即可；Windows laptop 与 n8 只能用这条路 |
| `ams watch` 的自动修复与护栏（cooldown、每日/每小时上限、freeze、烤肉 daemon 排空且永不 kickstart） | 自动修复不迁移；排空保留 | service-manager 不自动修复，只发事件，修复以后由 DSH 经 CLI 做；保留"排空式停止"的前置条件与维护静默（[architecture.md §10](./architecture.md#10-给外部-ai-agent-的接口)） |
| 非阻塞健康探测状态机、启动宽限期 | 复用语义 | 健康检查 source |
| tcc-host 签名启动器与 allowlist | 切换后退役 | 角色并入 service-manager（[architecture.md §2.3](./architecture.md#23-tccfdaservice-manager-自己是授权宿主仅-macos)） |
| supervisor 循环、子进程持有、管道读日志、重启策略实现 | 移除 | launchd / dockerd 负责 |
| Linux 隔离层（userns、uidmap、cgroup） | 移除 | Docker 负责 |
| 运行时供应（venv/pnpm/托管 Node） | 移除 | macOS 服务由各自的构建命令产出发布目录；Linux 用镜像 |
| platform core mode、Caddy 渲染、R2 备份 | 移除（不迁移） | phm 的 core 继续由 systemd + 自带 deployer 管；新系统只观察它 |
| `depends_on` 与 `waiting` 状态 | 不迁移 | 生产中没有服务声明 `depends_on`；launchd 没有依赖顺序，服务自己重试连接 |
| intake、journal-gate、两份 ams-watch、ams-log-rotate | 替换后退役 | hub 的摄入、告警规则与 sink；agent 的日志轮转 |

完整替换（重写成 Rust）是唯一能满足"原生二进制、不需要运行时"的方案。迁移按用户的决定一次切换：切换前做到行为对齐并完整预演，切换时逐个过健康门禁，保留 14 天一键回退（[plan.md](./plan.md)）。
