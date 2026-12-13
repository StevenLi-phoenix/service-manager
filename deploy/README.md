# deploy

部署文件与步骤：hub 放 openwrt（procd），controller 放 mini（LaunchAgent）、server、phm 与 laptop 的 WSL（systemd）、openwrt（procd）。先只读上线预演，再在一个时间窗里把 mini 从 AMS 切过来（[docs/plan.md](../docs/plan.md) Phase 1 与“切换”）。

| 文件 | 装到哪 | 作用 |
|---|---|---|
| `openwrt/service-manager-hub.init` | openwrt `/etc/init.d/service-manager-hub` | hub，数据在 eMMC 数据分区 `/mnt/mmcblk2p4/service-manager/hub`（不放 USB 盘），默认保留期稳态约 470 MB，监听 `127.0.0.1:8790` 与 tailnet `100.114.202.12:8790`，`SINKS=log`（预演） |
| `openwrt/service-manager-controller.init` | openwrt `/etc/init.d/service-manager-controller` | openwrt 的 controller，状态放 eMMC 数据分区 `/mnt/mmcblk2p4/service-manager/controller`（`/var` 是 tmpfs），spool 上限 8 MiB |
| `systemd/service-manager-controller.service` | server、phm `/etc/systemd/system/` | controller，root 运行，状态 `/var/lib/service-manager`，只可写状态目录 |
| `systemd/service-manager-controller.env.example` | `/etc/default/service-manager-controller` | `SERVICE_MANAGER_LOG`；节点名与 hub 地址在状态目录的 `controller.toml` |
| `install-macos.sh` | mini | 同目录临时文件 + `mv` 原子替换 `~/srv/bin/service-manager`；替换前校验签名身份 `app.lishuyu.service-manager` / `88U7V98QAC`；写 LaunchAgent 并（重）启 controller |
| `install-linux.sh` | server、phm（root） | 原子替换 `/usr/local/bin/service-manager`，装 unit，启用并重启 |
| `install-openwrt.sh` | openwrt（root，BusyBox ash） | 原子替换 `/usr/bin/service-manager`，装 init 脚本（`--role hub,controller`），启用并重启 |

controller 的节点名、hub 地址和 token 都由 `service-manager controller install --hub URL --node NAME < token` 写进状态目录（`controller.toml`、`token` 0600；macOS 上它也写 LaunchAgent plist），服务进程只跑 `service-manager controller`。安装脚本从 stdin 接收 token 并交给 `controller install`：`ssh root@100.114.202.12 'service-manager hub token create --scope node:<名字> --name controller-<名字> --data /mnt/mmcblk2p4/service-manager/hub' | ssh <节点> 'sudo bash …/install-linux.sh … --node <名字>'`，token 不落在中间任何地方；openwrt 的 controller 由 `install-openwrt.sh` 在本机铸 token。

三个安装脚本都支持 `--from <文件或 URL>` 与 `--sha256 <值>`（取自 CI 产物的 `SHA256SUMS`），校验通过才替换。hub 与 controller 的命令行参数（`hub --data --listen --sinks`、`controller --node --hub`）以安装版本的 `service-manager hub --help` / `controller --help` 为准，不一致就改 init 脚本 / unit 里那一行。

## 1. 构建

```sh
cargo zigbuild --release --target aarch64-unknown-linux-musl     # openwrt
cargo zigbuild --release --target x86_64-unknown-linux-musl      # server、phm
cargo build --release                                            # mini，然后按 README 用 Developer ID 签名
shasum -a 256 target/*/release/service-manager target/release/service-manager
```

## 2. 预演：只读上线（24–48 h）

纯增量：不碰 AMS、不碰任何服务，告警只写 openwrt 本地日志（`SINKS=log`）。

1. **hub（openwrt）**
   ```sh
   scp -O -r deploy target/aarch64-unknown-linux-musl/release/service-manager root@100.114.202.12:/tmp/sm-deploy/
   ssh root@100.114.202.12 'sh /tmp/sm-deploy/deploy/install-openwrt.sh --from /tmp/sm-deploy/service-manager --sha256 <值> --role hub'
   ssh root@100.114.202.12 'logread -e service-manager | tail -20; rm -rf /tmp/sm-deploy'
   ```
