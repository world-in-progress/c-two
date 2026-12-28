# 配置与默认值

[English](configuration.md)

## 配置来源与生效时机

Rust Core 按 **显式代码或 CLI 覆盖 > 进程环境变量 > `.env` > 默认值** 解析配置。默认读取当前工作目录的 `.env`。在进程环境中设置 `C2_ENV_FILE` 可选择其他文件，设为空字符串则关闭文件读取。Rust 可通过 `ConfigSources` 显式选择来源。若需在不修改进程环境变量的前提下让单个 Runtime 实例隔离所有 C-Two 环境变量与环境文件（`C2_*`、`C2_ENV_FILE`、`.env`），可在 Python 中构造 `cc.Runtime(inherit_env=False)`，或在 Rust 中设置 `RuntimeOptions { inherit_env: false, ..Default::default() }`；该实例仅采用显式代码覆盖与 Core 默认值，该设置在 Python `Runtime.shutdown()` 完成交接复用后保持不变，且不影响 `HOME`、`TMPDIR` 等操作系统/进程级变量。每个角色域激活时捕获一次 `EnvCatalog` 用于解析。relay 启动与 `--dry-run` 共用解析器，各自只读取一次。见[环境变量模板](../../.env.example)。

## 环境变量

容量变量分别作用于每个已激活的角色域。`M` 为内存预算字节数，`F` 为文件溢出预算字节数，`N` 为在途调用上限。

