# server 现状调查（只读，2026-12-13 02:35 UTC）

原始输出：`/tmp/sm-inspect/raw1.txt`、`/tmp/sm-inspect/raw2.txt`（经 `ssh server`）。

## 异常（调查时发现）
- **`dsh-event-dsh-event-1` 处于 Paused**（`docker inspect` State.Paused=true），health=unhealthy；最后一次 healthcheck 记录在 02:18:28，之后因暂停不再执行。
- **`dsh-event-health.timer` 无下次触发**（`systemctl list-timers` NEXT="-"，最后一次 02:18:12）——与容器暂停同时停摆，DSH 宕机告警链路此刻不在工作。
- `host-services-tick.timer` inactive；`host-services-global-awareness-1` 已 Exited 7 天；另有 2 个无名退出容器（trusting_keller exit 1、flamboyant_ramanujan exit 127）。
- `motd-news.service` failed。

## 1. 系统
| 项 | 值 | 来源 |
|---|---|---|
| 内核 | 7.0.0-43-generic x86_64 | `uname -a` |
| cgroup | v2（cgroup2fs，统一层级） | `stat -fc %T /sys/fs/cgroup` |
| CPU | 8 线程（i7-6700T） | `nproc` |
| uptime / load | 29 天 21 h；0.07 / 0.11 / 0.57 | `uptime` |
| 内存 | 7310 MiB 总，used 3870，avail 3439，buff/cache 2770 | `free -m` |
| swap | 8191 MiB，已用 171 | `free -m` |
| PSI memory | some avg10/60/300 = 0 | `/proc/pressure/memory` |
| 磁盘 / | ext4 LVM 107G，用 78G（77%），余 25G | `df -hT` |
| /boot 2.0G 8%，/boot/efi 1.1G 1%，efivars 86% | | |

内存前 15（RSS）：全部是 uid 10001（容器内 DSH 用户）—— `MainThread`（node 主进程）1.65 GB，其余 14 个 chrome 渲染进程 130–365 MB 各。即 DSH 容器（node + headless Chromium）就是主机唯一的大负载。

## 2. Docker
| 项 | 值 |
|---|---|
| 版本 | Docker 29.1.3，API 1.52 |
| 模式 | rootful（`/var/lib/docker`，docker.service 系统服务） |
| socket | `srw-rw---- root:docker /var/run/docker.sock` |
| docker 组 | gid 104，成员 lishuyu（lishuyu 可免 sudo 用 docker CLI） |
| cgroup driver | systemd，CgroupVersion 2 |
| storage | overlayfs |
| security | apparmor, seccomp(builtin), cgroupns |
| log driver | json-file（默认）；**无 `/etc/docker/daemon.json`**——上限只在 compose 里设（x-confined：max-size 50m × max-file 5） |
| live-restore | **false** |

## 3. 容器
| name | image | 状态 | restart | healthcheck | mem / cpu 限额 | 端口 | compose 项目 | 启动于 | RSS（stats） |
|---|---|---|---|---|---|---|---|---|---|
| dsh-event-dsh-event-1 | ghcr.io/stevenli-phoenix/dsh-event:bb1d5ce4… | Up ~1.5h **(Paused, unhealthy)** | unless-stopped | `node /opt/dsh/container/healthcheck.mjs`，30s/10s/start 3m/retries 3 | 8 GiB（memswap 16g）/ 6 CPU，pids 2048，shm 1g，oom_score_adj -500 | 127.0.0.1:3081→3081 | dsh-event | 2026-12-13 01:07:07Z | 3.70 GiB |
| dsh-event-disk-watch-1 | 同上 image | Up, healthy | unless-stopped | `node -e statfsSync('/watch/dsh-home')`，60s | 96 MiB / 0.25 CPU，pids 32 | 无 | dsh-event | 01:07:07Z | 17.6 MiB |
| dsh-event-searxng-1 | searxng/searxng:2026.12.4-e734a72f5 | Up, healthy | unless-stopped | `wget …/healthz`，30s | 512 MiB / 1 CPU，pids 128 | 无（仅 compose 网络） | dsh-event | 01:07:07Z | 115 MiB |
| host-services-global-awareness-1 | host-services/global-awareness:dc267f5b… | Exited(0) 7 天 | no | `fetch 127.0.0.1:8790/health`，30s | 768 MiB / 2 CPU | — | host-services | 12-05 | — |
| trusting_keller | e8e82f016819 | Exited(1) 7 天 | — | — | — | — | 无 | — | — |
| flamboyant_ramanujan | 7b52fa967267 | Exited(127) 7 天 | — | — | — | — | 无 | — | — |

