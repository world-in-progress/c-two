# 待办

尚未完成的工作与待维护者决定的事项都列在这里，细节写在各自的文档里。做完的条目从这里删掉，并在验收或发行记录里注明。顺序由维护者定；建议都标明是建议。

## 接下来（2026-12-25 维护者确认顺序）

同一块代码里的事合成一批做，免得先做的被后面的批次推翻。

1. **`0.13.0-rc.9` 收官清尾与 `c4 relay --upstream` 重试自愈**（作为 `0.13.0` 正式版前的最终 RC，同步做多轮独立只读清扫确保不留 0.x 尾巴）：
   - **服务端回调面：** 现役一元响应路径（`c2-server` `invoke_recycled` → `core/runtime/c2-core/src/host.rs` `ResponseSink` 经 `ResponsePool` 分配并生成 `ShmAlloc`，供 Python `BuildPlan` 直写 SHM 响应）保留；删除未被使用的旧 Vec 回调适配器、流回调 `ResponsePool` 参数、原始 `ResponsePool::write()` 与测试钩子 `response_pool_arc()`，并把 Rust 内部 `CrmError::UserError(Vec<u8>)` 改为直接携带 `C2Error`。
   - **Core、Python、Java 与 FFI 尾项：** 删除 `c2-mem` 无生产调用方的 `pub unsafe MemPool::free_at`；退役 `G2`（`crm.client` 鸭子对象与 `HeldResult(release_cb=...)`）；清理 E1、E2、E13、C5、G5、G9、Java 低层表面收口（`ServiceDefinition` 公开构造、`Registration.publisher` 与默认路径外移 `directSlabCounts()`）及 `test_sdk_boundary.py` 源码文本断言。
   - **本地端点、契约/CLI 与测试尾项：** tmpfiles（D-tmp）在 Linux 上复现后实施目录 flock 及 D1/D2/D5/D6/D10/R17 边界复查，核查 `c2-local` Drop 后台退役观察点与 `final_lease_stat_io_preserves_stale_bind_reap_and_sweep` 时序；H1、H4、H6、H8 与 R29（codegen 同次缓存与 typed projection，保留 H9）；Rust SDK 测试夹具 `/tmp` 下 `c2-sdk-*` 私有端点根改为测试结束核对并删除；清理路由身份块 7 测试的三处遗留项：删除 Rust 持久客户端夹具日志里过滤 `route_uid` 的处理、改为由测试自身主动记录 Python 清理回执、以及补齐 Python 与 Node 在旧持有者仍失联时的 relay-local 获取用例。
2. **`0.13.0` 正式版发布：** `0.13.0-rc.9` 在下游计算工作负载与应用验证稳定后，切 `0.13.0` 正式版全渠道发布。
3. **`0.14.0+` Web / TypeScript SDK 重点建设**（面向浏览器前后端计算资源互操作与 WebGPU 显存资源拉取需求）：
   - 将内嵌在生成文件里的 transport 拆成独立 `sdk/typescript` 运行时包，生成器只输出契约胶水；
   - 将实际依赖 `c2-core`/`c2-ipc`/`c2-contract`/`c2-error` 且只服务 Node 的 `core/foundation/c2-mem-ffi` 迁入 `sdk/typescript` 并按客户端职责重命名（同步 loader、C 头文件、npm 包与 CI 路径），评估 Node HTTP 路径经原生 ABI 走 Rust 客户端并收口不透明响应 allocator；
   - 补齐生成的 TypeScript 客户端经 relay 的 HTTP 流式消费（解除 `UnsupportedCallMode`）；
   - 设计并验证浏览器端运行边界（如将 Rust 中无 I/O 的编解码、调用终态/截止时间与路由逻辑编入 wasm，并对接浏览器/WebGPU 资源互操作链路）。
