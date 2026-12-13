# Linux 节点 agent（Rust, musl 静态, Docker 托管服务）调研

核查方式：crate 版本/依赖取自 crates.io API（2026-12-12 实查）；Docker 最新版本取自 GitHub releases（docker-v29.10.2，bollard-stubs 对应 API 1.57 / engine 29.10）。其余行为结论来自官方文档与内核文档，标注“未本机实测”的需在目标机验证。

实查版本：bollard 0.22.0（2026-11-30）· procfs 0.18.0（2025-08，更新放缓）· sysinfo 0.40.5（2026-11-30）· nvml-wrapper 0.13.0 · mimalloc 0.1.52 · tikv-jemallocator 0.8.0 · sd-notify 0.5.0 · hyper 1.13.1 · hyperlocal 0.9.1（2024-07 后未发版）· ureq 3.6.0 · cargo-zigbuild 0.24.1。

## 1. Docker Engine API 客户端
- 结论：bollard 维护活跃（每个 Engine 版本跟进 stubs），但**非可选依赖**就包含 tokio、hyper 1、serde/serde_json/serde_urlencoded、futures、url、http-body-util；默认 feature `http`+`pipe` 拉 hyper-util + hyperlocal。`default-features=false, features=["pipe"]` 可只留 unix socket，去掉 rustls/ssh/buildkit。bollard-stubs 是 OpenAPI 生成的全量模型，编译慢、体积大。
- 体积量级（经验值，未本机实测）：tokio+hyper+serde 的最小 HTTP 客户端 release+strip+LTO 约 1.5–3 MB；加 bollard 全量 stubs 再 +1–3 MB。RSS 主要来自 tokio 运行时与反序列化缓冲，几 MB 级。
- 推荐：agent 只需约 10 个 endpoint（/containers/json、inspect、create/start/stop/remove、/events、/logs、/images/create、/_ping、/version）。**自写薄客户端**：`tokio::net::UnixStream` + `hyper` 1.x client（http1 handshake，无需 hyperlocal）+ 只为用到字段定义的 serde 结构（`#[serde(default)]`，忽略未知字段）。若 agent 不想用 tokio，可用阻塞式 `ureq` 3（需自定义 unix connector，3.x 支持 Transport/Connector 抽象）或手写 HTTP/1.1（流式 /events 用 chunked 解码即可）。调用 `docker` CLI 作为兜底（compose、复杂操作），不在热路径。
- 坑：API 版本协商——请求路径带 `/v1.xx/`，先 `GET /_ping` 读 `API-Version` 头；Docker 29 已提高最低 API 版本（旧客户端版本会被拒），使用协商版本而非硬编码老版本。
- 来源：https://crates.io/crates/bollard · https://github.com/fussybeaver/bollard/blob/master/Cargo.toml · https://docs.docker.com/reference/api/engine/ · https://docs.docker.com/reference/api/engine/#api-version-matrix

## 2. 事件 `GET /events`
- 结论：流式 JSON（每行一个对象），支持 `since`/`until`（unix 时间戳或 RFC3339）和 `filters`（`{"type":["container"],"event":["die","start","health_status","oom","restart"],"label":["managed-by=agent"]}`）。dockerd 在内存里保留最近 **256 条**事件（daemon/events 包的 ring buffer，非持久化），**dockerd 重启即清空**。因此 `since` 只能补齐短时断连且事件量不大的情况。
- 推荐：事件只作“触发器”，真相源是周期 reconcile：重连后先 `GET /containers/json?all=1&filters={"label":[...]}` + inspect，对比本地快照（`State.Status`、`State.StartedAt`、`State.FinishedAt`、`State.ExitCode`、`State.OOMKilled`、`RestartCount`、`State.Health.Status`、`State.Health.Log[-1]`）合成错过的事件；再用 `since=<last_seen.timeNano>` 订阅以去重。`RestartCount` 增量 + `FinishedAt` 变化可准确推断丢失的 die/restart。
- health_status 事件格式：`{"Type":"container","Action":"health_status: healthy"|"health_status: unhealthy"|"health_status: starting","Actor":{"ID":...,"Attributes":{"name":..., "image":..., 以及容器 labels}},"time":..,"timeNano":..}`——Action 带冒号后缀，过滤时 `event=health_status` 可匹配。die 事件 Attributes 含 `exitCode`。
- 坑：`time` 秒精度，去重用 `timeNano`+ID+Action；`restart` 策略触发的重启会产生 die→start；`docker restart` 产生 kill/die/stop/start/restart。
- 来源：https://docs.docker.com/reference/api/engine/version/v1.47/#tag/System/operation/SystemEvents · https://docs.docker.com/reference/cli/docker/system/events/ （“returns the last 256 log events” 说明）· https://github.com/moby/moby/blob/master/daemon/events/events.go

