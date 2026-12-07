# C-Two

C-Two exposes stateful resources to other processes and machines: a resource implements a CRM contract, a Host serves it under a route name, and clients call it through a typed proxy, in the same process, over local IPC or through a relay. This file fixes the words for these things. Chinese text keeps `Runtime`, `Host`, `relay`, `hold`, `buddy` and `SHM` in English.

## Language

### Resources and contracts

**CRM 契约 / CRM contract**:
The interface class decorated with `@cc.crm(namespace=..., version=...)` that declares the remotely callable methods; its method bodies are `...`. CRM stands for Core Resource Model.
_Avoid_: interface, service, ICRM, an `I` prefix on contract names

**资源 / resource**:
The plain object that implements a CRM contract and holds state. It is registered under a route name and is not decorated.
_Avoid_: service, servant, component; implementation (for the registered object)

**客户端 / client**:
Any code that calls `cc.connect(...)` and uses the proxy it returns.
_Avoid_: component, consumer

**代理 / proxy**:
The typed object returned by `cc.connect(...)`; calling its methods calls the resource.
_Avoid_: stub, handle

**路由名 / route name**:
The name chosen by the application in `cc.register(..., name=...)` and `cc.connect(..., name=...)`. It is not the CRM namespace.
_Avoid_: service name, resource name, endpoint (for a route)

**路由 / route**:
A route name together with the contract identity it serves; it names one resource's state. Within one Host or direct IPC endpoint at most one registration of a name is live at a time; in a relay mesh, relays refuse a duplicate registration of a known held name and fail new acquisitions with `RouteConflict` (719) if a partition or race leaves multiple live holders.
_Avoid_: binding, endpoint

**注册 / registration**:
One period in which a Host serves a route, from `cc.register` until the route is unregistered or the Host stops. A route may have many registrations over time; the route UID tells them apart inside C-Two and is not shown to clients.
_Avoid_: instance, activation, incarnation

**CRM 命名空间 / CRM namespace**:
The `namespace` argument of `@cc.crm`, part of the contract identity.
_Avoid_: 命名空间 alone when the endpoint namespace could be meant

**契约身份 / contract identity**:
The CRM namespace, name and version together with the ABI hash and the signature hash. A call reaches a route only when the client's contract identity matches.
_Avoid_: tag (for the whole identity), contract name

**契约发布 / contract release**:
A validated, persistent contract identity derived from canonical `c-two.contract.v2` content (`ContractReleaseRef`). It never contains a route name.
_Avoid_: contract version (for the whole release)

**可移植载荷 / portable payload**:
A FastDB `Payload` declared with `@cc.transfer(input=..., output=...)`; the data form every SDK can read. Python-only values travel as pickle instead.
_Avoid_: transferable

### Runtime and hosts

**Runtime**:
The object that owns one native session: registrations, connections, configuration overrides and shutdown. The module-level `cc.*` functions use the default Runtime.
_Avoid_: 运行时 or a lowercase runtime for this object (both name C-Two as a system), session, context

**Host**:
The server side of a Runtime: it listens on an IPC endpoint and serves the registered resources.
_Avoid_: 宿主, server process

**角色域 / role domain**:
The scope of one role’s memory budget, file spill budget and outstanding-call limit. A Runtime creates its `client` domain for outgoing remote work and its `server` domain for its Host on demand. A standalone relay has a single `relay` domain for forwarding.
_Avoid_: process-wide budget, connection budget

### Calls, streams and topics

**一元调用 / unary call**:
A call that sends at most one value each way and ends with one terminal outcome.
_Avoid_: simple call, request (for the whole call)

**服务端流 / server stream**:
A call that sends one input and returns zero or more items, declared with `@cc.stream`; its contract method carries `"mode": "server_stream"`.
_Avoid_: subscription, streaming call (for this kind alone)

**调用模式 / call mode**:
Whether a call is a unary call or a server stream. A contract method declares its mode; each call states the mode it uses, and the server refuses a call whose mode differs from its method's before the call enters the resource.
_Avoid_: call type, call kind

**条目 / item**:
One complete domain value a server stream delivers per iteration; it may travel as several chunks.
_Avoid_: message, event, element

