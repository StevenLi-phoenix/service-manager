# mini 现状调查（只读，2026-12-12 21:35 EST）

原始输出：`/tmp/sm-inspect/raw2.txt`、`raw3.txt`、`raw4.txt`（同目录）。全部经 `ssh mini` 只读命令获得。

## 0. 当前正处于迁移中（最重要）
- 机器正处在 "single-account" 迁移中途：`~/single-account-finish.sh`（mtime 21:31）把 AMS 从 dsh-runtime(uid 502, LaunchDaemon `system/app.lishuyu.ams`) 迁到 lishuyu(uid 501, LaunchAgent `gui/501/app.lishuyu.ams`)。其 log `~/srv/logs/single-account-finish.log` 不存在（脚本未以完整形式跑过）。
- **两个 harness 同时存在**（`ps -axo user,pid,ppid,pgid,...`）：
  - 新：pid 99263 launcher → 99265 `~/srv/ams/.venv/bin/ams run --no-isolation --policy platform`，user lishuyu，etime 10 min（21:25 启动），16 个服务（复核：`ams ctl status` 返回 16 个）都是它的子进程。
  - 旧：pid 37392 launcher → 37393 `/Users/dsh-runtime/ams/.venv/bin/ams run ...`，user dsh-runtime，etime 9 天，**0 个子进程**（`pgrep -P 37393`），即空转的僵尸 harness。
- `/Library/LaunchDaemons/app.lishuyu.ams.plist` 与 `/Library/LaunchDaemons/app.lishuyu.dsh-events.plist` 仍在（同 label 的 LaunchAgent 也在）。
- LaunchAgent plist 的 ProgramArguments[0] 仍指向**旧路径** `/Users/dsh-runtime/.local/libexec/ams-fda-launcher/ams-fda-launcher`；新签名启动器 `~/srv/.local/libexec/ams-fda-launcher/ams-fda-launcher` 已存在（迁移脚本第 1 步尚未执行/已回滚）。
- `ams-watch` rules 里仍把 AMS 写成 `system/app.lishuyu.ams`（已过时）。

## 1. 硬件与系统
| 项 | 值 | 来源 |
|---|---|---|
| 机型 | Mac16,10（Mac mini M4），Apple M4，10 核（4P+6E） | `sysctl hw.model machdep.cpu.brand_string hw.perflevel*` |
| 内存 | 16 GiB | `hw.memsize` |
| macOS | 27.2.1 (26B131) | `sw_vers` |
| uptime | 14 天 3:45；上次重启 Nov 28 17:50 | `uptime`, `kern.boottime` |
| 内存用量 | 页 16 KiB：free 0.7 GiB，active 4.2 GiB，inactive 7.4 GiB，wired 2.1 GiB，compressor 占 1.0 GiB（存 2.7 GiB 压缩前） | `vm_stat` |
| swap | 3072 MB 中用 2348 MB | `sysctl vm.swapusage` |
| 压力 | `kern.memorystatus_vm_pressure_level=1`(normal)；`memory_pressure -Q` free 79% | |
| 磁盘 | `/` 228 GiB，余 64 GiB；`/Volumes/MiniSSD` 3.6 TiB，用 540 GiB，余 3.1 TiB | `df -h` |
| 睡眠 | sleep 0（caffeinate/powerd 阻止）、standby 0、displaysleep 0、autorestart 0、womp 1、powernap 1 | `pmset -g` |
- 内存前 15（RSS）：claude 447 MB（transfer 会话）、node kaorou-potoken 113 MB、Virtualization VM 112–177 MB、kaorou python ~95/84/74 MB、asr 78 MB、mds_stores 69 MB、journal-gate node 64 MB、WindowServer 62 MB、limactl hostagent 62 MB、tailscale ext 58 MB。
- 本地 LLM：无 LM Studio/llama.cpp/ollama 进程（`ps | grep -Ei 'lm ?studio|llama|ollama|mlx'`）。digest-llm（MLX Gemma 4 E4B）按需加载，当前 RSS 28 MB（未加载）；asr 30 min 空闲退出释放模型。