## 3. 容器资源指标
- 结论：`/containers/{id}/stats?stream=false` 默认会等一个采样周期（约 1–2 s）以填充 precpu；`one-shot=true`（API ≥1.41）跳过等待但 precpu 为空，需自己做差分。每次调用 dockerd 仍读 cgroup + 进 netns 读网卡，N 个容器 N 次请求，开销在 dockerd 侧。
- 推荐：**直接读 cgroup v2**，自己做差分：
  - systemd driver（主流发行版默认）：`/sys/fs/cgroup/system.slice/docker-<full-id>.scope/`
  - cgroupfs driver：`/sys/fs/cgroup/docker/<full-id>/`
  - 判断：`docker info` 的 `CgroupDriver`/`CgroupVersion`，或读容器主进程的 `/proc/<pid>/cgroup`（`0::/...` 一行，最稳，覆盖 `--cgroup-parent` 和 rootless 的 `user.slice/user-<uid>.slice/user@<uid>.service/...`）。
  - 文件：`cpu.stat`（usage_usec, throttled_usec, nr_throttled）、`memory.current`、`memory.stat`（anon/file/…，“used”=current−inactive_file，与 docker CLI 一致）、`memory.max`、`memory.events`（oom、oom_kill）、`io.stat`（rbytes/wbytes per maj:min）、`pids.current`、`cpu.pressure`/`memory.pressure`/`io.pressure`（每容器 PSI）。
  - 网络：读 `/proc/<pid>/net/dev`（pid 来自 inspect `State.Pid`）——/proc/<pid>/net 反映该进程 netns，无需 setns；host 网络模式的容器会读到宿主网卡，需识别 `HostConfig.NetworkMode`。
- 权限：cgroup 文件默认 0444，非 root 可读；`/proc/<pid>/net/dev` 对其他用户的进程通常可读（受 `hidepid` 挂载选项影响）。拿容器 ID/Pid 仍需 Docker socket。
- 坑：cgroup v1 主机（老 CentOS 7 等）路径/文件全不同，建议只支持 v2 并在 v1 上降级到 stats API；容器重启后 cgroup 路径不变但计数器重置，按 StartedAt 判断复位。
- 来源：https://docs.docker.com/reference/api/engine/version/v1.47/#tag/Container/operation/ContainerStats · https://docs.docker.com/engine/containers/runmetrics/ · https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html

## 4. Docker socket 安全
- 结论：能访问 rootful `/var/run/docker.sock` ≈ root（可创建 privileged + bind `/` 的容器）。docker 组与 root 等价，加组不降权，只是少了 root 进程本身的其他能力。
- 选项取舍：
  - agent 以 root 跑：简单；读 cgroup/proc 全权限；风险集中在 agent 自身漏洞。配 systemd 加固（`NoNewPrivileges`、`ProtectSystem=strict`、`ReadWritePaths=` 状态目录、`CapabilityBoundingSet=` 收窄）——但持有 socket 本质仍等价 root。
  - 专用用户 + docker 组：推荐默认；进程无直接 root 能力，减小非 Docker 路径的爆炸半径。
  - rootless Docker：真正降权，代价是端口<1024、cgroup 委派、overlay/网络性能（slirp4netns/pasta）、部分存储驱动受限；适合多租户/不信任场景，不作默认。
  - docker-socket-proxy（tecnativa、或 wollomatic/socket-proxy）：只按 endpoint/方法放行，**不检查请求体**，放行 POST /containers/create 就等于放行 privileged。对本 agent 价值有限。
  - **agent 内部白名单（推荐核心措施）**：远程请求不透传 Engine API，只接受声明式 spec（镜像、env、端口、资源限额、命名卷），由 agent 自己构造 `HostConfig`：强制 `Privileged=false`、`CapDrop=["ALL"]`+有限 CapAdd 白名单、禁止 `Binds` 到宿主路径（只允许命名卷或白名单目录）、禁止 `PidMode/NetworkMode/IpcMode=host`、`Devices` 白名单、`SecurityOpt` 不允许 `seccomp=unconfined`/`apparmor=unconfined`、`UsernsMode` 不允许 host、强制 label `managed-by=agent`，且只对带该 label 的容器执行 stop/rm。另可要求镜像来自白名单 registry 并按 digest 钉住，下发 spec 需签名（控制面私钥，agent 只持公钥）。
