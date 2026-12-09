# MuYunFRP Rust 开发版

当前开发版通过一条 WSS 连接转发一个 TCP 入口。Server 同时接受一个已鉴权的 Agent，Agent 为每条转发连接拨号到同一个 TCP 目标。两个 Server 监听地址和 Agent 的 TCP 目标都必须是显式回环地址。Agent 默认直连回环地址，也可以显式选择 [Nginx 公网 WSS 入口](docs/public-pilot.md)。Server 等待下一次 Agent 连接。默认情况下，Agent 在传输中断后退出，由操作者重新运行。

| 路径 | 职责 |
| --- | --- |
| `server/` | Server 命令行入口及回环验收 |
| `agent/` | Agent 命令行入口 |
| `runtime/` | TLS、鉴权、有界流控与会话内 TCP 转发 |
| `protocol/` | 实验版协议标识、消息编解码和流控参数 |
| `docs/` | 架构设计与上线切换条件 |

## 运行本机示例

需要稳定版 Rust、Python 3 和支持 `req -addext` 的 OpenSSL。在仓库的 `rust/` 目录执行。示例使用三个本地端口，可按需改成空闲端口。两个 Server 监听地址也支持端口 `0`，实际端口会记入日志。

```sh
cargo build --locked --workspace
```

从终端启动 Bash，执行以下代码。它为这次演示生成临时 CA、仅供本机 TLS 使用的证书及随机 token，随后启动目标、Server 和 Agent。

```sh
(
  set -e
  umask 077
  scratch="$(mktemp -d)"
  trap 'for pid in ${target_pid:-} ${server_pid:-} ${agent_pid:-}; do kill "$pid" 2>/dev/null || :; done; rm -rf "$scratch"' EXIT

  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=MuYunFRP-local-CA \
    -addext 'basicConstraints=critical,CA:TRUE' -keyout "$scratch/ca.key" -out "$scratch/ca.pem"
  openssl req -new -newkey rsa:2048 -nodes -subj /CN=localhost \
    -keyout "$scratch/server.key" -out "$scratch/server.csr"
  printf '%s\n' 'subjectAltName=DNS:localhost' 'extendedKeyUsage=serverAuth' \
    'basicConstraints=critical,CA:FALSE' > "$scratch/server.ext"
  openssl x509 -req -in "$scratch/server.csr" -CA "$scratch/ca.pem" -CAkey "$scratch/ca.key" \
    -CAcreateserial -days 2 -extfile "$scratch/server.ext" -out "$scratch/server.pem"

  mkdir "$scratch/www"
  printf '%s\n' 'MuYunFRP loopback ready' > "$scratch/www/index.html"
  MUYUN_FRP_TOKEN="$(openssl rand -hex 32)"
  export MUYUN_FRP_TOKEN
  python3 -m http.server 18082 --bind 127.0.0.1 --directory "$scratch/www" &
  target_pid=$!
  target/debug/muyun-frp-server 127.0.0.1:18080 127.0.0.1:18081 \
    "$scratch/server.pem" "$scratch/server.key" &
  server_pid=$!
  while ! (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; do
    kill -0 "$server_pid"
    sleep 0.1
  done
  target/debug/muyun-frp-agent 127.0.0.1:18080 localhost 127.0.0.1:18082 "$scratch/ca.pem" &
  agent_pid=$!
  wait "$agent_pid"
)
```

看到 `Agent authenticated` 后，在另一个终端访问业务入口。两次请求各自触发一次 Agent 拨号。

```sh
curl --fail http://127.0.0.1:18081/ &
curl --fail http://127.0.0.1:18081/
wait
```

两次均返回 `MuYunFRP loopback ready`。按 Ctrl-C 结束示例，退出处理会停止示例进程并删除临时文件。Agent 的 TLS 名称来自命令行，必须与证书中的名称匹配。双方从 `MUYUN_FRP_TOKEN` 读取相同的 1 至 256 字节 token。

### Agent 自动重连

如需让 Agent 在初次连接失败或会话中断后重试，在原命令的四个参数之前加 `--reconnect`。

```sh
target/debug/muyun-frp-agent --reconnect 127.0.0.1:18080 localhost 127.0.0.1:18082 "$scratch/ca.pem"
```

每次只执行一个连接与鉴权尝试，每次握手仍以 10 秒为限。临时传输错误按 250 毫秒起步的指数退避重试，间隔最多 4 秒。已鉴权的会话持续至少 10 秒后，下一次重试的间隔恢复到 250 毫秒。Agent 在日志中记录失败阶段和下次重试间隔。token 或协议版本被拒绝，以及证书校验失败时，进程报告原因并退出。重连前会关闭旧会话里的 TCP 流，业务客户端须重新连接。

## 自动验收

