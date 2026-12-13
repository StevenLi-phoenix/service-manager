# Phase 0 实验 1：launchd 语义实测

- 时间与环境：2026-12-12 22:53–22:59（美东），macm4，macOS 27.2（Darwin 27.2.0），用户域 `gui/501`。
- 被测：`service-manager launch`（e53ca66 起的版本）作为作业主进程，子进程是测试服务 [`scripts/phase0/probe.sh`](../../scripts/phase0/probe.sh)：记录收到的信号，可配置为忽略 SIGTERM、正常退出、出错退出或崩溃。
- 作业：测试标签 `app.lishuyu.service-manager.p0test.*`，plist 和状态目录都放在 `/tmp/sm-p0-launchd/`，不写 `~/Library/LaunchAgents`。辅助函数见 [`scripts/phase0/launchd-lib.sh`](../../scripts/phase0/launchd-lib.sh)。实验结束后全部 `bootout`，确认没有残留进程。

## 结论

| 问题 | 实测结果 | 对设计的影响 |
|---|---|---|
| 作业进程结构 | `launch` 是进程组组长（pgid = 自己的 pid），服务子进程在同一组 | 与 architecture §2.3 一致 |
| `launchctl kill SIGTERM` | 信号只发给作业主进程（`launch`）；`launch` 转发给子进程；子进程退出 0 后，`KeepAlive=true` 在 18 ms 内重新拉起（已运行超过 ThrottleInterval，不节流） | 重启路径可用 |
| `kickstart -k` | 发 **SIGTERM**，不是 SIGKILL；命令同步等待旧进程退出，超过 `ExitTimeOut` 后 SIGKILL 主进程 | 排空型服务（kaorou-daemon）也可以用 `kickstart -k`，只要 `ExitTimeOut` 足够长；仍统一用 `launchctl kill SIGTERM` + 等退出 |
| `ExitTimeOut` | 生效，但**只 SIGKILL 主进程** | 见下一行 |
| 忽略 SIGTERM 的子进程 | **修复前**：kickstart 超时、`kill -9 launch`、`bootout` 三种情况下，子进程都活下来成为孤儿（ppid 1），launchd 同时拉起新实例。launchd 对进程组只补发一次 SIGTERM，不 SIGKILL | `launch` 自己兜底（已实现，见下） |
| `bootout` | 立即返回（0.03 s），停止在后台进行：SIGTERM → `ExitTimeOut` 后 SIGKILL 主进程 | 运行时等 kqueue 退出事件确认停止，不以 `bootout` 返回为准 |
| `KeepAlive` 三种映射 | `true`：退出 0 也重启；`{SuccessfulExit=false, Crashed=true}`：退出 1 重启、崩溃重启、退出 0 不重启；`false`：都不重启 | 与 architecture §5.2 的映射表一致 |
| 崩溃信号的记录 | `launch` 以子进程相同的信号退出，launchd 记录 `last terminating signal = Segmentation fault: 11` | launchd 看到的就是服务真实的退出原因 |
| `ThrottleInterval` | 设为 2 s 时，短命作业每约 2.1 s 重启一次；launchd 不放弃 | 崩溃循环交给告警判断 |
| 日志截断后续写 | launchd 以追加方式打开 `StandardOutPath`：`: > stdout.log` 之后，新写入从文件头开始，没有空洞 | agent 用 copytruncate 轮转日志是安全的 |
| kqueue `NOTE_EXIT` | 非父进程（同 uid）注册 `EVFILT_PROC NOTE_EXIT \| NOTE_EXITSTATUS` 能收到 `launch` 的退出，带退出状态 | 状态观察可以不轮询 |
| `launchctl` 单次耗时（20 次平均） | `print gui/501/<label>` 11.3 ms；`print gui/501` 12.2 ms；`list`（577 行）14.8 ms | 每个退出事件后 `print` 一次、每 60 s `list` 一次，开销可忽略 |
| `disable` 后 `bootstrap` | 失败：`Bootstrap failed: 5: Input/output error`；`enable` 后恢复 | 期望状态 stopped 用 disable + bootout，与 §5.2 一致；`bootstrap` 前先 `enable` |

## `launch` 的修复（e53ca66）

1. **停止超时由 `launch` 自己执行。** `launch.json` 增加 `stop_timeout_s`（与 plist 的 `ExitTimeOut` 取同一个值，缺省 20 s，同 launchd 默认）。收到第一个 SIGTERM/SIGINT 后，`launch` 转发并定时；到 `stop_timeout_s - 1` 秒时子进程组还在，就 SIGKILL 组内除自己以外的全部进程，比 launchd SIGKILL `launch` 早 1 s。
2. **启动时清理上一轮遗留。** `launch` 每次拉起子进程后写 `services/<id>/run.json`（`launch` 与子进程的 pid 和启动时间，0600）。下一次启动时，如果上一轮的进程组里还有启动时间不早于旧子进程的进程（按 pid + 启动时间识别，防 pid 复用），先 SIGKILL 它们再启动。上一轮的 `launch` 本身还活着时拒绝启动（退出 75），由 launchd 节流后重试。
3. **`launch` 总是自己当进程组组长**（launchd 下本来就是；从 shell 启动时 `setpgid(0, 0)`），组内清理不会波及启动它的 shell。

修复后的重跑结果（ExitTimeOut = 4、`stop_timeout_s` = 4，子进程忽略 SIGTERM）：

| 场景 | 结果 |
|---|---|
| `kickstart -k` | 3 s 后 `launch` SIGKILL 子进程组，子进程按信号 9 退出；`kickstart` 3.0 s 返回，新实例启动；没有孤儿 |
| `kill -9 <launch>` | launchd 立即拉起新 `launch`，新 `launch` 先清掉上一轮的 3 个遗留进程（子进程和它的 `sleep`），再启动服务 |
| `bootout` | 3 s 后子进程组被 SIGKILL；没有残留进程 |

自动化测试覆盖了这两种行为：`tests/launch.rs` 的 `stop_timeout_kills_term_ignoring_child` 和 `next_start_reaps_orphans_of_previous_run`，CI 在 macOS 和 Linux 上都跑。

## 仍然存在的情形

`bootout` 或 `KeepAlive=false` 时，`launch` 被外部 SIGKILL 后不会再有下一次启动，遗留进程要等下次启动才被清理。Phase 1 由 agent 补上：收到作业退出事件后，按 `run.json` 检查上一轮进程组，有遗留就 SIGKILL 并产生 `service.orphan_killed` 事件。