- 可选附加：dockerd `userns-remap`、authorization plugin（如 OPA authz）在 daemon 侧强制同样策略，防 agent 被攻破后绕过（需 root 改 daemon.json）。
- 来源：https://docs.docker.com/engine/security/#docker-daemon-attack-surface · https://docs.docker.com/engine/security/rootless/ · https://github.com/Tecnativa/docker-socket-proxy · https://docs.docker.com/engine/extend/plugins_authorization/ · https://docs.docker.com/engine/security/userns-remap/

## 5. 部署/更新/回滚
- 结论：两条路都可行。`docker compose` v2 是 Go 插件（`docker compose`），`up -d` 幂等收敛、处理网络/卷/依赖顺序，标签 `com.docker.compose.project` 可用于观测；缺点：外部进程（启动数十 MB RSS、数百 ms）、错误只能解析文本/`--progress json`、版本差异、需在每台机器装插件、spec 语义被 compose 扩展（安全白名单要在生成 yaml 前做）。Engine API 直连：零外部依赖、错误结构化、白名单好控；要自己实现 pull→create(新名)→stop 旧→start 新→健康检查→rm 旧，网络/卷创建也自己做。
- 推荐：单容器服务为主时**直接 Engine API**（逻辑约几百行）；多容器项目可选后端 compose（agent 生成 compose.yaml 到 `/var/lib/agent/projects/<name>/`，调用 `docker compose -p <name> up -d --remove-orphans --wait`），两者共用同一白名单 spec。
- 钉版本/回滚：下发 `image@sha256:<digest>`；pull 后用 `/images/{name}/json` 的 `RepoDigests` 校验；本地持久化每个服务的 `current_digest`/`previous_digest` 和完整 spec；回滚 = 用 previous spec 重建容器；保留上一版镜像（清理时排除 previous digest）。容器 label 写 `agent.spec-hash`，reconcile 比对 hash 决定是否重建。
- live-restore：`/etc/docker/daemon.json` `"live-restore": true` 让 dockerd 重启/升级时容器不停；agent 崩溃本来就不影响容器（Docker 负责重启策略）。agent 要容忍 dockerd 短暂不可用（socket 断开→指数退避重连→全量 reconcile）。注意 live-restore 与 Swarm 不兼容。
- 来源：https://docs.docker.com/reference/cli/docker/compose/up/ · https://docs.docker.com/compose/how-tos/project-name/ · https://docs.docker.com/engine/daemon/live-restore/ · https://docs.docker.com/reference/api/engine/version/v1.47/#tag/Container/operation/ContainerCreate

## 6. 日志
- 结论：`GET /containers/{id}/logs?stdout=1&stderr=1&follow=1&since=<ts>&tail=N&timestamps=1`。非 TTY 容器为多路复用流：每帧 8 字节头 `[stream(0=stdin,1=stdout,2=stderr), 0,0,0, size u32 big-endian]` + payload；TTY 容器是原始字节流（inspect `Config.Tty` 判断）。响应 Content-Type `application/vnd.docker.multiplexed-stream`（API ≥1.42）。
- 大小上限：daemon.json `"log-driver":"local"`（默认 20MB×5 文件、压缩）或 `json-file` + `"log-opts":{"max-size":"10m","max-file":"3"}`（json-file 默认**不轮转**，必须设）；也可每容器在 create 的 `HostConfig.LogConfig` 设置，agent 白名单里强制设置。
- 推荐：agent 不复制、不存日志；控制面请求时代理 `/logs`（tail+since，限制最大字节与时长，follow 有超时和并发上限）。只有 `json-file`/`local`/`journald` 支持读取。
- 来源：https://docs.docker.com/reference/api/engine/version/v1.47/#tag/Container/operation/ContainerAttach （stream format 说明）· https://docs.docker.com/engine/logging/drivers/local/ · https://docs.docker.com/engine/logging/drivers/json-file/