（两个无名容器 inspect 的 healthcheck 模板报错：Healthcheck 结构里无 Interval。）

### compose 结构（`/srv/dsh-event/compose.yaml`，root 所有；另有 `compose.drill.yaml` 隔离演练覆盖层）
- 共享锚点 `x-confined`：restart unless-stopped、init、read_only、cap_drop ALL、json-file 50m×5。
- dsh-event：user 10001，自定义 seccomp（`seccomp-chromium.json`），tmpfs /tmp 1g，GPU 直通 `/dev/dri/renderD128`+`card0`（group 991/44），env_file `host-events.env`（必需）、`remote-services.env`；volumes：命名卷 `dsh-home`→/Users/dsh-runtime，bind `${DSH_LIVE_DIR:-/var/lib/dsh-event/live}`→/opt/dsh/live:ro。无 depends_on。
- searxng：user 977，bind `searxng-settings.yml`:ro + 命名卷 `searxng-data`。
- disk-watch：同 DSH 镜像，入口 `disk-watch`，挂 `dsh-home:ro`，磁盘过阈值向 `/hooks/events` 推 `host.disk.full`（阈值在 env，未读）。
- 命名卷：dsh-home、searxng-data。网络：dsh-event_default（drill 模式另有 internal 网络）。
- 目录内有大量 `.compose.yaml.bak.*`、`.env.bak.*`、`.retired-qq-20261205/`。

## 4. 容器 cgroup 可读性
- 路径存在：`/sys/fs/cgroup/system.slice/docker-<fullid>.scope/`（systemd driver）。
- lishuyu **不经 sudo 可读** `memory.current`（4568678400 B ≈ 4.25 GiB，含 page cache，比 docker stats 3.70 GiB 大）、`cpu.stat`（usage_usec 5.21e9）、`io.stat`（8:0 与 252:0 两行，rbytes 4.45 GB / wbytes 7.82 GB）。

## 5. systemd 自定义 unit
| unit | 状态 | 用途 |
|---|---|---|
| dsh-event.service | running | `docker compose up` 前台跑 /srv/dsh-event，Restart=always 10s，Requires docker |
| dsh-event-health.timer/.service | timer 每 1min（PartOf dsh-event）；**当前无 NEXT** | `/usr/local/libexec/dsh-event/health.sh check`；失败 → OnFailure=dsh-event-alert |
| dsh-event-alert.service | oneshot | `health.sh alert`：DSH 自身宕机/恢复走 notify API，其他服务事件走 DSH `/hooks/events` |
| dsh-event-turns.timer/.service | timer active，每 15s | `upgrade.sh watch`：记录运行中 turn，非计划重启后续跑 |
| dsh-event-upgrade.path/.service | path active | 卷内 `.dsh/upgrade/request` 出现即 `upgrade.sh serve`（no-build/hot/restart+回滚） |
| host-services-control.path/.service | inactive | DSH 写 `.dsh/host-services/request` → `host-services.py serve`（status/restart/deploy，带回滚） |
| host-services-tick.timer/.service | inactive | 每分钟 `host-services.py tick`：部署新 commit、故障报 `host.services.finding`、刷新状态文件 |
| fan-curve.service | running | `/usr/local/sbin/fan-curve.py`，dell_smm 风扇曲线 |
| 其他非默认 | smbd/nmb（Samba 445/139）、smartd、thermald、virtlogd/libvirt、iscsi | 发行版包 |

