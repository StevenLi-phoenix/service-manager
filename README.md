![](./assets/hero.svg)

# service-manager

一个轻量、跨平台的服务与基础设施管理器，管一个 tailnet 上的几台机器：macOS 上的原生服务作为 LaunchAgent 交给 launchd 监管，Linux 上的负载跑在 Docker 里，一个 hub 保存指标历史、给 AI controller 订阅的结构化事件日志和确定性告警。它替代 AMS（本仓库原名 `controller-managed-services`）。

**状态：已上线。** 2026-12-13 起 mini 上的 11 个服务由 service-manager 管理（`cutover-from-ams` 完成，AMS 已停，2026-12-27 前可 `--rollback`）；hub 跑在 openwrt，mini、server、phm、openwrt 四个节点有 controller，告警发给 DSH。本仓库的历史接在 AMS 之后：AMS 的 Python 实现最后一版是 tag `ams-final`（分支 `ams-legacy`，只供回退），其后的提交是 service-manager。

## 文档

| | |
|---|---|
| [docs/assessment.md](./docs/assessment.md) | 现状：AMS 做了什么、三台主机上分散的监控、架构问题、哪些复用 / 替换 / 移除 |
| [docs/architecture.md](./docs/architecture.md) | 目标架构：`service-manager controller` / `hub` / `launch`、TCC/FDA 授权、资源模型、运行时、指标、存储、信息源、告警、给 AI agent 的事件 API、安全、资源预算 |
| [docs/plan.md](./docs/plan.md) | 一次切换的策略、行为对齐清单、带可测验收标准的分阶段计划、基准方法、待决事项 |
| [docs/survey/](./docs/survey/) | 设计所依据的主机只读盘点（mini、server、phm、openwrt） |
| [docs/research/](./docs/research/) | 平台能力调研（附来源）：macOS 无 sudo 的指标与 launchd、Linux/Docker、Rust 技术栈与现成方案 |
| [docs/evidence/](./docs/evidence/) | 各阶段验收的实测证据（命令、数字、结论） |

## 一段话说明形态

一个 Rust 二进制 `service-manager`。每个节点上的 `service-manager controller` 用操作系统原生接口采集系统与服务指标，在本地跑健康检查和其他信息源，把服务声明落到 launchd（macOS）或 Docker Engine API（Linux）——它从不做服务的父进程，所以它停了服务照跑。macOS 上 service-manager 自己是签名的 TCC/FDA 宿主，授权只给它一次，服务作为 `service-manager launch` 的子进程继承。controller 经 tailnet 主动推给跑在 NY OpenWrt 路由器上的 `service-manager hub`，hub 不可达时写本地磁盘缓冲。hub 用 SQLite 保存有界的指标历史，给每条 CloudEvents 格式的事件分配可续传的序号，不借助任何模型评估告警规则，经 DSH 发通知，并提供 CLI、给 controller 的 REST/SSE API 和一个小的浏览器界面。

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

默认监听 `127.0.0.1:8790` 加本机 tailnet IPv4（`tailscale ip -4` 取不到就只听回环）；数据目录默认 `<state>/hub`（openwrt 上由 init 脚本指定 eMMC 数据分区 `/mnt/mmcblk2p4/service-manager/hub`），保留期用 `--keep raw=7d,5m=90d,1h=730d,events=30d,event-rows=200000` 调整（`hub.db` 存事件、声明、token、命令、幂等键、节点；`frames.db` 存指标帧）。指标帧每 30 s 合并提交一次，事件在回应推送之前提交。权限范围：`admin`、`read`、`events`、`logs`、`processes`、`operate[:id,…]`、`deploy[:id,…]`、`ingest:<来源>`（`ingest:warn` 用于兼容 AMS `warn` 的 `POST /escalate`）、`node:<名字>`（controller）。端点见 [architecture.md §4、§10](./docs/architecture.md)。

## 使用

CLI 经 hub 的 HTTP API 工作，人和 AI agent（DSH、Claude Code）用同一套命令；每个命令都有 `--json`（字段名稳定），出错时提示下一步怎么做。完整列表见 `service-manager help`。

```sh
service-manager state --json                     # 全局摘要：节点、服务、活跃告警（第一次调用用它）
service-manager status | nodes | services --node mini
service-manager restart kaorou-api               # 需要 operate:<id> 权限
service-manager start llmgateway-backup           # 定时任务：立即跑一次
service-manager logs asr --tail 200 --since 30m --grep ERROR
service-manager events -f --after 48213 --type 'service.*' --json   # 断线续传；游标过期（410）时从最新处继续并输出 notice
service-manager alerts && service-manager ack <fingerprint>
service-manager silence add node=mini 30m "maintenance"
service-manager apply -f services/ --dry-run     # 先在本地校验声明
printf %s "$VALUE" | service-manager secret set asr ASR_TOKEN   # 值只从 stdin 读
service-manager metrics mini node.memory.pressure --since 6h
service-manager doctor                           # 本机：二进制、签名身份、FDA、controller、token 权限、hub、时钟偏差
```