## 7. 节点指标（非 root 全部可读）
- `/proc/stat`（cpu 行差分）、`/proc/meminfo`（MemAvailable，内核≥3.14）、`/proc/pressure/{cpu,memory,io}`（PSI：内核≥4.20 且 `CONFIG_PSI=y`；部分发行版需 `psi=1` 启动参数，文件不存在时降级）、`/proc/vmstat`（pswpin/pswpout、`oom_kill` 计数，内核≥4.13）、`/proc/diskstats`（过滤 loop/ram/分区）、`/proc/net/dev`（过滤 veth*/docker0/br-*）、`statvfs`（`nix::sys::statvfs` 或 `rustix::fs::statvfs`，按 /proc/self/mountinfo 选真实文件系统）、`/sys/class/hwmon/hwmon*/temp*_input`（毫摄氏度，`name` 文件区分 coretemp/k10temp/nvme）、`/sys/class/thermal/thermal_zone*/temp`、`/sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq`（kHz；VM 内常缺失）。
- crate 对比：`procfs` 0.18 是 /proc 的逐文件类型化解析器，按需读、无后台线程、开销最低，但发版放缓、不覆盖 sysfs/PSI 以外部分（含 PSI 模块）。`sysinfo` 0.40 跨平台、维护活跃，但刷新粒度粗（refresh 会遍历进程列表等，需用 `RefreshKind`/`*RefreshKind` 精确收窄），类型与跨平台抽象带来额外分配，不暴露 PSI/vmstat/oom。
- 推荐：Linux 侧**自写解析**（每个文件几十行，复用一个 `String` 缓冲，`pread` 重读已打开的 fd 以免反复 open），或用 procfs 的子集；macOS 侧另做实现（sysinfo 可用在 macOS）。
- OOM 检测：节点级 `/proc/vmstat oom_kill` 增量；容器级 cgroup `memory.events` 的 `oom_kill`（可 inotify/poll 该文件，内核会发 modify 通知，零轮询）+ Docker `oom` 事件 + inspect `State.OOMKilled`；dmesg 受 `kernel.dmesg_restrict` 限制需 CAP_SYSLOG，不依赖。
- 来源：https://www.kernel.org/doc/html/latest/accounting/psi.html · https://www.kernel.org/doc/html/latest/filesystems/proc.html · https://www.kernel.org/doc/html/latest/hwmon/sysfs-interface.html · https://crates.io/crates/procfs · https://crates.io/crates/sysinfo · https://docs.rs/sysinfo/latest/sysinfo/

## 8. GPU
- 结论：完全静态 musl 二进制**不能 dlopen glibc 的 libnvidia-ml.so**（静态 musl 的 dlopen 是空桩，返回失败；即使动态 musl 也无法加载 glibc 库）。`nvml-wrapper` 0.13 用 libloading 在运行时 dlopen，因此在 musl 静态目标下不可用。
- 推荐：
  - NVIDIA：检测 `nvidia-smi` 存在后，常驻一个 `nvidia-smi --query-gpu=index,uuid,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw,clocks.sm --format=csv,noheader,nounits -l <秒>` 子进程（-l 循环模式，避免每次 fork + 驱动初始化的数百 ms 开销），逐行解析；或按需单次执行。另一路：如需 NVML 精度，可发一个 glibc 动态链接的小 helper 二进制（可选组件）。
  - AMD (amdgpu)：`/sys/class/drm/card*/device/gpu_busy_percent`、`mem_info_vram_used`/`mem_info_vram_total`、`hwmon/*/temp1_input`、`power1_average`。
  - Intel：i915/xe 没有简单的 busy 百分比文件；需 perf PMU（需权限）或 `intel_gpu_top -J`；低优先级，只报频率 `gt_cur_freq_mhz`。
- 来源：https://docs.nvidia.com/deploy/nvidia-smi/index.html · https://crates.io/crates/nvml-wrapper · https://wiki.musl-libc.org/functional-differences-from-glibc.html · https://docs.kernel.org/gpu/amdgpu/thermal.html

