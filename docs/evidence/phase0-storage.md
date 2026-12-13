# Phase 0 实验：hub 帧存储在 openwrt 上的 30 天快进模拟

- 节点：openwrt（N1，aarch64 musl）；模拟时数据库放在 USB 盘上，生产的 hub 数据放 eMMC 数据分区 `/mnt/mmcblk2p4`（不放 USB 盘）。
- 命令：`service-manager dev sim-storage --db … --frames-per-commit {1,24}`（`src/store/sim.rs`），4 个节点、每帧 150 列、10 s 一帧，快进 30 天；保留期 raw 7 天、5m 90 天、1h 730 天，page_size 8192。

| 指标 | 每帧一次提交（fpc1） | 24 帧一次提交（fpc24，约 4 min） |
|---|---|---|
| 30 天后文件大小 | 245 MB（freelist 0） | 245 MB（freelist 0） |
| 模型估算 / 误差 | 221 MB / 11% | 221 MB / 11% |
| 写入量 | 852 MB/天 | 367 MB/天（约 1/2.3） |
| 插入耗时 p50 / p99 / max | 210 µs / 1.1 ms / 2.6 s | 66 µs / 1.2 ms / 2.6 s |
| 查询 24 h（raw，8640 行）p50 / p95 | 43 / 43 ms | 43 / 43 ms |
| 查询 7 d（5m，2016 行）p50 / p95 | 17 / 18 ms | 17 / 17 ms |
| 查询 30 d（5m，8639 行）p50 / p95 | 72 / 73 ms | 71 / 72 ms |
| 进程 RSS | 59 MB | 59 MB |
| 模拟耗时 | 3075 s | 1956 s |

## 结论

- 体积：raw 层 7 天后稳定在约 243k 行；30 天时 245 MB。按默认保留期（raw 7 天、5m 90 天、1h 730 天）稳态约 470 MB，超过 eMMC 数据分区的空闲（约 310 MB）；openwrt 上改用 `--keep raw=2d,5m=30d,1h=365d,events=30d,event-rows=50000`，稳态约 210 MB。
- 组提交必须做：写入量降到约 1/2.3，与 Phase 0 在本机测的 2.4× 一致。hub 按 30 s 合并提交帧（`src/hub/`），事件仍在回应推送前提交。
- 插入的 max 2.6 s 出现在清理（prune）批次上，两种提交方式相同；hub 的保留清理每小时分批跑，不在推送路径上。
- 查询在 N1 上 100 ms 以内，`/v1/metrics/query` 按跨度自动选层（`Tier::for_span`）即可。
- 模拟进程的 RSS（59 MB）含整段快进的缓存，实际 hub 常驻见部署后的 `node` 指标。

模拟用的数据库与二进制已从 openwrt 删除。
