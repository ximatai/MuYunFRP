# Rust 单隧道公网试点

Server 和 Nginx 部署在同一台主机上。示例使用两个 HTTPS 虚拟主机，可以在同一个 Nginx 监听端口上按域名分流。两个域名均解析到 Nginx。示例监听 IPv4，启用 IPv6 时给两个虚拟主机配置对应的 IPv6 监听再发布 AAAA 记录。

| 对外入口 | Nginx 上游 | 后续连接 |
| --- | --- | --- |
| `wss://agent.example.test/` | `https://127.0.0.1:18080/` | Rust Server 在 TLS 和 WebSocket 升级后校验 Agent token |
| `https://app.example.test/` | `http://127.0.0.1:18081/` | Rust Server 经已鉴权的会话转发到 Agent，Agent 拨号至本机 `127.0.0.1:18082` |

## 配置

1. 为两个公网域名准备各自匹配的前端证书和完整证书链。为 Rust Server 准备一张包含 DNS SAN `rust-agent.internal` 的证书，及其证书链、私钥和签发 CA。Nginx 通过回环 IP 连接 Rust Server，用 `rust-agent.internal` 发送 SNI 并验证证书名称。这个内部证书名称无需 DNS 记录。
2. 配置双方的 `MUYUN_FRP_TOKEN`，用同一个试点专用随机 token。Nginx 无需 token。以下命令假定已经构建 Rust 二进制，并从受限的配置加载了 token。在 Nginx 主机启动 Server。

   ```sh
   target/debug/muyun-frp-server 127.0.0.1:18080 127.0.0.1:18081 \
     /path/to/rust-server-fullchain.pem /path/to/rust-server-key.pem
   ```

