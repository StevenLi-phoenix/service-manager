![](./assets/hero.svg)

# service-manager

一个轻量、跨平台的服务与基础设施管理器，管一个 tailnet 上的几台机器：macOS 上的原生服务作为 LaunchAgent 交给 launchd 监管，Linux 上的负载跑在 Docker 里，一个 hub 保存指标历史、给 AI agent 订阅的结构化事件日志和确定性告警。它替代 AMS（`agent-managed-services`）。

**状态：Phase 0（仓库骨架与验证性实验）进行中。** 已有：`service-manager launch`（服务的父进程兼 TCC 宿主）、macOS 与 Linux/OpenWrt 的节点采集器、hub 的帧存储（SQLite，5 min / 1 h 降采样与保留）、四个目标的 CI 构建。实验结论逐个写进 [docs/evidence/](./docs/evidence/)。agent、hub 服务端、CLI 管理命令在 Phase 1。

## 文档

| | |
|---|---|
| [docs/assessment.md](./docs/assessment.md) | 现状：AMS 做了什么、三台主机上分散的监控、架构问题、哪些复用 / 替换 / 移除 |
| [docs/architecture.md](./docs/architecture.md) | 目标架构：`service-manager agent` / `hub` / `launch`、TCC/FDA 授权、资源模型、运行时、指标、存储、信息源、告警、给 agent 的事件 API、安全、资源预算 |
| [docs/plan.md](./docs/plan.md) | 一次切换的策略、行为对齐清单、带可测验收标准的分阶段计划、基准方法、待决事项 |
| [docs/survey/](./docs/survey/) | 设计所依据的主机只读盘点（mini、server、phm、openwrt） |
| [docs/research/](./docs/research/) | 平台能力调研（附来源）：macOS 无 sudo 的指标与 launchd、Linux/Docker、Rust 技术栈与现成方案 |
| [docs/evidence/](./docs/evidence/) | 各阶段验收的实测证据（命令、数字、结论） |

## 一段话说明形态

一个 Rust 二进制 `service-manager`。每个节点上的 `service-manager agent` 用操作系统原生接口采集系统与服务指标，在本地跑健康检查和其他信息源，把服务声明落到 launchd（macOS）或 Docker Engine API（Linux）——它从不做服务的父进程，所以它停了服务照跑。macOS 上 service-manager 自己是签名的 TCC/FDA 宿主，授权只给它一次，服务作为 `service-manager launch` 的子进程继承。agent 经 tailnet 主动推给跑在 NY OpenWrt 路由器上的 `service-manager hub`，hub 不可达时写本地磁盘缓冲。hub 用 SQLite 保存有界的指标历史，给每条 CloudEvents 格式的事件分配可续传的序号，不借助任何模型评估告警规则，经 DSH 发通知，并提供 CLI、给 agent 的 REST/SSE API 和一个小的浏览器界面。

## 构建

```sh
cargo test
cargo build --release                                              # 本机（macOS arm64）
cargo build --release --target x86_64-apple-darwin
cargo zigbuild --release --target aarch64-unknown-linux-musl       # OpenWrt N1、pi
cargo zigbuild --release --target x86_64-unknown-linux-musl        # server、phm
```

CI（`.github/workflows/build.yml`）在 macOS 和 Linux 上跑测试，构建四个目标并检查每个不超过 6 MiB，产出 `SHA256SUMS`。

macOS 产物在本机签名，签名身份固定，TCC 授权才能跨版本保留：

```sh
codesign --force --sign <Developer ID Application 证书的 SHA-1> \
  --identifier app.lishuyu.service-manager --options runtime --timestamp service-manager
```

安装路径固定为 `~/srv/bin/service-manager`，升级时同目录写临时文件再 `mv` 原子替换。

## hub

```sh
service-manager hub [--listen ADDR:PORT …] [--data DIR] [--sinks log|dsh,notify,log] [--rules FILE]
service-manager hub token create --scope admin --name owner     # 只打印一次 token，hub.db 只存 SHA-256
service-manager hub token list | revoke <id|name>
```

默认监听 `127.0.0.1:8790` 加本机 tailnet IPv4（`tailscale ip -4` 取不到就只听回环）；数据目录在 `/mnt/llmgw-data/service-manager/hub` 存在时用它，否则 `<state>/hub`（`hub.db` 存事件、声明、token、命令、幂等键、节点；`frames.db` 存指标帧）。指标帧每 30 s 合并提交一次，事件在回应推送之前提交。权限范围：`admin`、`read`、`events`、`logs`、`processes`、`operate[:id,…]`、`deploy[:id,…]`、`ingest:<来源>`（`ingest:warn` 用于兼容 AMS `warn` 的 `POST /escalate`）、`node:<名字>`（agent）。端点见 [architecture.md §4、§10](./docs/architecture.md)。

## 开发用命令

`service-manager dev …` 是 Phase 0 实验用的命令，只读或只写到参数给出的路径：

| 命令 | 用途 |
|---|---|
| `dev collect [--ticks N] [--interval-ms MS] [--print]` | 跑节点采集器，输出每次采集的 CPU、耗时和 RSS 分位数；`--print` 附最后一帧和能力清单 |
| `dev sim-storage [--db PATH] [--nodes 4] [--cols 150] [--days 30] …` | 快进生成帧写入新的 SQLite 文件，输出文件大小、写入量、查询延迟和与容量模型的误差 |
| `dev wait-exit <pid>…` | 用 kqueue（macOS）或 pidfd（Linux）等进程退出 |
| `dev footprint <pid>…` | 进程内存（macOS phys_footprint，Linux RSS） |
| `dev time-read <file>…` | 读文件 100 次的平均耗时（procfs 生成成本） |

日志级别用 `SERVICE_MANAGER_LOG=error|warn|info|debug`；`debug` 会打印采集器各部分耗时。
