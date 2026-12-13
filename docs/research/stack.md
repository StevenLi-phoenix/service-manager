# 技术栈调研（2026-12-12）

版本号来自 crates.io API / GitHub releases API（本回合实测查询）；资源数字标“实测”的为本机实验，标“经验量级”的未在本回合核实，需上线后按实际进程复核。

## 1. 嵌入式存储

| 候选 | 当前版本 | 维护 | 体积/RSS 量级 |
|---|---|---|---|
| rusqlite (bundled) | 0.44.0（2026-12-10） | 活跃 | SQLite amalgamation 约 +0.8–1 MB（实验：整机二进制 1.44 MB 含 axum+tokio）；RSS 由 `cache_size` 决定 |
| redb | 5.0.1（2026-12-02） | 活跃 | 纯 Rust，约 +0.3–0.5 MB；KV，无 SQL/降采样查询 |
| fjall | 3.1.13（2026-10-25） | 活跃 | LSM，后台 compaction 线程，idle 不完全为零；对小写入量过重 |
| 追加分段文件/环形缓冲 | 自研 | — | 最小，但要自己写索引、崩溃恢复、查询 |

写入量估算：3 节点 × 150 序列 / 10 s = 45 点/s ≈ 389 万点/天。窄表 `(series_id INT, ts INT, val REAL)` + 主键 WITHOUT ROWID 约 25–35 B/点 → **≈ 100–140 MB/天**原始。保留 7 天 ≈ 1 GB；1 min 聚合(min/max/avg/count) 6.5 万行/天 ≈ 3 MB/天，保留 90 天 ≈ 300 MB；1 h 聚合可忽略。若磁盘/1 GB VPS 吃紧：原始只留 2–3 天，或按 (series, hour) 打包成 BLOB（delta+varint，约 2–4 B/点，降一个数量级）。

推荐：**SQLite 一库通吃**（hub 上）：(a) 指标原始表 + `rollup_1m`/`rollup_1h`，按时间分表或 `DELETE WHERE ts<?` 小批删除 + `PRAGMA incremental_vacuum`；(b) 事件表 `seq INTEGER PRIMARY KEY`（单调游标，按 seq 删除即有界保留）；(c) 告警状态表。WAL + `synchronous=NORMAL`，`cache_size=-2048`（2 MB）、`mmap_size=0`（避免 mmap 页面计入 RSS 造成误判；或设 64 MB 换读性能，RSS 显示会涨但属可回收文件页），`wal_autocheckpoint` 默认。长期 RSS ≈ cache_size + 每连接几百 KB，稳定不增长。node agent 侧只需内存环形缓冲（断网期间缓存几小时）——无需落盘或用同一 SQLite。
来源：https://crates.io/crates/rusqlite https://crates.io/crates/redb https://crates.io/crates/fjall https://www.sqlite.org/pragma.html#pragma_cache_size https://www.sqlite.org/wal.html https://www.sqlite.org/mmap.html

## 2. 异步运行时与 HTTP

- tokio 1.54.2（2026-12-11），axum 0.8.9（2026-04-14，hyper 1.13.1）。current_thread 运行时无工作线程池，idle 零唤醒；多线程默认每核一个 worker，RSS 多几 MB。
- 实测（§8）：tokio current_thread + axum + rusqlite bundled + serde_json = **1.44 MB 二进制，空闲 RSS 3.1 MB，200 次请求后 3.4 MB，CPU 0.0%**。
- 替代：smol 2.0.2（最后发布 2024-09）、tiny_http 0.12.0（最后发布 2022-10，基本停更）。节省 <1 MB 体积，但 SSE/长连接、超时、生态（rmcp、tower）都要自己补。**推荐 tokio current_thread + axum**，SSE 用 axum 自带 `response::sse`。
- TLS：tailnet 是 WireGuard 端到端加密，节点间**纯 HTTP over tailnet + bearer token** 即可，监听只绑 tailscale 接口 IP（100.x）。rustls 0.23.49 + ring/aws-lc 约 +1–2 MB，不需要。浏览器访问可用 `tailscale serve` 提供 HTTPS 证书，二进制零 TLS 代码。
来源：https://crates.io/crates/tokio https://crates.io/crates/axum https://crates.io/crates/smol https://crates.io/crates/tiny_http https://crates.io/crates/rustls https://docs.rs/tokio/latest/tokio/runtime/index.html https://tailscale.com/kb/1312/serve

