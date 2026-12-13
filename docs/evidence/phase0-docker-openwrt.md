# Phase 0 实验 4（openwrt 部分）：dockerd 在 N1 上的常驻开销

- 时间：2026-12-12 23:10（美东）。openwrt 自带 Docker 20.10.17（`/usr/bin/dockerd`、`containerd`、`runc`），平时不运行。
- 做法：临时起一个 dockerd，不碰路由器的配置与网络：`--config-file` 指向一个空 `{}`（路由器的 `/etc/docker/daemon.json` 里写了 data-root，和命令行冲突），`--data-root` 指向 USB 盘上的临时目录，自己的 socket `/tmp/sm-p0-docker.sock`，`--iptables=false --ip6tables=false --bridge=none`。空闲 30 s 后测一次；再拉 busybox 起一个 `--network none` 的 `sleep` 容器，20 s 后再测。测完删容器、停 dockerd（2 s 退出）、删临时目录（4.6 MB），确认没有残留进程、挂载和 `docker0`。

| 进程 | 空闲 | 跑一个容器时 |
|---|---|---|
| dockerd | 57.2 MB（VmRSS，HWM 同值） | 57.2 MB |
| containerd | 34.7 MB | 37.0–37.7 MB |
| containerd-shim-runc-v2（每个容器一个） | — | 7.5–8.3 MB |
| 合计 | 约 92 MB | 约 102 MB |

此时 N1 可用内存 1.27 GB（总 1.8 GB，无 swap）。

## 结论：openwrt 上的托管负载用 Docker，不加 procd 运行时

- 常驻开销约 92 MB + 每容器约 8 MB，占可用内存的 7–8 %。N1 现在的负载（tailscaled 48 MB 最大）加上 hub 预算（≤ 30 MB）之后仍有 1.1 GB 以上余量。这不构成需求里"有具体理由才加原生后端"的理由，所以 openwrt 沿用 Docker 运行时，Phase 2 不写 procd 运行时。
- 前提：data-root 必须在 USB 盘上（内置 eMMC 的 docker 分区已用 93 %）；路由器上的 `daemon.json` 在 Phase 2 纳入时改成指向 USB 盘，并接入 OpenWrt 的防火墙区域（自带的 dockerd 配置默认 `iptables=true`，bip `172.31.0.1/24`）。
- Docker 20.10 的 Engine API 最高 v1.41；service-manager 的客户端按 `/_ping` 协商版本，不写死版本号。
- service-manager 自己（agent、hub）在 openwrt 上由 procd 拉起，不进容器。