- OnFailure：仅 `dsh-event-health.service` 里有（→ dsh-event-alert）；**无 `warn@.service`、无 `OnFailure=warn@` drop-in**；`warn` 命令不存在（`command -v warn` 空；`/usr/local/bin` 空，`~/bin` 仅 `labreset-server`；`/etc/warn*`、`~/.config/warn*` 不存在）。

## 6. 现有监控/告警
| 组件 | 看什么 | 阈值 | 发往 |
|---|---|---|---|
| dsh-event-health (health.sh) | compose 各服务健康、OOM 事件扫描（OOM_IGNORE_SCORE=1000）、heap 扫描 | DSH 宕 `DOWN_AFTER_S=600` 秒；level down 7 / up 3 | DSH 自身：`https://api.lishuyu.app/notify/send`（凭据 `/etc/dsh-event/notify.env`）；其他：`http://127.0.0.1:3081/hooks/events`（`host.container.*`，凭据 `host-events.env`） |
| disk-watch 容器 | dsh-home 所在根文件系统用量 | 在 env 中（未读） | DSH `/hooks/events` `host.disk.full` |
| host-services-tick | host-services 项目故障 | — | DSH `host.services.finding`（当前 inactive） |
| fan-curve | coretemp 最大值，EMA 60s | T_LOW 45°C→PWM100，T_HIGH 80°C→255，GUARD 85°C，EMERGENCY 90°C | 只控风扇+日志，不告警 |
| MOTD | update-motd.d 仅发行版默认（00-header…92-unattended-upgrades），无自定义面板 | | |
| node_exporter/Prometheus/netdata/beszel/telegraf/glances | **均未运行**（`ps` 未匹配） | | |
| smartd | 发行版默认 | | |

## 7. 硬件传感器
- hwmon：hwmon0 acpitz 27.8°C、hwmon1 pch_skylake 54.5°C、hwmon2 dell_smm 45.0°C、hwmon3 coretemp 42.0°C —— **lishuyu 普通用户可读**。
- GPU：`/sys/class/drm` 有 card0（DP-1..3、HDMI-A-1..3）+ renderD128（Intel 集显 HD 530），已直通给 DSH 容器。
- smartctl：`/usr/sbin/smartctl` 存在；`/dev/sda` 为 `root:disk 0660`，普通用户 `smartctl -i` → Permission denied，**需要 root（或 disk 组）**。单盘 sda。

## 8. Tailscale 与端口
- tailscale 1.104.7；本机 100.81.201.108（server.tailc2559b.ts.net）。
- **mini（stevens-mac-mini 100.76.20.88）在线 active direct**；**phm 未在列表中出现**（可能是别名，`platform` 100.81.128.95 在线 active）；macbook-pro-m4 active；racknerd、raspberrypi-local 在线 idle。
- 监听（`sudo ss -ltnp`）：
  - 127.0.0.1:3081 docker-proxy（DSH，唯一发布端口）
  - 0.0.0.0/[::]:22 sshd；0.0.0.0/[::]:445,139 smbd（**所有接口**）
  - 127.0.0.53/127.0.0.54:53 systemd-resolved；127.0.0.1:43131 containerd
  - tailscale0 上 tailscaled 端口（100.81.201.108:56545、fd7a…:51380）

## 9. journald
- 占用 405.5 MB（`journalctl --disk-usage`）。
- 配置：仅默认 `ForwardToSyslog=yes`，无 SystemMaxUse 等上限（`systemd-analyze cat-config`），无 `journald.conf.d/` → 默认上限 = 文件系统 10%（≤4 GiB）。