4. **路线图上的其余产品能力**（完成标准见[路线图](roadmap.zh-CN.md#产品能力)）：官方不可变的 Rust/TypeScript 包分发、契约兼容、dry-run、async unary、遥测与背压、客户端流/双向流、发现与命名空间治理。顺序待维护者定。
5. **文档里的协作流程用词**（2026-11-04 维护者同意）：将 9 份旧设计文档里约 60 处指协作流程的 Host/Worker/微任务/看板等词与约 120 处指拍板者的“用户”统一改为不含角色或“维护者”，避免与 `CONTEXT.md` 中的 Host/执行 worker 撞名。

各批一并删除只钉源码文本或已删名字的测试；[瘦身账本](2026-10-13-local-slimming-batches.md)暂缓表与条目边界表里的其余各项仍按账本写明的条件。

## 要核实的事

- Windows 上历史出现过三次无转储 0xC0000374（STATUS_HEAP_CORRUPTION）；2026-11-09 捕获的 0xC0000005 已升至 mio 1.2.4 修复（[0.11.0 发布说明](../releases/0.11.0.md#notable-fixes-and-performance)）。若后续在 Windows 上再出现堆损坏或访问违例，保留完整输出与转储重查。
- 偶发时序观测池（复现时取证）：`unlimited_stream_uses_an_operation_slot_until_real_terminal` 偶发 `Closed`（已留诊断）；高负载下 `tests/repo/test_source_validation.py` 三个子进程回收用例超 30s；Windows 11 x64 上 Node `core/foundation/c2-mem-ffi/bindings/typescript/tests/c2-mem-ffi-protocol.test.mjs` 的 `ABI 10 unary encoding consumes the native pre-dispatch deadline`（原 ABI 8 1ms/20ms 用例）偶发失败；Windows 整夜高压循环中 `c2-server` 的 `stopped_local_reads_bound_calls_and_preserve_half_frame_close_truth`（BrokenPipe 232）与 `assembler_timeout_releases_charge_and_route_capacity_then_serves_again`；`windows-11-arm` 上 `route_identity_mesh.rs` 的 `host_a.shutdown_with_timeout(WAIT)` 屏障超时（已留诊断）。
- [内存策略验收记录](../acceptance/2026-09-26-memory-policy.md)中探针退出后客户端 backing 仍能打开的现象，在 ADR 0001 改完所有权后尚缺不经透明 socket 转发器的对照验证。

## 不排期

有了使用者或测得需要时，再登记成具体条目：

- [契约发布的延后能力](contract-release-deferred-capabilities.md)里仍开着的几项：Python portable 参数形状的扩展、原始 `unsafe_buffer` 别名的访问边界、产物里的非普通文件、C++ SDK，以及 descriptor 存储、签名与信任这类下游 catalog 的事。
- 内存：buddy 中间空洞的复用；逐处复制字节的归因测量。
- 暂不暴露、有真实需要再做的写死数值（2026-11-01 清点）：连接池宽限与每个 host 的空闲连接数、relay 注册重试和缓存、mesh 心跳与探测、relay 请求体上限、`c3 registry` 超时、codegen 产物上限。

## 将来

- **本地客户端经回环 HTTP 向本机 `c4 relay` 发送请求体载荷的 SHM 通道优化。** 当前本地客户端在请求实际经过回环 HTTP（`127.0.0.1`，如 `proxy_via_anchor` 或显式本地 relay 转发）发往本机 `c4 relay` 时，请求体载荷需经由回环 socket 拷贝；后续可优化为与 `c4 relay` 向本机 Resource 投递载荷对称的本地 IPC / SHM 通道，在保持 ADR 0001 单一属主释放语义的前提下消除本地入站 relay 的大载荷回环拷贝。
- **批量只读的无序并发原语。** 给 `@cc.read` 方法提供一次提交多组参数、按完成先后返回结果的客户端原语，让逐元素遍历（例如逐像素读 DEM）的往返互相重叠；文档里同时说明细粒度逐元素调用的代价，推荐批量读或在资源方法里就地计算。来源：协议批的配对基准显示，小调用在 CI runner 上每次约要 0.2–0.4 ms，写路径快速通道实验只能收回其中约 9%（见[实验记录](../research/2026-11-02-ipc-write-fast-path-experiment.md)）。
- **跨 NAT `IrohMesh` 拥塞控制再评估（BBRv3 与 `8 MiB` 窗口）。** 2026-12 WAN 传输调优批次评估过将 `IrohMesh` QUIC 切到 `noq-proto 1.5.0` 的 `Bbr3` 配 `8 MiB` 流接收窗口：在千兆/城域网低丢包与独享高 BDP 专线上（含 `0.1%–1%` 独立随机丢包），`Bbr3` 较 `Cubic` 吞吐高数倍至数十倍且显著降低排队延迟；但在真实跨公网跨 NAT 实测与隔离仿真中，暴露出两点阻塞将其作为全体默认配置：（1）`noq-proto 1.5.0` 的 `Bbr3` 仍明确标注为 `Experimental`，且多路径 `SpaceKind` 适配未完成；（2）在深缓冲混流公网或浅缓冲限速器下，`Bbr3` 一旦触发 `2%` 丢包红线将 `inflight_longterm` 压到约 `16 KiB`（此时 `2%` 阈值小于单包 1,452 B），即使链路恢复至 `0.25%` 低丢包也会长期锁死，吞吐反而落后 `Cubic` 3×–13×。因此本批暂保持成熟 `Cubic` 配安全上限 `4 MiB / 32 MiB`（`Cubic + 8 MiB` 在高 BDP 突发丢包下会撞上 `noq-proto` `MAX_CHUNKS = 1024` 断链）。后续待上游 `iroh`/`noq-proto` 迭代使 `Bbr3` 脱离实验态并完善多路径与低窗口恢复，或在确有跨洲专线高丢包需求时再重新评估启用或按场景暴露。
- **`IrohMesh` 打洞退避与上游 `iroh` / `noq-proto` 传输约束跟进。** 2026-12 对 `iroh 1.7.0` / `noq-proto 1.7.0` 源码核查与隔离对照实验确认了三项上游限制，当前均按保守稳妥策略保留现状，待上游演进或确有对应部署诉求时再跟进：（1）**打洞重试退避偏粗糙**：`RemoteStateActor` 的升级检查周期 `UPGRADE_INTERVAL` 为固定 60 秒（实际打洞仍受连接角色、候选地址与重试调度约束），在长期不可穿透、空闲连接以及跨城直连 `RTT > 10 ms`（`GOOD_ENOUGH_LATENCY`）下缺少连续失败指数退避，且在对称 NAT 外网端口随 20–26 秒周期 `re_stun` 漂移时会把探测拉快至 20–26 秒；后续跟进上游的连续失败指数退避、按活跃流量门控升级与对称 NAT 漂移抑制。（2）**Bridge 接收窗治理受限于上游流控约束**：隔离实验表明窄带高 RTT（`190 ms / 30 Mbps`）下 `2 MiB / 1 MiB` 可将控制面 p95 从 `954.6 ms` 降至 `294.4 ms` 且不降吞吐，但同样窗口在高速高 RTT（`190 ms / 100 Mbps`）会把单流吞吐由 `90.0 Mbps` 压至 `38.5 Mbps`；同时 `noq-proto 1.7.0` 在空闲连接缩窗再扩窗时未抵消 `receive_window_shrink_debt`（`32 → 1 → 32 MiB` 1 轮与 3 轮分别虚增实际信用至 `63 MiB` 与 `125 MiB`），且单流接收窗建连后不可动态扩容、`conn_win < stream_win` 会使慢读流饿死同连接其它流。因此暂维持默认 `4 MiB / 32 MiB`，待上游修复或确有长期不可穿透窄带 Bridge 场景时再评估显式上限或动态切窗。（3）**本地直连地址监听竞态**：`iroh 1.7.0` `remote_state.rs` 在 `biased` select 中先调 `local_direct_addrs.get()` 会提前推进 `n0-watcher` epoch，高并发地址变更下可能使既有连接漏同步一次本地候选地址，待上游修复。

## 待维护者决定

- 经 relay 的流的提前量：HTTP 不传 CREDIT，消费方停止读取后资源还能多推进 HTTP 与 TCP 缓冲装得下的条目；要不要给 HTTP 加一条按条目的需求通道，待定。
- Host 关闭返回时是否等待没有调用、没有借出的空闲已接受连接彻底关完（当前文档只把监听、调用与借出算作关闭完成）。

## 下游跟进（由维护者决定）

- 已知下游升级时按发行说明迁移：导入改到新的子模块，`ConcurrencyMode` 改为字符串，并按 [0.11.0 配置迁移说明](../releases/0.11.0.md#configuration-and-capacity)改用角色域配置入口。