## 2. AMS 本体
- harness pid 99265 RSS 34 MB，CPU 0.1%；Python 3.12.16（`~/srv/ams/.venv`）；系统 python3 3.9.6。`ams` CLI：`~/srv/ams/.venv/bin/ams`（不在 PATH）。
- `ams ctl status` 默认找 `~/ams-state/control.sock` 失败；需 `AMS_STATE_DIR=~/srv/.ams`，返回 JSON，16 个服务（复核：`ams ctl status` 返回 16 个）全部 running+healthy。
- 日志：harness stdout/stderr 由 launchd 写 `~/srv/logs/ams.{err,out}.log`（所有子进程输出汇入 ams.err.log），由服务 `ams-log-rotate` 每 6 h 按 128 MiB/3 代轮转（copytruncate）。`~/srv/.ams/logs/` 15 MB：`escalations.jsonl` 5.6 MB / 8982 行，`escalations.jsonl.1` 8.4 MB（大小轮转）、`escalations.acks.json` 220 KB。
- 所有服务 `runtime.kind="none"`（裸进程，无容器/cgroup，`cgroup: null`），无内存/CPU 限额字段。

| id | argv 摘要 | 端口(bind) | health | restart (retries/backoff s) | stop | MiniSSD | RSS |
|---|---|---|---|---|---|---|---|
| ams-log-rotate | python3.13 ~/srv/bin/ams-log-rotate | – | none | always 20/60–600 | – | 否 | 20 MB |
| ams-watch | python3.13 ~/srv/ams-watch/watch.py | – | none | always 5/5–300 | – | 否 | 41 MB |
| asr | asr-service/.venv python asr_service.py (FunASR+mlx-whisper) | 8099 (*) | http /health 30s | always 20/5–300 | TERM 20s | 否（模型在 ~/srv/opt） | 80 MB（空闲） |
| autocut-worker | autocut/.venv python -m autocut.worker | 8102 (lo) | http /health | always 20/10–300 | TERM 20s | 是 | 41 MB |
| bili-svc | bili-svc/.venv python -m bili_svc --config /Volumes/MiniSSD/... | 8097 (lo) | http /healthz | always 20/15–300 | TERM 330s | 是（配置在 SSD） | 52 MB |
| digest-llm | digest-llm/.venv python serve.py (MLX) | 18765 (lo) | http /health | always 20/5–300 | TERM 20s | 否 | 28 MB 未加载 |
| intake | ams python -m ams intake serve | 18090 (0.0.0.0) | http /healthz | always 5/5–300 | – | 否 | 29 MB |
| journal-gate | node journal-gate.mjs -- ams watch journal（子进程） | – | none | always 5/5–300 | – | 否 | 65+37 MB |
| kaorou-api | kaorou-env.sh serve → python -m yt2bili.server | 8096 (lo) | http /healthz start 180s | always 20/5–300 | TERM 15s | 是 | 97 MB |
| kaorou-cookies | bash kaorou-cookies-loop.sh (6h) | – | none | always 20/60–600 | – | 是 | 2 MB |
| kaorou-daemon | kaorou-env.sh daemon → yt2bili store-daemon (+mp 子进程) | – | none | always 20/30–300 | TERM 14400s（排空） | 是 | 86+76+20 MB |
| kaorou-potoken | node build/main.js (bgutil-pot) | 4416 (*) | http /ping | always 20/5–300 | TERM 10s | 否 | 116 MB |
| meme-wiki | memewiki serve | 8110 (*) | http /health 60s | always 20/10–300 | TERM 20s | 是 | 53 MB |
| openwrt-dsh-watch | bash watch.sh (600s 轮询) | – | none | always 5/5–300 | – | 否 | 3 MB |
| orm-tile-cache | /Volumes/MiniSSD/.../orm_tiles serve（二进制在 SSD） | 8103 (lo) | http /healthz | always 20/15–300 | TERM 10s | 是 | 17 MB |
| service-ops | python3.13 -I /Users/Shared/service-ops/service_ops.py | 18091 (lo) | http /healthz | always 5/5–300 | TERM 10s | 否 | 32 MB |
- 无任何服务声明 depends_on（toml 中未出现）。端口状态存 `~/srv/.ams/state/ports.json`。kaorou-* 的 env 中含 face_refs 路径等；secret 经 `~/srv/.ams/secrets/`（未读）。
- 服务合计 RSS 约 0.9 GB。

