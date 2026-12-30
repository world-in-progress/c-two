# C-Two Roadmap

Status refreshed: 2026-12-30.

This page records the direction of C-Two's 0.x line: the current foundation, the published vs. current `main` baseline, and the exit criteria of product capabilities that are not yet built. Open work, its order, and its status live only in the [backlog](backlog.md), a Chinese working record.

The latest stable release is [C-Two 0.12.0](https://pypi.org/project/c-two/0.12.0/) with [c3 0.8.0](https://github.com/world-in-progress/c-two/releases/tag/c3-v0.8.0) (`f388cc14`; see [0.12.0 release notes](../releases/0.12.0.md)). The latest published pre-release is **`C-Two 0.13.0rc8` / `c3 0.9.0-rc.8` / `c4 0.9.0-rc.8` / `c-two-sdk 0.13.0-rc.8`** (`c39241ce`), and `main` stages the final pre-GA candidate **`C-Two 0.13.0rc9` / `c3 0.9.0-rc.9` / `c4 0.9.0-rc.9` / `c-two-sdk 0.13.0-rc.9`** (IPC 18, SHM 4, C/FFI ABI 10, relay mesh 12; FastDB pinned to `0.4.1`, native source `9323e79a5cc7cc2baa5c5306597d5d5f0f2f9057`, with `c-two[fastdb]` dropping runtime NumPy requirements); see [unreleased notes](../releases/unreleased.md). The Rust SDK, Core, and TypeScript bindings keep independent 0.1.0 versions, with no C-Two crates.io or npm publication yet.

Near-term milestones and exit criteria: **`0.13.0-rc.9`** is planned as the final feature and 0.x cleanup RC for `0.13.0`, graduating to **`0.13.0` GA** once downstream workloads and applications stabilize on `rc.9`. **`0.14.0+`** prioritizes the **Web / TypeScript SDK** (standalone runtime package, relay HTTP server-stream consumption, and browser frontend-backend / WebGPU resource interop). Execution order lives in the [backlog](backlog.md).

`docs/reference/` owns current behavior. [CI and release qualification](../reference/ci-cd.md) distinguishes source validation, candidate package validation, and official publication; each release retains its exact source and artifact receipts.

## Current Foundation

| Capability | State (`main` / `0.13.0-rc.9` candidate) |
| --- | --- |
| Resource-oriented runtime | CRM contracts, resource registration, typed proxies, route-scoped exact contract admission, direct IPC, HTTP relay, relay mesh, concurrency, shutdown, per-Runtime environment isolation (`inherit_env=False`), and lifecycle remain the public runtime model. |
| Contract release identity | Rust `c2-contract` validates and canonicalizes `c-two.contract.v2`, derives exact route-independent `ContractReleaseRef` values, verifies resolved descriptor bytes, and adds a route name only when deriving `ExpectedRouteContract`. |
| Portable payload contract | Methods declare zero or one input and zero or one output with `@cc.transfer(input=..., output=...)`; nested `fastdb.payload.v1` values are opaque to C-Two and compiled by FastDB `0.4.1` Core. |
| Artifact composition | Rust `c2-codegen` delegates nested specifications, preserves structured FastDB errors, verifies identity and hashes, deterministically composes C-Two plus FastDB artifacts (Rust, Python, TypeScript, and Java 17), and atomically publishes a complete new regular-file tree at an absent destination. |
| Shared runtime authority | Language-neutral `c2-core` is the single owner of route selection, client/host calls, retry classification, error normalization, payload lifetime ordering, and runtime lifecycle. Rust, Python, and Java are projections; Python retains only Python-specific authoring/invocation glue and its explicitly nonportable pickle and ordinary direct same-process paths. |
| Language projections | The user-facing Rust SDK is `c-two` / `c_two`; Python projects Core via PyO3 (published on PyPI); Java 17 SDK `c-two-sdk` projects Core via JNI (published on Maven Central); generated TypeScript runs against real Rust/Python hosts under Node via ABI 10 while browser runtime remains unverified. |
| Post-dispatch unary deduplication and recovery | Delivered on the `0.13.0` line ([ADR 0006](../decisions/0006-post-dispatch-outcome-and-dedup.md)): registration-scoped explicit call-ID submission, result recovery, and independent outcome queries across IPC 18, ABI 10, and `/_c2/calls/{keyed,recover,outcome}`, with codes 721–723 distinguishing conflict, unrecoverable result, and unknown outcome. |
| Call metadata and admission hooks | Implemented on `main` ([ADR 0007](../decisions/0007-call-metadata-and-admission-hooks.md)): bounded `CallMetadata` across same-process, IPC 18, and relay HTTP (`x-c2-meta-*`); Host-level admission hooks (`724 AdmissionDenied`) and read-only `current_call_context()`; unified `CallOptions` / `with_call_options` in Rust and Python, and `C2CallOptions` / `withCallOptions` in generated TypeScript. |
| Server streams and publish/subscribe topics | Server streams ([ADR 0003](../decisions/0003-server-streams.md)) and resource-owned 1-to-N topics ([ADR 0005](../decisions/0005-publish-subscribe.md)) are delivered: same-host sealed multi-loan SHM 4 fan-out, two-tier single-upstream relay fan-out (`topic-stream;version=2`), per-subscriber admission on shared topic hubs, four-language codegen (Rust, Python, TypeScript, Java 17), and cross-language E2E proof; generated TypeScript streams over direct IPC and relay-selected local IPC, with relay HTTP server-stream consumption still open. |
| Standalone `c4` Conduit and cross-NAT Mesh 12 | Implemented on `main` ([ADR 0008](../decisions/0008-relay-tls-http2-and-iroh-mesh.md)): relay and bridge runtime split into `c2-mesh` and standalone pure-Rust `c4` (zero FastDB dependencies, independent release channel and installers, `c3` narrowed to CLI tooling); loopback control vs. native TLS 1.3/HTTP2 business edge separation, authenticated `iroh 1.7.0` cross-NAT mesh with zero-knowledge `c4 bridge`, continuous `c4 relay --upstream` backoff supervision and `c4 bridge` connect/reject/disconnect audit logs, process instance-ID fast teardown, bounded streaming zstd and WAN H2/QUIC windows, `portmapper`, loopback `/_mesh` diagnostics, and configurable relay control timeouts (`--control-timeout-secs`). |
| Cross-language matrices and package closure | The exact 18-row Rust/Python direct/relay matrix, 12-row Node TypeScript proof, 3-OS zero-config Java 17 smoke, and 4-channel immutable `Release Candidate` pipeline (PyPI, `c3`, `c4`, Maven Central) are normal gates; release profiles enable fat LTO and symbol stripping to keep binaries and runtime footprint lean. |
| Local endpoint and memory policy | One OS-derived endpoint and physical connection observations share Core on Linux, macOS, and Windows x64/ARM64 (with Unix shared directory `flock` protecting active namespaces against Linux `systemd-tmpfiles --clean` parent-directory aging and truthful native I/O error propagation); single-owner release ([ADR 0001](../decisions/0001-single-owner-release.md)), lazy buddy, idle decay, and independent `client`/`server`/`relay` `(M, F, N)` budget domains are implemented; over IPC SHM, direct-build-eligible Python `BuildPlan` values write straight into `WritableSlab` when a suitable slab is acquired (small payloads, HTTP, and allocation fallbacks materialize), while receivers copy peer SHM and reassembled payloads once into local `RecycledBytes` before `RELEASE` and decode without an extra copy via FastDB `0.4.1` `ExternalBytes`. |
| Python-only prototype path | Ordinary Python methods without an explicit portable binding may still use pickle locally (with security diagnostics); portable descriptor export/codegen diagnoses and rejects them. |

The historical July 2026 local candidate (C-Two `bf6f5c95` + FastDB `7eb74734`) remains preserved strictly as historical evidence in the [closure report](../acceptance/2026-07-24-rust-sdk-portable-payload-local-release-candidate.md).

## Product Capabilities

These capabilities are not yet built; the [backlog](backlog.md) records their order. Do not bypass a gap in an owner repository such as FastDB with a C-Two-local payload implementation.

| Capability | Why it is needed | Exit criteria |
| --- | --- | --- |
| Web / TypeScript SDK and browser resource interop (`0.14.0+` priority target) | Browser frontends need direct interop with backend scientific-computing resources (including WebGPU GPU-buffer workflows); generated TypeScript currently embeds transport code and lacks relay HTTP server-stream consumption and a verified browser boundary. | Split a standalone `sdk/typescript` runtime package and relocate `c2-mem-ffi` so codegen emits only contract glue; add relay HTTP server-stream consumption; define and prove the browser runtime boundary (e.g., I/O-free Core compiled to wasm) and the declared Node/browser lifetime and transport matrix. |
| Official immutable Rust and TypeScript package distribution | Python (PyPI), Java (Maven Central), `c3`, and `c4` (GitHub Releases) use one coordinated immutable source-bound pipeline; official C-Two crates.io and npm distribution remain open. | Authorized Rust and TypeScript artifacts are immutable and fetchable; production manifests pin them and repeat clean-environment package, codegen, runtime, and interoperability gates without local registries or sibling paths. |
| Contract compatibility | Exact release matching is the safety floor; semver/range rules need stable official release content first. | Rust-owned rules reject ambiguity and ABI-incompatible matches and project identical behavior across SDKs. |
| Dry-run mechanism | Impact analysis depends on the delivered explicit metadata/admission boundary. | Dry-run semantics state what is evaluated, which side effects are forbidden, and how unsupported methods fail. |
| Async unary API | Async should extend one stable unary contract instead of creating a second protocol. | Supported SDKs provide async proxy/context-manager behavior over the same route, error, payload, and lifetime semantics. |
| Telemetry, backpressure, and adaptive memory lifecycle | Streaming amplifies cancellation and retention risks. | Rust owns bounded telemetry and policy for pools, dedicated segments, chunks, queues, and cancellation; SDKs remain thin facades. |
| Client and bidirectional streaming RPC | Server streams ([ADR 0003](../decisions/0003-server-streams.md)) are delivered; client and bidirectional streams remain open. | Stream identity, frames, ordering, cancellation, errors, backpressure, and resource release are specified and proven end to end. |
| Discovery and namespace governance | Relay mesh propagates live routes; broad search is an admin/governance concern. | A separate discovery surface returns candidate metadata while ordinary calls remain exact contract-scoped and never fall back to name-only admission. |

## Performance and Hardening Tracks

These tracks must not be smuggled into unrelated feature work or used to overstate current behavior:

| Track | Current limit | Closure |
| --- | --- | --- |
| Direct final backing and local relay inbound SHM | Python (`BuildPlan` → `WritableSlab` direct SHM when a suitable slab is acquired, plus copy-before-release into local `RecycledBytes` decoded without an extra copy via `ExternalBytes`) and Rust (same copy-before-release + `ExternalBytes` decode path) are delivered on FastDB `0.4.1`; Rust send-side direct `BuildPlan`, TypeScript zero-copy backing, and an SHM request-payload path replacing loopback HTTP copies from a local client into a local `c4 relay` remain open. | Public FastDB backing adapters report direct/staged behavior truthfully without post-build repacking on proven paths, and local client-to-relay SHM preserves the single-owner release contract. |
| Portable-payload benchmark | Delivered for Python direct IPC across the `1 KiB–1 GiB` single-frame ladder, `4 GiB` bounded-memory streamed migration, multi-subscriber fan-out, relay-measured subsets, and 1M-row Kostya comparison ([2026-11-22 report](../acceptance/2026-11-22-kb-to-gb-slab-benchmark.md)). | A reproducible benchmark records workload, environment, distributions, copy/direct/staged facts, and retained-owner behavior. |
| Artifact publication hardening | Publication is new-tree-only and not a power-loss or hostile-parent durability receipt. | A versioned prior-manifest/update protocol and platform-specific durable/no-follow publication pass fault and race tests. |

The [deferred-capabilities record](contract-release-deferred-capabilities.md) keeps the reasons, owners, and closure criteria of open contract-release items.

## References

- [Portable contracts and routing](../reference/contracts-and-routing.md#portable-contract-v2-and-artifact-composition): the current architecture contract.
- [Rust SDK](../../sdk/rust/README.md), [Java SDK](../../sdk/java/README.md), [c4 Conduit](../../conduit/README.md), and [development qualification](../reference/development.md).
- Historical July [local-candidate closure report](../acceptance/2026-07-24-rust-sdk-portable-payload-local-release-candidate.md).
- [Endgame architecture](endgame-architecture.md): the long-term C-Two/Toodle/domain boundary.