在 `rust/` 下执行。Smoke 脚本使用系统分配的端口，在临时目录生成证书及合成数据，启动 Cargo 实际构建的两个二进制。

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --workspace
python3 server/tests/run_local_smoke.py
python3 -B server/tests/run_session_recovery.py
```

脚本断言错误 token、未知 CA 和错误证书名称会被拒绝，第二个 Agent 无法加入已占用的会话。它验证目标拨号失败后可以继续开流，检查 32 条并发流的接纳上限，并在第三条流因目标停读而积压时验证另外两条流的完整请求、响应和 TCP 半关闭。慢目标恢复后校验已发送的全部字节。两次进程终止分别验证 Server 关闭业务客户端连接和 Agent 关闭目标连接。Runtime 测试还用可控时钟及回环代理验证空闲探测、错误 Pong、写入期限和无 FIN/RST 的双向阻断。

重连脚本使用实际二进制及本地 TCP 代理，验证 Agent 先启动、退避至上限后连上后启动的 Server。代理在保持 TCP 套接字打开的同时暂停双向转发，脚本确认两端关闭旧流，随后恢复代理并用同一个 Agent 进程完成新的转发。脚本也验证了传输直接关闭后的恢复。

Nginx 试点验收另需 `nginx` 和 `curl`。脚本把 [Nginx 示例](docs/nginx-pilot.conf) 渲染到临时目录内，用回环端口检查 Agent 来源准入、两段 TLS、域名和 Upgrade、HTTPS 双向转发、目标拨号失败，以及经 Nginx 502 自动重连。

```sh
python3 -B server/tests/run_nginx_pilot.py
```

## 协议与资源上限

- Agent 通过 TLS 校验证书链及名称，再通过 WSS 发送带有实验版标识 `MuYunFRP-local/1` 的鉴权消息。Server 在允许开流前校验版本和 token。握手最长 10 秒。
- Server 按会话内递增的 32 位 ID 开流，Agent 返回目标拨号结果。Agent 拨号设有 5 秒超时，Server 的开流应答计时器为 10 秒。开流应答计时从本地接纳开始，WSS 写端拥塞期间仍处理入站帧、开流期限和本地取消。开流、数据、额度、FIN 和重置各使用一条二进制 WebSocket 消息。流结束后不复用 ID。
- 两端各允许 32 条开流中或活跃的 TCP 流。每条流的每个方向有 4 帧额度，每帧最多 16 KiB，即每流每方向 64 KiB、活动流每方向合计 2 MiB。写入目标 TCP 套接字后才归还额度。FIN 排在该方向的数据之后，反方向可继续转发。
- 每端的 WSS 发送 FIFO 有 352 个消息槽。DATA、CREDIT 和 FIN 合计最多占 288 个槽，为开流及重置信令留出 64 个槽。排队 DATA 载荷最多 4.5 MiB，另有 1 条写入中的消息。帧头、流内读缓冲和等候入队的数据、TLS 与内核缓冲另计。控制消息入队只表示本地已处理，实际送达取决于 WSS 写端恢复和对端读取。
- 拨号或 TCP 转发失败时关闭对应流。如果发送队列已满且需要新入队的控制消息，会话立即结束。WSS 单条消息发送及 flush 在 10 秒内未完成，或检测到传输中断时，也结束会话并释放其队列、TCP 套接字和待完成的拨号。
- 鉴权后两端都使用标准 WebSocket Ping/Pong 检测半开连接。首次 Ping 在会话启动 20 秒后调度，此后从上一条 Ping 写入并 flush 完成起间隔 20 秒。到调度时间起 10 秒内须完成 Ping 写入及 flush，写入完成后 10 秒内须收到载荷匹配的 Pong。Ping 使用单独的发送槽，在当前消息写完后优先发送，应用消息仍按 FIFO 顺序发送。任一探测期限超时会释放整个会话。该探测仅检查 WSS，业务 TCP 流的空闲和停读不影响探测。

本轮范围是单隧道、单目标、单活跃 Agent。隔离回环验证覆盖直连和 Nginx 双入口。真实公网接入、受控 RTT 和丢包、长期运行与高并发容量仍待验收。管理 API 和配置持久化留待后续开发。

## 独立评审

1. **架构评审。** 本机可运行的 Server 与 Agent 交付后，由未参与实现的独立兄弟 Agent 在固定提交上审查模块职责、会话和连接归属、流控与资源上限、错误隔离，以及协议演进。评审指出代码依据、严重程度和验收条件。实现方修正后，仍由原评审方复审。
2. **功能评审。** 架构评审通过后，由另一个独立兄弟 Agent 在修正后的固定提交上构建实际二进制，按 README 在隔离端口和临时目录验证。覆盖正常转发、凭据与证书错误、慢流并发、半关闭和断线清理，并给出执行命令、结果及未覆盖项。发起方负责复核，在实际整合后的分支上验证。

- [架构设计](docs/architecture.md)
- [原生转发协议草案与前三轮实验](docs/transport-proposal.md)
- [迁移与上线验收](docs/migration.md)