## 3. harness 死掉时
- 每个服务 pgid = 自身 pid（harness 用 new session/setsid 启动，见 `ps -o pgid`），不与 harness 同进程组；kaorou-daemon 的子进程与其同组。
- 推断：harness 被 SIGKILL 时子进程不会被连带杀死，会被 launchd(pid 1) 收养成孤儿继续跑；launchd KeepAlive 重拉 harness 后，新 harness 会再起一份→端口冲突。未实测（禁止改动）。正常 SIGTERM 下 harness 会停全部服务（AMS-wide shutdown cap 45 s，见 bili-svc 注释），plist ExitTimeOut 60 s。

## 4. AMS 外的常驻进程（launchd，非 Apple）
| label | 位置/域 | 程序 | KA/RAL | 运行 |
|---|---|---|---|---|
| app.lishuyu.ams | ~/Library/LaunchAgents（gui/501） | ams-fda-launcher run ams | KA/RAL, Throttle 30, ExitTimeOut 60 | pid 99263 |
| app.lishuyu.ams | /Library/LaunchDaemons（system，dsh-runtime） | 同上 | KA/RAL | pid 37392（空 harness） |
| app.lishuyu.dsh-events | /Library/LaunchDaemons | node dsh bin.js event | KA/RAL | 未见进程（mini DSH 已退役） |
| app.lishuyu.ams-watch | LaunchAgent | ~/Codes/agent-managed-services/.venv/bin/ams watch run | KA/RAL | pid 29575（7 天） |
| app.lishuyu.chrome-cookie-proxy | LaunchAgent | ~/.local/libexec/chrome-cookie-proxy serve --socket /Users/Shared/chrome-cookie-proxy/proxy.sock | KA/RAL | pid 6383 |
| app.lishuyu.claude-rc-launcher | LaunchAgent | python rc_launcher.py（:8795） | KA/RAL | pid 3437，上次退出 -9 |
| app.lishuyu.display-dim | LaunchAgent | ~/.local/libexec/display-dim | KA/RAL | pid 3073 |
| app.lishuyu.displayservice-report | LaunchAgent | /usr/bin/python3 report_ai_usage.py | StartInterval 1800 | 定时 |
| app.lishuyu.focus-watch | LaunchAgent | focus-watch run --url dsh/hooks/events | KA/RAL | pid 93038 |
| com.lishuyu.handshake-jobs | LaunchAgent | node handshake_jobs/src/server.js（*:3000） | KA/RAL | pid 3081 |
| sh.brew.colima | LaunchAgent | colima start -f | KA SuccessfulExit | pid 3088 |
| Google updater ×3 | LaunchAgent | – | – | – |
- `/Library/LaunchAgents` 为空（glob 无匹配）。另有 tailscale GUI/sysext、ghostty、ssh-agent。

## 5. Colima / docker
- colima default：VZ + virtiofs，2 CPU / 2 GiB / 20 GiB，Running（`colima list`）。宿主开销：VM xpc RSS 112–177 MB + limactl hostagent 62 MB + usernet 20 MB ≈ 0.25 GB。
- 容器：`napcat`、`napcat-login`（image `dsh-napcat:local`，Ubuntu 22.04 基础），**均 Exited (137) 5 周前**，restart=no，无 healthcheck，内存限 2 GiB / 128 MiB。即 colima VM 空跑 5 周。
- napcat = 基于 Linux 版 QQ（NTQQ）的 OneBot 协议机器人框架，故需 Linux；macOS 也有 QQ 客户端但 NapCat 官方以 Linux/Windows 为主。本机未见原生替代迹象。镜像说明（labels）只有 version=22.04。

## 6. 登录会话
- 自动登录：`autoLoginUser = lishuyu`；FileVault Off → 断电重启后可无人值守进入 gui/501。
- GUI 会话存在：`who` console lishuyu since Nov 28 18:09；`gui/501` type=login, session=Aqua；`user/501` 存在。
- 重启后恢复：Nov 28 17:50 开机，旧 AMS 当时由 system LaunchDaemon（dsh-runtime）拉起；当前 gui 版 harness 21:25 启动（ams.err.log 首行），属于手动迁移而非重启。

