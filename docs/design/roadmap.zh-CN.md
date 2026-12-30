# C-Two 路线图

状态更新：2026-12-30。

本页写 C-Two 0.x 的方向：现有的地基、已发布基线与当前 `main` 实现状态，以及还没做的产品能力各自的完成标准。还没做的事、它们的顺序与进度只记在[待办](backlog.md)里。

最新正式稳定版是 [C-Two 0.12.0](https://pypi.org/project/c-two/0.12.0/) 与 [c3 0.8.0](https://github.com/world-in-progress/c-two/releases/tag/c3-v0.8.0)（`f388cc14`，见 [0.12.0 发布说明](../releases/0.12.0.md)）。最新已发布预发布版为 **`C-Two 0.13.0rc8` / `c3 0.9.0-rc.8` / `c4 0.9.0-rc.8` / `c-two-sdk 0.13.0-rc.8`**（来源 `c39241ce`），当前 `main` 已收口最终候选版本 **`C-Two 0.13.0rc9` / `c3 0.9.0-rc.9` / `c4 0.9.0-rc.9` / `c-two-sdk 0.13.0-rc.9`**（IPC 18、SHM 4、C/FFI ABI 10、relay mesh 12，FastDB 固定 `0.4.1`，原生源码 `9323e79a5cc7cc2baa5c5306597d5d5f0f2f9057`，`c-two[fastdb]` 取消运行时 NumPy 依赖），详见 [未发布变更](../releases/unreleased.md)。Rust SDK、Core 与 TypeScript 绑定各自保持 0.1.0，C-Two 暂不在 crates.io 或 npm 发布。

近期里程碑与退出条件：**`0.13.0-rc.9`** 计划作为 `0.13.0` 功能与 0.x 遗留尾项的收官 RC；待下游工作负载与应用在 `rc.9` 上验证稳定后发布 **`0.13.0` 正式版**。**`0.14.0+`** 的重点产品方向为 **Web / TypeScript SDK**（独立运行时、relay HTTP 服务端流支持以及面向 Web 前后端资源互操作与 WebGPU 显存资源拉取的能力）。具体执行顺序见[待办](backlog.md)。

`docs/reference/` 负责现行行为。[CI 与发行流程](../reference/ci-cd.md)区分源码验证、候选包验证与正式发布；各次发行保留确切源码与产物收据。

## 当前地基

| 能力 | 当前状态（`main` / `0.13.0-rc.9` 候选） |
| --- | --- |
| 面向资源的 runtime | CRM contract、resource registration、typed proxy、按路由的精确契约准入、direct IPC、HTTP relay、relay mesh、并发、shutdown、per-Runtime 环境隔离（`inherit_env=False`）与 lifecycle 仍是公共 runtime model。 |
| Contract release identity | Rust `c2-contract` 校验并 canonicalize `c-two.contract.v2`，派生与路由无关的精确 `ContractReleaseRef`，验证 resolved descriptor bytes，并只在派生 `ExpectedRouteContract` 时加入 route name。 |
| Portable payload contract | Method 用 `@cc.transfer(input=..., output=...)` 声明零或一个 input 与零或一个 output；nested `fastdb.payload.v1` value 对 C-Two 是 opaque，并交给 FastDB `0.4.1` Core 编译。 |
| Artifact composition | Rust `c2-codegen` 委托 nested specification、保留 structured FastDB error、校验 identity/hash、确定性组合 C-Two 与 FastDB artifacts（覆盖 Rust、Python、TypeScript 与 Java 17），并在不存在的 destination 原子发布完整 regular-file tree。 |
| 共享的 runtime 权威 | 与语言无关的 `c2-core` 是路由选择、client/host 调用、重试分类、错误归一化、传输载荷生命周期与 runtime lifecycle 的唯一权威。Rust、Python 与 Java 是投影；Python 只保留 Python 专有的编写与调用胶水，以及明确不可移植的 pickle 与普通同进程直传路径。 |
| Language projections | 用户面 Rust SDK 为 `c-two` / `c_two`；Python 经 PyO3 投影 Core（PyPI 发布）；Java 17 SDK 为 `c-two-sdk` 经 JNI 投影 Core（Maven Central 发布）；生成的 TypeScript 在 Node 下经 ABI 10 对真实 Rust/Python host 运行，浏览器 runtime 仍未验证。 |
| 派发后一元调用去重与恢复 | 当前 `main` 已实现（[ADR 0006](../decisions/0006-post-dispatch-outcome-and-dedup.md)）：注册级显式 call ID 提交、结果恢复与独立结局查询（IPC 18、ABI 10 与 `/_c2/calls/{keyed,recover,outcome}`），错误码 721–723 区分冲突、结果不可恢复与未知结局。 |
| Call metadata 与 admission hooks | 当前 `main` 已实现（[ADR 0007](../decisions/0007-call-metadata-and-admission-hooks.md)）：有界 `CallMetadata` 跨同进程、IPC 18 与 relay HTTP（`x-c2-meta-*`）传播；Host 级准入钩子（`724 AdmissionDenied`）与只读 `current_call_context()`；Rust 与 Python 统一使用 `CallOptions` / `with_call_options`，生成 TypeScript 使用 `C2CallOptions` / `withCallOptions`。 |
| 服务端流与发布/订阅主题 | 服务端流（[ADR 0003](../decisions/0003-server-streams.md)）与资源归属 1-to-N 主题（[ADR 0005](../decisions/0005-publish-subscribe.md)）已交付：覆盖同机封存多借出 SHM 4 扇出、两级单上行 relay 扇出（`topic-stream;version=2`）、共享主题汇聚上的逐订阅者准入、四语言代码生成（Rust、Python、TypeScript、Java 17）与跨语言端到端证明；生成 TypeScript 已支持 direct IPC 与 relay 选择的本地 IPC 服务端流，尚缺经 relay HTTP 的服务端流消费。 |
| 独立 `c4` Conduit 与跨 NAT Mesh 12 | 当前 `main` 已实现（[ADR 0008](../decisions/0008-relay-tls-http2-and-iroh-mesh.md)）：relay 与 bridge 拆入 `c2-mesh` 与独立纯 Rust `c4`（零 FastDB 依赖，独立发布渠道与安装器，`c3` 收敛为开发运维 CLI）；支持回环控制面与原生 TLS 1.3/HTTP2 业务边缘面分离、认证 `iroh 1.7.0` 跨 NAT mesh 与零知识 `c4 bridge`、`c4 relay --upstream` 持续退避重连与 `c4 bridge` 接入/拒绝/断开审计日志、进程实例标识即时回收、有界流式 zstd 与 WAN 流控窗口、`portmapper` 端口映射、本机 `/_mesh` 诊断及可配控制面超时（`--control-timeout-secs`）。 |
| 跨语言矩阵与包闭环 | 精确 18 行 Rust/Python direct/relay 矩阵、12 行 Node TypeScript 证明、Java 17 三平台零配置冒烟与四渠道不可变 `Release Candidate` 流水线（PyPI、`c3`、`c4`、Maven Central）均为常规门禁；全仓 release 构建启用 LTO 与符号剥离并控制产物与内存体积。 |
| 本地端点与内存策略 | Linux、macOS 与 Windows x64/ARM64 共用 Core 唯一 OS 派生端点与物理连接通知（Unix 端以共享目录 `flock` 在 Linux `systemd-tmpfiles --clean` 对父目录执行按龄清理时保护活跃命名空间子目录，并透传真实 OS I/O 错误）；单一属主释放（[ADR 0001](../decisions/0001-single-owner-release.md)）、lazy buddy、idle decay 与 `client`/`server`/`relay` 独立 `(M, F, N)` 预算域已实现；IPC SHM 在取得合适 `WritableSlab` 时支持 Python `BuildPlan` 直写（小载荷、HTTP 与分配回退仍物化），接收端对 peer SHM 与重组载荷单次拷贝进本地 `RecycledBytes` 并释放租约后，经 FastDB `0.4.1` `ExternalBytes` 零额外拷贝解码。 |
| Python-only prototype | 没有 portable binding 的普通 Python method 仍可在本地使用 pickle（带安全诊断警告）；portable descriptor export/codegen 会诊断并拒绝它们。 |

历史上的 2026-07 本地候选（C-Two `bf6f5c95` + FastDB `7eb74734`）仅作为历史证据留存于[验收记录](../acceptance/2026-07-24-rust-sdk-portable-payload-local-release-candidate.md)。

## 产品能力

这些能力还没做，顺序记在[待办](backlog.md)里。不得用 C-Two 自有的载荷实现绕过上游仓库（例如 FastDB）的缺口。

| 能力 | 为何需要 | 完成标准 |
| --- | --- | --- |
| Web / TypeScript SDK 与浏览器资源互操作（`0.14.0+` 重点目标） | 浏览器前端与后端科学计算资源的直接互操作（含 WebGPU 显存资源拉取等场景）需要稳定的 Web 客户端支持；当前生成的 TypeScript 仍内嵌整份 transport，且未覆盖经 relay HTTP 的服务端流与浏览器边界。 | 拆分独立 `sdk/typescript` 运行时包并迁入 `c2-mem-ffi`，生成器只输出契约胶水；补齐经 relay HTTP 的服务端流消费；定义并验证浏览器端运行边界（如编译无 I/O Core 逻辑至 wasm）与声明的 Node/浏览器 lifetime 及传输矩阵。 |
| 官方不可变的 Rust 与 TypeScript 包分发 | Python（PyPI）、Java（Maven Central）、`c3` 与 `c4`（GitHub Releases）已走统一不可变源绑定发布流水线；C-Two 自身的 crates.io 与 npm 官方分发仍未闭环。 | 经授权的 Rust 与 TypeScript 产物不可变且可获取；生产清单固定它们，并在不用本地 registry 与 sibling 路径的前提下重复 clean-environment package、codegen、runtime 与 interoperability 门禁。 |
| Contract compatibility | 精确的 release 匹配是安全底线；semver/range 规则必须先有稳定的正式 release 内容。 | Rust 拥有的规则拒绝歧义与 ABI 不兼容的匹配，并在各 SDK 投影同一行为。 |
| Dry-run mechanism | Impact analysis 依赖已经交付的显式 metadata/admission 边界。 | Dry-run 明确评估什么、禁止哪些副作用，以及不支持的方法怎样失败。 |
| Async unary API | Async 应扩展同一个稳定的 unary contract，而不是形成第二套协议。 | 受支持的 SDK 在同一 route/error/payload/lifetime 语义上提供 async proxy/context manager。 |
| Telemetry、backpressure 与 adaptive memory lifecycle | Streaming 会放大取消与保留的风险。 | Rust 拥有 pool、dedicated segment、chunk、queue 与 cancellation 的有界遥测与策略；SDK 保持 thin facade。 |
| 客户端流与双向流 RPC | 服务端流（[ADR 0003](../decisions/0003-server-streams.md)）已交付；客户端流与双向流尚未实现。 | Stream identity、frame、ordering、cancellation、error、backpressure 与资源释放被规格化并端到端证明。 |
| Discovery 与 namespace governance | Relay mesh 传播 live route；广义搜索属于 admin/governance。 | 独立的 discovery surface 返回候选 metadata，普通调用仍按精确契约，绝不退化为只按名字准入。 |

## 性能与加固

这些轨道不得偷偷混入无关的功能，也不得用来夸大当前能力：

| 轨道 | 当前限制 | 完成标准 |
| --- | --- | --- |
| Direct final backing 与本地 relay 入站 SHM | Python（取得合适 `WritableSlab` 时 `BuildPlan` 直写 SHM，接收端单次复制释放租约后经 `ExternalBytes` 零额外拷贝解码）与 Rust（接收端同样先复制释放再以 `ExternalBytes` 零额外拷贝解码）已在 FastDB `0.4.1` 上交付；Rust 发送侧直写 `BuildPlan`、TypeScript 零拷贝 backing，以及本地客户端向本机 `c4 relay` 经回环 HTTP 发送请求体载荷改走 SHM 通道仍待补齐。 | 公开的 FastDB backing adapter 如实报告 direct/staged，已证明路径无构建后重打包，且本地客户端进 relay 的 SHM 路径与现有单属主释放契约一致。 |
| Portable-payload benchmark | 已交付覆盖 Python 直接 IPC 的 `1 KiB–1 GiB` 完整尺寸阶梯、`4 GiB` 受限内存流式迁移、多订阅者扇出、relay 实测子集及百万行 Kostya 对标基准（[2026-11-22 验收记录](../acceptance/2026-11-22-kb-to-gb-slab-benchmark.md)）。 | 可复现的基准记录 workload、环境、分布、copy/direct/staged 事实与 hold 保留载荷所有者时的行为。 |
| Artifact publication hardening | 当前只支持 new-tree 发布，不是断电或敌对父目录下的持久性收据。 | 带版本的 prior-manifest/update 协议与各平台 durable/no-follow 发布通过故障与竞态测试。 |

[契约发布的延后能力](contract-release-deferred-capabilities.md)保留其中仍开着的各项的理由、负责方与完成标准。

## 参考

- [可移植契约与路由](../reference/contracts-and-routing.md#portable-contract-v2-and-artifact-composition)：现行的架构契约。
- [Rust SDK](../../sdk/rust/README.md)、[Java SDK](../../sdk/java/README.md)、[c4 Conduit](../../conduit/README.md)与[开发验证](../reference/development.md)。
- 历史 7 月[本地候选闭环报告](../acceptance/2026-07-24-rust-sdk-portable-payload-local-release-candidate.md)。
- [远期架构](endgame-architecture.md)：C-Two、Toodle 与领域之间的长期边界。