2. **token**：在 openwrt 上用 `service-manager hub token create` 为每个 controller 铸 `node:<名字>` token、为 mini 的 CLI 铸 `read,events,logs` token（DSH 的 token 到切换前再铸，范围 = service-ops 现在的 allowlist）。controller token 按 `controller --help` 写进各节点状态目录；CLI token 写 `~/.local/state/service-manager/cli-token`（0600），hub 地址写同目录 `cli.toml`：`hub = "http://service-manager-hub.tailc2559b.ts.net"`。
3. **tailnet ACL**：放行 mini、server、phm → openwrt:8790（用户在 Tailscale 后台改，见 plan 待决事项 2）。
4. **controller**
   - openwrt：`install-openwrt.sh --from … --role controller`（同第 1 步）。
   - server、phm：把 `deploy/` 与 x86_64 musl 二进制拷到 `/tmp/sm-deploy/`，`sudo bash /tmp/sm-deploy/deploy/install-linux.sh --from /tmp/sm-deploy/service-manager --sha256 <值> --node server`（phm 用 `--node phm`），完成后删 `/tmp/sm-deploy`。
   - mini：`deploy/install-macos.sh --from <签名后的二进制> --sha256 <值> --node mini`。首次安装后用户在“系统设置 → 隐私与安全性 → 完全磁盘访问”给 `~/srv/bin/service-manager` 授权（只这一次，之后升级同路径同身份原子替换不掉授权）。
5. **核对**
   - 每个节点：`service-manager doctor`（mini 上 signature、controller、token、hub、clock 应为 ok；从终端跑时 fda 一行反映的是终端的授权）。
   - `service-manager state --json`：四个节点在线，能力清单如实列出不可用的指标。
   - `service-manager events -f` 挂着看事件；24–48 h 内按 plan §2 逐行对照（健康结论与 `ams ctl status`、告警与 journal-gate 同期推送、磁盘规则与 ams-watch）。
6. **切换脚本彩排（mini，替身服务）**：用一个独立的替身 AMS harness 和临时 HOME，真 AMS、`~/srv`、真 LaunchAgents 目录都不碰。服务 id 以 `p0test-` 开头，作业标签因此是 `app.lishuyu.service-manager.p0test-*`。
   ```sh
   R=/tmp/sm-rehearsal; mkdir -p "$R/home/srv/bin" "$R/home/Library/LaunchAgents" "$R/.ams/services/p0test-echo"
   ln -s ~/srv/bin/service-manager "$R/home/srv/bin/service-manager"
   cat > "$R/.ams/services/p0test-echo/service.toml" <<'EOF'
   id = "p0test-echo"
   [start]
   argv = ["/usr/bin/python3", "-m", "http.server", "${PORT_main}", "--bind", "127.0.0.1"]
   [ports]
   main = 28999
   [health]
   kind = "http"
   port = "main"
   path = "/"
   start_period_s = 5
   [restart]
   policy = "always"
   backoff_s = 5
   EOF
   # 替身 harness 作为测试标签的 LaunchAgent（plist 在 $R 下）
   cat > "$R/home/Library/LaunchAgents/app.lishuyu.service-manager.p0test-ams.plist" <<EOF
   <?xml version="1.0" encoding="UTF-8"?>
   <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
   <plist version="1.0"><dict>
     <key>Label</key><string>app.lishuyu.service-manager.p0test-ams</string>
     <key>ProgramArguments</key><array><string>$HOME/srv/ams/.venv/bin/ams</string><string>run</string><string>--no-isolation</string></array>
     <key>EnvironmentVariables</key><dict><key>AMS_STATE_DIR</key><string>$R/.ams</string></dict>
     <key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
     <key>StandardErrorPath</key><string>$R/ams.err.log</string>
   </dict></plist>
   EOF
   launchctl bootstrap gui/$(id -u) "$R/home/Library/LaunchAgents/app.lishuyu.service-manager.p0test-ams.plist"
   REAL_HOME="$HOME"; export HOME="$R/home" SERVICE_MANAGER_STATE_DIR="$R/state"
   SM=~/srv/bin/service-manager   # 即 $R/home/srv/bin/service-manager → 真二进制
   A="--ams-state $R/.ams --ams-bin $REAL_HOME/srv/ams/.venv/bin/ams --ams-labels app.lishuyu.service-manager.p0test-ams --offline"
   $SM import-ams --ams-state "$R/.ams"
   $SM cutover-from-ams $A --dry-run
   $SM cutover-from-ams $A            # 期望：p0test-echo done，替身 harness 被 bootout、plist 移到 $R/home/srv/.ams-cutover-archive/
   curl -s localhost:28999/ >/dev/null && echo serving-under-launchd
   $SM cutover-from-ams $A --rollback # 期望：作业卸载、root 移回、替身 harness 重新 bootstrap 并拉起 p0test-echo
   ```
   再做一次中断续跑：`SERVICE_MANAGER_CUTOVER_CRASH_AFTER=p0test-echo:root_moved $SM cutover-from-ams $A`（退出码 99），然后不带该变量重跑，应从 `root_moved` 继续。收尾：`export HOME="$REAL_HOME"; unset SERVICE_MANAGER_STATE_DIR`，`launchctl bootout gui/$(id -u)/app.lishuyu.service-manager.p0test-ams`，确认 `launchctl list | grep p0test` 为空，删 `$R`。

