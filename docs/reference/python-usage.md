# Python SDK usage

This guide describes C-Two 0.12.0 / c3 0.8.0 Python SDK usage, including CRM authoring, calls, server streams, portable FastDB 0.3.0 payloads, publish/subscribe topics and Runtime ownership.

English · [简体中文](python-usage.zh-CN.md)

The [0.12.0 release notes](../releases/0.12.0.md) describe migration from 0.11.0, including resource-owned publish/subscribe topics, IPC 17, C/FFI ABI 9, FastDB 0.3.0 (`BuildPlan` direct-SHM execution and zero-copy `ExternalBytes` decoding), and `Registration` return values from `register()`. CRM contracts expose stateful resources over same-process calls, local IPC and HTTP relay; portable Python payloads use the optional FastDB 0.3.0 extra. For installation and a runnable introduction, see the [quickstart](../../README.md#quickstart).

## Portable payloads (FastDB)

Use an explicit `@cc.transfer(...)` binding for portable FastDB data. Python methods and topics with a payload but no explicit binding default to Python-only pickle. Deserializing untrusted pickle bytes can execute arbitrary code in the receiving process: the Host for method inputs, the caller for outputs, and the subscriber for topics. Use pickle only between fully trusted Python peers. Never expose a CRM that accepts pickle inputs to callers you do not fully trust. On successful relay registration, the Python SDK warns when the CRM has any pickle input methods.

Methods that must move structured data across language boundaries bind an explicit FastDB specification. FastDB Core owns the nested payload semantics — validation, canonical identity, binary layout, builders, views, invalidation, and payload-only codegen — while C-Two owns the outer contract, routing, transport, and lifetimes:

```python
import json

import c_two as cc
from fastdb4py.payload import BuildPolicy, Builder, CompiledSpec, Payload

VALUE_SPEC = {
    "schema": "fastdb.payload.v1",
    "profile": "record.v1",
    "entries": [
        {"id": "value", "cardinality": "one",
         "type": {"kind": "u8", "nullable": False}},
    ],
    "components": [],
}


@cc.crm(namespace='demo.payload', version='0.1.0')
class Echo:
    @cc.transfer(input=VALUE_SPEC, output=VALUE_SPEC)
    def echo(self, payload: Payload) -> Payload: ...


def build_value(value: int) -> Payload:
    spec = CompiledSpec.compile(json.dumps(VALUE_SPEC).encode())
    builder = Builder.create(spec)
    builder.entry_begin(0, 1).value_u8(value)
    plan = builder.freeze()
    builder.close()
    try:
        return plan.execute(BuildPolicy.ALLOW_STAGING).payload
    finally:
        plan.close()
        spec.close()


class EchoResource:
    def echo(self, payload: Payload) -> Payload:
        return payload


cc.register(Echo, EchoResource(), name='echo')
source = build_value(7)
try:
    # Passing cc.server_address() routes through local IPC; omitting address uses same-process direct dispatch.
    with cc.connect(Echo, name='echo', address=cc.server_address()) as echo:
        result = echo.echo(source)
        result.close()
finally:
    source.close()
    cc.unregister('echo')
    cc.shutdown()
```

A portable method carries zero or one `Payload` envelope in each direction; C-Two embeds each nested specification as an opaque JSON value and never reinterprets it. On the send side (client requests, unary returns, `@cc.stream` yields, and `Publisher.publish(...)`), you may pass either a built `Payload` or a frozen `fastdb4py.payload.BuildPlan` (resource methods may annotate their return as `BuildPlan`, `Payload | BuildPlan`, or `Iterator[BuildPlan]`). Over IPC SHM, direct-build-eligible `BuildPlan` values execute straight into C-Two's `WritableSlab` shared-memory buffer with zero intermediate staging copies. Methods without an explicit binding can still use ordinary Python values for Python-scoped prototyping, but portable descriptor export and codegen diagnose and reject them.

Over IPC or relay HTTP, `cc.hold(echo.echo)(source)` retains the decoded response as `HeldResult`, which owns a local copy: the transport memory was released right after the copy, so holding never keeps the server's shared memory. Explicit `release()` runs FastDB invalidation once, then frees the local copy; invalidation does not replay and the value stays inaccessible afterwards. Release an additional exported memoryview before retrying an export rejection, which occurs before invalidation. On the same-process direct path (omitting `address` in the registering Runtime), `cc.hold()` returns `HeldResult(result)` wrapping the resource's original Python object without transport copying, FastDB invalidation, or `holds` accounting. Manually constructed `HeldResult(release_cb=...)` callbacks still run once. Use `with cc.hold(method)(args) as held` for normal scopes and materialize values that must outlive them.

`cc.observe.memory_stats()['holds']` counts transport-decoded local copies: `active_holds`, `total_held_bytes` (logical bytes, not SHM capacity), `oldest_hold_seconds` and `by_direction`. See [memory policy](memory-policy.md#statistics-and-payload-lifetime) for the role domains’ memory and file spill cells and their accounting limits.

## Remote connections and deadlines

Use the resource process's `cc.server_address()` value for direct IPC. Direct IPC works without a relay. For discovery by route name, set `cc.set_relay_anchor(...)` before registration or connection and run `c4 relay` separately. Calls in the registering process prefer same-process dispatch when no explicit address is supplied.

```python
source = build_value(7)
try:
    # Replace the address with the resource process's cc.server_address().
    with cc.connect(Echo, name='echo', address='ipc://resource-process', timeout=1.0) as echo:
        reply = cc.with_call_options(echo, timeout=5.0).echo(source)
        reply.close()
finally:
    source.close()
```

Connection `timeout` is one budget in seconds across pool waiting, OS connection, handshake, current route lookup and relay acquisition. Omission or `None` adds no caller deadline; zero expires immediately. A timeout replaces the fixed five-second guards for the OS connection and the handshake, and the namespace gate or pipe wait also runs until it; without one, those guards remain. Negative and non-finite values are rejected. Expiration raises `CallDeadlineExceeded` with `operation=connect`, `transport_phase=pre_dispatch` and the failed `stage`; no resource method has run.

HTTP route resolution and probing each use a 30-second guard when `timeout` is omitted or `None`. An explicit finite `timeout` governs both HTTP stages, including response bodies. A relay with a shorter configured control timeout can return HTTP `502` before the client deadline expires. [Connection configuration](configuration.md#connection-deadlines)

Business-call waiting and call metadata are independent of connection acquisition. `cc.with_call_options(proxy, *, timeout=_UNSET, metadata=_UNSET)` returns a reusable view of an existing connection without adding arguments to resource methods: omitting either keyword keeps the parent view's value, `timeout=...` resets the timeout to the transport default (`Inherit`) while keeping metadata, `timeout=None` selects unlimited waiting, `metadata=None` clears metadata, and `metadata=Mapping[str, str]` overlay-merges onto a shallow copy of the parent metadata and validates `CallMetadata` limits. A call deadline can end caller waiting after dispatch: the dispatched call keeps its `max_outstanding_calls` slot until its real terminal, whereas the request's outgoing storage and any IPC SHM loan can be released earlier once the transport has written or copied the request. Expiry does not cancel a running resource method or start a replay. Direct IPC and relay HTTP wait indefinitely by default. Same-process synchronous calls accept inherited or unlimited waiting. See [configuration](configuration.md#call-deadlines-and-admission) for defaults and outstanding-call limits.

A connection follows its route name. When C-Two already knows that the registration it served is gone, because the server process ended or an earlier call was refused before dispatch for a missing, removed or closed route or another contract, the next call acquires the route again by name within its own deadline and goes to the current registration: direct IPC returns to the same address, a relay-aware connection resolves through its relay anchor and may change between local IPC and the relay, and an explicit relay connection stays on HTTP. A call that learns of the change only from its own refusal fails before dispatch and is safe to retry; the next call follows. A same-process connection does the same once its registration is unregistered: the next call goes to a new local registration of the name, or through the relay to a remote one, while calls go straight to the resource as long as the registration stays. The process that serves the name keeps its state continuous; use a different name when callers must notice a different state. Identity and protocol refusals do not start a new acquisition.

Unix processes sharing an IPC domain use the same configured root (`cc.endpoint.set_local_endpoint(root=...)` or `C2_IPC_ROOT`). The application provisions custom roots; `0755` is accepted with verified ownership and protection from other-user mutation. The default is `0700`, and sockets are `0600`. Windows uses TokenUser-scoped Named Pipes across logons and rejects Unix root overrides. Native connections require the same user and a server integrity of at least Medium; cross-session payloads automatically avoid inaccessible Local mappings. The current source uses IPC 18 with the permanent fixed preamble introduced in 0.10.0. Upgrade communicating IPC peers together. The published 0.12.0 uses IPC 17. Different versions that both implement the fixed preamble raise `CoreError` with `category='protocol_version_mismatch'` and nonzero `local_protocol_version` / `peer_protocol_version` (`None` on every other error); mixing with 0.9.x still yields a generic connection/protocol failure. See the [handshake spec](ipc-handshake.md). See [endpoint configuration](configuration.md#local-endpoint-directories) and [lifecycle management](local-endpoint-lifecycle.md).

## Keyed unary calls and outcomes

Use `cc.with_call_id(proxy.step, call_id)(*args, **kwargs)` to submit a unary call with a call ID. Choose a fresh ID for each logical operation on a route. A call ID is a string of 1–128 ASCII characters from `[A-Za-z0-9_-]` and can be used across physical connections and client processes. A repeated submission with the same method and encoded-input SHA-256 digest attaches to or replays the matching record in the current registration. Conflicting methods or digests raise `cc.error.CallIdConflict` (721).

`cc.query_call(proxy, call_id, *, timeout=...)` returns a read-only `cc.CallOutcome` snapshot without waiting for the resource to finish or taking a business call slot. It inherits both `timeout` and `metadata` from `proxy`; pass `timeout` to override the deadline in seconds, or pass `None` for an unlimited client deadline.

| Field | Meaning |
| --- | --- |
| `status` | `in_flight` includes calls still receiving input or awaiting resource entry. `succeeded` and `failed` report a settled outcome. `unknown` means the current registration has no matching record. |
| `method_name` | Method associated with a known call ID, or `None`. |
| `result_available`, `result_unavailable_reason` | Whether a successful response can be recovered, and, for an unavailable successful response, `'not_retained'` or `'evicted'`. Otherwise the reason is `None`. |
| `error_code`, `error_details_available` | Integer error code for a failed call, or `None`, and whether the full error is available for recovery. |

`cc.recover_call(proxy.step, call_id)()` takes no method arguments. It attaches to a pending or executing call, or replays the recorded response or error. Recovery for an unknown call ID raises `CallOutcomeUnknown` (723) without invoking the resource. A known successful call whose response is unavailable raises `CallResultUnavailable` (722). If only the code of a failed call remains, recovery raises that code with `details_evicted='true'`. An attached recovery uses a unary call slot while it waits. [Errors](errors.md#call-outcome-errors)

`cc.hold` can wrap either keyed operation or be applied to the bound method first. Use `cc.hold(cc.with_call_id(proxy.step, call_id))(*args)` or `cc.with_call_id(cc.hold(proxy.step), call_id)(*args)` for submission, and `cc.hold(cc.recover_call(proxy.step, call_id))()` or `cc.recover_call(cc.hold(proxy.step), call_id)()` for recovery. Each returns a `HeldResult` for the local response copy. Combining submission and recovery on the same callable raises `TypeError`. Both keyed wrappers require a bound unary CRM method and reject server streams and topics, which still support `cc.hold` on its own.

Outcome operations on a same-process proxy for a registered route use that Runtime's local IPC encoding path and the same Host call outcome table as remote clients. Unkeyed same-process calls still pass Python objects directly. A manually constructed `thread_local` proxy without a registered Runtime route fails outcome operations before dispatch.

When a keyed call raises a `cc.error.CCBaseError` with `transport_phase == 'dispatch_uncertain'`, read its call ID from the read-only `err.call_id`. For at-most-once execution, submit each call ID once and use query or recovery after dispatch uncertainty. A record can disappear after eviction, unregistration or Host restart. Repeating submission on a miss can execute the call again. Resolve `unknown` or 723 against persistent application state before deciding whether to start another operation. [Call outcome lifecycle](runtime-lifecycle.md#keyed-unary-call-lifecycle)

## Call metadata, admission hooks, and call context

C-Two propagates bounded string `metadata` across `thread_local`, direct IPC and `c4 relay` HTTP for unary calls, holds, keyed calls, recoveries, outcome queries, server streams and topic subscriptions ([ADR 0007](../decisions/0007-call-metadata-and-admission-hooks.md)). `CallMetadata` is a single-value mapping bounded to at most 64 entries and 16,384 cumulative `key + value` bytes: keys are 1–64 lowercase ASCII bytes from `[a-z0-9_.-]`, and values are 0–4,096 printable ASCII bytes (`0x20..=0x7E`) with no leading or trailing spaces.

Configure one Host-level admission hook before the server role freezes via `cc.set_server(admission_hook=hook)` or `runtime.set_server(admission_hook=hook)` (pass `None` before freeze to clear it; after freeze, passing the exact same callable object `is` succeeds idempotently while any other change raises `CoreError` with `lifecycle_kind='config_frozen'`). The hook receives a read-only `cc.AdmissionContext` (`route_name`, `crm_ns`, `crm_name`, `crm_ver`, `target`, `access`, `operation`, `transport`, `call_id`, `metadata`) and returns `None` or `cc.AdmissionDecision.allow(extension=...)` to admit, or `cc.AdmissionDecision.deny(message, details=...)` to refuse before dispatch with `cc.error.AdmissionDenied` (724, `transport_phase='pre_dispatch'`). Any uncaught exception (including a downstream `AdmissionDenied`) or unrecognized return value fails closed to `AdmissionDenied` (`message='admission hook failed'`, `details={'reason': 'hook_error'}`). Do not synchronously call or query the same Host from inside its admission hook. Because `KeyedUnary` deduplication digests exclude `metadata` so callers can refresh tokens across retries, check `call_id` ownership inside the hook for `KeyedUnary`, `Recover` and `QueryOutcome` when cross-principal isolation is required.

```python
def admit(ctx: cc.AdmissionContext) -> cc.AdmissionDecision:
    token = ctx.metadata.get('x-token')
    if token != 'secret':
        return cc.AdmissionDecision.deny('invalid token', details={'policy': 'token'})
    return cc.AdmissionDecision.allow(extension={'principal': 'alice'})

cc.set_server(admission_hook=admit)
```

Inside an executing unary method or `@cc.stream` generator (including setup, each `next()` and cleanup), `cc.current_call_context()` returns the read-only `cc.CallContext` (`route_name`, `target`, `operation`, `call_id`, `metadata`, `extension`), or `None` outside a call. On `KeyedUnary` deduplication hits, `Recover`, `QueryOutcome` and `Subscribe`, any hook `extension` is dropped rather than stored. Nested same-process calls always bind their own `CallContext` (shadowing any outer context even when the inner call has empty metadata and no hook). `Runtime.shutdown()` preserves `admission_hook` across clean session rotation. [Admission errors](errors.md#admission-errors)

## Low-level server bridge

`c_two.transport.Server` is a bridge bound to one native `RuntimeSession`. Applications normally use the module-level `cc.register()` / `cc.shutdown()` or an explicit `cc.Runtime()` instance. Low-level hosts can obtain a bridge from their explicitly configured session:

```python
from c_two._native import RuntimeSession

session = RuntimeSession(server_id='local-host', use_process_relay_anchor=False)
server = session.ensure_server_bridge()
```

`Server(runtime_session, ...)` uses the given session’s Host settings, including server identity, capacity and relay configuration. Registration, unregister and shutdown use that session. Configure independent sessions explicitly. `start()` takes no timeout argument. `shutdown(timeout=...)` observes the Core shutdown receipt. Call `shutdown()` when finished with the Host.

## Payload lifetimes

On remote transports, C-Two copies an incoming SHM or reassembled frame once into a warm-recycled local buffer and releases the transport loan immediately (ADR 0001), then opens the FastDB `Payload` directly over that local buffer via `Payload.open_external` / `ExternalBytes` without a second decode copy. Over remote transports, `cc.hold()` is a lifetime contract that retains the response's local copy together with the payload owner and guarantees that release invalidates the payload owner and its checked views *before* freeing or recycling the local copy (on the same-process direct path, `cc.hold()` wraps the original Python object in `HeldResult(result)` without transport copies or FastDB invalidation).

```python
with cc.connect(Echo, name='echo', address=cc.server_address()) as echo:
    with cc.hold(echo.echo)(source) as held:
        payload = held.value                    # FastDB Payload owner; checked views stay valid
        ...
# leaving the block (or held.release()) invalidates the payload owner and checked views, then frees the local copy
```

Release is layered: explicit `.release()`, the `with` context manager, and a `__del__` fallback that warns if you forget both. `cc.observe.memory_stats()["holds"]` reports active holds for monitoring.

`held.unsafe_buffer` exposes the retained raw wire buffer as a `memoryview` escape hatch. Raw NumPy arrays or pointers derived from it bypass FastDB's payload owner and checked views and **cannot be revoked mechanically** — materialize values through FastDB before storing them beyond the hold scope.

On the server side, portable inputs are owned by default. Registering with `cc.register(..., input_lifetime={...: 'borrowed'})` opts specific methods into call-scoped borrowed inputs: the request lease is already released before the resource method runs. When the method returns or raises, C-Two invalidates the payload owner and its checked views, then frees the local input copy. Do not retain a borrowed payload or view after the method returns.

`cc.transfer` accepts only `input` and `output`. The former `buffer` keyword is removed, including `None` and `"view"`; passing it raises `TypeError`. Remove that keyword and select borrowed inputs through registration-level `input_lifetime`. The module-level `auto_transfer` follows the same rule.

## Server streams

A CRM method marked with `@cc.stream` returns zero or more items for one input. Annotate its return as `Iterator[T]` or `Generator[T, None, None]`, where `T` is one item; `@cc.transfer(output=...)` describes the encoding of one item, as it does for a unary return. `@cc.stream` combines with `@cc.read`, `@cc.write` and `@cc.transfer`. The resource implements the method as a generator, or returns an iterator:

```python
from collections.abc import Iterator

@cc.crm(namespace='science.sim', version='0.1.0')
class Simulation:
    @cc.stream
    @cc.transfer(input=PARAMETERS, output=STATE)
    def steps(self, parameters: Payload) -> Iterator[Payload]: ...

class BasinSimulation:
    def steps(self, parameters: Payload) -> Iterator[Payload]:
        model = initialize(parameters)
        try:
            while model.has_next():
                model.advance()
                yield model.export_owned_state()
        finally:
            model.finish()

cc.register(Simulation, BasinSimulation(), name='basin')

with cc.connect(Simulation, name='basin', address='ipc://resource-process') as sim:
    results = sim.steps(parameters)
    with results:
        for state in results:
            consume(state)
    outcome = results.close()
```

Each `next()` of the generator runs as one resource step: it holds the route permit and the GIL only while it runs, over IPC also an execution worker, and nothing between items. The stream copies the context once when it starts, and creating the generator, every `next()` and its `close()` all run in that one context, so `contextvars` and `decimal` contexts set inside the generator stay with it across workers and do not leak into them. Over IPC each item is encoded inside its step, so the generator may reuse or change an object after yielding it; within the process the consumer receives the yielded object itself. For transport-decoded calls registered with `cc.register(..., input_lifetime={'steps': 'borrowed'})`, the borrowed input stays valid until the generator has been closed, then is invalidated and released (same-process direct calls pass the caller's object directly without borrowed-input invalidation).

A call returns a `cc.Stream`, an iterator of decoded items. Leaving a `with` block or dropping the stream cancels it without waiting. `close(timeout=30.0)` cancels the stream if it is still running and then waits for the original call to finish: `None` waits without bound and `0` observes once. It returns a dict with `completed`, `error` and `complete_items`; while `completed` is false, the cleanup is still running and a later `close()` can observe it. `error` is the exception the stream ended with, or `None` after a natural end; a stream that the server or a relay ended reports `CallCancelled` naming shutdown, unregistration or relay shutdown. Over IPC or relay HTTP, `cc.hold(sim.steps)(parameters)` returns a stream of `HeldResult` items, each keeping its own local copy until released; several holds may coexist, and when they fill the client domain memory budget the next item waits until one is released (on the same-process direct path, each item is wrapped in `HeldResult(item)` without transport copies or `holds` accounting). A call deadline from `cc.with_call_options` covers the whole iteration and is not reset for each item; its expiry ends only the caller's wait. Every stream holds one `max_outstanding_calls` slot until its real terminal.

Within the registering process, a stream passes the yielded objects themselves, without encoding, and steps under the route's own concurrency limits; a finite call deadline is refused before dispatch. Over IPC, Python and Rust resources and clients stream to each other, and through a relay they stream over HTTP with the same `cc.Stream`, `close` and hold behavior; there a resource can run ahead of a consumer that stops reading by as many items as the HTTP and TCP buffers hold, which for small items can be thousands. [Runtime lifecycle](runtime-lifecycle.md#execution-admission) describes steps, cancellation and shutdown.

## Publish-subscribe topics

A topic is a third connection primitive, orthogonal to unary calls and server streams: the resource publishes immutable frames, and any number of local and remote subscribers receive them ([ADR 0005](../decisions/0005-publish-subscribe.md)). Declare it on the CRM contract with `@cc.topic` — zero parameters, no `@cc.read`/`@cc.write`/`@cc.stream` access, one return annotation describing the published value, and no resource-side implementation. `@cc.transfer(output=...)` selects a portable FastDB binding; any other annotation travels as Python-private pickle between Python peers only and is refused by portable descriptor export.

```python
@cc.crm(namespace='demo.telemetry', version='0.1.0')
class Telemetry:
    @cc.read
    def device_name(self) -> str: ...

    @cc.topic
    def state(self) -> dict: ...

    @cc.topic
    def heartbeat(self) -> int: ...


class TelemetryImpl:
    def device_name(self) -> str:
        return 'sensor-1'
```

`cc.register(...)` (and `runtime.register(...)`) returns a `Registration` instead of a `str`. The Runtime keeps the registration alive; dropping or garbage-collecting the handle never unregisters the route — that remains `cc.unregister(name)`. The handle exposes `registration.name` (the route name), `registration.is_closed`, `registration.active_subscribers` and `registration.publisher(topic)`, whose returned `Publisher` is bound to that one registration: after the registration ends, `publish()` raises `ResourceClosed` (707) and never writes to a later registration of the same name. `Publisher.publish(value)` returns the frame's monotonic registration-scoped `seq` and never blocks on a slow subscriber; it also exposes `topic_name`, `is_closed` and `head_seq`. Registration accepts two topic options, both validated against the contract's declared topics: `topic_capacity={'state': 4}` sets each topic's history ring depth (default `1`, at most 65,536; the newest published frame is always retained), and `initial_topics={'state': {...}}` publishes initial frames atomically before the route opens, with the same publish logic — a serialization or capacity failure rolls the whole registration back and leaves the route unopened.

```python
registration = cc.register(
    Telemetry, TelemetryImpl(), name='telemetry',
    topic_capacity={'state': 4, 'heartbeat': 8},
    initial_topics={'state': {'online': True, 'voltage': 3.3}},
)
state_pub = registration.publisher('state')
state_pub.publish({'online': True, 'voltage': 3.1})  # returns the frame's seq
```

Clients subscribe by calling the topic member on a connected CRM instance, or with `proxy.subscribe(topic, ...)`. Both take `start` (`'latest'`, the default: the first delivery is the retained newest frame, including an initial frame; or `'next'`: only frames published after attach) and `on_lag` (`'skip'`, the default: jump to the newest available frame; or `'error'`: terminate with `SubscriptionLagged`). They return a `Subscription` whose iteration yields immutable `Delivery(value, seq, dropped)` records; `dropped` counts the frames skipped before this one under `skip`. A subscription spans at most one registration: unregistering the route or stopping the Host ends it with `CallCancelled` (718) naming the cause, and the next `subscribe()` follows the current registration. `subscription.start_seq` reports the READY sequence; `cancel()` submits cancellation without blocking; `close(timeout=30.0)` cancels and observes the real terminal, returning a `TopicCloseReceipt` (`completed`, `error`, `complete_items`) — the same shape as a stream's. `cc.with_call_options(...)` views carry the subscription policy, and a finite timeout is refused for same-process subscriptions. `cc.hold(telemetry.state)()` yields `Delivery[HeldResult[T]]`: each `.value` owns a retained local copy that stays valid after the subscription closes and is released by its owner.

```python
telemetry = cc.connect(Telemetry, name='telemetry')
latest = telemetry.state()                          # start='latest', on_lag='skip'
following = cc.with_call_options(telemetry).heartbeat(start='next')
delivery = next(latest)                             # Delivery(value, seq, dropped)
state_pub.publish({'online': True, 'voltage': 3.0})
beats = [next(following).value for _ in range(3)]
latest.close(timeout=5.0)
following.close(timeout=5.0)
cc.close(telemetry)
```

On the same-process path a publish takes an immutable snapshot of a mutable Python object, so the publisher's later mutation or one reader's release cannot affect other readers. Over direct IPC the frame travels through one sealed shared-memory block lent per subscriber; through a relay it travels over the relay's topic HTTP forwarding. A subscription holds one `max_outstanding_calls` slot of its role domain for its whole life under the internal `N − 1` guard, takes no route concurrency permit and no execution worker, and does not count against a method's `max_pending`. `publish()` that cannot fit a new frame in the topic's budget fails immediately with `CallCapacityExceeded` (717), keeping the previous frame and consuming no `seq` — topic history never spills to disk. Client-side subscribers also reserve each received frame directly from `client.M` and never use `client.F` (`file_spill_budget_bytes`); only a relay's topic hub spills frames to `relay.F` ([memory policy](memory-policy.md#lazy-allocation-and-transport-fallback)). A runnable end-to-end example is [pubsub.py](../../examples/python/pubsub.py); the wire rules are in the [handshake spec](ipc-handshake.md#topic-subscriptions) and the [error semantics](errors.md#semantic-error-wire-and-sdk-projection).

## Resident simulation pattern

CRM methods default to `@cc.write`. Under `ConcurrencyConfig(mode='read_parallel', max_workers=...)`, writes execute exclusively while concurrent reads share up to `max_workers` permits (still serialized around queued writes). For long-running stateful simulations that must remain responsive to state inspection, parameter interventions and live subscribers while advancing, do not block inside a single long-lived `@cc.write` step call. Instead:

- Run the simulation's time-stepping loop in a background thread owned by the resource, synchronizing internal state updates at step boundaries.
- Register the route with `ConcurrencyConfig(mode='read_parallel', max_workers=...)` so concurrent observers do not serialize behind one another.
- Keep contract methods short: expose `@cc.read` for snapshot queries, `@cc.write` for queueing interventions into the stepping loop, and `@cc.stream` combined with `@cc.read` for pushing published state frames. Ensure each stream `next()` step finishes promptly on its own or exits via an application-side signal before `unregister()` / `shutdown()` — Core drains any currently executing stream step before Python invokes `@cc.on_shutdown`, so `@cc.on_shutdown` performs final cleanup rather than waking an indefinitely blocked step.
- For what-if branching from live state, clone the resource state in application code, register the temporary branch under a new route name with `register()`, and call `unregister()` once the branch finishes; active streams and concurrent calls on the primary route continue unaffected.

See [resident_simulation.py](../../examples/python/resident_simulation.py) for a complete runnable example covering background stepping, live streaming, interventions, dynamic branch registration and clean shutdown.

### Deployment layering for web frontends

`c4 relay` is an internal routing fabric for C-Two peers, not a public browser-facing API; web browsers run inside a sandbox that cannot use local IPC or host a relay. When a web UI needs to inspect, steer or subscribe to a resident resource, place a Python backend gateway (BFF) on the application tier that connects to resources with standard `cc.connect(...)` over direct IPC or `c4 relay`, and expose HTTP or WebSocket endpoints from that gateway to browsers.

## Entry points

### Python SDK

The `c_two` root holds only the everyday API: contract decorators (`crm`, `read`, `write`, `stream`, `topic`, `transfer`, `on_shutdown`), `Stream` / `StreamCloseReceipt`, `Registration` / `Publisher` / `Subscription` / `Delivery` / `TopicCloseReceipt`, `hold` / `HeldResult`, register / connect / close / unregister / serve / shutdown, `server_address`, `with_call_options`, `with_call_id` / `recover_call` / `query_call` / `CallOutcome`, `AdmissionContext` / `AdmissionDecision` / `CallContext` / `current_call_context`, setters, `Runtime`, `ConcurrencyConfig` and `error`. Endpoint maintenance, diagnostics and contract tooling live in `c_two.endpoint`, `c_two.observe` and `c_two.contract`; the Rust SDK uses the same three modules under `c_two::`. Do not add root names, aliases or second spellings for these capabilities; option values such as concurrency modes and input lifetimes are string literals.

Applications start with `import c_two as cc`. Import the specialized modules when needed:

```python
from c_two import endpoint, observe, contract
```

Rust users import the user-facing package as `c_two`, not by a Core or transport crate name:

```rust
use c_two::{Connect, ContractRelease, Runtime};
use fastdb::Payload;
```

Generated Rust modules may use the hidden `c_two::generated` seam. Ordinary application code must not assemble `c2-ipc`, `c2-http`, `c2-server`, `SyncClient`, or route bindings directly.

Contract export does not select a Runtime. Concurrency modes are `'parallel'`, `'exclusive'`, and `'read_parallel'`; registration input lifetimes are `'materialized'` and `'borrowed'`.

- Authoring: `@cc.crm`, `@cc.read`, `@cc.write`, `@cc.stream`, `@cc.topic`, `@cc.on_shutdown`, `@cc.transfer`, `cc.hold`, `cc.HeldResult`, `cc.Stream`, `cc.StreamCloseReceipt`, `cc.Registration`, `cc.Publisher`, `cc.Subscription`, `cc.Delivery`, `cc.TopicCloseReceipt`
- Calls and admission: `cc.with_call_options` (reusable per-view `timeout` and `metadata`), `cc.with_call_id`, `cc.recover_call`, `cc.query_call`, `cc.CallOutcome`, `cc.AdmissionContext`, `cc.AdmissionDecision`, `cc.CallContext` and `cc.current_call_context`. [Keyed unary calls and outcomes](#keyed-unary-calls-and-outcomes), [call metadata and admission hooks](#call-metadata-admission-hooks-and-call-context)
- Runtime: `cc.Runtime(inherit_env=...)`, whose read-only `inherit_env` property and instance methods include `set_local_endpoint`, `set_server`, `set_client`, `set_relay_anchor`, `register`, `connect`, `unregister`, `start`, `server_id`, `server_address`, `server_credential`, `local_endpoint_context`, `shutdown`, `connection_events`, `lifecycle_snapshot`, `shutdown_outcome`, `memory_stats` and `call_execution_snapshot`
- Default Runtime: `cc.register`, `cc.connect`, `cc.unregister`, `cc.serve`, `cc.shutdown`, `cc.server_address`, `cc.endpoint.server_credential`, `cc.endpoint.server_id`, `cc.set_server`, `cc.set_client`, `cc.set_relay_anchor`, `cc.endpoint.set_local_endpoint`; `cc.close(proxy)` follows the proxy's own connection
- Contracts: `cc.contract.export_descriptor`, `cc.contract.release_ref`, `cc.contract.compile_artifacts`, `cc.contract.diagnostics`
- Endpoint maintenance: `cc.endpoint.inspect_endpoint`, `cc.endpoint.reap_endpoint`, `cc.endpoint.sweep_endpoints`, `cc.endpoint.local_endpoint_context`, `cc.endpoint.LocalEndpointContext`, `cc.endpoint.EndpointCredential` (immutable native value; explicit JSON import/export)
- Connection observations: `cc.observe.connection_observation`, `cc.observe.connection_events`, `cc.observe.ConnectionObservation`, `cc.observe.ConnectionClosed`, `cc.observe.ConnectionEvent`, `cc.observe.ConnectionEvents`, `cc.observe.ConnectionEventsLagged`
- Errors: `cc.error.ErrorCode`, `cc.error.CoreError` (structured local/Core errors with read-only `semantic`), `cc.error.CCError` (semantic errors with `side` and `stage`, including `ResourceExecutionError`, `SerializationError` and the route/protocol subclasses), and common `cc.error.CCBaseError` (read-only `transport_phase`)
- Monitoring: `cc.observe.memory_stats`, `cc.observe.call_execution_snapshot`, `cc.observe.lifecycle_snapshot`, `cc.observe.shutdown_outcome` (read-only)

Use `cc.set_server(startup_timeout=...)` before registration to choose a native startup wait. Startup expiry has `CoreError.lifecycle_kind == 'startup_timeout'`, `startup_stage` and `timeout_seconds`; see [startup configuration and errors](configuration.md#server-startup-timeout).

After a listener reaches Ready, `cc.endpoint.server_credential() -> cc.endpoint.EndpointCredential | None` returns its native credential from the existing lifecycle watch without inspection or filesystem I/O. It returns `None` before start and after terminal shutdown; a snapshot is not proof of liveness or cleanup authority. See the [lifecycle guide](local-endpoint-lifecycle.md#exact-cleanup-and-bounded-sweeps).

`set_client` sets the outgoing role's capacity. `set_server` sets the incoming role's capacity and Host options. Each call updates only the fields it supplies. The second call keeps the memory and slot settings from the first, and the third clears the slot override so the environment or derived default applies.

```python
cc.set_client(memory_budget_bytes=128 * 1024**2, max_outstanding_calls=128)
cc.set_client(file_spill_budget_bytes=0)
cc.set_client(max_outstanding_calls=None)

memory = cc.observe.memory_stats()
calls = cc.observe.call_execution_snapshot()
print(memory["client"]["memory"], calls["server"]["used_operations"])
```

Read the snapshots before starting or connecting to see an inactive role: its byte and call counters are `None`, and observation leaves the role inactive. After a role freezes, an update with the same effective values succeeds. An effective change raises `CoreError.lifecycle_kind == 'config_frozen'`. [Role configuration](configuration.md#role-domains-and-sdk-configuration) · [Diagnostic fields](memory-policy.md#statistics-and-payload-lifetime)

The [lifecycle API guide](local-endpoint-lifecycle.md) specifies observation return values, timeout/end/lag behavior and error outcomes. Its [bind/connect section](local-endpoint-lifecycle.md#bind-and-connect-failures) documents the structured OS fields on public `cc.error.CoreError`. These observations do not prove process exit or authorize replay or cleanup.

### CRM contracts, clients and names

CRM contract classes are interfaces with `...` method bodies. `@cc.crm()` requires `namespace` and `version`; contract class names have no `I` prefix. Resource implementations are plain classes named for the domain, such as `NestedGrid` or `PostgresVectorLayer`; `{ContractName}Impl` is acceptable for generated code. Python-only data types exchanged between Python peers use descriptive domain names such as `GridAttribute`.

```python
@cc.crm(namespace='cc.demo', version='0.1.0')
class Grid:
    def some_method(self, arg: int) -> str:
        ...
```

Any code calling `cc.connect(CRMClass, name='...', address='...')` is a client. Its typed proxy matches the CRM contract and supports context-manager close:

```python
with cc.connect(Grid, name='grid', address='ipc://server') as grid:
    result = grid.some_method(1)
```

There is no separate `compo/` module, `@cc.runtime.connect` decorator, or `Component` type. Routing names are user-chosen strings passed to `cc.register(name=...)` and `cc.connect(name=...)`, distinct from the CRM `namespace`. Different CRM contracts, or different instances of one contract, can coexist under distinct names. For remote IPC and relay paths, the native runtime also matches the expected CRM tag and contract hashes derived from the client's CRM class.

### Default Runtime API pattern

Module-level registration, connection, configuration and shutdown delegate to the default Python Runtime. `cc.close(proxy)` follows the Runtime that created the proxy. `cc.Runtime()` creates an application-owned instance with the same register / connect / configure / shutdown methods and an empty-Host `start()`:

```python
import c_two as cc

# Server side
cc.set_relay_anchor('http://relay-host:8080')
cc.set_server(server_id='my_server', memory_budget_bytes=256 * 1024**2)
cc.register(Grid, grid_instance, name='grid')
cc.register(Network, net_instance, name='network')
cc.serve()

# Client side, same process: thread preference
grid = cc.connect(Grid, name='grid')
grid.some_method(arg)
cc.close(grid)

# Client side, direct IPC
cc.set_client(memory_budget_bytes=128 * 1024**2, max_outstanding_calls=128)
grid = cc.connect(Grid, name='grid', address='ipc://my_server')
grid.some_method(arg)
cc.close(grid)

# Client side, relay-based name resolution and routing
cc.set_relay_anchor('http://relay-host:8080')
grid = cc.connect(Grid, name='grid')
grid.some_method(arg)
cc.close(grid)

# Cleanup
cc.unregister('grid')
cc.shutdown()
```

### Independent Python Runtime instances

`cc.Runtime(inherit_env=...)` creates independent Python bindings over one native session. Its `set_*`, `register`, `connect`, `unregister` and `shutdown` methods have the module-level signatures. Module functions use a separate default Runtime. Each explicit instance starts with empty code overrides; by default (`inherit_env=True`), process environment and `.env` remain shared configuration sources, resolved by Core at the usual freeze points. Pass `cc.Runtime(inherit_env=False)` (readable via `runtime.inherit_env`) to isolate that instance from all C-Two environment variables and env files (`C2_*`, `C2_ENV_FILE`, `.env`) without mutating `os.environ`; only explicit instance setters and Core defaults apply, OS/process variables such as `HOME` or `TMPDIR` are unchanged, and `inherit_env=False` persists across completed `shutdown()` session swaps. Use instance setters when different Runtime instances need different settings. Independence means separate route, connection, observation and configuration ownership within one process.

`runtime.start()` starts a Host with no registered CRM and waits for native readiness and the existing IPC PING/PONG. A later `runtime.register()` uses that Host. Without an explicit address, `runtime.connect()` first searches this instance's local routes and, if not found locally, resolves the name through this instance's configured relay anchor; use `address=other.server_address()` and the same Unix endpoint context for a direct cross-instance IPC call without a relay. `cc.close(proxy)`, its context manager, `cc.hold()` and `cc.with_call_options()` follow the Runtime that created the proxy. Explicit instances have no `serve()` method or automatic signal/atexit cleanup; `cc.serve()` handles the module-level default Runtime.

Calling `runtime.shutdown(timeout=...)` starts the Core Runtime's single permanent retirement scope for that SDK session; module-level `cc.shutdown()` does the same for the default Runtime. This scope seals the Core client pool and closes admission for new registration, start and remote connection work. A pending observation keeps the old session and its slots; later Core completion alone does not replace them. Call SDK shutdown again to consume the completed receipt and perform the session handoff. A zero or short wait budget limits only this caller's observation and does not cancel the driver. If the deadline expires before retirement is handed off, shutdown raises `CoreError` with `lifecycle_kind='shutdown_wait_timeout'`, `details.stage` and `timeout_seconds`; this is not a pending receipt. `shutdown()` acquires the SDK instance lock first to call native `begin_shutdown(timeout_seconds=...)` (where Python numeric validation and retirement handoff begin), then releases the lock before calling `observe()` so the observation wait, shutdown error projection and shutdown hooks run outside the Python binding lock; after handoff begins, Native Host, Core and pool waits share one absolute deadline. Hooks run after session replacement; if replacement construction fails, the original slots and journal remain available.

Shutdown never fails a unary call already sent: calls in flight on other threads finish and receive their results, and shutdown reports `completed=False` while they run. A server stream that this Runtime serves is the exception: shutdown ends it between its steps, delivers the items already produced, runs its cleanup and ends it with `CallCancelled` naming shutdown, and shutdown completes only after that cleanup. A stream that this Runtime consumes as a client is not ended by its shutdown; close or drop it. A thread waiting without a call deadline on a stopped server keeps waiting, and Python waits for non-daemon threads before it exits; give such calls a deadline with `cc.with_call_options(timeout=...)`.

`cc.serve(shutdown_timeout=30.0)` rejects an invalid budget before serving, blocks until SIGINT or SIGTERM on Unix, SIGINT or SIGBREAK on Windows, or the native Host stops (for example, after a direct IPC shutdown request), then calls `shutdown(timeout=shutdown_timeout)` once and returns that outcome. A pending outcome means cleanup continues in the background; a later `cc.shutdown()` observes its completion. With `blocking=False`, it returns `None` immediately.

The deadline passed to remote `connect()` also bounds the SDK's final publication check. If that original deadline expires before publication, connect raises the corresponding deadline error and releases only its own logical client; it does not retry. An otherwise successful connection continues to reuse its pooled client normally. A `runtime_retired` lifecycle error has no I/O cause. HTTP-only use does not create an IPC pool, and shutdown does not promise that every HTTP keepalive socket has physically closed. The Rust low-level Host shutdown/restart lifecycle remains separate and restartable; this permanent retirement applies to the Python SDK Runtime scope.

The session rotates only with `completed=True`. The handoff atomically transfers both roles’ explicit overrides, including `server_id` and `startup_timeout`, and preserves the real usage reported in `retired` and `holds`. An existing `connection_events()` subscription observes its original session only; subscribe again for the new session. The return value is the closing session's result, and held payloads retain their own lifetime. An application owns any custom endpoint directory it creates; the Runtime does not remove that directory. The [preflight example](../../examples/python/independent_runtime.py) checks the shutdown outcome before deleting its newly created private directory.