## 3. 事件协议与投递

- CloudEvents 规范最新 **v1.0.2**（cloudevents/spec tag `ce@v1.0.2`）。必需：`id`、`source`、`specversion`、`type`；可选：`datacontenttype`、`dataschema`、`subject`、`time`；扩展属性小写字母数字。HTTP 绑定有 binary/structured 模式；JSON 批量格式 = `application/cloudevents-batch+json`（JSON 数组）。
- `cloudevents-sdk` 0.9.0（2025-11-30，一年未发版），拉入多套可选集成；**不依赖，手写 ~30 行 serde struct**（`#[serde(rename_all="lowercase")]` + `seq` 作为扩展属性），按 structured JSON 输出。
- 投递：
  - `GET /events?after=<seq>&type=&source=&limit=&wait=30`（长轮询）——curl/agent 最友好，无状态，**首选**。
  - SSE `GET /events/stream`，`id:` = seq，支持 `Last-Event-ID` 续传——浏览器 UI 与常驻消费者用。
  - WebSocket：双向不需要，跳过。
  - 游标过旧（已被保留策略删除）返回 410 + 最早可用 seq。
- MCP：规范当前版本 **2026-07-28**（modelcontextprotocol repo 最新 release tag），传输为 Streamable HTTP（单一端点 POST/GET，可选 SSE 流）。Rust 官方 SDK `rmcp` 3.13.0（2026-12-09），活跃。建议作为 **hub 上可选 feature**（`--features mcp`）暴露 `query_events`/`query_metrics`/`list_alerts` 工具，体积另行测量；核心接口仍是 REST，Claude Code 用 curl 即可。
来源：https://github.com/cloudevents/spec/blob/main/cloudevents/spec.md https://github.com/cloudevents/spec/blob/main/cloudevents/formats/json-format.md https://github.com/cloudevents/spec/blob/main/cloudevents/bindings/http-protocol-binding.md https://crates.io/crates/cloudevents-sdk https://html.spec.whatwg.org/multipage/server-sent-events.html https://github.com/modelcontextprotocol/modelcontextprotocol/releases https://modelcontextprotocol.io/specification https://crates.io/crates/rmcp

## 4. Prometheus / OpenMetrics

- `prometheus-client` 0.26.0（2026-11-11）。但 text exposition 格式极简，`/metrics` **手写 writer（几十行）即可**，不加依赖；作为可选输出值得提供（零成本，方便以后接 Grafana）。
- 抓取外部 exporter 作为 source：解析 text 格式自写行解析器 ~150 行（忽略 HELP/TYPE 外的 histogram 细节或只取 `_sum/_count`），成本低；要过滤序列（node_exporter 一次上千条）以免撑爆 150 序列预算。
来源：https://crates.io/crates/prometheus-client https://prometheus.io/docs/instrumenting/exposition_formats/ https://github.com/prometheus/OpenMetrics

## 5. 浏览器管理界面

- uPlot **1.6.32**：`uPlot.iife.min.js` 实测 51 081 B（gzip -9 22 KB），CSS 1.9 KB。
- 做法：hub 用 `include_bytes!`（或 rust-embed 8.14.0，release 下同样编进二进制）嵌入 index.html + 原生 JS（ES module，无构建）+ uPlot，总计 <100 KB；预压缩 gzip 后嵌入、带 `Content-Encoding` 与 ETag。htmx（~15 KB gz）可选，原生 fetch + SSE 足够。只 hub 编入 UI（cargo feature `ui`），agent 构建不含。
来源：https://github.com/leeoniya/uPlot/releases https://unpkg.com/uplot/dist/uPlot.iife.min.js https://crates.io/crates/rust-embed

## 6. 现成方案对比

