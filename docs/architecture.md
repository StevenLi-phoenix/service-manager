# 目标架构：service-manager

本文回答需求文档 §20 的第 5–11 项。现状与问题见 [assessment.md](./assessment.md)，迁移、切换计划与待决事项见 [plan.md](./plan.md)。平台能力的原始调研（含来源链接与本机实测）在 [research/](./research/)。名字一律写全称 `service-manager`，不用缩写。

## 1. 总览

一个 Rust 二进制 `service-manager`，四种运行方式。在 macOS 上它本身就是 TCC/FDA host：授权只授给它一次，它启动的服务全部继承。

| 组件 | 跑在哪 | 职责 |
|---|---|---|
| `service-manager controller` | 每个节点一个（mini 是 LaunchAgent，Linux 是 systemd 单元，OpenWrt 是 procd 服务） | 采集节点与服务指标、运行本地信息源和健康检查、观察运行时事件、把服务声明落到 launchd 或 Docker、断线时本地缓冲 |
| `service-manager hub` | 一个，放 NY 的 OpenWrt 路由器 `openwrt`（procd） | 节点清单、指标历史存储与查询、事件日志与订阅、确定性告警、通知 sink、管理 API、浏览器界面 |
| `service-manager`（CLI） | 任何能连 hub 的机器 | 人和 AI agent 用的命令行，调用 hub API；`--local` 直接问本机 controller |
| `service-manager launch <id>` | macOS，每个服务的 LaunchAgent 直接拉起它 | 服务的父进程兼授权宿主：读声明和 secret、设好环境、启动真正的服务作为子进程、转发信号、以子进程状态退出；服务继承 service-manager 的 TCC 授权 |

```
                       Claude Code / DSH / 浏览器（tailnet 内）
                                     │  REST · 长轮询 · SSE
       ┌─────────────────────────────▼──────────────────────────────┐
       │ openwrt（NY，N1 路由器）: service-manager hub（procd）           │──► DSH /hooks/events（告警通知）
       │ 只绑 tailnet IP + 127.0.0.1；SQLite 在 USB 盘                   │──► notify 兜底（DSH 不可用时）
       └──────▲──────────────────▲──────────────────▲───────────────┘
   controller 主动连 hub：POST 批次（指标帧 + 事件），GET 长轮询取命令；phm 的 controller 兼做 hub 看门狗
   ┌──────────┴──────────┐ ┌─────────┴──────────┐ ┌─────────┴──────────┐
   │ mini                │ │ server             │ │ phm                │
   │ controller（LaunchAgent） │ │ controller（systemd）    │ │ controller（systemd）    │
   │ runtime: launchd    │ │ runtime: docker    │ │ 只做信息源：          │
   │ 源：系统、launchd、    │ │ 源：系统、docker 事件、│ │ systemd 单元、Caddy  │
   │ 日志、HTTP、tailscale │ │ cgroup、HTTP        │ │ 日志、证书、corectl   │
   └──────────┬──────────┘ └─────────┬──────────┘ └────────────────────┘
   launchd ── service-manager launch ── 服务   dockerd ── 容器
```

核心立场：

- **像不花哨的 k8s。** 声明式：每个服务写明部署到哪个节点，任何节点都能部署（mini 用 launchd，Linux 节点用 Docker）；换节点就是改声明。不做自动调度、不做跨节点迁移、不做自动修复——修复留给 DSH 经 API 来做，service-manager 只把状态变化作为事件交出去。
- **管理层不做进程监管。** 服务的拉起、重启、退出码、资源限额由 launchd 或 dockerd 负责；服务定义也由它们持久化（plist 文件、带重启策略的容器）。`service-manager` 任何部分崩溃，服务照跑；重启后靠 launchd / dockerd 自己回来。
- **指标、事件、告警分开。** 指标是定频采样，存成有界的时间序列；事件是状态变化，带稳定 ID 和全局游标；告警是规则对指标和事件的确定性判定，带生命周期和通知策略。
- **集中存储与告警，本地采集与检查。** 采集、健康检查、日志门禁在节点本地进行，断线期间照常；历史、规则、通知在 hub 一处。
- **没有 LLM，没有共识，没有外部 TSDB 或消息队列。**
- **命名：节点组件叫 controller。** “agent”只指 AI agent（DSH、Claude Code），它们也用这套 CLI。
- **不做兼容层。** 协议、配置、CLI 和命名的变更一次切换上线：hub 与所有 controller 一起升级，不留别名、不读旧名字或旧字段、不跑新旧混合版本。唯一例外是迁移步骤：安装时清掉旧产物（旧的 unit、init 脚本、LaunchAgent），免得新旧两份同时运行。

## 2. 组件与职责

### 2.1 `service-manager controller`

- **系统采集**：定频（默认 10 s）读 CPU、内存、swap、磁盘、网络、负载、进程数；低频（默认 60 s）读文件系统容量、温度、GPU。每平台自写薄 FFI / procfs 解析（[research/macos.md §7](./research/macos.md)：`sysinfo` 缺 macOS 的 pressure、压缩内存、footprint、整盘 IO 和 GPU）。
- **运行时适配**：macOS 生成 LaunchAgent plist 并调用 `launchctl`；Linux 调 Docker Engine API。按 hub 下发的期望状态对账（reconcile），报告漂移。
- **信息源**：健康检查（http/tcp/command）、日志尾随与门禁、launchd/Docker/systemd 状态观察、证书、Caddy 访问日志、Tailscale 状态等（§8）。每个源独立运行、独立报错。
- **断线缓冲**：最近 30 min 的指标帧留在内存环形缓冲（本地查询用）；未被 hub 确认的批次写入磁盘 spool（上限 64 MiB），重连后按序重放。
- **本地接口**：unix socket（macOS `~/.local/state/service-manager/controller.sock`，Linux `/run/service-manager/controller.sock`），给 `service-manager --local` 用。不在网络上监听。
- **不做的事**：不评估告警规则，不发通知，不长期持有任何服务进程。唯一会 fork 的地方是有超时的一次性命令（`command` 健康检查、构建命令、`launchctl`、`systemctl show`）。

### 2.2 `service-manager hub`

- 接收 controller 批次：指标帧写入 SQLite，事件去重后分配全局序号 `seq`。
- 维护节点在线状态与数据新鲜度，产生 `node.online/offline`。
- 告警引擎：每 10 s 在内存里最近 30 min 的指标窗口和新事件上评估规则；管理告警生命周期、静默、分组、通知（§9）。
- 对外 API：状态、指标查询、事件订阅、告警、日志与进程快照（经 controller 按需取回）、管理操作（§10）。
- 声明存储：服务、信息源、规则、sink 的期望状态带修订历史，下发给对应 controller。
- 浏览器界面：内嵌静态页面（§11）。

### 2.3 TCC/FDA：service-manager 自己是授权宿主（仅 macOS）

FDA 等 TCC 授权只授给 `service-manager` 这一个二进制，一次；它启动的服务、controller 跑的检查和构建命令全部继承，不需要逐个授权。现在 AMS 用的独立启动器 tcc-host（`ams-fda-launcher`）在切换后退役，不再多一层。