## 7. tcc-host / FDA
- 启动器 `ams-fda-launcher` 就是 `tcc-host`（codesign Identifier=tcc-host，TeamIdentifier 88U7V98QAC，hardened runtime）。用法：`tcc-host run <service> [-- extra]` / `check` / `list` / `version`；只执行 allowlist 里登记的 exe，`run` 必须由 launchd 启动，转发信号并以子进程状态退出。
- allowlist `~/srv/.config/tcc-host/allow.json`：字段 `version`, `services`；services 1 条（`ams`），条目字段 `exe`, `args`, `cwd`。默认路径 `~/.config/tcc-host/allow.json`，可用 `TCC_HOST_ALLOWLIST` 覆盖。
- 需 MiniSSD 的服务：autocut-worker、bili-svc、kaorou-api/daemon/cookies、meme-wiki、orm-tile-cache（7 个）。
- 独立 LaunchAgent 方案：每个服务可写一个 plist 跑 `tcc-host run <svc>`，在 allowlist 加条目即可；FDA 授予在启动器二进制上（迁移脚本要求在系统设置给新路径打开 FDA），TCC 以 responsible process = launcher 计，因此多 plist 共用一个签名启动器理论可行。新路径启动器是否已获 FDA：未核实（tccdb 属 secret 级，未读）。

## 8. 监控/告警
- `~/.local/bin/warn` 存在：stdlib Python，POST `/escalate` 到 intake，失败落本地 spool 重放，URL 读 `~/.config/warn/url`。
- intake（:18090, 0.0.0.0，tailscale svc:ams-intake）收 escalations → `~/srv/.ams/logs/escalations.jsonl`；harness 自己也把日志行升级写入（如 kaorou-potoken "3 occurrences in one window"）。
- journal-gate：node 包装 `ams watch journal --journal-config ~/srv/work/ga-watch/journal.toml`，把 escalation 推到 `EVENT_INGEST_URL=https://dsh.tailc2559b.ts.net/hooks/events`。
- 两个 watch 并存：
  - **AMS 服务 ams-watch**（`~/srv/ams-watch/watch.py` + `rules.yaml`，JSON 格式）：规则 service-unhealthy(status→restart, 仅限 restart_allow: disk-watch/openwrt-dsh-watch/orm-tile-cache)、repeat-service-warning(log ams.err.log)、aged-ams-escalation、disk-pressure(MiniSSD 与 ~/srv，<15 GiB 或 <5%)、kaorou-stuck-job、autocut-stuck-job(jobs 队列阶段超时)；global_cap 6，verify 240 s；事件 kind `host.dsh.finding` 推 DSH。
  - **LaunchAgent app.lishuyu.ams-watch**（`~/.config/ams-watch/watch.toml`）：tick 30 s，live；forward 到 `http://127.0.0.1:18090/escalate`；actions cooldown 1800 s、每目标每日 3 次、每小时 4 次；服务：chrome-cookie-proxy(launchd+socket，kickstart)、tcc-host(日志)、dsh-events(https 探针，401=活)、ams(`system/app.lishuyu.ams`，已过时)、tailscale(advertise svc:dsh/svc:bili)。
- 直推 DSH 的还有：autocut、kaorou-*、openwrt-dsh-watch(600 s)、service-ops、focus-watch。disk-watch 被引用但不在服务列表中（未查到进程）。displayservice-report 每 30 min 跑 report_ai_usage.py（推送目标未查）。

## 9. Tailscale 与监听
- Tailscale 1.104.1（`/Applications/Tailscale.app/Contents/MacOS/Tailscale`，CLI 不在 PATH）；本机 stevens-mac-mini 100.76.20.88。peers：platform 100.81.128.95 在线、macbook-pro-m4 active direct、openwrt-1 active；名为 server/phm 的节点未出现在前 12 行。
- Tailscale Services（serve）：svc:ams-intake(→18090, /service-ops→18091)、svc:autocut(8102)、svc:bili(8097)、svc:claude-rc(8795)、svc:digest(18765)，可能更多（只看前 15 行）。
- 监听（`lsof -nP -iTCP -sTCP:LISTEN`）：
  - `*`：intake 18090、asr 8099、meme-wiki 8110、kaorou-potoken 4416、handshake-jobs 3000、limactl 53、ARDAgent 3283、ControlCenter 5000/7000、rapportd。
  - `127.0.0.1`：8096 kaorou、8097 bili、8102 autocut、8103 orm、18091 service-ops、18765 digest、8795 claude-rc、limactl 49902。