**资源推进 / resource step**:
One run of a server stream's resource code under a route permit, until it yields an item, finishes or raises. Waiting for demand, budget or the network happens between steps.
_Avoid_: iteration (for the server side), tick

**调用记录 / call record**:
The single state of one call inside C-Two: its admission, progress, values awaiting delivery, terminal outcome and cleanup.
_Avoid_: request state, internal call state

**调用元数据 / call metadata**:
The bounded, single-valued, ordered map of lowercase ASCII keys (`[a-z0-9_.-]`, 1–64 bytes) to printable ASCII values (`0x20..=0x7E`, 0–4096 bytes, no leading or trailing spaces; at most 64 entries and 16 KiB total) attached to a call via `with_call_options` and propagated across `thread_local`, direct IPC and relay HTTP (`x-c2-meta-*`).
_Avoid_: request headers (as the cross-transport concept), call tags, baggage

**准入钩子 / admission hook**:
The single Host-level callback configured before the `server` role freezes (`HostOptions::with_admission_hook` / `cc.set_server(admission_hook=...)`) that inspects a read-only `AdmissionContext` and allows or denies (`724 AdmissionDenied`) an incoming unary call, server stream, topic subscription, recovery or outcome query before it enters the resource, outcome store or topic.
_Avoid_: middleware, interceptor, auth plugin

**调用上下文 / call context**:
The read-only per-call snapshot returned by `current_call_context()` inside a running resource method or server stream step, exposing the call's identity, `metadata` and any in-process `extension` attached by the Host's admission hook.
_Avoid_: call record, request state, ambient session

**未执行 / not executed**:
The call-end status a server sends when it refused a call before the call entered the resource. The client reports such a call as pre-dispatch, so retrying it is safe.
_Avoid_: rejected (for the status)

**请求号高水位 / request-ID high-water mark**:
The largest request ID a connection has opened. A later chunk for a smaller ID whose call has ended is discarded without a new call or another reply.
_Avoid_: tombstone, settled marker

**准入凭证 / admission token**:
The proof that a call was admitted to a route. Later steps and the cleanup of the same call continue under it while the route drains.
_Avoid_: lease, permit (for the admission)

**路由许可 / route permit**:
The execution permission one resource step or cleanup takes under the route's concurrency mode; it is released when the step ends.
_Avoid_: lock, slot

**调用槽 / call slot**:
The capacity an active call occupies until its real terminal, charged to the role domain’s outstanding-call limit `N`. A Host also applies each route’s `max_pending` and counts active execution workers separately.
_Avoid_: worker (for a slot)

**条目需求 / item demand**:
Permission for a server stream to produce one more item. The first is granted when the stream opens, and each delivered item grants the next.
_Avoid_: credit (for demand)

**窗口 / flow-control window**:
Staging space a receiver has really reserved and granted to its sender. Only a hop that forwards while it receives uses one, returning the space chunk by chunk.
_Avoid_: buffer (for the grant), quota

**调用终态 / call terminal outcome**:
The one final result of a call, reported after its execution and cleanup have really ended; separate from the settlement of its loans.
_Avoid_: status (alone), completion

**调用定位符 / call locator**:
The server instance, connection and request id an error carries to identify the original call. It is not a durable query handle.
_Avoid_: call id, trace id

**调用令牌 / call token**:
The random value a relay gives at the start of one forwarded call's response. A client uses it only to cancel that call while the relay is still forwarding it; it is not a query or replay handle.
_Avoid_: call id, session token

**调用标识 / call ID**:
The client-supplied key (`1..=128` ASCII bytes `[A-Za-z0-9_-]`) attached to a unary call so repeated submissions, queries and recovery requests refer to the same logical operation across reconnects and client processes within one registration. Distinct from a call locator (error diagnostic only) and a call token (relay in-flight stream cancellation only).
_Avoid_: request id (wire-level per-connection ID), trace id, idempotency token

**调用结局 / call outcome**:
The authoritative status snapshot (`in_flight`, `succeeded`, `failed` or `unknown`) a Host registration records for a keyed unary call and returns from `query_call`. Distinct from call terminal outcome, which names only the final result of one completed execution.
_Avoid_: call result (when `in_flight` or `unknown` is meant), execution log