- **启动链**：服务的 LaunchAgent `ProgramArguments = [~/srv/bin/service-manager, launch, <id>]`。`launch` 读 controller 落盘的 `launch.json`（argv、workdir、env，0600）和该服务的 secret 文件（0600），清空继承的环境、设好声明的环境，`posix_spawn` 真正的服务作为子进程（同一进程组），然后留在父进程位置：转发 SIGTERM/SIGINT/SIGHUP，以子进程的退出状态退出。TCC 的"责任进程"是 `service-manager`，服务因此继承它的授权。
- **为什么要留在父进程位置**：launchd 直接拉起的进程自己就是责任进程，若 `execve` 成服务程序（多半是未签名的 Python），身份就变成那个程序，授权随之丢失（[research/macos.md §10](./research/macos.md)）。
- **launchd 仍是监管者**：`launch` 不重启、不读日志（服务的 stdout/stderr 直接继承 launchd 打开的日志文件）。launchd 停止作业时只 SIGKILL 主进程，对进程组其余成员只发一次 SIGTERM（Phase 0 实测），所以 `launch` 自己兜底：收到停止信号后转发，到 `stop_timeout_s - 1` 秒子进程组还在就 SIGKILL 整组；每次启动先按 `run.json`（上一轮 `launch` 与子进程的 pid + 启动时间）清掉上一轮遗留的进程，不留孤儿抢端口。`launch` 不初始化异步运行时，footprint 见 Phase 0 实验 2。
- **controller 自己**：`service-manager controller` 由 launchd 直接拉起，本身就是责任进程，同样有授权。
- **授权只给一次、升级不掉**：二进制用 Developer ID（`88U7V98QAC`，本机钥匙串里有该身份）签名，固定 signing identifier（`app.lishuyu.service-manager`）和固定安装路径 `~/srv/bin/service-manager`。TCC 按路径加签名要求匹配，换新版本（同身份签名、同路径原子替换）不需要重新授权——Phase 0 实测确认。安装时由用户在"系统设置 → 隐私与安全性"里给它授一次 FDA（以及以后需要的其他权限）。
- **授权状态由 service-manager 自己管理**：服务声明里写它需要的权限（例如 `tcc = ["fda"]`）；controller 启动时检测本机实际拿到了哪些（用一次不读内容的 `open` 探测受保护路径），作为节点能力上报。声明需要而本机没有时，产生 `node.tcc_missing` 事件，`service-manager doctor` 给出缺哪一项、去哪里授。
- **安全边界**：`launch` 只启动 controller 写进自己状态目录（0700）的服务；能写这个目录就等于能借用 FDA，这一点与现在 tcc-host 的 allowlist 相同。

## 3. 资源模型

| 资源 | 身份 | 主要字段 | 谁产生 |
|---|---|---|---|
| Node | 稳定名字（`mini`、`server`、`phm`） | 平台（OS、版本、架构）、能力清单（每个指标族可用/不可用及原因）、controller 版本与协议版本、boot 时间、连通状态（online/offline/unknown）、最后一次成功上报、时钟偏差 | controller 上报，hub 判定连通 |
| Service | `id`（`^[a-z][a-z0-9-]{0,31}$`）+ 所属节点 | 运行时（`launchd`/`docker`）、期望状态（running/stopped）、声明修订号、当前部署、观察到的运行时状态、应用健康、最近退出码与原因、重启次数 | 声明由人/AI agent 经 hub 写入；状态由 controller 观察 |
| Source | `id` + 所属节点（或 `hub`） | 种类、配置、启用、状态（ok/failing/disabled）、最后成功时间、最后错误 | 声明 |
| Observation | （节点, 序列, 时间） | 指标采样值（缺失为 NaN），或状态观察（键、状态值） | controller |
| Event | CloudEvents `id`（ULID）+ hub 分配的 `seq` | 类型、来源、主题、时间、节点、服务、严重度、数据 | controller、hub、外部摄入 |
| Alert | 指纹 = 规则 id + 标签集（节点、服务、挂载点…） | 状态（pending/firing/resolved）、严重度、开始/恢复时间、最后通知时间、相关事件、ack | hub 告警引擎 |

一个服务的"状况"由七个互相独立的维度组成，界面和 API 分开展示，不合成一个红绿灯：

| 维度 | 取值 | 来源 | 例 |
|---|---|---|---|
| 期望状态 | running / stopped | 声明 | 手动停掉的服务是 `stopped`，不算故障 |
| 运行时状态 | running / exited / not-loaded / crash-looping / unknown | launchd / dockerd | |
| 应用健康 | healthy / unhealthy / starting / unknown / none | 健康检查 | 进程在跑但 `/health` 500 → `running` + `unhealthy` |
| 节点连通 | online / offline | hub | 节点离线时服务显示 `unknown（节点不可达）`，不显示 crashed |
| 资源状况 | ok / threshold（规则名） | 告警引擎 | |
| 信息源健康 | ok / failing | 源自身 | 检查本身出错（如 DNS 失败）与被检查对象不健康分开报 |
| 数据新鲜度 | fresh / stale（最后观察时间） | hub | 超过 3 个采集周期没有新数据即 stale |

## 4. 节点、传输与断线

**网络**：复用现有 tailnet，不引入新的 overlay、mesh 或 TLS 栈（tailnet 是 WireGuard 端到端加密）。hub 只监听 tailnet IP 与 127.0.0.1，并通过 Tailscale Service `svc:service-manager` 发布，controller 和 CLI 按服务名访问；以后挪 hub 只需改服务的宿主。浏览器访问经 `tailscale serve` 拿 HTTPS 证书。

**hub 放在 NY 的 `openwrt`**（Phicomm N1，4 × Cortex-A53，1.8 GiB 内存、可用 1.3 GiB，已连续运行 277 天，平时负载 0.0x；系统本身就是 musl，`aarch64-unknown-linux-musl` 静态二进制直接可用）。理由：它不跑任何重负载，server 被 DSH 拖垮或 mini 内存吃紧时监控和告警不受牵连；server 宕机时 hub 仍在，能发现并经兜底通知报告 DSH 所在机器的故障。数据库放外接 USB 盘（SanDisk，110 GB 可用；内置 eMMC 只剩几百 MB）。代价与对策：

- CPU 慢：长时间范围查询走 5 min / 1 h 降采样表；查询预算在 openwrt 上实测（Phase 0）。
- 与 mini、server 同在 NY 家里，断电或断网会一起失联：由 phm（数据中心，不同故障域）的 controller 做 hub 看门狗（§9）。
- tailnet ACL：现在 mini、server 到 openwrt 只通 22 端口（实测 80 端口不通，phm 能通），需要加一条放行各节点 → openwrt 的 hub 端口的 grant。
- 机器上还跑着 dnsmasq、hostapd、Tailscale exit node，并正在部署 llmgateway；hub 预算 ≤ 30 MB RSS，不影响它们。
- OpenWrt 用 procd：hub 与 controller 各一个 `/etc/init.d` 脚本（`procd_set_param respawn`）。

**方向**：所有连接由 controller 主动发起，controller 不在网络上监听。好处是 tailnet ACL 只需放行"所有节点 → hub 的一个端口"（现状里 racknerd 到 mini:18090 就卡在缺一条 grant，mini、server 到 openwrt 也只通 22），也把"谁能操作节点"收敛到 hub 一处。

**协议**（HTTP/1.1 + JSON，带版本的 DTO，两端在边界校验，增量演进）：

| 请求 | 用途 |
|---|---|
| `POST /v1/controller/hello` | 握手：节点名、controller 版本、协议版本、平台、能力清单、boot 时间、本机时钟；hub 回 hub 时间、期望配置修订号。协议版本不兼容时 hub 拒绝并产生事件 |
| `POST /v1/controller/push` | 每 10 s 一批：指标帧（带帧结构哈希）、事件、状态快照、批次号。`warning` 及以上的事件不等周期立即推。hub 持久化后回确认的批次号，controller 再删 spool |
| `GET /v1/controller/commands?after=<n>&wait=25` | 长轮询取命令：应用声明、启停、取日志片段、取进程快照、轮转日志等。命令带过期时间（默认 5 min），过期不执行，避免分区恢复后执行陈旧操作 |
| `POST /v1/controller/results` | 回传命令结果，按命令 id 幂等 |

**断线行为**：

- controller 照常采集、检查、生成事件；批次写入 spool（追加写分段文件，64 MiB 上限 ≈ 单节点 12 天的帧）。满了删最旧段，并产生 `data.gap` 事件说明丢掉的时间范围。
- 重连后按序重放。hub 对帧按 `(node, ts)`、对事件按 `id` 去重写入，重放是幂等的。
- 重放的旧数据进入历史，不回溯触发指标阈值告警（避免恢复连接时告警风暴）；状态类事件（崩溃、健康失败）照常进入事件流，带原始时间，告警引擎把它们标记为 `delayed`。
- hub 在 60 s 没收到某节点批次时产生 `node.offline`。hub 所在节点的 Tailscale 状态会附在事件里，用来区分"controller 挂了但节点在线"和"节点或网络不可达"。

**时钟**：帧和事件用 controller 时间戳（UTC，毫秒）。hub 在握手和每批比较时钟，偏差超过 2 s 产生 `node.clock_skew`。

## 5. 服务运行时

### 5.1 统一接口

