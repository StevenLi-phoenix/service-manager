# macOS node-agent 调研（Rust，无 sudo）

本机：macOS 27 (Darwin 27.2.0)，Apple Silicon，24 GiB，10P+4E。实验代码在 `/tmp/sm-inspect/exp-macos/`。
标注：[实测] = 本回合在本机跑过；[文档/源码] = 附 URL；[未核实] = 来自经验，未在本回合验证。

## 1. 内存
- 结论：总量 `hw.memsize`；页计数 `host_statistics64(HOST_VM_INFO64)` → `vm_statistics64`（free/active/inactive/speculative/wire/purgeable/external_page_count(file-backed)/internal_page_count(anonymous)/compressor_page_count(occupied)/total_uncompressed_pages_in_compressor(stored)/swapins/swapouts/compressions/decompressions）。压力等级 `kern.memorystatus_vm_pressure_level`（1=normal,2=warn,4=critical）；事件式用 `dispatch_source_create(DISPATCH_SOURCE_TYPE_MEMORYPRESSURE)`，零轮询。swap：`vm.swapusage`（`struct xsw_usage`）。
- Activity Monitor 口径（社区逆推，Apple 未文档化 [未核实]）：App Memory = internal − purgeable；Wired = wire_count；Compressed = compressor_page_count；Memory Used = App + Wired + Compressed；Cached Files = external + purgeable。"可用" ≈ free + inactive(file-backed部分) + purgeable + speculative，但 macOS 设计上把 free 压到很低并用压缩，**不能套 Linux MemAvailable**；健康度应以 pressure level + swapouts 速率 + compressor 占比为准。
- 无 root：全部可用。
- Rust：`mach2`（host_statistics64、vm_statistics64 定义）、`libc::sysctlbyname`；dispatch 源用 `dispatch2` crate 或直接 FFI libdispatch。
- 坑：页大小 16 KiB（`vm_page_size`/`hw.pagesize`，勿写死 4096）；swapins/swapouts 是累计计数需差分；pressure level 为 1 时 swap 已用 3.9 GB 也可能正常。
- [实测] `sysctl`：memsize=25769803776，pressure_level=1，swapusage total 5120M used 3981M；`vm_stat`：free 37184 页、wired 228519、stored in compressor 668118、occupied 352678、swapins 345724649、swapouts 353905132。
- 来源：https://developer.apple.com/documentation/kernel/1502546-host_statistics64 · https://developer.apple.com/documentation/dispatch/dispatch_source_type_memorypressure · https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/mach/vm_statistics.h

## 2. CPU
- 结论：每核 tick 用 `host_processor_info(PROCESSOR_CPU_LOAD_INFO)`（user/system/idle/nice），两次差分得利用率；记得 `vm_deallocate` 返回的数组。load avg：`getloadavg`/`vm.loadavg`。P/E：`hw.perflevel0/1.{logicalcpu,physicalcpu,name}`。
- 频率/温度：无公开 API。macmon 不用 sudo，靠私有 `IOReport.framework`（`IOReportCopyAllChannels`/`CreateSubscription`/`CreateSamplesDelta`，读 "CPU Stats"/"GPU Stats" 的 P-state residency 再乘以 IORegistry `pmgr` 节点 `voltage-states*` 的频率表算平均频率；"Energy Model" 组算功耗），温度用私有 `IOHIDEventSystemClient`（PrimaryUsagePage 0xff00/Usage 5 温度传感器），并有 SMC (`AppleSMC` + `IOConnectCallStructMethod`) 回退（移植自 mactop）。
- 无 root：可（私有 API，无 entitlement）。稳定性：IOReport 通道名随芯片代际变化（macmon 已加 `fallback.rs` 处理 PMP 组 "EACC0/PACC0/MACC1"，说明 M4/M5 改过名），每次大版本都可能需要适配；非 App Store 发行即可。
- Rust：`mach2` + `libc`；频率/温度建议作为可选 feature，直接依赖 `macmon` crate（lib 形态，依赖仅 core-foundation/libc/serde）或拷其 sources.rs。
- [实测] perflevel0=Performance 10 逻辑核，perflevel1=Efficiency 4；loadavg 10.58/10.59/7.93。
- 来源：https://github.com/vladkens/macmon/blob/main/src/sources.rs · https://github.com/vladkens/macmon/blob/main/src/fallback.rs · https://developer.apple.com/documentation/kernel/1502854-host_processor_info