## 3. 切换（一个时间窗，mini）

切换在 hub 模式下进行（controller 落地声明）；不设置 `SERVICE_MANAGER_STATE_DIR`，让 secret 复制到 controller 用的同一个状态目录 `~/.local/state/service-manager/`。

1. **前一天**
   ```sh
   service-manager import-ams                      # 写 ~/.local/state/service-manager/imported-ams/，打印逐服务对齐报告
   less ~/.local/state/service-manager/imported-ams/parity.json
   service-manager import-ams --copy-secrets       # 逐个文件复制 secret（0600，值不经过输出）
   for f in ~/.local/state/service-manager/imported-ams/services/*.toml; do service-manager secret check "$(basename "$f" .toml)" --local; done
   ```
   报告里的 `!`（警告）逐条看过；`x`（错误）必须先在 AMS 声明里修好再重跑。
2. **前置检查**（plan 切换第 1 步里工具查不到的部分，手动确认）：DSH 来源 token 与订阅可用（发一条测试事件得到 202）、`notify` 兜底凭据可用、DSH 侧 CLI 改动的镜像已构建、kaorou-daemon 没有在跑的任务。
3. **演练一遍计划**：`service-manager cutover-from-ams --dry-run`。preflight 全部 ok（`manual` 一行是上一步的提醒）。
4. **执行**：`service-manager cutover-from-ams`。它依次：在 mini 上加 30 min 维护静默；停 AMS 的 service-ops、ams-watch；按 orm-tile-cache → … → kaorou-daemon 的顺序逐个 `ams ctl stop` → root 改名到 `~/srv/var/<id>`（旧路径留符号链接）→ 复制 secret → `POST /v1/apply` → 健康门禁（宽限期后连续 3 次通过）；最后 global-awareness 以 desired=stopped 落地。某个服务过不了门禁会单独退回 AMS，其余继续；全部完成后卸载 `app.lishuyu.ams` 与 `app.lishuyu.ams-watch`，plist 移到 `~/srv/.ams-cutover-archive/`。每一步记在 `~/.local/state/service-manager/cutover.json`，中断后原样重跑即续上。
   - 退回 AMS 的服务修好后：`service-manager cutover-from-ams --only <id>`；全部完成后再不带 `--only` 跑一次，收尾停 AMS。
5. **收尾**（plan 切换第 4–6 步）：hub 的 `SINKS` 改为 `dsh,notify` 并 `/etc/init.d/service-manager-hub restart`；phm、mini 的 `warn` URL 改指 hub（n8、laptop 上线后补改）；部署 DSH 侧 CLI 改动；`kill -9` controller 确认服务不受影响；从 phm 发一条测试 warn，DSH 收到对应告警；`service-manager state` 看到四个节点。
6. **回退**：`service-manager cutover-from-ams --rollback`（先 `--dry-run` 看计划）。按日志倒序：经 hub 删掉每个服务的声明并等作业卸载、root 移回、删掉复制过的 secret，再把 AMS 的两个 plist 放回并 bootstrap，AMS harness 自己拉起全部服务。AMS 停掉之后不支持部分回退（重启 harness 会把所有服务一起拉起）。
7. **14 天后**（`cutover.json` 的 `supervisor.delete_after`）：无回退需要时，删除 AMS 的代码、`~/srv/.ams-cutover-archive/` 里的 plist、AMS 声明与 secret、tcc-host 启动器与 allowlist；用户在系统设置里撤销启动器的 FDA；AMS 仓库归档。