| 项目 | 语言/许可/版本 | agent 资源（量级，未本回合实测） | macOS 原生 | 管 launchd | 结构化事件 API/续传 | 存储依赖 |
|---|---|---|---|---|---|---|
| Beszel | Go, MIT, v0.21.2 | agent ~10–20 MB RSS | 有 darwin agent 二进制 | 否 | 否（告警推通知，无事件流） | hub 内嵌 PocketBase(SQLite) |
| Komodo | Rust, GPL-3.0, v2.4.0 | periphery ~10–30 MB | periphery 可跑 macOS（Docker 为主） | 否（管 Docker/compose、stack、build） | 有 API/WS 更新，无事件游标 | MongoDB 或 FerretDB(+Postgres) |
| Netdata | C/Go, GPL-3.0, v2.13.0 | 100+ MB，idle CPU 非零 | 有，但重 | 否 | REST 查询，无事件续传 | 自带 dbengine |
| node_exporter+Prom+AM | Go, Apache-2.0, 1.13.1 | exporter ~15–25 MB；Prometheus 数百 MB | node_exporter 有 darwin | 否 | Alertmanager webhook，无续传 | Prometheus TSDB |
| Gatus | Go, Apache-2.0, v5.38.0 | ~20–30 MB | 可编译 | 否 | 有 API，无事件流 | 内存/SQLite/Postgres |
| Uptime Kuma | JS, MIT, 2.5.13 | Node ~100 MB | Node 可跑 | 否 | socket.io，无游标 | SQLite/MariaDB |
| Dozzle | Go, MIT, v11.6.2 | ~10–20 MB | 只看 Docker 日志 | 否 | 日志流 | 无 |
| Glances | Python, LGPL, v5.0.0 | 50+ MB，CPU 非零 | 有 | 否 | REST | 可选 |
| Vector | Rust, MPL-2.0, v0.63.0 | 二进制 ~100 MB 级，RSS 数十 MB | 有 | 否 | 管道，非查询 API | 无 |

结论：**没有现成品同时满足 Linux Docker + macOS LaunchAgent 统一管理 + 带游标的事件 API 给 AI agent**；Komodo 最接近“管理”但不管 launchd 且要 MongoDB/FerretDB，对 1 GB VPS 和内存紧的 mini 都偏重。→ **自研**。借鉴：Beszel 的 hub/agent 模型（agent 主动连 hub、SSH/token 鉴权、SQLite）；Gatus 的声明式健康检查配置；Prometheus text 格式作为可选 source/输出（node_exporter、cadvisor 等可选接入）；Dozzle 式 Docker 日志尾随作为可选事件 source（Docker Engine API `/events` 本身就是很好的事件源）。
来源：https://github.com/henrygd/beszel https://github.com/moghtech/komodo https://komo.do/docs/setup https://github.com/netdata/netdata https://github.com/prometheus/node_exporter https://github.com/TwiN/gatus https://github.com/louislam/uptime-kuma https://github.com/amir20/dozzle https://github.com/nicolargo/glances https://github.com/vectordotdev/vector

## 7. 预算参照（Rust 常驻 agent）

本回合只实测了 §8 基线；其余为量级线索、未核实：Vector 发布二进制约百 MB 级、idle RSS 数十 MB；bottom 是 TUI（非常驻）；macmon 单二进制 ~1–2 MB、RSS 数 MB；Komodo periphery ~十几 MB。**建议预算：agent 二进制 ≤3 MB、idle RSS ≤8 MB、idle CPU <0.1%（10 s 采集周期）；hub ≤6 MB 二进制（含 UI）、RSS ≤20 MB（含 SQLite 2 MB cache）**。

## 8. 本机实验（aarch64-apple-darwin，cargo 1.99.1）

目录 `/tmp/sm-inspect/exp-stack/`。依赖：tokio 1.54.2（rt,net,macros,time，无 default）、axum 0.8.9（http1,json,tokio,query，无 default）、rusqlite 0.37.0 bundled（libsqlite3-sys 0.35）、serde/serde_json。Profile：`opt-level="z"`, `lto=true`, `codegen-units=1`, `strip=true`, `panic="abort"`。程序：current_thread 运行时，WAL + `cache_size=-512`，`GET /events` 查 SQLite 返回 JSON。

```
cargo build --release           # 19.7 s 增量
ls -l target/release/stackexp   # 1 444 160 B (1.38 MiB)
./target/release/stackexp & ; ps -o rss=,%cpu=  # 启动后 3104 KB, 0.0%
200 次 curl 后 5 s                # 3424 KB, 0.0%, 累计 CPU 0:00.02
```

注：实验用 rusqlite 0.37，最新为 0.44.0，体积差异应很小；正式项目用最新版。