## 9. 静态 musl 构建
- malloc：musl 自带 mallocng 在多线程高频分配下慢，但 RSS 偏低。本 agent 分配量小、低并发，**可先用 musl 默认**；若用 tokio 多线程 + 大量 JSON 解析再换 `mimalloc`（0.1.52，RSS 通常比 jemalloc 小、体积小）；jemalloc 起步 RSS 更高（arena/后台线程），对“极低 RSS”目标不优先。建议用 tokio `current_thread` 运行时 + 默认分配器起步，基准后再决定。
- DNS：Rust std `ToSocketAddrs` 走 musl `getaddrinfo`：只读 /etc/resolv.conf 前 3 个 nameserver、并发查询、不支持 `search`/`domain` 的部分行为差异（旧 musl 无 TCP 回退，musl ≥1.2.4 已加 TCP fallback）、无 nsswitch（mDNS/systemd-resolved 的 nss 不可用，但 resolv.conf 指向 127.0.0.53 时可用）。若控制面地址是固定域名，影响小；需要更稳可用 `hickory-resolver`。
- TLS：用 rustls（ring 或 aws-lc-rs；aws-lc-rs 交叉编译需 cmake/clang，ring 更省事），避免 OpenSSL。
- 交叉编译（macOS 主机）：`cargo-zigbuild` 0.24 可在 macOS 上直接产出 `x86_64/aarch64-unknown-linux-musl` 和 macOS universal（`--target universal2-apple-darwin`），不需要 Docker；`cross` 依赖 Docker/Linux 容器，在 macOS 上可用但较慢且不支持构建 darwin 目标。Darwin 两个目标用 rustup target + 原生 cargo 即可。
- GitHub Actions 常见做法：Linux musl 目标在 ubuntu runner 用 cargo-zigbuild（或 `ubuntu-24.04-arm` 原生 runner 构建 aarch64）；darwin 在 `macos-latest`（arm64）上构建两种 arch 并 `lipo`。工具：`houseabsolute/actions-rust-cross`、`taiki-e/upload-rust-binary-action`、`cargo-dist`。
- 体积/RSS：`[profile.release] opt-level="z"或"s", lto=true, codegen-units=1, panic="abort", strip=true`。
- 来源：https://github.com/rust-cross/cargo-zigbuild · https://github.com/cross-rs/cross · https://wiki.musl-libc.org/functional-differences-from-glibc.html#Name-Resolver/DNS · https://musl.libc.org/releases.html · https://crates.io/crates/mimalloc · https://github.com/taiki-e/upload-rust-binary-action

## 10. systemd 托管 agent
- 推荐 unit（要点）：
  ```
  [Unit]
  After=network-online.target docker.service
  Wants=network-online.target docker.service   # 用 Wants 不用 Requires：dockerd 重启不连带停 agent
  [Service]
  Type=notify
  ExecStart=/usr/local/bin/agent
  WatchdogSec=30s
  Restart=always
  RestartSec=2s
  MemoryMax=64M
  MemoryHigh=48M
  CPUQuota=20%
  User=agent
  SupplementaryGroups=docker
  StateDirectory=agent
  NoNewPrivileges=yes
  ProtectSystem=strict
  ProtectHome=yes
  PrivateTmp=yes
  [Install]
  WantedBy=multi-user.target
  ```
- 实现：`sd-notify` 0.5 发 `READY=1`（首次连上 docker 或超时后都发，避免阻塞启动）与周期 `WATCHDOG=1`（间隔 ≤ WatchdogSec/2，从主循环发以真实反映卡死）；`$NOTIFY_SOCKET` 不存在时 no-op（非 systemd 环境）。`StartLimitIntervalSec/StartLimitBurst` 设合理值防抖。
- 坑：After=docker.service 只管顺序，dockerd 起来不代表 socket 就绪，agent 仍需重试；`ProtectSystem=strict` 下 /sys/fs/cgroup、/proc 仍可读；`ProtectKernelTunables`/`ProcSubset=pid` 会挡住 /proc/sys 或非 pid 文件，别开 `ProcSubset=pid`。
- 来源：https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html · https://www.freedesktop.org/software/systemd/man/latest/sd_notify.html · https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html · https://crates.io/crates/sd-notify

## 未本机实测 / 需在目标机验证
- 二进制体积数字为经验估算；events 256 条缓冲、`one-shot` 行为、musl 1.2.4 DNS TCP 回退以文档/源码为准，未在 Linux 机上跑。