| 环境变量 | 默认值 | 显式入口或用途 |
| --- | --- | --- |
| `C2_ENV_FILE` | 当前目录的 `.env` | 进程环境或 Rust `ConfigSources` |
| `C2_RELAY_ANCHOR_ADDRESS` | 未设置，仅直接 IPC | `cc.set_relay_anchor(address)` / `Runtime.set_relay_anchor`（传 `None` 清除代码覆盖，空白字符串抛 `ValueError`），Rust `RuntimeOptions` / `HostOptions` |
| `C2_IPC_ROOT` | Unix `/tmp/c2-v3-<uidhex>` | `cc.endpoint.set_local_endpoint(root=...)`、Rust `LocalEndpointOptions`、c4 relay `--ipc-root`。Windows 使用命名管道。 |
| `C2_MEMORY_BUDGET_BYTES` | 每个已激活的域 16 GiB | `memory_budget_bytes`、`--memory-budget-bytes` |
| `C2_FILE_SPILL_BUDGET_BYTES` | 每个已激活的域 16 GiB | `file_spill_budget_bytes`、`--file-spill-budget-bytes`。0 禁用文件溢出；用于分片一元重组与 relay 主题 hub（不用于客户端流/主题接收与 Host 主题历史）。 |
| `C2_CALL_MAX_OUTSTANDING` | `M == 0` 时为 0，其余为 `max(64, floor(M / 65536))` | `max_outstanding_calls`、`--call-max-outstanding` |
| `C2_MAX_PAYLOAD_SIZE` | 16 GiB | Host 单条载荷上限，`max_payload_size` 须为正数 |
| `C2_MAX_EXECUTION_WORKERS` | 主机并行度限制在 4–64，取不到时按 4 计算 | Host 的 `max_execution_workers`。显式值须至少为 1，可以超过 64。 |
| `C2_OUTCOME_MAX_ENTRIES` | 4096 | Host 的 `outcome_max_entries`，至少为 1。限制所有注册中已结算的调用结局总条数。 |
| `C2_OUTCOME_MAX_RETAINED_BYTES` | `min(64 MiB, server.M / 4)` | Host 的 `outcome_max_retained_bytes`，范围为 0 到 `server.M`。设为 0 时仅保留元数据。 |
| `C2_RELAY_BIND` | `127.0.0.1:8080` | `c4 relay --bind` / `-b` |
| `C2_RELAY_EDGE_BIND` | 未设置 | `c4 relay --edge-bind` |
| `C2_RELAY_EDGE_MAX_CONNECTIONS` | 512 | `c4 relay --edge-max-connections` |
| `C2_RELAY_EDGE_MAX_CONCURRENT_STREAMS` | 128 | `c4 relay --edge-max-concurrent-streams` |
| `C2_RELAY_EDGE_IDLE_TIMEOUT_SECS` | 60 | `c4 relay --edge-idle-timeout-secs` |
| `C2_RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS` | 30 | `c4 relay --request-body-idle-timeout-secs` |
| `C2_RELAY_CONTROL_TIMEOUT_SECS` | 30 | `c4 relay --control-timeout-secs` |
| `C2_RELAY_TLS_CERT`, `C2_RELAY_TLS_KEY` | 未设置 | `--tls-cert`, `--tls-key` |
| `C2_RELAY_TLS_AUTO` | `false` | `--tls-auto` |
| `C2_RELAY_TLS_SAN` | 空 | `--tls-san` |
| `C2_RELAY_STATE_DIR` | `~/.c4-relay` | `--state-dir` |
| `C2_RELAY_INSECURE_PLAINTEXT` | `false` | `--insecure-plaintext` |
| `C2_RELAY_ID` | 自动生成 | `c4 relay --relay-id` |
| `C2_RELAY_ADVERTISE_URL` | 由实际监听地址和承载推导 | `c4 relay --advertise-url` |
| `C2_RELAY_SEEDS` | 空 | `c4 relay --seeds` / `-s`，逗号分隔的回环 HTTP URL 或 iroh seed 地址 |
| `C2_RELAY_BRIDGE` | 未设置 | `c4 relay --bridge`，私有 HTTPS 跳板 URL |
| `C2_RELAY_BRIDGE_TOKEN` | 未设置 | `c4 relay --bridge-token`，使用跳板时必填 |
| `C2_RELAY_CLUSTER_SECRET` | 未设置 | `c4 relay --cluster-secret`，启用 iroh 时必填 |
| `C2_BRIDGE_BIND` | `0.0.0.0:8443` | `c4 bridge --bind`，HTTPS 监听地址 |
| `C2_BRIDGE_QUIC_BIND` | `0.0.0.0:7842` | `c4 bridge --quic-bind`，设为 `off` 关闭 QUIC 地址发现 |
| `C2_BRIDGE_TLS_CERT`, `C2_BRIDGE_TLS_KEY` | 自动生成自签证书 | `c4 bridge --tls-cert`、`--tls-key`，显式证书和私钥必须成对提供 |
| `C2_BRIDGE_STATE_DIR` | `~/.c4-bridge` | `c4 bridge --state-dir` |
| `C2_BRIDGE_TOKEN` | 自动生成并持久化 | `c4 bridge --token`，可打印且无空白的 ASCII |
| `C2_RELAY_USE_PROXY` | `false` | 允许 relay 流量使用进程 HTTP 代理设置。Rust `HostOptions::with_relay_use_proxy` 可以覆盖。 |

`M == 0` 时，该域拒绝正字节内存预约及全部新业务调用，包括空调用与空流。同时显式配置正数 `N` 会报配置错误。`M > 0` 时，显式 `N`（含 0）优先于推导值。关闭业务准入后，拒绝、释放和关闭排空仍可继续。见[内存策略](memory-policy.md)。

## 角色域与 SDK 配置

Core Runtime 在首次远端业务连接或调用尝试时创建 `client` 域，在首次 Host 启动尝试时创建 `server` 域。冻结后启动失败仍保持冻结。Host 启动及经 relay 注册或注销路由时，业务客户端域保持未激活。Python `thread_local` 调用计入目标 Host 的 `N`。如果同一进程承载资源并远端调用下游资源，两侧各自计费和占用调用槽。两侧继承相同 `M` 时，合计记账上限为 `2M`。进程 RSS 还包含其他内存。