## 3. GPU / 功耗
- 结论：GPU 利用率最便宜的来源是 IORegistry `IOAccelerator` 子类的 `PerformanceStatistics` 字典（"Device Utilization %"、"Renderer Utilization %"、"Tiler Utilization %"、"In use system memory"、"Alloc system memory"），公开 IOKit API 即可读。GPU 频率与 CPU/GPU/ANE 功耗只有 IOReport（"GPU Stats" residency、"Energy Model" 能量计数）——私有。`powermetrics` 需 sudo，不用。
- 统一内存：没有独立显存。表示为 "GPU in-use system memory"（IOAccelerator `In use system memory`）+ 总量 = hw.memsize；另可报 `iogpu.wired_limit_mb`（GPU 可 wire 上限，0=默认约 2/3–3/4 RAM [未核实具体比例]）。不要报 "VRAM total"。
- 无 root：利用率/GPU 内存 公开可读；频率/功耗 私有 IOReport 可读。
- Rust：`io-kit-sys` + `core-foundation`（IOServiceGetMatchingServices("IOAccelerator") → IORegistryEntryCreateCFProperty("PerformanceStatistics")）。
- 坑：键名非契约；Utilization 是驱动内部滑动值，非严格采样窗口。
- [实测] `ioreg -r -c IOAccelerator -l`：Device Utilization 41%，Renderer 38%，In use system memory 1048281088，Alloc system memory 30084808704。
- 来源：https://github.com/vladkens/macmon · https://developer.apple.com/documentation/iokit

## 4. 磁盘
- 容量：`getmntinfo`/`statfs`（f_blocks/f_bavail/f_bsize）；APFS 容器共享空间，多个卷报告同一 free，需按 `f_mntfromname` 的容器去重；"可清除空间" 只有 `NSURLVolumeAvailableCapacityForImportantUsageKey`（Foundation）能拿到。
- IO：IOKit `IOBlockStorageDriver` 的 "Statistics"（Bytes/Operations/Total Time/Errors/Retries (Read|Write)），无 root 可读，累计计数需差分。
- SMART/健康：内置 NVMe 无 root 基本拿不到完整 SMART；`diskutil info` 仅有 "SMART Status: Verified" 级别（可无 root 解析，或 IOKit `IONVMeController` 下的 "SMART Status"）[未核实属性名]；详细属性需 smartmontools + 内核扩展/root —— 结论：只报 Verified/Failing。
- Rust：`libc::getmntinfo`/`statfs`；`io-kit-sys` 遍历 IOBlockStorageDriver。
- [实测] 本机 2 个 driver，主盘 Bytes(Read)=10361862512640，Bytes(Write)=8408146247680，Ops(Read)=459201986。
- 来源：https://developer.apple.com/documentation/foundation/urlresourcekey/volumeavailablecapacityforimportantusagekey · https://www.freebsd.org/cgi/man.cgi?query=getmntinfo

## 5. 网络
- 结论：用 `sysctl({CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0})` 解析 `if_msghdr2` 的 `if_data64`（ibytes/obytes/ipackets/ierrors/oerrors/collisions/iqdrops 全 64 位）。`getifaddrs` 的 `if_data` 是 32 位计数，约 4 GiB 回绕，不可用于速率。接口列表/地址用 getifaddrs。
- 无 root：可。Rust：`libc`（含 if_msghdr2/if_data64 定义）手写约 80 行；sysinfo 内部也用 IFLIST2。
- 坑：utun/awdl/llw/bridge 等虚接口很多，需过滤；遍历要按 ifm_msglen 前进。
- 来源：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/if.h · https://github.com/GuillaumeGomez/sysinfo/blob/master/src/unix/apple/network.rs

## 6. 进程
- 结论：`proc_listallpids` → `proc_pidinfo(PROC_PIDTBSDINFO)`（name、ppid、uid、status、start time 秒+微秒，`pbi_comm`/`pbi_name`）+ `PROC_PIDTASKINFO`（total_user/system 纳秒级 mach 时间、resident_size、threadnum）+ `proc_pid_rusage(RUSAGE_INFO_V4+)`（`ri_phys_footprint`，即 Activity Monitor 的 Memory 列）；全路径 `proc_pidpath`；参数 `KERN_PROCARGS2`。
- 权限：同用户进程全部可读；**其他用户（root/系统 daemon）的 TASKINFO 与 rusage 失败（EPERM）**，但 `PROC_PIDTBSDINFO`/`proc_listallpids`/`proc_pidpath` 通常仍可得 名字/PID/PPID/uid [TBSDINFO 部分未核实]。即不 sudo 只能拿非本用户进程的身份，拿不到其 CPU/内存。
- footprint vs RSS：RSS 只计驻留物理页（含共享库页，压缩/换出的不计）；phys_footprint = 进程私有 dirty + 压缩内存 + IOKit/GPU 映射 等记账，是 jetsam 判定依据，更能反映真实占用。托管服务的内存指标应报 footprint。
- 坑：CPU 时间单位是 mach absolute time（Apple Silicon 上 timebase 125/3，需 `mach_timebase_info` 换算）；PID 复用须用 (pid, start time) 当键。
- [实测] `./p`：771 个 PID，TASKINFO 成功 572、失败 199（全为其他用户进程），rusage 成功 572，全量扫描 2.05 ms。
- 来源：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h · https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/resource.h

