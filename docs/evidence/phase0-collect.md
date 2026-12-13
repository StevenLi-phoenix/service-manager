# Phase 0 实验 3：节点采集开销

- 方法：`service-manager dev collect --ticks 30 --interval-ms 1000 --print`（release 构建）。每次采集前后用 `getrusage(RUSAGE_SELF)` 计 CPU 时间，单调时钟计墙钟时间；RSS 在 macOS 取 `phys_footprint`，Linux 取 `VmRSS`。取 30 次的分位数。低频序列（温度、频率、文件系统、进程数）每 6 次刷新一次，等于 10 s 间隔下的 60 s。
- 采集间隔按设计是 10 s，所以"CPU 占比"= 每次 CPU 时间 ÷ 10 s。
- 2026-12-12 23:03–23:06（美东）测量；openwrt 那一行在存储模拟结束后单独测。

| 节点 | 平台 | 序列数 | 缺失（NaN） | 每次 CPU p50 / p99 | 每次墙钟 p50 / p99 | RSS | 10 s 间隔的 CPU 占比 |
|---|---|---|---|---|---|---|---|
| macm4（M4 Pro，本机） | aarch64 macOS 27.2 | 64 | 0 | 0.80 / 1.65 ms | 0.85 / 1.95 ms | 2.3 MiB | 0.008 % |
| mini（M4） | aarch64 macOS 27.2 | 61 | 0 | 1.92 / 2.10 ms | 1.91 / 2.09 ms | 2.3 MiB | 0.019 % |
| server（i5，Ubuntu） | x86_64 Linux | 59 | 0 | 1.78 / 4.98 ms | 1.97 / 5.95 ms | 2.6 MiB | 0.018 % |
| phm（1 vCPU VPS） | x86_64 Linux | 49 | 0 | 0.76 / 1.21 ms | 0.77 / 3.16 ms | 0.9 MiB | 0.008 % |
| GitHub ubuntu runner（musl 产物） | x86_64 Linux | 44 | 0 | 0.36 ms（p50） | 0.35 ms（p50） | 1.0 MiB | 0.004 % |
| openwrt（N1，A53） | aarch64 Linux（musl） | 待测 | | | | | |

全部远低于预算（agent CPU ≤ 0.2 %，architecture §15）。p99 高于 p50 的那几次是低频刷新所在的 tick。

## 过程中发现并修掉的开销

| 问题 | 修前 | 修后 |
|---|---|---|
| macOS 网卡：每个接口调 `if_indextoname`、每次 `getifaddrs`，各自重新查询内核 | mini 上网络部分 7.5 ms / 次 | 名字取自 `RTM_IFINFO2` 后面的 `sockaddr_dl`，IPv4 判定取自同一次转储里的 `RTM_NEWADDR`：0.4–0.9 ms |
| Linux：每次遍历 `/sys/class/hwmon` 找温度传感器、遍历 cpufreq | openwrt 上温度部分 3.3 ms、CPU 部分 4.6 ms | 传感器与 cpufreq 文件路径启动时解析一次；温度、频率、文件系统、进程数按 60 s 刷新 |

`SERVICE_MANAGER_LOG=debug` 会打出采集器每一部分的耗时，以后定位用同一个办法。

## OpenWrt 的 CPU 时间受降频影响

N1 的调频策略是 `ondemand`，最低 100 MHz（可选 100 MHz–1.512 GHz）。空闲后的第一次采集跑在低频上，同样的工作 CPU 时间是满频的数倍。procfs 文件本身很便宜：`dev time-read` 在 N1 上测得读一次 `/proc/meminfo` 71 µs、`/proc/vmstat` 152 µs、`/proc/stat` 77 µs、`/proc/diskstats` 272 µs、`/proc/net/dev` 169 µs、`/proc/self/mountinfo` 403 µs（100 次平均，频率已升高）。

## 各平台缺的指标（能力清单如实列出）

- macOS：`node.memory.available_bytes`（没有对应物，用 `node.memory.pressure`）、PSI、CPU 频率 / 温度 / GPU 功耗（需要私有 IOReport，可选 feature，未构建）、磁盘健康（Phase 1）、节点级 OOM（用服务的 jetsam 退出原因）、Tailscale（Phase 1 的 tailscale 源）。
- Linux：`node.memory.pressure`（macOS 专有，Linux 用 PSI）、磁盘健康（smartctl 需要 root）、GPU（按厂商的源，Phase 1）、Tailscale（Phase 1）。phm 另缺温度和 CPU 频率（VPS 不暴露）；openwrt 的内核没开 PSI。
