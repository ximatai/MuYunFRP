# MuYunFRP

MuYunFRP 是一个自托管的 TCP 内网穿透工具。公网 Server 接收业务连接，内网 Agent 通过 TLS 加密的 WebSocket 接入 Server，并把连接转发到配置的目标。常见用途包括 HTTPS 网站、WebSocket 服务和 SSH/SFTP。

## 下载与安装

从 [GitHub Releases](https://github.com/ximatai/MuYunFRP/releases) 选择对应平台的归档和 `SHA256SUMS`。也可以在 [GitHub Actions](https://github.com/ximatai/MuYunFRP/actions/workflows/rust.yml) 下载指定构建的产物 ZIP，先解开 ZIP，再校验其中的归档。

| 平台 | 归档 |
| --- | --- |
| Linux x86_64 | `muyun-frp-rust-<版本>-linux-x86_64.tar.gz` |
| macOS Apple Silicon | `muyun-frp-rust-<版本>-macos-arm64.tar.gz` |

`3.0.0-rc.2` 的 Release 归档只有 Linux x86_64。macOS ARM64 归档从启用双平台构建后的标签开始随 Release 提供，亦可从对应的 Actions 构建下载。

将选定的归档和 `SHA256SUMS` 放在同一空目录。以下以 macOS 为例，把 `<版本>` 替换为实际下载的版本：

```sh
package='muyun-frp-rust-<版本>-macos-arm64'
shasum -a 256 --ignore-missing -c SHA256SUMS &&
  tar -xzf "$package.tar.gz" &&
  cd "$package"
```

Linux 使用对应的 `linux-x86_64` 包名，可用 `sha256sum --ignore-missing -c SHA256SUMS` 校验。

解包后可直接运行 `./muyun-frp-server` 和 `./muyun-frp-agent`。从[本机快速开始](rust/README.md#运行本机示例)验证转发，再按需要选择入口：

- **HTTPS 和 WebSocket**。使用 Nginx 按业务域名反代，Agent 使用独立的 WSS 域名接入。 [公网部署](rust/docs/public-pilot.md)
- **SSH、SFTP 或其他 TCP 服务**。使用 Nginx stream 暴露业务端口，按需限制客户端来源。 [通用 TCP 部署](rust/README.md#发布-ssh-等通用-tcp-服务)
- **多隧道运维**。使用 TOML 配置独立监听和凭据，按隧道查询状态、在线新增、排空停启及轮换文件凭据。 [配置与运维](rust/README.md)

## 从 Java 版迁移

保留旧版配置、凭据和运行包，按隧道把 Server 和 Agent 成对切到 Rust，再用同一业务入口验证并演练回退。 [迁移与回滚](rust/docs/migration.md)

Java 版源码与原有安装说明保存在 [`java-legacy` 分支](https://github.com/ximatai/MuYunFRP/tree/java-legacy)。Java 与 Rust 使用各自的配置和传输协议。

## 开发

从源码构建、运行测试和了解项目结构，见 [Rust 开发入口](rust/README.md)。项目采用 [许可证](LICENSE) 所列的许可条款。
