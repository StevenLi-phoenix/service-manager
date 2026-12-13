# openwrt（NY）现状调查（只读，2026-12-13 03:08 UTC）

来源：`ssh root@100.114.202.12` 只读命令；连通性从 mini、server、phm 各自测试。

| 项 | 值 | 来源 |
|---|---|---|
| 硬件 | Phicomm N1，4 × Cortex-A53（aarch64），1.8 GiB 内存，eMMC 7.3 GiB（寿命指标 `life_time 0x01 0x01`、`pre_eol 0x01`，即已用 0–10%） | `/proc/cpuinfo`、`/proc/device-tree/model`、`/sys/block/mmcblk2/device/*` |
| 系统 | OpenWrt SNAPSHOT（flippy），kernel 5.15.174，`armvirt/64`；libc 为 musl | `/etc/openwrt_release`、`uname -a` |
| 运行时长 / 负载 | 277 天；0.00 / 0.01 / 0.08 | `uptime` |
| 内存 | 用 193 MiB，可用 1.27 GiB，无 swap | `free -m` |
| 存储 | `/` btrfs 960 MiB 余 294 MiB；`mmcblk2p4`（docker）4.5 GiB 已用 93%；`mmcblk2p3` btrfs 余 784 MiB；外接 USB 盘 SanDisk 3.2Gen1 `/dev/sda1` ext4 112 GiB 挂在 `/mnt/llmgw-data`，余 110.8 GiB（当天新建，内有 `llmgateway/`、`node/`） | `df -h`、`/proc/mounts`、`/sys/block/sda` |
| 进程 | tailscaled 48 MB 最大；sshd、uhttpd、hostapd、dnsmasq 各数 MB | `/proc/*/status` |
| 服务 | procd；`/etc/init.d` 有 `llmgateway`、`llmgateway-mock`、`dockerd`（未运行）、`tailscale`、`samba4` 等 | `ls /etc/init.d`、`docker ps` |
| Tailscale | 1.104.6，`openwrt` 100.114.202.12，提供 exit node | `tailscale status` |
| 监听 | 22 与 53 在所有接口；80、443 只在 tailnet IP（uhttpd） | `netstat -ltn` |
| 从各节点可达性 | mini：22 通、80 不通；server：22 通、80 不通；phm：22 通、80 通（uhttpd 在 80 监听，所以不通是 tailnet ACL 拦截） | 各节点 `nc -z` / `/dev/tcp` |