```rust
trait Runtime {
    fn capabilities(&self) -> Capabilities;
    async fn apply(&self, spec: &ServiceSpec) -> Result<ApplyOutcome>;   // 创建或更新，幂等
    async fn remove(&self, id: &ServiceId) -> Result<()>;
    async fn start(&self, id: &ServiceId) -> Result<()>;
    async fn stop(&self, id: &ServiceId, mode: StopMode) -> Result<()>;  // Graceful | Drain
    async fn restart(&self, id: &ServiceId, mode: StopMode) -> Result<()>;
    async fn status(&self, id: &ServiceId) -> Result<RuntimeStatus>;
    async fn logs(&self, id: &ServiceId, q: LogQuery) -> Result<LogChunk>; // since/tail/cursor，有字节上限
    fn stats(&self, id: &ServiceId) -> Result<ServiceStats>;              // 指标采集用
    fn watch(&self) -> RuntimeEvents;                                      // 退出、启动、健康变化
}
```

能力如实报告，界面和 API 不为 launchd 伪造 Docker 才有的东西：

| 能力 | launchd（macOS） | Docker（Linux） |
|---|---|---|
| 进程监管与自动重启 | `KeepAlive`，固定间隔 `ThrottleInterval`（无指数退避） | 重启策略（指数退避） |
| 隔离（文件系统、网络、用户） | 无（以当前用户运行） | 有 |
| 内存 / CPU / PID 限额 | 无（只有 rlimit 类 `SoftResourceLimits`） | 有 |
| 重启次数 | `launchctl print` 的 `runs`（bootstrap 后累计，含首次） | `RestartCount` |
| 最近退出码与原因 | `last exit code`、`last exit reason`（含 jetsam） | `State.ExitCode`、`OOMKilled` |
| 每服务 CPU / 内存 | 按进程树汇总：CPU 时间差分、`phys_footprint` | cgroup v2：`cpu.stat`、`memory.current − inactive_file` |
| 每服务磁盘 IO | `proc_pid_rusage` 的 `ri_diskio_bytes*` | cgroup `io.stat` |
| 每服务网络 IO | 不可用（只有私有框架） | `/proc/<pid>/net/dev`（host 网络模式不可用） |
| 日志 | launchd 写文件，不轮转，由 controller 轮转 | 驱动 `local`，按大小轮转 |
| 版本与回滚 | 发布目录 + `current` 链接 | 镜像 digest |
| 健康检查 | 由 service-manager 做 | 由 service-manager 做；容器自带的 healthcheck 作为额外观察 |

### 5.2 macOS：每服务一个 LaunchAgent

**生成的 plist**（`~/Library/LaunchAgents/<prefix>.service-manager.<id>.plist`，前缀可配置，例如 `app.lishuyu`；service-manager 只碰带自己前缀的文件）：

| 声明字段 | plist 键 | 说明 |
|---|---|---|
| `exec.argv` 等 | `ProgramArguments = [~/srv/bin/service-manager, launch, <id>]`（§2.3） | argv、env、secret 不进 plist |
| `launchd.restart = always / on-failure / never` | `KeepAlive = true` / `{SuccessfulExit = false, Crashed = true}` / `false` | |
| `launchd.throttle_s` | `ThrottleInterval` | 默认 10 s |
| `launchd.stop_timeout_s` | `ExitTimeOut`，同时写进 `launch.json` 的 `stop_timeout_s` | `kaorou-daemon` 这类排空型服务设 14400；launchd 到时只 SIGKILL 主进程，所以由 `launch` 提前 1 s 清掉整个子进程组（§2.3） |
| `launchd.process_type` | `ProcessType`，默认 `Standard` | 不默认 `Background`：后台型会被降级 QoS、可能只排到 E 核，推理服务受影响 |
| 日志 | `StandardOutPath` / `StandardErrorPath` = `~/srv/logs/<id>/{stdout,stderr}.log` | 按服务分开 |
| — | `RunAtLoad = true`，`LimitLoadToSessionType = Aqua` | |
| `schedule.calendar` / `schedule.every_s` | `StartCalendarInterval` / `StartInterval`，并且 `RunAtLoad = false`、`KeepAlive = false` | 定时任务，见下 |

**生命周期**（全部不需要 sudo）：

| 操作 | 做法 |
|---|---|
| 注册并启动 | 写 plist（原子替换）→ `launchctl enable` → `launchctl bootstrap gui/$UID <plist>` |
| 停止（期望状态 stopped） | `launchctl disable`（持久化到 launchd 的覆盖库，重启后仍停）→ `launchctl bootout`（立即返回，停止在后台进行；以 kqueue 退出事件为准）。被 disable 的作业 `bootstrap` 会失败（错误 5），所以启动前总是先 `enable` |
| 重启 | `launchctl kill SIGTERM gui/$UID/<label>`，等 kqueue 收到退出，KeepAlive 拉起新进程；排空型服务先过前置条件检查（§10.4） |
| 更新声明 | plist 有变化才 `bootout` + `bootstrap`；只改 argv/env/secret 时 plist 不变，重启即可（`service-manager launch` 每次启动都重读 `launch.json`） |
| 注销 | `bootout`，删 plist 与 `launch.json`，保留日志 |

Phase 0 实测（[evidence/phase0-launchd.md](./evidence/phase0-launchd.md)）：`kickstart -k` 发 SIGTERM 并同步等待，超过 `ExitTimeOut` 后 SIGKILL 主进程；`launchctl kill` 只把信号发给主进程；launchd 对进程组的其余成员只补发一次 SIGTERM，不 SIGKILL——忽略 SIGTERM 的子进程会成为孤儿。`launch` 因此自己执行停止超时，并在启动时清理上一轮的遗留进程（§2.3）。

**状态观察**（不轮询）：拿到作业 PID 后用 kqueue `EVFILT_PROC | NOTE_EXIT` 订阅退出；退出事件到达后执行一次 `launchctl print` 取新 PID、`runs`、`last exit code/reason`，生成 `service.crashed` / `restarted` / `stopped` 事件；另每 60 s 用一次 `launchctl list`（一次 exec 列出全部作业）兜底对账，覆盖 controller 自己重启期间错过的事件。`launchctl print` 的文本格式不是 API，解析要宽松，字段缺失时降级为 `unknown` 并让 `launchd` 源报告 failing，而不是猜。

**定时任务**：声明里有 `[schedule]` 的服务到点跑一次就退出，不保活。触发交给 launchd：controller 停着也照跑；睡眠错过的日历时间醒来后补跑一次；上一轮没结束就不起第二个。

- `calendar = [{ hour = 4, minute = 10 }]`（本地时间，字段 `minute`、`hour`、`day`、`weekday`、`month`，`minute` 必填，否则 launchd 会每分钟跑一次）与 `every_s`（≥ 60）二选一；`max_age_s` 可选，距上次成功（从未成功则从启用时算）超过它就报超期，用来发现卡住或根本没跑的任务。
- `launch` 在每轮结束时写 `services/<id>/last_run.json`（起止时间、退出码或信号、没能启动的原因）。几秒就跑完的任务在 60 s 对账之间开始又结束，只有这个文件能证明它跑过；结果因此最多晚 60 s 上报，每轮只报一次。
- 事件：`job.succeeded`（info）、`job.failed`（error，带退出码、耗时和 stderr 末尾）、`job.overdue`（error，一次）、`job.disabled`（失败状态下被停用或删除，用来关闭告警）。失败的一轮不算崩溃，不进崩溃循环。
- 状态：两轮之间 `runtime_state = scheduled`；`health` 就是上一轮的结果（成功 healthy，失败或超期 unhealthy，没跑过 unknown），所以不能再声明 `health`；另有 `last_run_ms`、`last_success_ms`。
- 操作：`start` 立即跑一次（已停用的先启用），`stop` 停用并终止正在跑的一轮，`restart` 重跑。正在跑的时候改时间表会被拒绝（重新加载会杀掉这一轮）；只改 argv/env 则下一轮生效。
- 只支持 `runtime = "launchd"`；Docker 声明带 `[schedule]` 会被拒绝。

**发布与回滚**：`deploy.kind = "release-dir"` 的服务，每个版本一个不可变目录 `~/srv/opt/<id>/releases/<rev>/`，由声明里的构建命令产出（例如 `git worktree` 检出某个 sha 后 `uv sync --frozen`；构建是 controller 的一次性子进程，有超时，输出存进部署记录）；成功后原子切换 `current` 链接、重启、过健康门禁，失败切回上一个目录并重启。`deploy.kind = "external"` 的服务由它自己的部署脚本更新，service-manager 只负责重启与观察。

