# Phase 0：构建产物与体积

- 来源：CI run [49063773129](https://github.com/StevenLi-phoenix/service-manager/actions/runs/49063773129)（提交 3593084），产物 `service-manager-dist`，本机下载后 `shasum -a 256 -c SHA256SUMS` 四个全部 OK。
- release profile：`opt-level = "z"`、`lto = true`、`codegen-units = 1`、`strip = true`、`panic = "abort"`。darwin 两个目标用原生 cargo，linux-musl 两个目标用 cargo-zigbuild（静态链接）。

| 目标 | 字节 | MiB | 预算 6 MiB |
|---|---|---|---|
| aarch64-apple-darwin | 1,413,152 | 1.35 | 通过 |
| x86_64-apple-darwin | 1,486,064 | 1.42 | 通过 |
| aarch64-unknown-linux-musl | 1,772,512 | 1.69 | 通过 |
| x86_64-unknown-linux-musl | 1,851,040 | 1.77 | 通过 |

此时二进制里已有：`launch`、两个平台的采集器、SQLite（bundled）与帧存储、lexopt、serde_json。tokio、axum、hyper 已在依赖里但还没有代码用到，链接时被丢弃；Phase 1 的 agent/hub 服务端会把它们带进来。参考值：设计阶段的最小 tokio + axum + rusqlite 实验二进制是 1.44 MB（[research/stack.md](../research/stack.md)），所以预计 Phase 1 完成后仍在 3 MB 左右。CI 每次构建都检查 6 MiB 上限，超出即失败。

## 签名（macOS）

本机钥匙串里的 Developer ID Application（团队 `88U7V98QAC`）签名：

```sh
codesign --force --sign <证书 SHA-1> --identifier app.lishuyu.service-manager --options runtime --timestamp service-manager
```

`codesign -dvv` 结果：`Identifier=app.lishuyu.service-manager`、`TeamIdentifier=88U7V98QAC`、`flags=0x10000(runtime)`、带安全时间戳。指定要求（designated requirement）是"identifier `app.lishuyu.service-manager` + Apple 签发的 Developer ID 证书 + 团队 OU `88U7V98QAC`"，与具体某次构建的 cdhash 无关，所以同身份签名的新版本满足同一条 TCC 记录（实验 2 实测）。
