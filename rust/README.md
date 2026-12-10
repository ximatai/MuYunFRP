# MuYunFRP Rust

每条隧道通过一条 WSS 连接转发一个 TCP 入口。Server 可以从 TOML 文件启动多条命名隧道，也支持用位置参数启动单条隧道。每条隧道同时接受一个已鉴权的 Agent，Agent 为每条转发连接拨号到自己配置的 TCP 目标。Server 的监听地址须为回环地址。Agent 默认只允许回环目标，也可以显式启用非回环目标。Agent 可直连回环 Server，或选择 [Nginx 公网 WSS 入口](docs/public-pilot.md)。默认情况下，Agent 在传输中断后退出，由操作者重新运行。

| 路径 | 职责 |
| --- | --- |
| `server/` | Server 命令行入口及回环验收 |
| `agent/` | Agent 命令行入口 |
| `runtime/` | TLS、鉴权、有界流控与会话内 TCP 转发 |
| `protocol/` | 实验版协议标识、消息编解码和流控参数 |
| `docs/` | 架构设计与上线切换条件 |

## 构建产物

GitHub Actions 的 **Rust CI and package** 为 Linux x86_64 和 macOS Apple Silicon 分别打包。每个归档包含 Server、Agent 和部署文档。从 `3.0.0-rc.3` 起，同一个 Rust Release 提供两个平台的归档，使用同一份 `SHA256SUMS`。

从 Release 下载对应平台的归档及 `SHA256SUMS`。如果下载的是 Actions 产物 ZIP，先解开 ZIP。将选定的归档和 `SHA256SUMS` 放在同一空目录，以下以 macOS 的 `3.0.0-rc.3` 为例：

```sh
package='muyun-frp-rust-3.0.0-rc.3-macos-arm64'
shasum -a 256 --ignore-missing -c SHA256SUMS &&
  tar -xzf "$package.tar.gz" &&
  cd "$package"
```

Linux 使用对应的 `linux-x86_64` 包名，可用 `sha256sum --ignore-missing -c SHA256SUMS` 校验。进入解包目录后可直接使用 `./muyun-frp-server` 和 `./muyun-frp-agent`，从源码构建时这两个程序位于 `target/debug/`。

Rust 发布标签使用 `rust-v<版本>`，版本须匹配 Cargo 工作区版本。推送标签后，两个平台的 CI 都通过才会把归档及统一校验和附到 GitHub Release 草稿。维护者复核包、校验和及发布说明后公开。Rust 预发布不标为仓库的 Latest Release。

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
  while ! (exec 3<>/dev/tcp/127.0.0.1/18082) 2>/dev/null; do
    kill -0 "$target_pid"
    sleep 0.1
  done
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

### 发布 SSH 等通用 TCP 服务

以下例子使用一条现有 Rust 隧道。公网侧的 Server 业务监听为 `127.0.0.1:18081`，采用 [公网 WSS 试点配置](docs/public-pilot.md) 提供 Agent 接入。Agent 主机与 SSH 目标 `192.168.6.203:22` 位于可互通的内网。

```sh
./muyun-frp-agent --reconnect --allow-non-loopback-target \
  --wss agent.example.test 192.168.6.203:22 /path/to/wss-ca.pem
```

与回环目标一样，Agent 从 `MUYUN_FRP_TOKEN` 读取该隧道的凭据。目标地址必须填写具体 IP 和非零端口，IPv6 使用 `[地址]:端口`。目标由 Agent 启动参数固定。配置后，可先在 Agent 主机直接通过 SSH 核对目标服务和身份。