3. 将 [Nginx 示例](nginx-pilot.conf) 放入 `http` 块包含的配置目录，替换域名、证书路径和回环端口。确认 `proxy_ssl_trusted_certificate` 指向 Rust Server 的签发 CA 文件，并保留上游 `proxy_ssl_protocols TLSv1.3;`。在 Agent 入口的 `deny all;` 前添加已知 Agent 出口的 IP 或 CIDR。模板中的 `allow` 示例处于注释状态，填写有效规则前，所有来源的升级请求都会被拒绝。核对来源规则和业务访问策略后执行 `nginx -t`，通过后再重载。[Nginx 来源规则](https://nginx.org/en/docs/http/ngx_http_access_module.html) · [WebSocket 代理](https://nginx.org/en/docs/http/websocket.html) · [上游 TLS 配置](https://nginx.org/en/docs/http/ngx_http_proxy_module.html)

   直连 Nginx 时，以 Nginx 实际看到的连接来源为准。前面还有代理时，仅在能限定提供地址信息的可信代理，且能确认代理会清洗客户端自填的转发头或提供可信来源链时，才使用 Nginx real IP 恢复来源。检查生效的 `set_real_ip_from` 仅覆盖这些可信代理，禁止直接以客户端自填的 `X-Forwarded-For` 做准入。无法验证来源时，使用仅允许试点 Agent 访问的专用隔离入口。[Nginx real IP 配置](https://nginx.org/en/docs/http/ngx_http_realip_module.html)
4. 在目标服务所在主机启动 Agent。最后一个参数是验证 **公网 Agent 入口**证书所需的 PEM CA bundle。

   ```sh
   target/debug/muyun-frp-agent --reconnect --wss agent.example.test \
     127.0.0.1:18082 /path/to/agent-edge-ca.pem
   ```

   公网模式接受 `--wss <domain[:port]>`，路径固定为 `/`。省略端口时使用 443。Agent 将域名用于 TLS 名称校验和 SNI，WebSocket Host 包含域名及非默认端口。每次尝试均调用系统解析器，按解析器返回的地址顺序尝试 TCP，直至连接成功或达到 10 秒的总握手期限。地址更新受系统或上游 DNS 缓存影响。使用 `--reconnect` 时，解析失败、临时传输错误和网关 HTTP 502、503、504 进入原有指数退避。Agent 自身的 TLS 校验错误、重定向和明确的鉴权拒绝会终止进程。每个建连尝试都使用 TLS。原有的回环命令仍可直连 Rust Server。

## 首次接入核对

启用 [Server 本机诊断](../README.md#查询本机隧道状态) 时，在 Server 主机以运行用户身份执行 `status` 和 `check`。命令中的 `pilot`、socket 路径、业务 Host 和健康路径应与试点一致。使用已有 Agent 会话。

| 检查点 | 预期结果与失败定位 |
| --- | --- |
| 本机监听 | `status` 应显示 `listeners=ready` 及实际回环地址。若启动失败，查隧道配置、Server 绑定日志和端口占用。查询不可达时，核对进程和诊断 socket 路径、运行用户。 |
| Agent 会话 | `status` 应显示 `agent=online`。离线时查 Agent 的 DNS、TCP、TLS、WebSocket 或鉴权日志，并核对 Server 的会话结束记录。Nginx 回 403 时核对准入来源和允许规则，升级回 502 时核对回环上游和证书校验。 |
| 隧道内目标响应 | `check --http-path /health --http-host app.example.test` 应显示通过隧道返回的 HTTP 2xx。若失败，在 Agent 主机用相同路径和 Host 直查目标，并对照目标访问日志、Agent 的 `target dial` 和 Server 的 `Agent rejected target connection`。本机 check 仅通过配置的隧道检查状态码。 |
| 公网业务 HTTPS | 从外部执行实际业务健康请求，核对预期响应和证书。若本机 check 成功而外部请求失败，查 DNS、前端证书和 Nginx 的业务虚拟主机、上游地址及 Host 转发设置。 |

```sh
# Server 主机
target/debug/muyun-frp-server status --socket /run/muyun-frp-pilot/frp.sock pilot
target/debug/muyun-frp-server check --socket /run/muyun-frp-pilot/frp.sock pilot \
  --http-path /health --http-host app.example.test

# Agent 主机排查目标
curl --fail --show-error -H 'Host: app.example.test' http://127.0.0.1:18082/health

# 外部客户端检查实际 HTTPS 入口
curl --fail --show-error --cacert /path/to/app-edge-ca.pem \
  https://app.example.test/health
```

使用位置参数启动试点时，在 Server 和 Agent 日志中核对监听地址和最近一次鉴权及断线记录，再用同样的路径和 Host 请求 Server 的回环业务入口。

业务入口示例转发 HTTP 和支持 Upgrade 的 WebSocket。Agent token 仅校验隧道会话。启用试点业务入口前，核对域名公开的路径，并由应用实施访问控制，或在业务入口添加独立的试点来源限制。下一步是在独立试点域名上用一条真实业务并行验证，之后按[迁移与上线验收](migration.md)演练切换和回滚。

## 本地验收与现场边界

试点前置代码已通过独立架构与功能评审。本机 Nginx 用例验证了默认拒绝、伪造来源头请求不触达上游、放行后的 WSS 鉴权、两段 TLS 校验、业务 HTTPS 往返和代理 502 后的重连。两条 Rust 监听仍绑定回环。使用现有 Agent 会话执行这些检查，避免新 Agent 与原会话竞争。

同一业务并行试点前，在目标主机核对实际 DNS、证书链和 Nginx 生效的来源规则，分别验证允许与拒绝来源。先用独立域名或端口发真实业务请求并记录结果，保留原 Java 入口。

公网试点已用同一业务目标演练 Rust → 隔离 Java → Rust。演练仅调整验证域名的 Nginx 上游，每次都确认 `/health` 返回 200、`/ws` 与 `/fs` 完成 WebSocket 升级及 Ping/Pong，`/fs` 协商到 `sip` 子协议。Java 回退实例的端口均绑定回环，Agent 通过本机 SSH 转发接入。演练结束后验证域名继续使用 Rust，临时 Java 实例和转发已停止。此次验证未发送设备业务消息或上传数据，生产流量迁移仍需单独验收。

## 公网多隧道试点

先在隔离的 Linux x86_64 Alpine 容器用实际二进制复验 TOML、双隧道转发、部分绑定回收、同 UID Unix socket 诊断、超时回收和重启。容器在 ARM64 宿主上兼容执行。本次现场另在 CentOS Stream 9 x86_64 上启动独立 Server，由 Nginx 1.20.1 让两个测试业务域名共用公网 `443`。对应的两个 Agent 接入域名都通过证书与来源校验，Rust 监听全部绑定回环。

两个测试目标分别返回可区分的 `/health` 内容，现场 `status` 和 `check` 也确认各自已鉴权且探测成功。未放行来源访问两个 Agent WSS 入口均返回 403。只暂停 Alpha Agent 时，Alpha 在约 30 秒后返回 502，Beta 在中断和恢复期间的 13 次 HTTPS 检查全部成功。恢复 Alpha 后，同一个 Agent 进程重新鉴权并正常转发。外部试点使用合成业务数据，验收结束撤下该组代理转发并停止临时服务。原单隧道试点和 Java 服务继续运行。
