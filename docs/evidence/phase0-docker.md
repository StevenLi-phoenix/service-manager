# Phase 0 实验 4：Docker（CI runner 部分）

- CI run：https://github.com/StevenLi-phoenix/service-manager/actions/runs/49064936033 （job `docker-exp`，artifact `phase0-docker` 含全部原始 JSON）
- 环境：GitHub Actions ubuntu-latest，Docker 29.4.2，协商 API 1.54（最低 1.40），cgroup v2 + systemd driver，内核 7.0.0-1020-azure；`ping` 25 ms。
- 代码：`src/runtime/docker.rs`（薄客户端：`/_ping` 协商、list、inspect、`/events` 增量按行解析）、`src/runtime/reconcile.rs`（状态 diff + 去重）、`src/runtime/cgroup.rs`、`src/runtime/dev.rs`（`service-manager dev docker ping|events|watch|stats`）。
- 脚本：`scripts/phase0/docker-exp.sh <binary> <outdir>`（CI 里 `cargo build --release` 后运行）。

## a. 256 条事件缓冲 —— 证实（但按全部事件类型计）

命令：110 次 `docker run --rm --label service-manager.service=p0 busybox true`，然后 `dev docker events --since <start> --until <now>`（filter `type=container`）。

| 量 | 值 |
| --- | --- |
| 理论 container 事件数（create/attach/start/die/destroy × 110） | 550 |
| dockerd 返回 | **183**（`docker events` CLI 同为 183） |
| 只查前 5 s 的窗口 | **0** |

183 条约等于最后 37 个容器的 container 事件；每个容器另有 network connect/disconnect 2 条（被 `type=container` 过滤掉），37 × 2 = 74，183 + 74 ≈ 256。结论：ring buffer 是**所有类型共用的最近 256 条**，过滤在其后进行，所以按 container 类型能拿回的远少于 256；更早的事件直接丢失。`since` 只能补很短的断线。

## b1. 断线窗口后的对账 —— 符合预期

命令：`--restart always busybox sh -c 'sleep 2; exit 3'` 的 crash 容器 + 带健康检查的 hc 容器；`dev docker watch --seconds 45 --disconnect-at 10 --reconnect-at 25`（第 10–25 s 主动断开事件流）。

- 断开时 RestartCount 4，重连前 7 → 期望 delta 3；重连对账报出 `service.restarted{delta:3}`、`service.exited{code:3}`、`service.started`，以及断线期间发生的 `health.changed unhealthy→healthy`。
- 重复转换 0，`suppressed_duplicates` 0；流事件 56 条原始 → 19 条服务事件，对账补 6 条（含首连 2 条 discovered）。
- 注意：Docker 重启退避使断线 15 s 内只重启 3 次；一次对账只报最后一次 exit（中间退出码丢失，只剩 delta）。

## b2. 真实 `sudo systemctl restart docker` —— 重连成功，但退避路径未被触发

- systemctl restart 耗时 11.2 s；事件流在 dockerd 退出时才结束（停服期间 kill/die 事件仍经流送达），之后 **16 ms** 内 ping 成功、对账、重新订阅，`ping_failures` 0。
- 原因：`docker.socket` 由 systemd 持有，新 dockerd 起来前连接被排队，客户端看不到拒绝连接。**退避逻辑（0.5 s 起翻倍到 8 s）未在本场景实际执行**，需在无 socket 激活的节点（如 openwrt）或停掉 socket 再测。
- 重连对账 0 条新事件（流已全部送达）；hc（无重启策略）被停成 exit 137，并附带一条 `health.changed healthy→unhealthy`——这是停止时 Docker 的健康状态副作用，告警层应在容器未运行时忽略健康变化。

## c. cgroup v2 读取 vs `docker stats` —— 吻合

以 runner 用户（uid 1001，docker 组，非 root）运行，`/proc/<pid>/cgroup`、`/sys/fs/cgroup/system.slice/docker-<id>.scope/*`、`/proc/<pid>/net/dev` 均可读。

| 容器 | 我们 CPU %（3 轮） | docker stats | 我们内存 | docker stats |
| --- | --- | --- | --- | --- |
| busy（`--cpus 0.5` 忙循环） | 50.11 / 49.95 / 49.91 | 49.94 / 50.17 / 49.82 % | 0.44 MiB | 452 KiB |
| mem（/dev/shm 写 150 MiB） | 0.0 | 0.00 % | 150.78 MiB | 150.8 MiB |

网络 rx 780–932 B，oom_kill 0，pids 1。CPU 差异 < 0.25 个百分点，内存一致（current − inactive_file）。

## d. 资源占用（`watch` 进程）

| 场景 | 时长 | VmRSS | CPU 时间 | CPU 占比 |
| --- | --- | --- | --- | --- |
| b1 | 45 s | 3.4 MiB | 14.9 ms | 0.033 % |
| b2 | 60 s | 3.4 MiB | 12.4 ms | 0.021 % |

## 与预期不符 / 待补

1. 256 缓冲按所有事件类型计，container 过滤后实际只剩约 180 条（见 a）。
2. dockerd 重启时退避未触发（socket 激活），需另测。
3. 停止容器时出现 `healthy→unhealthy` 的伪健康变化。**已修**（合并时）：对账只在容器运行时报告健康变化，停止只产生 `service.exited`；单元测试覆盖。

## 对设计的影响

- 断线后能补回的事件很少（全部类型共用 256 条），所以 architecture §5.3 "真相以对账为准"是必须的，不是兜底：重连后与每 60 s 对账，`RestartCount` 差值给出断线期间的重启次数，中间几次的退出码只能丢失（只保留最后一次）。
- 健康变化按"容器正在运行"过滤后再进告警。
- 退避重连在 Phase 1 补测：openwrt 上没有 socket 激活，停 dockerd 即可。
- openwrt 部分（dockerd 在 N1 上的常驻开销与结论）见 [phase0-docker-openwrt.md](./phase0-docker-openwrt.md)。