## 7. sysinfo crate
- 版本：0.40.5（crates.io，2026-12 查询）。
- 覆盖（macOS & Linux）：总/可用/已用内存、swap、每核 CPU 利用率与频率字段（macOS 频率不准/常为固定值 [未核实]）、load avg、磁盘容量（Disks）与 0.30+ 的进程级 disk_usage、网络字节/包/错误（Networks）、组件温度 Components（macOS 走 IOHID/SMC）、进程 PID/名字/cmd/CPU/memory(RSS)/virtual/start_time/parent/status/user。
- 缺：memory pressure、压缩内存、compressor/swapins、phys_footprint（报的是 RSS）、整盘 IO 速率（无 IOBlockStorageDriver 统计）、GPU、功耗、P/E 拆分、launchd 信息。Linux 上没有 PSI。
- 开销/问题：`refresh_processes` 全量会对每进程做多次 syscall 并分配 String/HashMap；历史上有内存随进程 churn 增长、刷新 CPU 偏高的 issue（建议 `ProcessRefreshKind` 精确开关、复用 System 实例、按需 `remove_dead_processes`）[issue 号未逐一核实]。10 s 周期够用；1 s 全量进程刷新不划算。
- 建议：**自写薄层**为主。macOS：内存/压力 ~150 行，CPU ~80，网络 ~100，磁盘 ~150（含 IOKit），进程 ~250，GPU ~80，合计 ~800–1000 行 FFI（`libc`、`mach2`、`core-foundation`、`io-kit-sys`）；Linux 走 /proc（~600 行）。sysinfo 可作为 Linux 首版的捷径，但为了 footprint/pressure/IO 仍需在 macOS 自写，故统一自写更省心、RSS 更低。温度/频率/功耗作为可选 feature 借用 macmon。
- 来源：https://crates.io/crates/sysinfo · https://github.com/GuillaumeGomez/sysinfo · https://docs.rs/sysinfo/latest/sysinfo/

## 8. launchd（无 sudo）
- 域：`gui/<uid>` = 该用户的 Aqua 登录会话域（只在 GUI 登录后存在，`~/Library/LaunchAgents` 默认装到这里）；`user/<uid>` = 背景用户域，launchd 为“有活动的用户”创建（如 SSH 登录、或任何以该 uid 跑的进程触发），不依赖 GUI。命令：`launchctl bootstrap gui/$UID <plist>`、`bootout gui/$UID/<label>`、`kickstart -k gui/$UID/<label>`、`enable|disable gui/$UID/<label>`（写入 disabled 覆盖库，持久）。
- 无人登录：开机 FileVault 未解锁/未自动登录时 gui 域不存在，LaunchAgent 不运行；FileVault 开启时系统不允许自动登录（需先输入密码解锁卷），二者冲突。`user/<uid>` 域在 SSH 登录时出现，可 `bootstrap user/$UID` 并配 `LimitLoadToSessionType=Background`，但会话结束后域可能被回收、且重启后不会自动出现——**真正无人值守开机自启只能 LaunchDaemon（需 root，可用 `UserName` 键降权）**。这是设计约束，须在文档写明：要么开启自动登录（关 FileVault），要么一次性 sudo 装 daemon。
- SSH 下：若用户同时已 GUI 登录，SSH 会话里 `launchctl bootstrap gui/$UID` 可用（本机实测 `launchctl print gui/501` type=login 存在）；未 GUI 登录时报 "Domain does not support specified action"/125 [未在本回合复现]。
- 键：`KeepAlive`（bool 或 dict：`SuccessfulExit`=false 表示仅非 0 退出才重启，`Crashed`，`PathState`，`OtherJobEnabled`；`NetworkState` 已废弃无效）；`ThrottleInterval` 默认 10 s（重启最小间隔）；`ExitTimeOut` 默认 20 s（SIGTERM→SIGKILL）；`ProcessType`：Background 会被 CPU/IO 降级（低 QoS、可能只调度到 E 核），推理服务用 `Interactive` 或 `Standard`（不设即 Standard）；`StandardOutPath/ErrorPath` launchd 只打开追加，不轮转——由 agent 自己做 copytruncate 式轮转或让服务写 stdout 到 agent 管的管道/文件；`EnvironmentVariables` 明文落 plist（~/Library/LaunchAgents 默认 644），密钥应放 Keychain/0600 文件由包装器读取；`AssociatedBundleIdentifiers` 只影响 系统设置 "登录项与扩展" 中的归属显示（macOS 13+ 后台项通知会提示用户新增后台项）。
- 坑：macOS 13+ 每新增一个 LaunchAgent，系统弹 "Background Items Added" 通知并在 登录项 里列出，用户可关掉（关掉后 bootstrap 静默失败/被禁）；plist 权限须为当前用户且不可 group/world 可写；修改 plist 必须 bootout+bootstrap 才生效。
- 来源：https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html · `man launchd.plist` / `man launchctl`（本机）· https://support.apple.com/guide/deployment/manage-login-items-background-tasks-mac-depdca572563/web · https://support.apple.com/en-us/102594 (FileVault 与自动登录)

