# Phase 0 实验 2：service-manager 作为 TCC/FDA 宿主（mini）

- 节点：mini，macOS 27.2.1，用户的单账号（迁移后唯一的登录账号）。
- 被测二进制：`~/srv/bin/service-manager`。签名为 Developer ID，团队 `88U7V98QAC`，identifier `app.lishuyu.service-manager`，hardened runtime，带安全时间戳（见 [phase0-build.md](./phase0-build.md)）。安装方式：先写同目录的临时文件，再 `mv` 原子替换。
- 测试作业：标签 `app.lishuyu.service-manager.p0test.probe`。`ProgramArguments = [~/srv/bin/service-manager, launch, probe]`，状态目录 `/tmp/sm-p0-tcc/state`。子进程是 `/bin/sh` 调 `/bin/ls <受保护路径>`，结果写进 stdout 日志。脚本见 [`scripts/phase0/tcc-probe.sh`](../../scripts/phase0/tcc-probe.sh)。作业 `KeepAlive=false`，跑完即 `bootout`，不碰现有服务。

## 结果

两项验收都是"是"：**子进程继承 FDA：是**；**升级（同身份签名、原子替换）后授权仍在：是**。

| 检查 | 结果 | 证据 |
|---|---|---|
| 授权前（基线） | 子进程被拒：`ls: ~/Library/Safari: Operation not permitted` | 2026-12-13T04:01:13Z、04:09:03Z、04:14:09Z |
| 授权前访问外置卷 `/Volumes/MiniSSD` | `ls` 卡住不返回：可移除卷触发 TCC 询问，等待界面上的回应 | 04:00:52Z，作业被 `bootout` 后 `launch` 转发 SIGTERM 结束 |
| 用户在系统设置里给 `~/srv/bin/service-manager` 授 FDA | 授权后第一次探测即通过 | 04:16:14Z `RESULT=allowed` |
| 子进程（平台二进制 `/bin/sh` → `/bin/ls`）读 FDA 保护路径与外置卷 | `~/Library/Safari`、`/Volumes/MiniSSD` 都允许 | 04:16:24Z、04:16:26Z |
| 子进程是未签名（ad-hoc）的 Python（AMS 的 venv 解释器，`Signature=adhoc`） | 允许：`os.listdir` 读到 Safari 40 项、MiniSSD 24 项；pid 3298 的父进程是 `launch` 3296 | 04:16:59Z |
| 升级：新构建（af6caf5，CDHash `5e09c2…` → `2e23f7…`，sha256 `a9aeae…` → `938acc…`），同身份签名，同目录临时文件 + `mv` 原子替换 | 两个路径仍然允许，不需要重新授权 | 04:16:43Z、04:16:45Z |
| `launch` 父进程开销 | `phys_footprint` 1.74 MB（`ps` RSS 5.4 MB，含共享页）；11 个服务约 19 MB | `dev footprint`，04:14Z |
| `launch` 被杀后的进程组清理 | 在 macm4 上已实测（[phase0-launchd.md](./phase0-launchd.md)）：子进程忽略 SIGTERM 时由 `launch` 自己兜底 | `tests/launch.rs` 自动化覆盖 |

外置卷的询问说明：未授权时访问可移除卷不是立即失败，而是等用户在弹窗里选择。service-manager 的服务若在授权前就去读 MiniSSD，会卡在第一次访问上。所以 `doctor` 和切换前置检查必须先确认 FDA 已授予（读一个只受 FDA 保护、不会弹窗的路径，例如 `~/Library/Safari`），不能用 MiniSSD 做探测。

## 现状

- mini 上 `~/srv/bin/service-manager` 已持有生产用的 FDA，当前版本 af6caf5。以后升级沿用同一做法：同身份签名、同目录临时文件、`mv` 替换。
- 测试作业已 `bootout`，`/tmp/sm-p0-tcc` 已删除。launchd 的覆盖库里留着 `app.lishuyu.service-manager.p0test.*` 的 enabled 记录，无害。