**登录会话依赖**：LaunchAgent 只在 GUI 登录会话（`gui/$UID` 域）里运行。mini 现在开了自动登录、关了 FileVault，所以断电重启后会话自动出现、服务自动回来。service-manager 不引入特权 daemon、不改登录设置；controller 把"`gui/$UID` 域是否存在、自动登录是否开启、FileVault 是否开启"作为节点能力上报，域不存在时产生 `node.session_missing`。若将来开启 FileVault，重启后要有人登录一次服务才会运行（[plan.md 待决事项](./plan.md#待决事项)）。

**其他约束**：macOS 13+ 每新增一个 LaunchAgent 会弹一次"已添加后台项目"通知并列入"登录项与扩展"，用户在那里关掉的作业会静默加载失败——controller 检测到并报告。plist 必须属当前用户且不可被组/其他人写。

**还没纳入托管的 launchd 作业**（chrome-cookie-proxy、claude-rc-launcher、handshake-jobs 等）先登记为观察对象：`launchd` 源按 label 观察状态、退出码与重启次数。它们以后逐个改成 service-manager 的声明；chrome-cookie-proxy 自己持有用户的 FDA 与钥匙串访问，纳入前要确认改由 service-manager 启动后钥匙串访问仍然可用。

### 5.3 Linux：Docker

- **客户端**：自写薄客户端（tokio `UnixStream` + hyper 1.x），只覆盖用到的约 10 个端点；先 `GET /_ping` 协商 API 版本。不用 bollard（全量 OpenAPI 模型，体积与编译时间大，[research/linux.md §1](./research/linux.md)）。
- **托管容器**：名字 `service-manager-<id>`，标签 `service-manager.service`、`service-manager.revision`、`service-manager.spec-hash`；service-manager 只对带 `service-manager.service` 标签的容器做写操作。
- **声明 → 容器**：远程请求不透传 Engine API。controller 按策略自己构造 `HostConfig`：拒绝 `privileged`、host 的 PID/网络/IPC/user 命名空间、`seccomp/apparmor=unconfined`；`CapDrop=ALL`，只允许白名单里的 `CapAdd`；卷只允许命名卷和白名单根目录下的宿主路径；设备按节点白名单（例如 server 的 `/dev/dri`）；端口只允许绑 127.0.0.1 或 tailnet IP；日志驱动强制 `local` 并设大小上限；镜像必须按 digest 钉住。
- **部署**：pull `image@sha256:…` 并核对 `RepoDigests` → 停旧容器 → 改名为 `service-manager-<id>.prev` → 创建并启动新容器 → 健康门禁 → 成功删旧容器（保留旧镜像）；失败停新、改回、启动旧，产生 `deployment.failed` 与回滚事件。单节点非 HA，切换期间有短暂中断，这是声明过的取舍。
- **事件**：一条 `GET /events?filters=type=container` 长连接作为触发器。dockerd 只在内存里保留最近 256 条事件、重启即清空，所以真相以对账为准：重连后与每 60 s 列出并 inspect 带标签的容器，对比 `StartedAt`、`FinishedAt`、`ExitCode`、`OOMKilled`、`RestartCount`、`Health`，补出错过的事件。
- **指标**：直接读 cgroup v2（路径取自 `/proc/<pid>/cgroup`），网络读 `/proc/<pid>/net/dev`。server 上已验证 `docker` 组用户不经 sudo 可读。
- **compose 项目**：多容器项目（DSH 的 `dsh-event`：dsh-event、searxng、disk-watch）以 compose 文件为声明主体，后端是 `docker compose -p <project> up -d --wait` / `stop` / `restart`；生命周期、健康、指标、事件和单容器服务一样。项目自带的部署流程（DSH 的 `upgrade.sh request <sha>`：免构建 / 热替换插件 / 重启三条通路、重启前等回合、重启后续跑）作为声明里的 `deploy.command` 由 service-manager 调用，停止前的排空作为 `stop.pre` 命令。compose 文件同样过声明策略；超出策略的项（DSH 的自定义 seccomp、GPU 设备直通）在声明里显式列为例外，只有 `admin` 能批准。纳入时间见 plan 的 Phase 2。
- **controller 身份**：系统用户 `service-manager`，附加 `docker` 组。能访问 rootful Docker socket 等同 root，这一点写进文档；收敛靠上面的声明策略和 hub 侧的权限范围。

### 5.4 phm 与 openwrt

- **openwrt**：controller 由 procd 拉起。托管负载按需求默认走 Docker（OpenWrt 自带 `dockerd`，目前未运行；data-root 放 USB 盘，内置 eMMC 只剩几百 MB）。现在由 procd 跑的服务（正在部署的 llmgateway）先作为观察对象（`ubus call service list` 给出实例与 PID），之后改成 service-manager 的声明。若实测 dockerd + containerd 在 N1 上的常驻开销不可接受，再为 OpenWrt 加一个 procd 运行时——这是需求允许的"有具体理由才加原生后端"的情形，Phase 0 先测。
- **phm**：怎么用还没定。默认先只跑信息源：系统指标、`systemd` 单元观察（core、caddy、tailscaled、tinyproxy）、Caddy JSON 访问日志（按站点统计请求与 5xx）、证书到期、公网端点 HTTP 检查、`corectl status` 的插件状态变化。phm 没有 Docker、内存只有 961 MiB，平台 core 由 systemd 和它自己的 deployer/corectl 管理。controller 以系统用户 `service-manager` 运行，附加读日志所需的组（`systemd-journal`，Caddy 日志目录的属组 Phase 1 核实）。

## 6. 系统监控与指标

### 6.1 命名与类型

- 名字：`<域>.<对象>.<量>`，单位写进名字或元数据，统一 SI 基本单位：字节、秒、比例（0–1）、摄氏度、赫兹、瓦。例：`node.memory.used_bytes`、`node.cpu.utilization`、`service.memory.bytes`。
- 每个序列带：名字、标签（取值集合封闭）、单位、类型、节点、服务（如有）。
- 类型：`gauge`（瞬时值）、`rate`（由累计计数器在 controller 端差分得到的每秒速率）、`state`（离散状态，数值编码并附映射表）、`info`（几乎不变的值，如核数，只在变化时上报）。
- 累计计数器只在 controller 内存里出现。controller 差分时检测复位：数值变小、boot 时间变化、进程或容器启动时间变化；复位所在的区间记为缺失，不产生负值或尖峰。
- 缺失与零分开：采样失败或指标不适用的格子是 NaN；平台没有的指标根本不产生序列，并在节点能力清单里写明"不可用：原因"。超过 3 个采集周期没有新帧，API 标 `stale`。
- 基数上限：每节点默认最多 512 个序列，controller 端强制。标签只允许核序号、过滤后的真实挂载点与网卡、服务 id、传感器名；PID、容器 id 永不进入存储的序列。

### 6.2 节点指标

默认 10 s；标注 60 s 的为低频。完整的 API 出处与权限实测见 [research/macos.md](./research/macos.md) 与 [research/linux.md §7](./research/linux.md)。

| 指标 | macOS（无 sudo） | Linux（非 root） |
|---|---|---|
| `node.cpu.utilization`、`node.cpu.core.utilization{core}` | `host_processor_info` tick 差分 | `/proc/stat` 差分 |
| `node.cpu.logical`、`physical`、`performance`、`efficiency`（info） | `hw.*`、`hw.perflevel0/1.*` | `/proc/cpuinfo`、sysfs topology；无 P/E 时不产生 |
| `node.load.1m/5m/15m` | `getloadavg` | `/proc/loadavg` |
| `node.cpu.frequency_hz`、`node.temperature.celsius{sensor}`（60 s） | 私有 IOReport / IOHIDEventSystemClient（可选 feature，芯片代际会改通道名） | `scaling_cur_freq`、hwmon |
| `node.memory.total_bytes`（info）、`used_bytes` | `hw.memsize`；used = App + Wired + Compressed | MemTotal；used = MemTotal − MemAvailable |
| `node.memory.available_bytes` | **不产生**：macOS 没有 MemAvailable 的等价物 | MemAvailable |
| `node.memory.{app,wired,compressed,cached_files}_bytes` | `host_statistics64` 的 `vm_statistics64`（页大小 16 KiB，取 `vm_page_size`） | — |
| `node.memory.{cached,reclaimable}_bytes` | — | Cached、SReclaimable |
| `node.memory.pressure`（state：normal / warning / critical） | `kern.memorystatus_vm_pressure_level` + `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` 事件 | — |
| `node.memory.psi.{some,full}_avg60` | — | `/proc/pressure/memory`（文件不存在时不产生） |
| `node.swap.{total,used}_bytes` | `vm.swapusage` | `/proc/meminfo` |
| `node.swap.{in,out}_bytes_rate` | `swapins/swapouts` × 页大小 | `/proc/vmstat` `pswpin/pswpout` |
| OOM | 节点级不可用；服务级见 jetsam 退出原因 | `/proc/vmstat oom_kill` 增量 → `node.oom_kill` 事件 |
| `node.fs.{size,used,avail}_bytes{mount}`（60 s） | `getmntinfo`，APFS 按容器去重 | `statvfs` + `mountinfo` 过滤 |
| `node.disk.{read,write}_bytes_rate{device}`、`ops_rate` | IOKit `IOBlockStorageDriver` Statistics | `/proc/diskstats` |
| `node.disk.health{device}`（state，60 s） | 只有 SMART Verified / Failing | 不可用（smartctl 需 root 或 disk 组） |
| `node.net.{rx,tx}_bytes_rate{iface}`、`errors_rate`、`up` | `NET_RT_IFLIST2` 的 64 位 `if_data64`（`getifaddrs` 是 32 位，会回绕） | `/proc/net/dev`、`operstate` |
| `node.gpu.utilization`（60 s） | IOKit `IOAccelerator` `PerformanceStatistics` | AMD sysfs；Intel 不可用；NVIDIA 常驻 `nvidia-smi -l`（静态 musl 不能 dlopen NVML） |
| `node.gpu.memory_in_use_bytes{kind}` | `kind=unified`：GPU 正在使用的统一内存，不报 VRAM 总量 | `kind=dedicated` |
| `node.gpu.power_watts` | 私有 IOReport（可选） | NVIDIA `power.draw` |
| `node.uptime_seconds`、`node.boot_time`（info）、`node.process.count` | `kern.boottime`、`proc_listallpids` | `/proc/stat btime`、`/proc` |
| `node.tailscale.online`、`node.tailscale.peer_online{peer}`（60 s） | `tailscale status --json`（CLI 在 App 包内） | 同 |
| `controller.{rss_bytes,cpu_rate,spool_bytes,collect_seconds}` | controller 自身 | 同 |

### 6.3 服务指标

见 §5.1 能力表。补充：

- macOS 按 launchd 作业 PID 的进程树汇总（`proc_listchildpids`；全量扫描 771 个进程实测 2.05 ms）。内存报 `phys_footprint`（Activity Monitor 的"内存"列、jetsam 的判据），不报 RSS。
- `service.uptime_seconds`、`service.restarts`（转成事件）、`service.last_exit_code`（state）。
- 应用自定义指标：服务暴露 Prometheus 文本格式端点时，用 `prometheus` 源抓取白名单里的序列，计入该节点的序列上限。

### 6.4 进程检查

不持续采集进程明细。`GET /v1/nodes/<node>/processes?sort=cpu|memory&limit=N` 时，hub 下发命令，controller 扫描一次返回 PID、名字、PPID、CPU、内存（macOS 为 footprint）、启动时间、状态。macOS 上其他用户（root/系统）进程只能拿到身份，CPU/内存标为不可用。资源类告警触发时，hub 自动取一次前 10 名快照附在告警上，给后续排查和 AI controller 用。

## 7. 存储

只有 hub 有持久存储：一个 SQLite 文件（WAL，`synchronous=NORMAL`，`cache_size` 8 MiB，`mmap_size=0`）。controller 只有内存环形缓冲和 spool。

### 7.1 指标：按节点存"帧"

逐点一行（`series_id, ts, value`）的窄表要么按序列聚簇（每次写入改约 150 个散落的页，按 3 节点估算一天约 15 GB 的 WAL 写入），要么按时间聚簇（查一个序列要扫全部序列）。改为每节点每个采样时刻一行"帧"：

```sql
CREATE TABLE frame_schema (schema_id INTEGER PRIMARY KEY, node_id INTEGER, hash BLOB UNIQUE, columns TEXT);  -- 列 = 有序的序列描述（名字、标签、单位、类型）
CREATE TABLE frames_raw (node_id INTEGER, ts INTEGER, schema_id INTEGER, data BLOB, PRIMARY KEY (node_id, ts)) WITHOUT ROWID;  -- data = f32 小端数组，NaN = 缺失
CREATE TABLE frames_5m  (node_id INTEGER, ts INTEGER, schema_id INTEGER, data BLOB, PRIMARY KEY (node_id, ts)) WITHOUT ROWID;  -- 每列 (avg, min, max)
CREATE TABLE frames_1h  (/* 同上 */);
```

- 写入：每节点每 10 s 追加一行，落在该节点 B 树的右边缘，约 1 页；3 节点约每天几百 MB 的 SSD 写入（含 checkpoint），比窄表少两个数量级。
- 帧结构：controller 决定列顺序，每批带结构哈希；hub 不认识的哈希会要求 controller 发完整列表。服务增删、新挂载点出现时换新结构，旧帧仍按旧结构解析。
- 降采样：hub 在内存里累计当前 5 min 和 1 h 的 avg/min/max，区间结束写一行；hub 重启时从原始帧补算未完成的区间。
- 查询：按时间跨度自动选分辨率（≤ 48 h 原始，≤ 30 d 5 min，更长 1 h），扫描该节点区间内的行，按结构取出目标列，再按请求的 `step` 聚合。返回值里缺失为 `null`，并带 `resolution`、`stale`。
- 保留：每小时小批删除过期行，SQLite 复用空闲页，文件大小稳定。

容量模型（每节点 C 列，帧开销约 30 B）：原始 `8640 × (4C + 30)` B/天；5 min `288 × (12C + 30)`；1 h `24 × (12C + 30)`。C = 150 时：

| 层 | 默认保留 | 每节点 | 3 节点 |
|---|---|---|---|
| 原始 10 s | 7 天 | 38 MB | 114 MB |
| 5 min | 90 天 | 47 MB | 142 MB |
| 1 h | 2 年 | 32 MB | 96 MB |
| 合计 | | 117 MB | ≈ 350 MB（含 SQLite 开销 ≤ 420 MB） |

保留天数可配置；`service-manager hub storage-plan` 按实际列数打印预计稳态大小。原始数据量按此模型估算，Phase 1 实测后修正。

### 7.2 事件、告警与声明

```sql
CREATE TABLE events (seq INTEGER PRIMARY KEY, id TEXT UNIQUE, time INTEGER, type TEXT, source TEXT, subject TEXT,
                     node TEXT, service TEXT, severity INTEGER, trust TEXT, data TEXT);
CREATE INDEX events_type ON events(type, seq);   -- 另有 (node, seq)、(service, seq)
CREATE TABLE alerts (fingerprint TEXT PRIMARY KEY, rule_id TEXT, labels TEXT, state TEXT, severity INTEGER,
                     started_at INTEGER, resolved_at INTEGER, last_notified_at INTEGER, acked_by TEXT, ...);
CREATE TABLE alert_history (...);  CREATE TABLE silences (...);
CREATE TABLE specs (kind TEXT, id TEXT, revision INTEGER, body TEXT, applied_at INTEGER, applied_by TEXT, PRIMARY KEY (kind, id, revision));
CREATE TABLE deployments (...);  CREATE TABLE tokens (hash BLOB PRIMARY KEY, name TEXT, scopes TEXT, created_at INTEGER, expires_at INTEGER);
CREATE TABLE sink_cursors (sink TEXT PRIMARY KEY, seq INTEGER);
```

- 事件保留默认 30 天且不超过 20 万行（先到者为准）；告警历史保留 1 年。
- 声明（服务、源、规则、sink）带修订历史，回滚就是重新应用旧修订。
- 每天一次 `VACUUM INTO` 本地快照，保留 3 代。

## 8. 信息源与健康检查

### 8.1 源

源是 controller（或 hub）里的一个独立任务，有自己的配置、启用开关、状态和错误计数。一个源 panic 或超时，只把它自己标为 failing 并产生 `source.unavailable`，按退避重启；其他源不受影响。所有 I/O 都有超时。不做动态插件：新种类就是仓库里的新代码，长尾靠 `command` 和 `webhook`。

| 种类 | 位置 | 产出 |
|---|---|---|
| `system` | 每个 controller，常开 | 节点指标、`node.rebooted`、OOM 事件 |
| `launchd` | macOS controller | 托管与观察中的作业状态、退出、重启 |
| `docker` | Linux controller | 容器状态、退出、OOM、健康、cgroup 指标 |
| `systemd` | Linux controller | 指定单元的 ActiveState、NRestarts、退出状态（每 30 s 一次 `systemctl show`） |
| `http` / `tcp` / `command` | 任意 controller | 健康检查（§8.2） |
| `log` | 任意 controller | 尾随服务日志（文件或 Docker 日志），分级、按原因签名，经门禁产生 `log.error`；每服务错误行速率指标 |
| `cert` | 任意 controller | 按 SNI 连 TLS 端点，`cert.days_left{name}` 指标 |
| `caddy` | phm | Caddy JSON 访问日志 → 每站点请求速率、按状态类的速率 |
| `tailscale` | 每个 controller | 本机与对端在线状态；节点应广播的 Tailscale Services（如 `svc:bili`）缺失时产生 `node.tailscale_service_missing` 事件 |
| `prometheus` | 任意 controller | 抓取文本格式端点里白名单内的序列 |
| `webhook` | hub | 外部生产者推送事件（应用业务事件、UptimeFlare 等），按 token 限定类型前缀 |
| `escalate` | hub | 兼容 `warn` 的 `POST /escalate`，转成 `external.warn` 事件；不跑 controller 的机器（没有 Docker 的 Windows 机器等）继续用 |

日志门禁移植 AMS 的 `LogGate`：原因签名折叠数字、id、时间戳；只在原因**新出现**、**沉寂 12 h 后复发**、**抖动**（1 h 内 5 次，最多每 6 h 一条）时产生事件，其余只计数。每服务的原因表有上限（LRU 1000）。日志文件的变化用 kqueue `EVFILT_VNODE`（macOS）/ inotify（Linux）唤醒，不可用时退化为 2 s 一次 `stat`。

### 8.2 健康检查

- 种类：`http`（期望状态码范围）、`tcp`、`command`（argv，退出 0 为健康，输出截断）、`launchd`/`docker` 运行状态、容器自带 healthcheck。
- 参数：`interval_s`、`timeout_s`、`failure_threshold`（连续失败次数）、`recovery_threshold`（连续成功次数）、`start_grace_s`（启动或部署后这段时间内失败不计）。
- 状态机：unknown → starting（宽限期）→ healthy ⇄ unhealthy。只在跨过阈值时产生 `health.failed` / `health.recovered`。报过的失败一定有对应的恢复事件：controller 重启后首次成功、检查或服务被删、服务被停用时都会补发（未关闭的失败记在状态目录的 `open_failures.json`）。
- 不健康时不自动重启：进程在跑但持续不健康，只产生 `health.failed` 事件（带最近一次失败的详情和相关链接），由 DSH 决定是否经 API 重启。崩溃后的重启仍由 launchd / Docker 负责。
- 检查在服务所在节点本地运行，断线期间照常；结果随事件进 spool。
- 一个检查自身出错（DNS 失败、命令不存在）是源的故障，与"被检查对象不健康"分开报告。

## 9. 告警

在 hub 上，纯确定性规则，不调用任何模型。

**规则种类**：

| 种类 | 例 |
|---|---|
| `threshold` | 指标在窗口内的 avg/max/min/last 与阈值比较，持续 `for` 才触发；恢复用独立的 `resolve` 阈值与持续时间（滞回），短时尖峰不触发 |
| `event_count` | 某类事件在窗口内达到 N 次，例如 10 min 内 3 次 `service.crashed` = 崩溃循环 |
| `event_state` | 由事件直接驱动的状态，例如 `health.failed` 到 `recovered` 之间、`node.offline` 到 `online` 之间 |
| `absence` | 某节点或源在 N 分钟内没有数据 |

**生命周期**：inactive → pending（条件成立，等 `for`）→ firing → resolved。指纹 = 规则 id + 标签集，状态按指纹存，重复事件（同一 `id`）不会被计两次。

**通知策略**：触发、严重度升级、恢复时各通知一次；持续触发期间只在 `repeat_interval`（默认 12 h）后再提醒一次；同一节点在 `group_wait`（30 s）内触发的多条合成一条通知。静默（维护）按匹配条件（节点、服务、规则）加时限与原因，静默期间告警照常记录为 `silenced`、不发通知。ack 针对一个告警指纹，不针对单次出现。

**事件与告警的关系**：阈值规则进入 firing 时先产生事实事件 `resource.threshold`（恢复时 `resource.recovered`），再由告警层决定是否产生 `alert.fired` 和通知。静默只挡后者。

**默认规则**（阈值可改）：

| 规则 | 条件 | 严重度 |
|---|---|---|
| CPU 持续高 | `node.cpu.utilization` 10 min 平均 > 0.9 | warning |
| Linux 可用内存低 | `available_bytes / total_bytes` 5 min < 0.1，或 `psi.some_avg60` > 0.2 | warning |
| macOS 内存压力 | `pressure` ≥ warning 持续 5 min / = critical 持续 1 min | warning / critical |
| swap 抖动 | `swap.out_bytes_rate` 10 min 平均 > 10 MB/s | warning |
| 磁盘将满 | `fs.used` > 90% 或可用 < 5 GiB / > 95% | warning / critical |
| 节点离线 | `node.offline` 持续 2 min | critical |
| 崩溃循环 | 10 min 内 ≥ 3 次 `service.crashed` | error |
| 健康检查失败 | `health.failed` 未恢复 | error |
| 定时任务失败 | `job.failed` 或 `job.overdue`，到下一次 `job.succeeded` 为止 | error |
| 应用错误率 | `log` 源错误行速率或 Caddy 5xx 速率 5 min 超过阈值 | warning |
| 证书将过期 | `cert.days_left` < 14 / < 3 | warning / critical |
| 信息源不可用 | 源 failing 持续 5 min | warning |
| 数据过期 | 节点 stale 但仍 online（controller 采集卡住） | warning |

**sink**：

- `dsh`（主）：`POST https://dsh.<tailnet>/hooks/events`，ingest 来源 `service-manager`（DSH 侧要配一个 `EVENT_INGEST_TOKEN_SERVICE_MANAGER` 和订阅）；DSH 要求 kind 以来源名开头，sink 发出时加前缀，例如 `service-manager.alert.fired`。DSH 决定要不要、经哪个渠道告诉用户，与现有规则一致。
- `notify`（兜底）：只在 DSH sink 连续失败 10 min、或 hub 自身不可达时使用，调用 `api.lishuyu.app/notify/send`——与 server 上 `dsh-event-alert` 现在的兜底路径相同。
- `log`：只写本地文件，切换前的预演时用。
- 每个 sink 有持久化游标，至少一次投递，失败退避重试；消费方按事件 `id` 去重。

**谁来看 hub**：hub 由 procd `respawn` 拉起；phm 的 controller（数据中心，与 NY 家里的 openwrt、mini、server 不在同一故障域）做看门狗：连续 10 min 推不上 hub 时，直接经 `notify` 兜底发一条"hub 不可达"，恢复时再发一条。NY 家里整体断电或断网也由它报出。

## 10. 给外部 AI agent 的接口

### 10.1 事件格式

CloudEvents 1.0.2，structured JSON 模式；按规范手写约 30 行 serde 结构，不依赖一年没发版的 `cloudevents-sdk`。

```json
{
  "specversion": "1.0",
  "id": "01JF3Q8Y6V9K2M4N5P7R8S0T1A",
  "source": "/service-manager/mini/launchd",
  "type": "service.crashed",
  "subject": "service/kaorou-api",
  "time": "2026-12-13T02:31:07.412Z",
  "datacontenttype": "application/json",
  "seq": 48213,
  "node": "mini",
  "service": "kaorou-api",
  "severity": "error",
  "trust": "system",
  "correlationid": "deploy-7f3c",
  "data": {
    "exit_code": 1, "signal": null, "reason": "exited", "restarts_10m": 2,
    "links": { "service": "/v1/services/kaorou-api", "logs": "/v1/services/kaorou-api/logs?tail=200",
               "metrics": "/v1/metrics/query?node=mini&service=kaorou-api&from=-30m" },
    "untrusted": { "last_stderr": "…截断到 4 KiB，已去除控制字符…" }
  }
}
```

- `id`：生产者分配的 ULID，重试不变，hub 按它去重。`seq`：hub 分配的全局单调序号，消费游标。
- 扩展属性：`seq`、`node`、`service`、`severity`（debug/info/warning/error/critical）、`trust`（`system` = service-manager 自己的判定；`external` = 外部摄入）、`correlationid`（告警指纹、部署 id）。
- 来自日志、外部 webhook、应用输出的内容一律放进 `data.untrusted`，截断并去除控制字符。转给 AI agent 时它们是数据，不是指令。
- `data.links` 指向可按需取回的上下文，事件本身保持小。

**事件类型**：

| 类型 | 产生者 |
|---|---|
| `node.online` / `offline` / `rebooted` / `clock_skew` / `session_missing` / `oom_kill` | hub / controller |
| `service.registered` / `updated` / `unregistered` | hub |
| `service.started` / `stopped` / `crashed` / `restarted` | controller（`stopped` 只用于期望内的停止；非预期退出是 `crashed`） |
| `health.failed` / `recovered` | controller |
| `resource.threshold` / `recovered` | hub |
| `deployment.started` / `completed` / `failed` / `rolled_back` | controller |
| `alert.fired` / `resolved` / `acknowledged` | hub |
| `source.unavailable` / `recovered` | controller / hub |
| `log.error` | controller（经门禁） |
| `operation.requested` / `completed` / `rejected` | hub（管理操作审计） |
| `data.gap` | controller |
| `external.<来源>.<类型>` | hub（摄入，`trust=external`） |

定频指标采样永远不变成事件。

### 10.2 投递

- **长轮询**（`service-manager events --follow` 的底层）：`GET /v1/events?after=<seq>&type=service.*&node=mini&service=&min_severity=warning&limit=100&wait=30`。有新事件立即返回，否则 30 s 后返回空列表和当前 `seq`。
- **SSE**：`GET /v1/events/stream?…`，每条 `id: <seq>`，断线用 `Last-Event-ID` 续传。浏览器界面和常驻消费者用。
- **推送**：sink（§9）。
- **续传与缺口**：游标早于保留窗口时返回 `410 Gone` 和最早可用的 `seq`，消费方明确知道自己漏了数据，而不是悄悄从中间接上。
- 消费方自己保存游标；hub 只为 sink 保存游标。

### 10.3 查询接口

| 端点 | 用途 |
|---|---|
| `GET /v1/state` | 一次拿全局摘要：节点（连通、新鲜度、关键资源）、服务（七个维度）、源、活跃告警。给 AI agent 作为第一次调用 |
| `GET /v1/nodes/<node>`、`/v1/services/<id>`、`/v1/sources` | 明细 |
| `GET /v1/metrics/catalog?node=` | 该节点有哪些序列、单位、类型、不可用的指标及原因 |
| `GET /v1/metrics/query?node=&metric=&labels=&service=&from=&to=&step=&agg=` | 历史查询 |
| `GET /v1/alerts?state=firing`、`/v1/alerts/<fingerprint>` | 告警与其相关事件、触发时的进程快照 |
| `GET /v1/health` | 全部健康检查当前状态 |
| `GET /v1/services/<id>/logs?tail=&since=&grep=` | 经 controller 按需取回，字节与时长有上限 |
| `GET /v1/nodes/<node>/processes?sort=&limit=` | 经 controller 按需扫描 |
| `POST /v1/ingest/events` | 外部生产者写事件（CloudEvents 批量格式），token 限定类型前缀 `external.<前缀>.*` |

例：节点持续内存压力时，DSH 的 `service-manager events --follow` 收到 `alert.fired`（规则 `macos-memory-pressure`，附前 10 名进程快照），再按需执行 `service-manager metrics mini node.memory.pressure --since 1h --json`、`service-manager state --json`——不需要持续轮询或消费原始指标。

**AI agent 只用 CLI，不做 MCP。** Claude Code 和 DSH 都调 `service-manager` 命令行：每个命令都有 `--json` 输出；`service-manager events --follow --after <seq> --json` 续传事件流；`service-manager state --json` 拿全局摘要。CLI 是静态单文件，DSH 的容器里放一份即可。上面的 HTTP 端点是 CLI 的底层传输，也服务浏览器界面，但对 agent 的约定接口是 CLI。

### 10.4 管理操作与权限

- 端点：`POST /v1/services/<id>/actions/{start,stop,restart}`、`/deploy`、`/rollback`、`POST /v1/silences`、`POST /v1/apply`（声明）。
- 每个写请求带 `Idempotency-Key`；hub 保存结果 24 h，同键重放返回同一结果，重复投递的事件或重试不会造成重复操作。
- 排空型服务的停止与重启先跑声明里的前置条件命令（例如烤肉 daemon：有在跑的 ffmpeg 或任务时拒绝），不通过返回 `rejected` 并产生 `operation.rejected`。维护静默期间拒绝非 `admin` 的操作。
- service-manager 自己不做自动修复。DSH 是以后的修复者：它订阅事件，按需调用这些端点；给它的 token 决定它能操作哪些服务。
- 外部 AI agent 默认只有读和订阅权限，操作权限按服务逐个授予（§12）。

## 11. 管理界面

- **CLI**：`service-manager status`、`service-manager nodes`、`service-manager services [--node]`、`service-manager start|stop|restart <id>`、`service-manager deploy <id> --rev <sha|digest>`、`service-manager rollback <id>`、`service-manager logs <id> [-f] [--since] [--tail]`、`service-manager top <node> [--sort memory]`、`service-manager metrics <node> <metric> --since 6h`、`service-manager events [-f] [--type] [--after]`、`service-manager alerts`、`service-manager silence add <匹配> <时长> <原因>`、`service-manager apply -f <目录> [--dry-run]`、`service-manager secret set <id> <NAME>`（值从 stdin）、`service-manager token create --scope …`。默认人读的表格，`--json` 给 controller。
- **API**：§10，所有 CLI 能做的都有对应端点。
- **浏览器界面**：只在 hub 里，内嵌静态文件（原生 JS + uPlot 1.6.32，总量 < 150 KB，无构建步骤），其他节点不跑前端。页面：总览（每节点一张卡：连通与新鲜度、CPU、内存/压力、磁盘、网络、GPU；活跃告警条）→ 节点详情（时间范围 1h/6h/24h/7d/30d 的图表，按需进程前 N）→ 服务（按节点分组：七个维度、CPU、内存、重启、最近部署，带操作按钮）→ 服务详情（图表、日志尾随、部署历史、事件）→ 信息源 → 事件时间线（筛选）→ 告警（活跃、历史、静默）。服务失败事件以标记叠在同一时间轴的资源曲线上，用来对照"崩溃前内存在涨"这类关联。实时更新走 SSE。
- 访问：经 `tailscale serve` 的 HTTPS；用 Tailscale 注入的身份头识别 tailnet 用户（Phase 3 核实头部行为），否则退回 token 登录。

## 12. 安全与权限

| 权限范围 | 能做什么 | 默认给谁 |
|---|---|---|
| `read` | 状态、指标、告警、健康 | 用户的 CLI、DSH、Claude Code 会话 |
| `events` | 读事件、订阅 | 同上 |
| `logs` | 取服务日志（可能含敏感内容，单列） | 用户的 CLI；AI agent 按需授予 |
| `processes` | 进程快照（不含命令行参数） | 同上 |
| `ingest:<前缀>` | 写 `external.<前缀>.*` 事件 | 每个外部生产者一个 token，不能写别的前缀 |
| `operate:<服务列表>` | 启停、重启 | 显式授予；DSH 拿到它现在经 service-ops 能操作的那些服务 |
| `deploy:<服务列表>` | 部署、回滚、改声明 | 显式授予 |
| `admin` | 全部，含 token、规则、源、secret 写入 | 只给用户本人 |
| `node:<id>` | controller 专用：只能推自己节点的数据、取自己的命令 | 每个 controller |

- token 是高熵随机串，hub 只存 SHA-256；可设过期；外部生产者的 token 不带任何管理权限。
- hub 只监听 tailnet IP 与 127.0.0.1，不在公网暴露；phm 上的 controller 不监听任何端口。
- secret 写入后不可读回：`service-manager secret set` 经 hub 转发给对应节点的 controller，落 0600 文件；API、日志、事件、`status`、诊断输出只出现名字。Docker 服务的 secret 以环境变量注入，`docker inspect` 能看到——只有等同 root 的 `docker` 组用户能看，写进文档。
- 日志、外部事件、应用输出都是不可信数据（§10.1），在 hub 和 controller 里只截断、去控制字符、存储，不解释。
- macOS 日常管理与监控全部不需要 sudo；需要特权的硬件指标（SMART 详情、私有 IOReport 之外的功耗）标为不可用，不强求特权。
- Linux 上 controller 能访问 Docker socket 等同 root：用专用用户、systemd 加固（`NoNewPrivileges`、`ProtectSystem=strict`、`ReadWritePaths` 只给状态目录）、声明策略收窄能创建的容器。

## 13. 可靠性

| 需求 §15 | 机制 |
|---|---|
| service-manager 崩溃，负载照跑 | 服务由 launchd / dockerd 监管与持久化；每个服务的 `launch` 父进程与 controller 互相独立，controller 崩溃不影响它们；controller 不持有服务的 fd |
| 节点断网，本地服务照跑 | 同上；controller 本地继续采集与检查 |
| hub 不可用，本地监控照跑 | controller 写 spool（64 MiB 上限），重连后幂等重放 |
| 事件消费方断线可续传 | `seq` 游标 + 长轮询 / SSE `Last-Event-ID`；过期游标返回 410 |
| 重复事件不产生重复告警或操作 | 事件按 `id` 唯一；告警按指纹；操作按 `Idempotency-Key`；命令有过期时间 |
| 陈旧观察与当前观察可区分 | 新鲜度维度、`stale` 标记、节点离线时服务显示 `unknown` |
| 不可用指标与零值可区分 | NaN 缺失 + 能力清单里的"不可用：原因" |
| 一个源失败不影响其他 | 每源独立任务、超时、退避重启 |
| 缓冲与存储有界 | 内存环 30 min；spool 64 MiB；事件 30 天 / 20 万行；指标分层保留；日志轮转（macOS 每服务 2 × 64 MiB，Docker `local` 驱动 5 × 20 MiB） |

## 14. 技术选型

| 关注点 | 选择 | 理由 | 不选 |
|---|---|---|---|
| 二进制形态 | 一个 `service-manager`，多模式 | 实验里 tokio + axum + SQLite + serde 的 release 二进制 1.44 MB，拆分省不了多少，单文件分发最简单 | 多二进制 |
| 异步运行时 | tokio `current_thread` | 空闲零唤醒；阻塞的 SQLite 查询放 `spawn_blocking` | 多线程运行时（多几 MB RSS）；smol（2024 年后未发版） |
| HTTP | axum 0.8（服务端，含 unix socket）+ hyper 1.x client（hub 与 Docker） | SSE、超时、长连接现成 | reqwest（体积大）；tiny_http（停更） |
| TLS | 不内置 | tailnet 已加密；浏览器经 `tailscale serve` | rustls（+1–2 MB） |
| 存储 | rusqlite（bundled），仅 hub | 一个文件装指标帧、事件、告警、声明 | redb（KV，降采样要自写）；fjall（后台 compaction）；外部 TSDB |
| 系统指标 | 自写：macOS `libc` + `mach2` + `core-foundation` + `io-kit-sys`（约 1k 行），Linux 读 procfs/sysfs（约 600 行） | 精确语义（pressure、footprint、64 位网卡计数）、低开销 | sysinfo（缺关键指标，进程刷新重） |
| Docker | 自写薄客户端 | 只用约 10 个端点 | bollard（全量模型） |
| plist | `plist` 1.10 | serde 读写 | — |
| 事件格式 | CloudEvents 1.0.2 手写结构 | 标准、简单 | cloudevents-sdk（停滞） |
| 指标导出 | 可选 `/metrics`（Prometheus 文本格式，手写几十行） | 以后能接 Grafana，零依赖 | prometheus-client |
| 日志 | `tracing` + `tracing-subscriber`（fmt、env-filter） | 结构化、可按模块调级别，便于排障与性能分析 | println |
| 其他 | serde、serde_json、toml、ulid、sha2、`time` | | chrono |
| CLI 解析 | `lexopt` 手写子命令；Phase 0 若可维护性差再测 clap 的体积 | 体积 | — |
| 构建 | darwin 两目标原生 cargo；linux-musl 两目标 `cargo-zigbuild`；GitHub Actions 矩阵出四个产物 + `SHA256SUMS` | 不需要 Docker | cross |
| 分配器 | musl 默认分配器起步，基准后再评估 mimalloc | 低 RSS | jemalloc |
| macOS 授权 | service-manager 自己是 TCC/FDA 宿主：Developer ID 签名、固定 identifier 与路径，授权只给它一次，服务继承 | 少一层组件；升级不需要重新授权 | 保留 tcc-host 作为独立宿主（多一个组件、多一份 allowlist 要同步） |

## 15. 资源预算

预算是验收标准，Phase 0/1 按 [plan.md](./plan.md) 的基准方法实测后可以修正，但每次修正要写明数据。

| 组件 | 指标 | 预算 |
|---|---|---|
| `service-manager` 二进制 | 每个目标 stripped 大小 | ≤ 6 MB（含 hub 与 UI） |
| controller | 启动到第一帧 | ≤ 500 ms |
| controller | 空闲 RSS | Linux ≤ 10 MB；macOS ≤ 15 MB |
| controller | 平均 CPU（10 s 采集，20 个服务，10 个检查） | ≤ 0.2% 单核（每 tick ≤ 20 ms CPU） |
| controller | 每多一个服务 / 一个源的内存 | ≤ 64 KB / ≤ 32 KB |
| controller | 断线 24 h | RSS 增长 ≤ 2 MB；spool ≤ 64 MiB |
| hub | 空闲 RSS（3 节点） | ≤ 30 MB（SQLite cache 8 MiB） |
| hub | 平均 CPU | ≤ 0.5% 单核 |
| hub | 稳态磁盘 | 指标 ≤ 420 MB，事件 ≤ 200 MB |
| hub | 事件摄入 | ≥ 2,000 条/s 持续 |
| hub | 查询 p95 | 24 h 单序列 ≤ 200 ms；7 d ≤ 500 ms |

对照（mini 现状，[survey/mini.md](./survey/mini.md)）：管理与告警面本身约占 266 MB RSS（harness 34、ams-watch 服务 41、intake 29、journal-gate 102、ams-log-rotate 20、LaunchAgent 版 ams-watch 约 40），空转的 colima VM 另占约 0.25 GB。service-manager controller 替代前者后，mini 至少腾出 240 MB。

## 16. 被否决的备选方案

| 方案 | 否决理由 |
|---|---|
| 继续用 AMS，补指标与多节点 | 监管者结构（P1）与 Python 运行时（P3）正是要去掉的东西 |
| 采用现成平台（Komodo、Beszel、Netdata、Prometheus 全家） | 没有一个管 launchd；Komodo 要 MongoDB/FerretDB；都没有带游标的事件 API（[research/stack.md §6](./research/stack.md)）。借鉴 Beszel 的 agent 主动连 hub、Gatus 的声明式检查 |
| 每个节点自存历史，hub 联邦查询 | 节点离线时恰好查不到它离线前发生了什么；离线检测本来就需要另一方 |
| 告警规则在 controller 本地评估 | 规则与去重逻辑分散到每个节点；健康检查状态机是例外（必须本地） |
| hub 主动连 controller | 每个节点都要监听端口、ACL 要放行 hub → 每个节点；controller 主动连接只需一条 |
| 每点一行的窄表 | 写放大大两个数量级，或查询要扫全部序列（§7.1） |
| macOS 上用 LaunchDaemon 跑服务以摆脱登录会话 | 需要特权安装，需求明确不允许悄悄引入；现有自动登录已满足无人值守 |
| Linux 上原生进程 + systemd 单元 | 需求指定 Docker；隔离与限额 Docker 现成 |
| 在 phm 上装 Docker | 1 GB 内存，core 已由 systemd + 自带 deployer 管好 |
| `service-manager launch` 直接 `execve` 成服务 | `execve` 后 TCC 身份变成服务自己的程序，FDA 丢失（§2.3） |
| 不健康时由 service-manager 自动重启 | 修复交给 DSH；service-manager 只交出事件，规则里不藏修复逻辑 |
| hub 放 server | server 跑着 DSH（3.7 GiB），它出问题时监控、告警与 DSH 一起倒下 |
| hub 放 phm | 只有 1 GB 内存且是公网边缘；改由它做 hub 看门狗，用上它独立的故障域 |
| 渐进迁移、新旧长期并存 | 用户要求直接切换；以切换前的完整预演和一键回退代替长期并存（[plan.md](./plan.md)） |