将 [四层入口示例](docs/nginx-tcp.conf) 纳入带 stream 代理和地址访问模块的 Nginx 1.21.4 或更新版本的 `stream` 块。保持 `proxy_pass` 指向 Server 的回环业务监听，使用计划暴露的公网端口，并在 `deny all` 前填入允许的客户端 IP 或 CIDR。验证 `nginx -t` 后重载，再从授权来源连接。SSH 仍使用目标服务的主机密钥和用户认证。 [Nginx stream 来源限制](https://nginx.org/en/docs/stream/ngx_stream_access_module.html) · [TCP 半关闭语义](https://nginx.org/en/docs/stream/ngx_stream_proxy_module.html#proxy_half_close)

示例的代理空闲超时为一小时。保持长时间空闲的 SSH 会话时，可以按部署需要调整该值或配置 SSH keepalive。

```sh
ssh -p 2222 user@your-server-host
```

## 在同一个 Server 启动多条隧道

将以下内容保存为 `tunnels.toml`。示例复用上面的证书生成方式，把 `server.pem`、`server.key` 和供 Agent 使用的 `ca.pem` 放在该文件旁。准备两个本机 TCP 目标，分别监听 `127.0.0.1:18082` 和 `127.0.0.1:18092`。

```toml
cert = "server.pem"
key = "server.key"

[[tunnels]]
name = "alpha"
agent_listen = "127.0.0.1:18080"
tcp_listen = "127.0.0.1:18081"
token_env = "MUYUN_FRP_ALPHA_TOKEN"

[[tunnels]]
name = "beta"
agent_listen = "127.0.0.1:18090"
tcp_listen = "127.0.0.1:18091"
token_file = "beta.token"
```

在包含配置和证书的目录生成凭据。路径相对于 TOML 所在目录解析，每条隧道通过 `token_env` 或 `token_file` 二选一读取独立的 1 至 256 字节 token。文件使用原始字节，换行也算在内。Agent 仍从 `MUYUN_FRP_TOKEN` 读取对应的值。

```sh
umask 077
MUYUN_FRP_ALPHA_TOKEN="$(openssl rand -hex 32)"
export MUYUN_FRP_ALPHA_TOKEN
printf '%s' "$(openssl rand -hex 32)" > beta.token
```

在 `rust/` 下启动以下进程。把 `config_dir` 设为配置和证书所在的目录，并让启动 Server 的终端继承上述环境变量。

```sh
target/debug/muyun-frp-server --config "$config_dir/tunnels.toml" &

MUYUN_FRP_TOKEN="$MUYUN_FRP_ALPHA_TOKEN" target/debug/muyun-frp-agent --reconnect \
  127.0.0.1:18080 localhost 127.0.0.1:18082 "$config_dir/ca.pem" &

MUYUN_FRP_TOKEN="$(cat "$config_dir/beta.token")" target/debug/muyun-frp-agent --reconnect \
  127.0.0.1:18090 localhost 127.0.0.1:18092 "$config_dir/ca.pem" &
```

看到两条隧道各自报告 `Agent authenticated` 后，分别连接 `127.0.0.1:18081` 和 `127.0.0.1:18091` 检查各自的目标。Server 日志以 `Tunnel alpha:` 或 `Tunnel beta:` 标识监听地址、鉴权、会话和转发错误。两条隧道共享 Server 的 TLS 证书，分别管理监听、凭据、Agent 会话和流。端口设为 `0` 时，由系统分配并在启动日志中给出实际地址。

- 配置文件无法读取、TOML 或字段结构错误、缺少隧道、名称缺失或无效，以及共享 TLS 配置错误会使 Server 退出。名称允许 1 至 64 个 ASCII 字母、数字、连字符或下划线，区分大小写。
- 重复名称的条目均跳过。按文件顺序启动，先成功启动的隧道保留监听地址和凭据。后续隧道出现监听地址冲突或 token 值重复时跳过，并报告已有隧道名。
- 地址或凭据无效、端口被占用等启动问题仅影响对应隧道。第二个监听绑定失败时立即关闭第一个监听。只要有一条隧道成功启动，Server 就继续运行。全部启动失败时返回非零退出码。
- 修改已启动隧道的监听配置、凭据来源或共享 TLS 等进程配置时，通过重启 Server 重新加载整份文件。文件型凭据的内容可以[按隧道在线轮换](#轮换单条隧道的凭据)。带 `--reconnect` 的 Agent 会重新连接，业务客户端可在入口恢复后建立新连接。

### 在线新增一条隧道

以 `--config` 启动并启用[本机诊断](#查询本机隧道状态)后，在原 TOML 中保存新的 `[[tunnels]]` 条目。下面以新增 `gamma` 为例。建议为新条目生成独立的 `token_file`；使用 `token_env` 时，该变量须已存在于运行中 Server 的环境。用 Server 的运行用户执行：

```sh
target/debug/muyun-frp-server preflight --socket "$config_dir/admin/frp.sock" gamma
target/debug/muyun-frp-server add --socket "$config_dir/admin/frp.sock" gamma
target/debug/muyun-frp-server status --socket "$config_dir/admin/frp.sock" gamma
```

`preflight` 检查指定条目的名称、凭据和监听地址，并短暂绑定两个端口确认可用后释放。它不会为之后的 `add` 保留端口。 `add` 会重读文件并做同样的检查，两个监听都成功后才接纳新隧道。先前已启动的同名隧道不能通过此命令替换。失败会给出阶段和原因，释放本次申请的端口，其他隧道继续服务。命令成功返回 `0`，条目校验或绑定失败返回 `1`，无效用法或无法访问诊断入口返回 `2`。

操作只应用指定条目，沿用启动时装载的 TLS 和诊断配置。以后重启仍使用 TOML 文件，因此请保留新增条目。 `add` 返回实际监听地址，初始 Agent 为离线。启动对应 Agent 后，用 `status` 确认会话已鉴权，再用 `check` 或实际业务请求核对目标。

如果 `add` 提示结果未确认，先用 `status` 查询该隧道，再决定是否重试。Server 可能已完成新增，CLI 也可能因为诊断连接中断而没有收到回包。

### 停止或重启单条隧道

使用同一个本机诊断入口，按名称操作已启动过的隧道：

```sh
target/debug/muyun-frp-server stop --socket "$config_dir/admin/frp.sock" gamma
target/debug/muyun-frp-server status --socket "$config_dir/admin/frp.sock" gamma
target/debug/muyun-frp-server restart --socket "$config_dir/admin/frp.sock" gamma
```

`stop` 关闭这一条隧道的两个监听，并按 Server 的排空期限处理已接纳的连接。运行中的隧道收到 `restart` 时先排空，之后以当前运行时记录的地址和凭据重新监听。已停止的隧道可用 `restart` 直接恢复。重启后，启用 `--reconnect` 的 Agent 可重新鉴权。其他隧道继续转发。

看到命令返回 `draining` 表示排空已发起，可用 `status` 跟踪后续的 `draining`、`stopped`、`ready` 或带原因的失败状态。操作沿用现有运行时配置，TOML 文件保持原样。整进程重启后仍按 TOML 启动各条目；要在整进程重启后继续停用某条隧道，请从文件中移除对应条目。

### 轮换单条隧道的凭据

启用本机诊断后，可以轮换已运行隧道的 `token_file`。Server 读取该隧道启动或在线新增时记录的文件路径。预先在同一目录准备只有 Server 用户可读的临时文件，写入完整的新凭据，再原子替换原文件。保留旧值，以便需要时恢复。以下示例假设 `beta.token.new` 已准备好。

```sh
mv -f "$config_dir/beta.token.new" "$config_dir/beta.token"
target/debug/muyun-frp-server rotate --socket "$config_dir/admin/frp.sock" beta
target/debug/muyun-frp-server status --socket "$config_dir/admin/frp.sock" beta
```

Server 完整读取并校验文件后才排空该隧道。候选值须与其他已接纳隧道的当前凭据及待轮换凭据不同。已停止或正在排空的隧道须先回到 `ready`。若文件值已经应用，命令成功返回且无需排空。

返回 `rotation scheduled; draining` 表示已安排切换。排空期间原端口继续保留，新连接会被关闭，已接纳流可以在 `shutdown_grace_seconds` 内继续传输。排空结束或到期后，同一地址开始接受使用新凭据的 Agent，旧凭据失效。请在 `status` 显示 `ready` 后，用新凭据启动 Agent 并验证实际转发。轮换不会替换现有 Agent 进程。其他隧道照常接受新流并服务现有流。

读取或校验失败时，命令返回 `1`，运行中隧道继续使用原凭据，磁盘文件仍保留操作者写入的值。可以修正文件并再次应用，也可以原子恢复旧值。诊断连接异常时，CLI 返回 `2`，操作可能已经生效。先用 `status` 等待排空结束，再用计划中的凭据验证鉴权和转发。若确认要回退，原子写回旧值并再次执行 `rotate`，然后复验。Server 重启时读取磁盘上的 TOML 和凭据文件，包括已写入但尚未成功在线应用的值。

使用 `token_env` 的隧道需更新 Server 的启动环境并重启 Server，同时更新对应 Agent 的 `MUYUN_FRP_TOKEN`。已启动隧道的地址或 `token_file` 路径变更也须重启 Server 才会载入。

## 计划停止和重启

Unix Server 收到 `SIGTERM` 或 `SIGINT` 后，关闭 Agent 和业务 TCP 监听。已接纳的 TCP 流可以继续拨号和双向传输，保留数据与 FIN 的顺序。所有隧道共用同一个排空期限。所有会话提早排空时，Server 记录 `drain complete` 并以退出码 `0` 退出。如果排空期间 Agent 会话异常结束，Server 记录受影响的隧道，让其他隧道继续排空，并在期限内结束时记录 `drain interrupted`、返回 `1`。全局期限到达时仍返回 `0`，记录 `drain deadline reached` 并关闭剩余连接。排空中被中止的客户端连接若尚未转发响应方向的 FIN，会收到 TCP 重置。已转发的半关闭仍保留。

整进程停机开始时，已经在单独排空的隧道也使用上述全局期限；待执行的单隧道重启和凭据轮换都不会再开启监听。

默认期限是 30 秒，位置参数入口使用此默认值。TOML 可在第一个 `[[tunnels]]` 之前设置整数 `shutdown_grace_seconds`，范围为 1 至 300 秒。

```toml
shutdown_grace_seconds = 30
```

命令行运行时，用 `kill -TERM "$server_pid"` 停止并等待进程退出。启用本机诊断时，排空一开始即关闭诊断端点，期间查询返回退出码 `2`。日志记录排空开始和对应结果。正常停止会移除 Server 创建且仍位于原路径的诊断 socket，同一份配置可以直接重启。

用 systemd 管理时，`systemctl stop` 通过默认的 `SIGTERM` 发起排空。将 `TimeoutStopSec` 设得大于应用排空期限，并为进程退出留出余量。例如应用期限为 30 秒时，可设 `TimeoutStopSec=40s`。单独部署的 Agent 应保持运行直到 Server 排空完成，带 `--reconnect` 的 Agent 会等待 Server 恢复。

## 查询本机隧道状态

在 `tunnels.toml` 的第一个 `[[tunnels]]` 之前加入以下设置。

```toml
diagnostics_socket = "admin/frp.sock"
```

在启动 Server 前建立 socket 目录。相对路径以 TOML 所在目录为基准，绝对路径也可用。使用较短的路径以符合系统的 Unix socket 路径长度限制。目录须由 Server 的运行用户拥有且仅该用户可访问。查询命令由同一个用户运行，只需 socket 路径。运行期间应保持 socket 的路径和权限；手工修改权限会使 Server 保留该文件，重启前需要在确认旧进程已退出后清理。

```sh
mkdir -m 700 "$config_dir/admin"
```

用上一节的命令启动 Server。看到监听地址后，在同一目录执行查询。

```sh
target/debug/muyun-frp-server status --socket "$config_dir/admin/frp.sock"
target/debug/muyun-frp-server status --socket "$config_dir/admin/frp.sock" alpha
target/debug/muyun-frp-server check --socket "$config_dir/admin/frp.sock" alpha
```

`status` 显示当前监听状态和实际地址、已鉴权的 Agent 是否在线，以及上次状态变化距今的秒数。目标标记为未验证。至少有一条隧道在运行时，启动失败的条目仍可按名称查询。所有隧道均启动失败时 Server 退出。

`check` 分别报告入口监听、Agent 会话和目标验证结果。监听与鉴权状态来自 Server 当前记录。确认目标支持明文 HTTP，并提供已知安全、可重复执行的健康检查路径后，可以用下面的命令验证业务路径。

```sh
target/debug/muyun-frp-server check --socket "$config_dir/admin/frp.sock" alpha --http-path /health
```

业务按 HTTP Host 路由时，在同一个 check 上加 `--http-host app.example.test`。Host 支持 DNS 名称、IPv4 地址或方括号包裹的 IPv6 地址，可带数字端口。省略时，Host 使用入口实际监听的地址和端口。这个值仅写入请求的 Host 头，拨号仍使用该隧道已配置的地址。

Server 通过该隧道实际监听的 TCP 入口发一次 HTTP GET，最多等待 2 秒，只取最多 1024 字节内的 HTTP 状态行。收到 2xx 表示这次请求通过隧道得到了对应响应。其他响应和超时会报告失败，重定向不会跟随。探测在读到状态行或到期时主动中止专用连接，触发现有转发流的重置。返回状态行后仍在发送的响应正文可能被截断。探测结果只输出 HTTP 状态码或探测错误。省略 `--http-path` 时只查询状态，目标标为未验证。普通 TCP 建连只能说明连接到了业务入口。

| 退出码 | 含义 |
| --- | --- |
| `0` | `status` 成功读取指定状态，或 `check` 收到 HTTP 2xx |
| `1` | `check` 发现监听或 Agent 会话不可用，或 HTTP 探测失败 |
| `2` | 参数无效、隧道名未知或诊断 socket 不可达 |
| `3` | 监听与已鉴权的 Agent 均可用，目标未验证 |

Server 启动时发现诊断路径已存在会退出并保留该路径。若进程被强制杀死，普通目录中的旧 socket 可能需要在确认 Server 已退出后手动清理。

需要无人值守恢复时，为每个 systemd 系统服务实例分配独占的临时运行目录。将 TOML 中的 `diagnostics_socket` 设为 `"/run/muyun-frp-pilot/frp.sock"`，在服务的 `[Service]` 中加入下列配置。保留服务实际使用的 `User=` 和启动命令。为不同实例使用不同的目录名，并只在目录中放该服务的临时运行文件。

```ini
[Service]
RuntimeDirectory=muyun-frp-pilot
RuntimeDirectoryMode=0700
RuntimeDirectoryPreserve=no
Restart=on-failure
RestartSec=1s
TimeoutStopSec=40s
```

systemd 创建归运行用户所有的私有目录，并在服务停止时移除该目录，包括异常退出触发自动重启的情形。诊断命令仍以 Server 用户身份运行，使用上述绝对路径。配置、证书和凭据应继续保存在各自的持久目录。[systemd.exec 手册](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#RuntimeDirectory=)

## 自动验收

在 `rust/` 下执行。Smoke 脚本使用系统分配的端口，在临时目录生成证书及合成数据，启动 Cargo 实际构建的两个二进制。

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --workspace
python3 server/tests/run_local_smoke.py
python3 -B server/tests/run_session_recovery.py
python3 -B server/tests/run_multi_tunnel.py
python3 -B server/tests/run_tunnel_diagnostics.py
python3 -B server/tests/run_graceful_shutdown.py
python3 -B server/tests/run_token_rotation.py
```

脚本断言错误 token、未知 CA 和错误证书名称会被拒绝，第二个 Agent 无法加入已占用的会话。它验证目标拨号失败后可以继续开流，检查 32 条并发流的接纳上限，并在第三条流因目标停读而积压时验证另外两条流的完整请求、响应和 TCP 半关闭。慢目标恢复后校验已发送的全部字节。两次进程终止分别验证 Server 关闭业务客户端连接和 Agent 关闭目标连接。Runtime 测试还会暂扣开流消息，让客户端先分段发送 multipart 请求并半关闭，再验证目标端收到的所有字节顺序一致。Runtime 测试还用可控时钟及回环代理验证空闲探测、错误 Pong、写入期限和无 FIN/RST 的双向阻断。

重连脚本使用实际二进制及本地 TCP 代理，验证 Agent 先启动、退避至上限后连上后启动的 Server。代理在保持 TCP 套接字打开的同时暂停双向转发，脚本确认两端关闭旧流，随后恢复代理并用同一个 Agent 进程完成新的转发。脚本也验证了传输直接关闭后的恢复。

多隧道脚本使用同一个 Server 和两个 Agent，验证凭据隔离、两条独立转发路径、拨号失败和 Agent 断开时的隔离，以及同一配置重启。它还覆盖重复名称、监听与凭据冲突、外部占用端口时释放已绑定的监听，以及解析失败时不输出 token。

本机诊断脚本验证入口启动失败、Agent 离线、目标不可用与 HTTP 探测成功的区别。它检查鉴权和断线后的状态、诊断期间另一条隧道的转发、退出码、凭据与响应脱敏，以及 Server 停止后查询失败。

排空脚本用同一个 Server 和两条实际 Agent 隧道验证 `SIGTERM`。脚本在确认双监听关闭后检查新连接被拒绝，验证已有流的尾部数据和半关闭，并检查另一条持续打开的流在全局期限到达时被关闭。脚本还会在排空中强制停止其中一个 Agent，核对截断响应收到 TCP 重置、已转发的 FIN 得以保留，以及另一条隧道可继续传输。位置参数入口另测最后一条流完整结束和无已鉴权 Agent 时提前退出。

Nginx 试点验收另需 `nginx` 和 `curl`。脚本把 [Nginx 示例](docs/nginx-pilot.conf) 渲染到临时目录内，用回环端口检查 Agent 来源准入、两段 TLS、域名和 Upgrade、HTTPS 双向转发、目标拨号失败，以及经 Nginx 502 自动重连。

```sh
python3 -B server/tests/run_nginx_pilot.py
```

## 协议与资源上限

- Agent 通过 TLS 校验证书链及名称，再通过 WSS 发送带有实验版标识 `MuYunFRP-local/1` 的鉴权消息。Server 在允许开流前校验版本和 token。握手最长 10 秒。
- Server 按会话内递增的 32 位 ID 开流，Agent 返回目标拨号结果。Agent 拨号设有 5 秒超时，Server 的开流应答计时器为 10 秒。开流应答计时从本地接纳开始，WSS 写端拥塞期间仍处理入站帧、开流期限和本地取消。开流、数据、额度、FIN 和重置各使用一条二进制 WebSocket 消息。流结束后不复用 ID。
- 每条会话的两端各允许 32 条开流中或活跃的 TCP 流。每条流的每个方向有 4 帧额度，每帧最多 16 KiB，即每流每方向 64 KiB、活动流每方向合计 2 MiB。写入目标 TCP 套接字后才归还额度。FIN 排在该方向的数据之后，反方向可继续转发。
- 每端的 WSS 发送 FIFO 有 352 个消息槽。DATA、CREDIT 和 FIN 合计最多占 288 个槽，为开流及重置信令留出 64 个槽。排队 DATA 载荷最多 4.5 MiB，另有 1 条写入中的消息。帧头、流内读缓冲和等候入队的数据、TLS 与内核缓冲另计。控制消息入队只表示本地已处理，实际送达取决于 WSS 写端恢复和对端读取。
- 拨号或 TCP 转发失败时关闭对应流。如果发送队列已满且需要新入队的控制消息，会话立即结束。WSS 单条消息发送及 flush 在 10 秒内未完成，或检测到传输中断时，也结束会话并释放其队列、TCP 套接字和待完成的拨号。
- 鉴权后两端都使用标准 WebSocket Ping/Pong 检测半开连接。首次 Ping 在会话启动 20 秒后调度，此后从上一条 Ping 写入并 flush 完成起间隔 20 秒。到调度时间起 10 秒内须完成 Ping 写入及 flush，写入完成后 10 秒内须收到载荷匹配的 Pong。Ping 使用单独的发送槽，在当前消息写完后优先发送，应用消息仍按 FIFO 顺序发送。任一探测期限超时会释放整个会话。该探测仅检查 WSS，业务 TCP 流的空闲和停读不影响探测。

每条隧道连接单一 TCP 目标并允许一个活跃 Agent。隔离回环验证覆盖直连和 Nginx 双入口。多隧道配置在 Server 启动时加载，启用本机 Unix socket 后可在线新增隧道。已在独立公网试点验证双业务域名共用 443，以及通用 TCP 的 SSH/SFTP 转发。受控 RTT 和丢包、长期运行与高并发容量仍需按部署环境验收。

## 独立评审

1. **架构评审。** 本机可运行的 Server 与 Agent 交付后，由未参与实现的独立兄弟 Agent 在固定提交上审查模块职责、会话和连接归属、流控与资源上限、错误隔离，以及协议演进。评审指出代码依据、严重程度和验收条件。实现方修正后，仍由原评审方复审。
2. **功能评审。** 架构评审通过后，由另一个独立兄弟 Agent 在修正后的固定提交上构建实际二进制，按 README 在隔离端口和临时目录验证。覆盖正常转发、凭据与证书错误、慢流并发、半关闭和断线清理，并给出执行命令、结果及未覆盖项。发起方负责复核，在实际整合后的分支上验证。

- [架构设计](docs/architecture.md)
- [原生转发协议草案与前三轮实验](docs/transport-proposal.md)
- [迁移与上线验收](docs/migration.md)