Python `cc.set_client` 与 `cc.set_server` 接受表中的三个容量字段。`cc.set_server` 还接受 `server_id`、`startup_timeout`、`max_payload_size`、`max_execution_workers` 和 `admission_hook`。身份、启动超时与 `admission_hook` 只通过代码设置。显式创建的 `cc.Runtime(inherit_env=...)` 使用相应实例方法（传入 `inherit_env=False` 可隔离 `C2_*`、`C2_ENV_FILE` 与 `.env`）。在 Rust 中，`RuntimeOptions` 拥有客户端容量、本地端点、发现与 `inherit_env` 选项，`HostOptions` 拥有服务端身份、启动、承载上限、服务端容量与可选的准入钩子（`HostOptions::with_admission_hook` / `without_admission_hook`）。每个 Node 连接器拥有一个仅使用客户端域的 Core Runtime，接受 [C ABI](c-abi.md#client-domain-endpoints-and-calls) 所列的三个容量选项。

使用 `cc.set_server(outcome_max_entries=..., outcome_max_retained_bytes=...)` 或对应的 `Runtime.set_server` 方法设置 Host 的调用结局容量。Rust 提供 `HostOptions::with_outcome_max_entries` 和 `HostOptions::with_outcome_max_retained_bytes`。条数上限计入所有已结算的调用结局，包括未保留字节的记录。保留字节预算由该 Host 的所有注册共享，默认为生效的服务端内存预算的四分之一，向下取整且最多为 64 MiB。设为 0 时，成功的空响应仍可恢复，因为它无需保留字节。见[调用结局保留](memory-policy.md#call-outcome-retention)。

更新逐字段合并。省略参数（`Keep`，Python `_UNSET`）保留已接受的代码覆盖。`Inherit`（Python `None`）清除该字段的覆盖，恢复环境变量和默认值。`Set` 写入显式值。Core 校验整个候选配置并原子提交。修改 `M` 会保留显式 `N`，除非同一次更新清除或替换它。如果将 `server.M` 降至解析后的显式保留字节预算以下，必须在同一次更新中让保留预算符合新的 `server.M`，校验才能通过。

角色冻结后，Core 使用该域冻结时捕获的来源解析更新。非法候选配置会先报配置校验错误；有效配置相同即成功，包括空更新和沿用自动选择的 `server_id`。任何通过校验但改变已冻结有效值的更新会报 Rust `LifecycleError::ConfigFrozen`（Python 投影为 `c_two.error.CoreError` 且 `lifecycle_kind == 'config_frozen'`，不存在独立的 `ConfigFrozen` Python 异常类）。另一角色仍可在自身冻结前配置。见 [Runtime 生命周期](runtime-lifecycle.md)。

显式 `ipc://` 地址独立于 relay 锚点，直接使用本地 IPC。路由发现可为 HTTP 调用选择其他 relay。见[契约与路由](contracts-and-routing.md#relay-discovery-and-forwarding)。

## 服务启动超时

用 `cc.set_server(startup_timeout=...)`（单位为秒）或 Rust `HostOptions::with_startup_timeout` 设置原生启动等待。默认五秒。Python 参数须为有限非负秒数，0 立即到期。就绪及随后的直接 IPC ping 共用这段预算。配置与契约校验在等待前执行，超时后的清理使用自己的关闭预算。启动超时投影为 `CoreError.lifecycle_kind == 'startup_timeout'`，并提供 `startup_stage`（`readiness` 或 `responsiveness`）和 `timeout_seconds`。见 [Runtime 生命周期](runtime-lifecycle.md#startup-and-readiness)。

## Relay 与 bridge

独立 relay 启动时解析一个 `relay` 域。内存、文件溢出和调用槽覆盖业务转发及其上游 IPC 存储，跨物理连接和重连共用。`c4 relay --dry-run` 校验并显示有效的 `M`、`F`、`N`、`request_body_idle_timeout_secs`、`control_timeout_secs` 与 `--upstream` 目标，无需启动监听。配置了公网边缘面时也显示边缘限制。`--upstream`（`-u`）仅通过 CLI 指定路由及上游身份，启动监听前完成静态校验，就绪前先做一次立即接手尝试，对瞬时失败在后台按 1–30 秒带抖动指数退避持续重试，直至接手、被 `POST /_admin/unregister` 暂停，或因协议、身份或契约错误终止。见 [c4 relay](../../conduit/README.md#relay)。

`--control-timeout-secs` 或 `C2_RELAY_CONTROL_TIMEOUT_SECS` 设置 relay 等待转发探测、调用结局查询和主题确认的时限，默认 30 秒。配置值须为有限正数，舍入后至少为 1 纳秒，并且在单调时钟可表示的范围内。来源 relay 的结局查询在获取上游 IPC 和查询时共用一段预算，主题确认使用一段预算等待上游准入或同步头序号。各 relay 的控制时限与客户端截止时间独立。若客户端显式期限更长，relay 的控制时限到期时，客户端可能先收到 HTTP `502`。

本机控制入口仅接受回环地址。可选的业务边缘入口接受发现和 RPC。边缘默认在非回环地址启用持久化自签 TLS，在回环地址使用明文。显式证书和私钥必须成对设置。显式证书、`--tls-auto` 和 `--insecure-plaintext` 互斥。SAN 用于自动证书。状态目录保存自动证书和 iroh 端点私钥。在 Windows 上，已存在的状态目录若带有继承 ACE（例如 `SYSTEM` 或 `Administrators`）会校验失败；请先创建受信的父目录，并将其中尚未存在的专用叶子子目录传给 `--state-dir`，让 `c4` 以所需的受保护单 TokenUser DACL 创建并在重启间复用。

`--edge-bind` 入口支持传输层 TLS、契约校验、容量限制与流控，不内置调用者身份认证。面向公网部署时，使用具备调用者鉴权的反向代理，限制对边缘入口的直接访问，并按需配置 Host 的 `admission_hook`。反向代理通过 `x-c2-meta-*` 头向该钩子传递可信身份元数据时，必须先剥离或覆写调用方自带的 `x-c2-meta-*` 头。回环控制入口（`--bind`）信任整个本机网络命名空间。在共享多用户主机上，使用操作系统网络命名空间、容器或独立主机隔离控制入口。见 [ADR 0007](../decisions/0007-call-metadata-and-admission-hooks.md)。

`c4 bridge` 通过 HTTPS 提供节点会合与密文转发，默认在 UDP 7842 提供 QUIC 地址发现。它在私有状态目录中保存自动生成的证书 `bridge-cert.pem`、私钥 `bridge-key.pem` 和 `bridge-token`。启动时输出跳板 URL、证书指纹和私有 `bridge-token` 的路径，或提示正在使用显式配置的 token。在默认 `info` 日志级别下，跳板通过 `c2_mesh::bridge` 输出允许接入、5 秒聚合拒绝与断开审计日志（含 `endpoint_id`、`connection_id` 与 `duration_ms`，绝不记录 token、完整 URI 或请求头）。Dry-run 仅显示凭据的设置状态，且不创建文件或监听套接字。见 [c4 bridge](../../conduit/README.md#bridge)。

`bridge_token` 是私密的跳板准入凭据。轮换时，停止跳板并删除自动生成的 token 文件，或更新显式 token 配置。重启跳板后，更新并重启使用它的 relay。`cluster_secret` 保留在 relay 上供相互认证。用密码学随机数生成器生成至少 32 个可打印且无空白的 ASCII 字符，取值须与跳板 token 不同。要撤销失陷 relay 的访问，轮换 `cluster_secret`，用新密钥重启仍参与组网的 relay，且不要将密钥交给失陷节点。`force-leave` 清理不可达成员状态并断开与该成员的连接。持有当前密钥的节点仍可重新加入。

跳板 URL 形如 `https://host:8443?pin=<64-lower-hex>&quic=off`。自动生成的证书使用叶证书 DER 的 SHA-256 指纹校验，省略 `pin` 时按 WebPKI 验证。省略 `quic` 时采用 7842，或填写其他端口或 `off`。配置跳板、集群密钥或 `iroh://` seed 会启用 iroh。无跳板的 seed 必须附加 `@<ip:port>`。Relay 在 `~/.c4-relay` 或指定状态目录下持久化 `mesh-key.ed25519`，未显式指定 relay ID 时从端点身份派生。通过 iroh 的控制请求与数据请求使用独立的 QUIC 连接。Relay 保留 HTTPS 探测，并关闭明文 HTTP captive portal 检查。跨机 relay 经 iroh 加入 Mesh 12 并交换路由。同一 mesh 中的 relay 须同步升级。使用同一跳板时，可用启动时输出的 `iroh://<endpoint-id>` 作为 seed。直连时使用 `iroh://<endpoint-id>@<ip:port>`，其中地址必须可达。HTTP seed 用于回环组网。SDK 配置 HTTP(S) relay 锚点。发现响应返回 `proxy_via_anchor: true` 时，SDK 沿用该 URL 和 TLS 信任配置，由锚点转发到持有路由的 relay。见 [ADR 0008](../decisions/0008-relay-tls-http2-and-iroh-mesh.md)。

角色内存预算足够容纳编解码工作区时，iroh mesh 数据使用有界 zstd 流，无需另设压缩配置。小于 4 KiB 的一元请求与响应使用原始编码。本地客户端与回环 mesh 流量保持原始字节。见[契约与路由](contracts-and-routing.md)。

`--edge-max-connections` 设置公网边缘全局 TCP 连接上限。按来源 IP 限流由反向代理或防火墙负责。公网边缘的 HTTP/2 请求头部列表固定上限为 64 KiB。公网边缘面达到 TCP 连接上限后暂停接受新连接。TLS 握手、明文 HTTP/2 前言探测以及 HTTP/2 握手各自最多等待 10 秒或连接空闲超时，取较小值。HTTP/1.1 以连接空闲超时限制读取请求头的等待，HTTP/2 只在没有活跃流时启动连接空闲计时。以上连接限制只作用于公网边缘面。请求体空闲超时作用于 relay 业务请求的上传和要求读取空体的请求。上传只有收到非空字节才算进展。Host 执行及响应下载不受这两个空闲超时影响。四项设置均须为正数。

## 固定传输常量

| 常量 | 值 | 用途 |
| --- | --- | --- |
| `SHM_THRESHOLD` | 16 KiB | IPC 载荷小于或等于此值时走内联，更大的载荷可以使用 SHM。 |
| `CHUNK_SIZE` | 128 KiB | 标准 IPC 分片大小，relay 上传窗口较窄时可发送合法短片。 |
| `REMOTE_PAYLOAD_CHUNK_SIZE` | 1 MiB | HTTP 载荷分批大小。TCP 包和 HTTP 帧边界各自独立。 |
| `MAX_HANDSHAKE_FRAME_BYTES` | 8 MiB | 握手帧上限（也用于匹配在途控制请求的路由目录回复），覆盖最多 64 条路由、每条最多 256 个方法。 |
| `MAX_RPC_FRAME_BYTES` | 1 MiB | 双向 RPC 帧上限，覆盖分片和有界内联错误载荷。 |
| `WRITE_TIMEOUT` | 30 s | 单帧写入和 flush 的预算。 |
| `IDLE_CONNECTION_TIMEOUT` | 60 s | 客户端和 relay 上游连接的空闲驱逐时间。 |
| `POOL_DECAY_SECONDS` | 60 s | 空闲 buddy 段的回收时间，预热和最小保留段数均为 0。 |
| `CHUNK_ASSEMBLER_TIMEOUT` | 60 s | 输入尚未收齐时，从最后一次分片入队或实际拷贝活动起计时。 |
| `CHUNK_GC_INTERVAL` | 5 s | 扫描过期重组的周期。 |
| `RELAY_ANTI_ENTROPY_INTERVAL` | 60 s | relay mesh 反熵周期。 |
| `SPILL_THRESHOLD` | 0.8 | 新建 SHM 映射的可用内存启发式比例。 |

## 段几何与服务端线程

请求和响应主池各按 `B = floor(M / 4)` 推导，段数上限为 16。重组池按 `B = floor(M / 16)` 推导，段数上限为 4。令 `T = min(4, segment_cap)`、`min_size = 64 KiB`、`max_size = 64 MiB`。`B` 低于 `min_size` 时停用 buddy 分配。`B` 达到 `min_size` 但低于 `T × min_size` 时，段大小取 `min_size`，段数取 `floor(B / min_size)`。其余情况下，段大小取 `min(max_size, prev_pow2(floor(B / T)))`，段数取 `min(segment_cap, floor(B / segment_size))`，其中 `prev_pow2` 向下取最大的二次幂。各启用池的总容量受其份额约束，已创建的 backing 计入该域的预算。默认 16 GiB 下，每个主池最多 16 × 64 MiB，重组池最多 4 × 64 MiB。域预算为 1 GiB 时，每个主池为 4 × 64 MiB。域预算低于 256 KiB 时主池不建 buddy 段，低于 1 MiB 时重组池不建 buddy 段，按路径使用内联、独占 SHM、分片或文件溢出。单次重组上限在客户端取路由通告的 `max_payload_size`，在服务端取 Host 自身的值。

每个角色域最多复用四个空闲本地缓冲，每个至少 256 KiB。空闲缓冲的总容量受 2 GiB 和 `M` 中尚未保留的额度约束。新的保留需要空间时，域优先驱逐最早归还的空闲缓冲。空闲缓冲不计入 `used_bytes` 或 `peak_bytes`。

设 `P` 为主机并行度（取不到时为 4），`W` 为配置的 `max_execution_workers`，`C = E = A = clamp(P, 4, 64)` 分别限制入站分片拷贝、流条目编码和 Host 准入钩子的并发量。服务端使用两个异步 I/O 线程，通过检查加法溢出设置 Tokio 阻塞线程上限 `T = max(512, W + C + E + A + 16)`。四类工作都在提交阻塞闭包前取得许可，直到闭包返回才释放，为监听器启停与收尾留出至少 16 个线程。

## 本地端点位置与平台差异

| 平台 | 端点 | 位置配置 |
| --- | --- | --- |
| Unix | 配置目录内的 UDS | 代码 `cc.endpoint.set_local_endpoint(root=...)`、环境 `C2_IPC_ROOT`、c4 relay `--ipc-root`，默认 `/tmp/c2-v3-<uidhex>` |
| Windows | 当前用户 TokenUser SID 下的 Named Pipe | 自动选择；Unix root 配置不适用 |

Unix root 是最终端点目录，实际 socket 位于 `<root>/<32 字符标识>`。自定义目录由应用预建，允许 `0755`：当前用户持有目录，具备读、写、遍历权限，组和其他用户没有写权限。默认目录由 C-Two 创建为 `0700`。Socket 在开始监听前设置并核实为 `0600`。路径允许中文和空格，绑定、连接与探测通过目录句柄定位短名称，目录长度受文件系统限制。C-Two 只管理自身端点、租约及协调文件，不修改已有目录权限、不递归创建父目录、不删除应用目录或无关文件。

macOS 默认端点命名空间的 gate/marker/lease 协调记录放在 `confstr(_CS_DARWIN_USER_DIR)/c2-ipc-coordination-v3`，与 `/tmp/c2-v3-<uidhex>` 下的 socket 分离；默认目录的别名共用同一协调器。两个默认目录均随 namespace 磁盘格式 3 改名。非默认自定义 root 与 Linux 保持同目录布局。默认目录中的 `v3` 取自 namespace 磁盘格式版本；自定义 root 不追加版本名。不同格式各用自己的默认目录，旧默认目录无需同名冷切换。不同磁盘格式不得显式共用同一自定义物理 root；若出现 `unsupported-namespace-format`，须在全部旧进程退出并禁止重启、完整离线归档该 root 后重建。协调记录与精确回收规则见[生命周期指南](local-endpoint-lifecycle.md)。

macOS 会额外拒绝允许修改目录内容、属性或权限的扩展 ACL 条目，包括继承条目；只读、遍历和 deny 条目可用。

```python
from pathlib import Path
import c_two as cc

ipc_dir = Path.home() / 'my-app' / 'ipc'
ipc_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
cc.endpoint.set_local_endpoint(root=str(ipc_dir))
```

共享本地域的资源进程、客户端和 relay 上游使用相同目录。Root 不改变 SHM 或 file-spill 的位置。配置在首次本地 I/O 尝试时冻结，包括失败的尝试。端点凭据保留其捕获的作用域；控制器在确认进程退出后使用精确凭据清理。参见[生命周期指南](local-endpoint-lifecycle.md)和 [0.7.4 指南](../releases/0.7.4.md)。

## 连接截止时间

`cc.connect(CRM, name='resource', address='ipc://server', timeout=0.1)` 为本次连接获取设置总预算。省略或 `None` 不增加调用方截止时间，保留已有阶段保护；`0` 在入口到期，负数和非有限值被拒绝。预算贯穿池等待、连接、握手、路由查询及 relay 发现与获取，重试不重置预算。Rust 使用 `ConnectOptions::new().with_timeout(Duration::from_millis(100))` 和 `Runtime::connect_with_options`。

到期返回 `CallDeadlineExceeded`，details 中 `operation=connect`、`transport_phase=pre_dispatch` 和 `stage` 标明失败位置。连接操作尚未执行资源方法。成功连接后，业务调用的等待由 `cc.with_call_options(...)` 独立设置。

没有调用方截止时间时，Rust 和 Python 的 HTTP 路由解析与探测各有 30 秒守卫。调用方给出有限期限时，两阶段共用该期限，涵盖响应头和响应体。HTTP 流与主题取消通知使用 30 秒请求守卫。健康检查以及 Host 注册、注销分别使用独立的 5 秒请求守卫。

生成的 TypeScript 客户端对 HTTP 路由解析、HTTP 探测及原生订阅准备各使用 `30_000` 毫秒的默认守卫。省略 `resolveTimeoutMs` 时，显式有限的调用或订阅 `timeoutMs` 为每个阶段提供剩余预算。使用继承或无限期限时，每个阶段受默认守卫限制，也受剩余调用预算限制。显式设置正数 `resolveTimeoutMs` 时，阶段取该值与剩余调用预算中的较小者。设置 `resolveTimeoutMs: 0` 时，阶段只受剩余调用预算限制。

## 调用等待与准入

Rust 与 Python 的直接 IPC 和 relay HTTP 业务调用，以及生成的 TypeScript 直接 IPC 调用，默认均无截止时间。生成的 TypeScript 显式 relay 与 relay-aware 传输默认将一元调用的 `callTimeoutMs` 设为 `300000` 毫秒（包括后者选中本机 IPC 的调用），传入 `callTimeoutMs: 0` 才取消默认期限。主题订阅绝不套用 300 秒一元默认超时；生成的 TypeScript 订阅期限优先级为 `TopicSubscribeOptions.timeoutMs` > `withCallOptions` 视图 `timeoutMs` > 无时限（`null` 显式无时限，`0` 立即到期）。在 Rust（`CallOptions`，已退役 `UnaryCallOptions`）、Python（`cc.with_call_options(proxy, *, timeout=..., metadata=...)`）与生成的 TypeScript（`client.withCallOptions({ timeoutMs?, metadata? })`）三端，可复用客户端视图统一承载超时与有界 `CallMetadata`，覆盖普通一元、带键、恢复、结局查询、服务端流与主题订阅。0 在派发前到期，负数和非有限值无效。同进程同步调用接受继承的等待设置或无限等待。连接截止时间独立设置。

到期结束调用方等待。已派发的调用可继续到真实终态，调用槽随之释放。只有派发前的失败可以安全重提。远端一元调用（包括 `recover_call`）与服务端流均计入 `N`，包括无截止时间的调用。`query_call` 使用独立的控制上限。见[执行准入](runtime-lifecycle.md#execution-admission)和[诊断快照](memory-policy.md#statistics-and-payload-lifetime)。
