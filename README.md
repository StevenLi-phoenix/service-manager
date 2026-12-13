![](./assets/hero.svg)

# service-manager

一个轻量、跨平台的服务与基础设施管理器，管一个 tailnet 上的几台机器：macOS 上的原生服务作为 LaunchAgent 交给 launchd 监管，Linux 上的负载跑在 Docker 里，一个 hub 保存指标历史、给 AI agent 订阅的结构化事件日志和确定性告警。它替代 AMS（`agent-managed-services`）。

**状态：设计阶段，还没有代码。** 架构与切换计划已按第一轮审阅修订（全称命名、service-manager 自己持有 TCC/FDA 授权、hub 放 NY 的 openwrt、从 AMS 一次切换、所有节点都由它托管、不做自动修复、agent 只用 CLI），同意后从 Phase 0 开始实现。

## 文档

| | |
|---|---|
| [docs/assessment.md](./docs/assessment.md) | 现状：AMS 做了什么、三台主机上分散的监控、架构问题、哪些复用 / 替换 / 移除 |
| [docs/architecture.md](./docs/architecture.md) | 目标架构：`service-manager agent` / `hub` / `launch`、TCC/FDA 授权、资源模型、运行时、指标、存储、信息源、告警、给 agent 的事件 API、安全、资源预算 |
| [docs/plan.md](./docs/plan.md) | 一次切换的策略、行为对齐清单、带可测验收标准的分阶段计划、基准方法、待决事项 |
| [docs/survey/](./docs/survey/) | 设计所依据的主机只读盘点（mini、server、phm、openwrt） |
| [docs/research/](./docs/research/) | 平台能力调研（附来源）：macOS 无 sudo 的指标与 launchd、Linux/Docker、Rust 技术栈与现成方案 |

## 一段话说明形态

一个 Rust 二进制 `service-manager`。每个节点上的 `service-manager agent` 用操作系统原生接口采集系统与服务指标，在本地跑健康检查和其他信息源，把服务声明落到 launchd（macOS）或 Docker Engine API（Linux）——它从不做服务的父进程，所以它停了服务照跑。macOS 上 service-manager 自己是签名的 TCC/FDA 宿主，授权只给它一次，服务作为 `service-manager launch` 的子进程继承。agent 经 tailnet 主动推给跑在 NY OpenWrt 路由器上的 `service-manager hub`，hub 不可达时写本地磁盘缓冲。hub 用 SQLite 保存有界的指标历史，给每条 CloudEvents 格式的事件分配可续传的序号，不借助任何模型评估告警规则，经 DSH 发通知，并提供 CLI、给 agent 的 REST/SSE API 和一个小的浏览器界面。