## 9. 不轮询获取服务状态
- 无公开作业状态通知 API；`launch_msg` 已废弃；`SMAppService.agent(plistName:)` 只管理 app bundle 内 `Contents/Library/LaunchAgents` 的 plist，CLI 生成的任意 plist 不适用（且需打包为 .app）。
- 推荐组合：(1) 启动/对账时 `launchctl print gui/$UID/<label>` 取 pid、state、runs、last exit code/reason（文本格式不稳定，Apple 明确说非 API——解析要宽松、失败降级）；(2) 拿到 pid 后 kqueue `EVFILT_PROC` + `NOTE_EXIT`（同用户进程无需 root），退出事件即时到达，再触发一次 print 获取新 pid（launchd 按 ThrottleInterval 重启）；(3) 低频（30–60 s）兜底对账，处理 agent 自身重启期间丢失的事件。`launchctl list <label>` 输出 plist 风格含 PID/LastExitStatus，比 print 稳定但无 runs。
- 代价：每次 print 是一次 fork/exec（~ms 级），只在事件触发时做；空闲 CPU 近零。
- [实测] `launchctl print gui/501/<label>`：可见 `runs = 38`、`pid = 73821`、`state = running`、`last exit reason = JETSAM_REASON_MEMORY_IDLE_EXIT`（另有 `last exit code` 字段，进程有过退出时出现）。
- 来源：https://developer.apple.com/documentation/servicemanagement/smappservice · https://man.freebsd.org/cgi/man.cgi?kqueue(2) · `man launchctl`

## 10. TCC / 完全磁盘访问
- launchd 直接拉起的 LaunchAgent，责任进程是**它自己的可执行文件**（launchd 将其设为 responsible，TCC 按 ProgramArguments[0] 的代码签名/路径判定）。
- 签名启动器 exec 真服务：`execve` 不换进程，责任身份保持为原 PID 的 responsible 记录，通常能继承；`posix_spawn` 子进程默认继承父进程的 responsible（这正是 Terminal 子进程沿用 Terminal 权限的机制），除非父进程用私有 `responsibility_spawnattrs_setdisclaim(attr, 1)` 放弃。因此 "授予 FDA 的签名 launcher → spawn/exec 服务" 能让服务继承 FDA [依据 Qt/Chromium 源码与 Apple 开发者论坛，未在本回合实验]。
- 坑：launcher 需稳定签名（ad-hoc 签名每次重建 cdhash 变，TCC 授权失效）；FDA 只能用户在系统设置手动授予，不能程序化。
- 来源：https://developer.apple.com/forums/thread/737818 · https://chromium.googlesource.com/chromium/src/+/main/base/process/launch_mac.cc（disclaim 用法）· https://www.qt.io/blog/the-curious-case-of-the-responsible-process

## 11. plist crate
- `plist` 1.10.5（crates.io，维护中，ebarnard/rust-plist），支持 XML/二进制读写、serde（`plist::to_file_xml` / `from_file`）、`plist::Value`。生成 LaunchAgent 用 serde struct + `to_writer_xml` 即可。
- 来源：https://crates.io/crates/plist · https://docs.rs/plist/latest/plist/