**主题 / topic**:
A resource-scoped 1-to-N publication channel declared on a CRM contract (`"topics"` in `c-two.contract.v2`) with zero input and one output payload type.
_Avoid_: channel, event stream, broadcast method

**发布句柄 / publisher**:
The registration-scoped handle returned by `registration.publisher(topic)` through which application code pushes values to a topic. It becomes closed when that registration ends and never publishes to a later registration.
_Avoid_: producer, emitter

**订阅 / subscription**:
One live client attachment to a route's topic, configured with a start position (`latest` or `next`) and lag policy (`skip` or `error`), spanning at most one registration.
_Avoid_: stream (for a topic subscription), listener

**交付 / delivery**:
One immutable record `Delivery(value, seq, dropped)` yielded to a subscriber, pairing the received value with its monotonic registration-scoped sequence number and skipped-item count.
_Avoid_: message, event, item (reserved for server streams)

**落后策略 / lag policy**:
A subscriber's declared response (`skip` or `error`) when its next expected sequence number has been evicted from the topic's bounded history ring.
_Avoid_: overflow mode, backpressure policy

**主题汇聚 / topic hub**:
The relay-side fan-out state for one active upstream subscription (local IPC or single-hop remote relay HTTP) shared across downstream HTTP subscribers.
_Avoid_: broker, fan-out cache

### Transport

**直接 IPC / direct IPC**:
A same-machine connection to an `ipc://` address that needs no relay.
_Avoid_: local relay, native mode

**relay**:
The standalone `c4 relay` process (from `conduit/`) that resolves route names across machines and forwards calls over HTTP. SDKs never embed or start it.
_Avoid_: 中继, proxy, gateway, broker

**relay 锚点 / relay anchor**:
The relay a process registers its routes with and resolves names through (`C2_RELAY_ANCHOR_ADDRESS`). Calls may travel through a different relay.
_Avoid_: home relay, registry

**路由冲突 / route conflict**:
The state in which more than one relay holds a live registration of the same route name, after a partition heals or when two relays accept the same new name at the same time. New acquisitions fail until only one registration is left; C-Two never chooses between them.
_Avoid_: duplicate route, split brain

**强制离开 / force-leave**:
The deployer's declaration, made at any live relay, that an unreachable relay has left the mesh. Each relay that already sees it as unreachable forgets it and its routes, so its route names can be registered elsewhere. It is not a ban: the relay joins again when it comes back.
_Avoid_: release (for this operation), evict

**端点 / endpoint**:
The operating-system object behind an `ipc://` address: a Unix socket in an endpoint namespace, or a Windows named pipe.
_Avoid_: address (for the OS object), socket (on Windows)

**端点命名空间 / endpoint namespace**:
The owner-controlled directory that holds Unix endpoints and their coordination files, identified by a disk format version.
_Avoid_: 命名空间 alone when the CRM namespace could be meant, IPC root

**凭据 / credential**:
The record a listener leaves about its endpoint, used later to inspect or reap that endpoint. It proves nothing about liveness.
_Avoid_: token, certificate

**握手 / handshake**:
The exchange that opens an IPC connection: the fixed version preamble, identity checks and route metadata.
_Avoid_: hello (for the whole exchange)

**物理连接 / physical connection**:
One established OS stream between two processes. Several proxies may share it, and the loans made over it are settled on it.
_Avoid_: connection (for a proxy), channel

**连接核心 / connection core**:
The internal state machine of one physical connection, holding its write queue, loan book and end state (`ConnectionCore`). It does no I/O itself.
_Avoid_: 负责方, coordinator, owner (for this object)

**停用 / deactivation**:
A physical connection refusing new calls and loans while it stays open until the calls already sent and its loans have settled.
_Avoid_: close, shutdown (for this state)

**对端结束 / peer end**:
Proof that the peer's side of a physical connection is gone: a read returns EOF, or ECONNRESET on a Unix local stream.
_Avoid_: disconnect; timeout (as proof)

