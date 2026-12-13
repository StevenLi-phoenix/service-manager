# phm 现状调查（只读）

来源：`ssh phm` 只读命令，原始输出在 `/tmp/sm-inspect/raw1.txt` `raw2.txt` `raw3.txt`。

## 1. 系统
| 项 | 值 | 来源 |
|---|---|---|
| 内核 | 6.8.0-147-generic（Ubuntu 24.04） | uname -r |
| cgroup | v2 (cgroup2fs) | stat -fc %T /sys/fs/cgroup |
| CPU | 1 vCPU | nproc |
| 内存 | 961 MiB 总，used 538，available 423 MiB | free -m |
| swap | /swapfile 2 GiB，已用 336 MiB | swapon |
| 磁盘 / | 24G，已用 11G（48%），余 13G | df -h |
| load / uptime | 0.12 0.31 0.35；up 41 天 | uptime |

内存前列（RSS）：node core 213 MiB、caddy 45 MiB、multipathd 27 MiB、tailscaled 25 MiB、journald 12 MiB、do-agent 12 MiB，其余 <11 MiB（udisksd、fwupd、ModemManager、polkitd 等可裁剪）。

## 2. 进程管理
- 平台 core 由 systemd `core.service` 拉起：`/opt/core-tools/node/bin/node /opt/core/dist/core/main.js`，User=core，Restart=always RestartSec=2，StartLimitBurst=5/300s，控制 socket `/run/core/control.sock`，状态 `/var/lib/core`。无 ams、无 harness。
- 自定义 unit/timer：`core.service`；`core-backup.service/.timer`（每日，`/usr/local/bin/core-daily-backup` → 私有 R2 快照）；`warn@.service`（OnFailure 模板）；`tinyproxy.service`（监听 100.81.128.95:8888，仅 tailnet 的 HTTP 代理）；DO 自带 do-agent、droplet-agent(+update timer)。其余为 Ubuntu 默认 timer（sysstat、apt、logrotate…）。
- `/usr/local/bin`：corectl、core-release、core-ship、core-daily-backup、warn、warn-unit-failed、bun、uv。
- Docker：未安装（`command -v docker` 空）。

## 3. 反向代理（Caddy）
- `/usr/bin/caddy run --config /etc/caddy/Caddyfile`，admin 走 unix socket `/run/caddy/admin.sock`；trusted_proxies = Cloudflare 段，client IP 取 `Cf-Connecting-Ip`。
- 配置：主 `Caddyfile`（api.lishuyu.app），`/etc/caddy/services/*.caddy`（每域一文件：auth、emergency、display、file、llm、location、mail、registry、deploy、pages.shuyuli.com、turning-test）、`/etc/caddy/services-api/*.caddy`（api 下路径前缀：/clock /deploy /email /files /github-relay /kv /llm-live-pricing /logs /message /notify /oss /codex-relay /quota-reader /resume-tailor /resume /time /wechat），由 deployer 按插件 expose 声明生成；`services-sites/` 为空。
- **上游**：33 处 `reverse_proxy 127.0.0.1:18080`（core），1 处 `127.0.0.1:18081`（pages.caddy）。**Caddy 里没有任何指向 tailnet（mini/server）的 upstream**——“公网入口经 phm 反代到 tailnet”在 Caddy 层不成立；跨机转发若有，发生在 core 插件内（如 github-relay 日志里“target unreachable”）或 tinyproxy。
- 健康端点：`https://api.lishuyu.app/health` → core `/health`（返回 `{"ok":true,"plugins":{24 个: active}}`）；18081 `/health` → `{"ok":true}`。
- 日志：`/var/log/caddy/<site>-access.log`，**JSON**，Caddy 自带轮转 roll_size 50MiB / keep 10 / 90d（gz）；目录 277 MiB。api-access.log 当前 28 MB 中 5xx 行 322 条。无单独 error log（Caddy 错误进 journald）。

## 4. TLS
Caddy 自动 ACME（Let's Encrypt YE1/YE2），无 certbot，无 Origin CA。证书在 `/var/lib/caddy/.local/share/caddy/certificates/acme-v02.api.letsencrypt.org-directory/`。
| CN | notAfter |
|---|---|
| api / auth / registry.lishuyu.app | 2027-01-20 |
| emergency.lishuyu.app | 2027-01-27 |
| llm.lishuyu.app / pages.shuyuli.com | 2027-01-27 |
| file.lishuyu.app | 2027-01-30 |
| location.lishuyu.app | 2027-03-07 |
| display.lishuyu.app | 2027-03-08 |
| turning-test.lishuyu.app | **2026-12-28**（站点已不在 Caddyfile 主列表？存疑，留旧证书） |
| mail.lishuyu.app | **2026-12-04 已过期**（站点仍配置；续期失败或 CF 前置掩盖，未核实原因） |

## 5. 监控/告警
- core 自带：desired/observed/live 三态、lastKnownGood + previousArtifactId 回滚、consecutiveReverts、每插件 calls/failures 计数、failure evidence（`corectl failures`：最近 20 条 messageservice 10、emailservice 4、quota-reader 4、resume-tailor 1、wechatservice 1）、dailyQuota 30、autoDeploy/lifecycle 开关。
- `warn`：`/usr/local/bin/warn`（Python 单文件，POST 到 `ams intake /escalate`，URL 在 `~/.config/warn/url`，失败落本地 spool 重放）。
- `OnFailure=warn@%n.service` drop-in：core、caddy、tailscaled、tinyproxy（`/etc/systemd/system/<unit>.d/10-warn.conf`）；host 名在 `warn@.service.d/host.conf`。
- 指标 agent：仅 DigitalOcean `do-agent`；sysstat 采集 timer。无 node_exporter/beszel/netdata。
- 18090/intake 引用只在 `/usr/local/bin/warn`。

## 6. 平台插件（24 个，全部 active）
auth clock deployer displayservice emailservice files files-p2p gateway github-relay health llm-ops llmpricing locationservice messageservice **notificationservice**（/notify）oss pages quota-reader resume resume-tailor secrets store timeservice wechatservice。
可作告警下游：notificationservice（/notify）、messageservice（/message）、emailservice（/email）、wechatservice（/wechat）；logservice 有 caddy 路由（/logs）但不在 health 插件列表（未核实）。

## 7. Tailscale / 监听
- tailscale 1.104.6；本机名 platform 100.81.128.95。server 100.81.201.108 active direct；stevens-mac-mini 100.76.20.88 在线（idle）。
- 监听：caddy *:80 *:443；sshd 0.0.0.0:22 [::]:22；core(node) 127.0.0.1:18080、127.0.0.1:18081；tinyproxy 100.81.128.95:8888；tailscaled tailnet 端口；resolved 127.0.0.53/54:53。

## 8. 日志占用
- journald 512 MiB（journald.conf 无 SystemMaxUse 设置，默认上限=10% 盘/4G 封顶，当前已到 ~512M）。
- /var/log 907 MiB：journal 513M、caddy 277M、syslog.1 82M（rsyslog 与 journald 双写）。