hub 地址：`--hub`、环境变量 `SERVICE_MANAGER_HUB`，或状态目录里的 `cli.toml`（`hub = "http://<host>:8790"`）；token：`SERVICE_MANAGER_TOKEN` 或状态目录里的 `cli-token`（必须 0600）。退出码：0 成功、1 操作失败、2 用法或配置错误、3 hub 不可达。

从 AMS 迁移：`service-manager import-ams` 把 `~/srv/.ams/services/*/service.toml` 转成声明并打印逐服务对齐报告（环境变量按 AMS harness 的规则逐个复现，退役的 intake、journal-gate、ams-watch、ams-log-rotate、service-ops 不导入）；`service-manager cutover-from-ams [--dry-run] [--only ID,..] [--rollback]` 按 plan 的顺序逐个切换并过健康门禁，每步记日志可续跑，失败的服务单独退回 AMS。

## 部署

部署文件、安装脚本、只读预演与切换当天的步骤见 [deploy/README.md](./deploy/README.md)：hub 与 openwrt 的 controller 用 procd，server、phm 的 controller 用 systemd，mini 的 controller 是 LaunchAgent `app.lishuyu.service-manager.controller`。安装脚本在同目录写临时文件后 `mv` 原子替换，macOS 上替换前校验签名身份。

## controller

```sh
service-manager controller install --hub http://service-manager-hub.tailc2559b.ts.net --node mini < token-file   # 写 controller.toml、token（0600），macOS 上再写并加载 LaunchAgent app.lishuyu.service-manager.controller
service-manager controller [--config FILE] [--state DIR]                                        # 前台运行（launchd / systemd / procd 拉起的就是它）
```

配置在 `<state>/controller.toml`（`node`、`hub`、`collect_interval_s = 10`、`spool_max_bytes = 64 MiB`；可选 `bin`、`launch_agents_dir`、`logs_dir`、`label_prefix`、`[docker]` 的 `socket`、`volume_roots`、`devices`、`cap_add`），token 在 `<state>/token`，不是 0600 或不属于当前用户就拒绝启动。状态目录里还有：`services/<id>/{spec.json,launch.json,observed.json,run.json,last_run.json}`（声明缓存，hub 不可达时照样管理服务）、`secrets/<id>/<NAME>`（0600，目录 0700）、`spool/`（追加写分段，超上限先丢最旧的帧再丢整批并产生 `data.gap`，批次号跨重启单调）、`commands.cursor`。

- macOS：每服务 `~/Library/LaunchAgents/app.lishuyu.service-manager.<id>.plist`，`ProgramArguments = [~/srv/bin/service-manager, launch, <id>]`；启动 `enable` + `bootstrap`，停止 `disable` + `bootout` 并等退出，重启 `launchctl kill SIGTERM` 后由 KeepAlive 拉起（不拉起就 `kickstart`）；`stop.pre` 不通过就拒绝。kqueue 盯 `launch` 的 pid，每 60 s 用一次 `launchctl list` 兜底对账，事件 `service.started/stopped/exited/crashed/crash_loop/restarted/orphan_killed`。日志 `~/srv/logs/<id>/{stdout,stderr}.log` 按 `logs.max_bytes` copytruncate 轮转。只碰 `label_prefix` 之下的标签。
- 定时任务（macOS）：声明加 `[schedule]`，由 launchd 到点拉起、跑完退出，结果是 `job.succeeded` / `job.failed` / `job.overdue` 事件，失败和超期经默认规则 `job-failed` 告警。语义见 [architecture §5.2](./docs/architecture.md)。

  ```toml
  [schedule]
  calendar = [{ hour = 4, minute = 10 }]   # 本地时间；或 every_s = 3600
  max_age_s = 93600                        # 26 h 没有成功就告警
  ```
- Linux：`runtime = "docker"` 的声明用 `[docker]` 段（镜像必须按 digest 钉住、端口只绑 127.0.0.1 或 tailnet IP、宿主路径只在 `volume_roots` 下、`CapDrop=ALL`、日志驱动 `local`）创建 `service-manager-<id>`，或用 `docker.container` 接管已有容器（只启停、不重建不删除）；事件流 + 每 60 s inspect 对账。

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