**分片 / chunk**:
One piece of a payload sent in several parts; over IPC the receiver puts the pieces back together by reassembly.
_Avoid_: 分块, fragment, segment

**重组 / reassembly**:
Putting the chunks of one payload back together on the receiving side, using the role domain’s memory budget or file spill budget for the backing.
_Avoid_: 组装, 拼装, assembly

### Memory and lifetime

**租约 / lease**:
The transport's claim on a buffer from the moment a call delivers it until it is released; a call releases it as soon as it has copied the bytes out.
_Avoid_: 句柄 (for the claim), lock

**借出 / loan**:
An allocation a pool owner has published to the peer of a physical connection, named by a `loan_id`. It ends with a release record from the peer or with peer end.
_Avoid_: 归还 (for the release), share

**借出表 / loan book**:
A pool owner's per-connection record of the loans it has made and not yet seen released.
_Avoid_: pending table

**hold**:
Keeping a response's local copy after the call returns, with `cc.hold(...)` and `HeldResult`, until it is released. A hold keeps no transport storage and no connection.
_Avoid_: 持有 (for the API; 保留 is the verb in Chinese text), pin, cache

**本地副本 / local copy**:
The bytes a call copies out of transport storage before it releases the lease. Holds and borrowed inputs keep only local copies.
_Avoid_: lease (for a local copy), snapshot

**借用输入 / borrowed input**:
A server-side input that is valid only while the resource method runs, selected at registration with `input_lifetime`.
_Avoid_: zero-copy input, view

**载荷所有者 / payload owner**:
The FastDB `Payload` object that owns a payload's memory; releasing a hold or ending a borrowed call invalidates it and its checked views first.
_Avoid_: 所有者 alone, FastDB owner

**属主 / pool owner**:
The process whose allocator owns a shared-memory pool; in the single-owner release design (单一属主释放) only it changes its allocator.
_Avoid_: 所有者

**buddy 池 / buddy pool**:
The shared-memory segments carved by the buddy allocator for ordinary payloads.
_Avoid_: SHM pool (for the buddy part alone)

**独占段 / dedicated segment**:
A shared-memory mapping made for one payload that does not fit the buddy pool.
_Avoid_: 专用段, large segment

**文件溢出 / file spill**:
A file-backed buffer used when shared memory is unavailable or over budget.
_Avoid_: disk cache, swap

**预算 / budget**:
A finite allowance of bytes or time that one scope may consume, such as the bytes owned by one role domain or the wait of one call.
_Avoid_: quota; limit (for a budget)

**内存预算 / memory budget**:
`M`, the byte limit for one role domain’s accounted memory, including created SHM backing, in-memory reassembly and payload buffers owned by C-Two. It bounds those charges independently of process RSS.
_Avoid_: SHM backing budget or payload buffer budget for the whole domain

**文件溢出预算 / file spill budget**:
`F`, the byte limit on one role domain’s temporary file-backed reassembly.
_Avoid_: disk quota, file cache

**在途调用上限 / outstanding-call limit**:
`N`, the number of concurrent business calls or forwards one role domain can admit. A call holds its slot through its real terminal, even after its caller stops waiting.
_Avoid_: worker limit, deadline-bounded call limit

**释放 / release**:
Ending a lease, an allocation or a hold. Across processes it travels as a release record on the physical connection; a local release does not mean the pool owner has reclaimed the allocation.
_Avoid_: free (for a lease), close, 归还

**截止时间 / deadline**:
The absolute end of one bounded operation, such as a connect, a call, a Host start or a shutdown; every wait inside the operation shares it.
_Avoid_: 期限

**超时 / timeout**:
A configured or caller-passed duration after which something expires, such as `timeout=` or `startup_timeout`; a bounded operation computes its deadline from it.
_Avoid_: 期限

### Project

**维护者 / maintainer**:
The people who decide C-Two's direction; the backlog, designs and ADRs record their decisions and approvals.
_Avoid_: 用户 and 开发者 for a maintainer (both name the people and applications that use C-Two)

**部署方 / deployer**:
The people or systems that run a C-Two deployment's relays and Hosts. They choose route names, resolve route conflicts and force unreachable relays to leave the mesh.
_Avoid_: operator, 运维方