`--offline`：hub 不可用时，切换工具自己写 `launch.json` 与 plist 并 `launchctl bootstrap`，健康门禁照常在本机探测；事后用 `service-manager apply -f ~/.local/state/service-manager/imported-ams/services` 把声明交给 hub。`--skip-check codesign|fda|controller|ports` 只在确知原因时用，会记在输出里。

## hub 地址

所有客户端（controller、CLI、`warn`、DSH、phm 的 quota-reader）经 Tailscale Service `svc:service-manager-hub` 访问 hub：`http://service-manager-hub.tailc2559b.ts.net`（tcp:80）。openwrt 上 `tailscale serve --service=svc:service-manager-hub --http=80 http://127.0.0.1:8790` 把它转到 hub；ACL grant 在 tailnet 策略里，按节点 IP 放行 tcp:80。openwrt 自己的 controller 用 `http://127.0.0.1:8790`。hub 换机器时：新主机上跑同一条 `tailscale serve`、在后台批准它为 Service 宿主，客户端配置不用改。各处配置位置：controller `<state>/controller.toml` 的 `hub`，CLI `cli.toml` 或 `SERVICE_MANAGER_HUB`，`warn` 的 `~/.config/warn/url`（root 用 `/root/.config/warn/url`），DSH `$DSH_HOME/.env` 的 `SERVICE_MANAGER_HUB`（server 上 `/var/lib/docker/volumes/dsh-home/_data/.dsh/.env`），quota-reader 的 `/etc/core/plugins.json` → `plugins["quota-reader"].config.section.warnUrl`。

## Windows 机器（WSL）

laptop（`ssh laptop-stevenli`）的 controller 跑在 WSL 发行版 `Ubuntu`（systemd 开着）里，节点名 `laptop`，用 `install-linux.sh` 安装，经 Docker Desktop 的 socket 管容器：

- **Docker 集成**：Docker Desktop 的 WSL 集成要对该发行版打开（`%APPDATA%\Docker\settings-store.json` 里 `IntegratedWslDistros: ["Ubuntu"]`，改完重启 Docker Desktop），发行版里才有 `/var/run/docker.sock`。集成进程同时让发行版常驻；没有它，WSL 在最后一个 `wsl.exe` 会话结束几秒后就停掉发行版，controller 跟着停。
- **重启 Docker Desktop**：经 SSH 起的 Docker Desktop 落在 session 0，SSH 断开就退出；要在用户桌面会话里拉起，用一次性 `schtasks /create … /it` + `schtasks /run`，用完删任务。
- **安装**：`deploy/` 与二进制拷到 Windows 侧目录，`… token create --scope node:laptop … | ssh laptop-stevenli 'wsl -d Ubuntu -u root -- bash /mnt/c/<目录>/deploy/install-linux.sh --from /mnt/c/<目录>/service-manager --sha256 <值> --node laptop'`；多行命令经 `wsl -d Ubuntu -u root -- bash -s < 脚本` 送进去，避开 cmd 的引号。
- **时钟**：WSL 跟随 Windows 时钟，chronyd 以 `-x` 运行不调钟；Windows 的 `w32time` 已设为自动启动。hub 报 `clock_skew` 时先在 Windows 上 `w32tm /resync /force`。

## 从 agent 改名迁移

三个安装脚本在装 controller 前清掉改名前的旧产物（只认这几个确切名字）：macOS 的 LaunchAgent `app.lishuyu.service-manager.agent`（`controller install` 也会做），Linux 的 `service-manager-agent.service` 与 `/etc/default/service-manager-agent`，openwrt 的 `/etc/init.d/service-manager-agent` 与状态目录 `/mnt/mmcblk2p4/service-manager/agent`（改名为 `…/controller`）；状态目录里的 `agent.toml` 改名为 `controller.toml`。新版本不读旧名字，hub 与所有节点同一窗口升级。
