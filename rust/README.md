# MuYunFRP Rust 开发入口

Rust 版面向个人和可信环境部署，将内网 TCP 服务接到公网入口。开发分支从 Java 版 `d03f782` 起步，Java 工程用于业务行为对照和切换演练。Rust 版按自身需求设计配置和协议，旧格式兼容为可选项。当前 workspace 只有 Server、Agent 和协议库的构建骨架。

## 目录

| 路径 | 职责 |
| --- | --- |
| `server/` | 公网监听、Agent 会话、隧道管理、配置持久化和状态查询。 |
| `agent/` | Server 建连与重连、内网目标拨号和连接生命周期。 |
| `protocol/` | 双方共享的帧格式、编解码、协议版本和能力协商。 |
| `docs/` | 架构设计与上线切换条件。 |

## 本地检查

使用稳定版 Rust，需要 `rustfmt` 和 `clippy`。在仓库根目录执行以下命令。当前命令验证构建骨架，后续随实现加入测试。

```sh
cd rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

端到端测试使用系统分配的端口、独立临时目录和合成数据。Java 对照测试从仓库根目录执行 `./gradlew test`。

## 交付顺序

1. **TCP 转发原型。** 验证普通双向流量、multipart 字节一致性、慢连接和并发下的积压上限。根据测试结果决定传输复用与流控协议，再冻结线协议。
2. **可持续运行。** 补齐 Agent 会话恢复、WSS 和证书校验、单隧道故障隔离，以及配置持久化与实际监听的状态一致性。覆盖两个进程的启动顺序、断网重连、端口冲突和写盘失败。
3. **可管理的公网入口。** 支持显式选择暴露范围、查询入口地址、执行连通性检查，以及通过现有反向代理让多个域名共用 `443`。先以 CLI 和管理 API 交付。
4. **实际部署切换。** 用独立端口验证至少一条现有业务隧道，演练切换和回滚，再决定何时将 Rust 版作为默认版本。

- [架构设计](docs/architecture.md)
- [原生转发协议草案](docs/transport-proposal.md)
- [迁移与上线验收](docs/migration.md)
- [Java 版历史协议参考](../docs/protocol.md)
