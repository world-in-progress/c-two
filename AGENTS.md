# AGENTS.md

## 0.x Development Constraint

C-Two is in the 0.x line. Do not preserve backwards compatibility for incorrect, experimental, or superseded internal APIs unless the maintainer explicitly asks for a compatibility window. Prefer clean cuts over compatibility shims: remove obsolete code paths, retired wire representations, tests, docs, and stale SDK-side guidance in the same change when a mechanism changes or moves into Rust Core.

Breaking API/ABI or protocol changes require GitHub Actions validation of the exact implementation candidate across the applicable Linux, macOS, and Windows gates; wait for all required jobs to succeed and retain the source commit and run URL with the validation record. Keep source-validation, release-candidate, and official-publication evidence strictly separate: never substitute registry packages for a candidate artifact or treat documentation-only commits as package inputs.

## Project Overview

C-Two invokes stateful resources across processes and machines for distributed scientific computation: a plain domain-named resource implements a CRM contract, a Host serves it under a route name, and clients call it through a typed proxy over same-process calls, direct IPC, or a relay.

- Python imports `c_two as cc`; contracts use `@cc.crm(namespace=..., version=...)` with `...` method bodies, declare portable payloads via `@cc.transfer(input=..., output=...)`, retain local response copies via `cc.hold(...)`, and register routes returning a `Registration`.
- Rust applications import the `c_two` facade and leave hidden `c_two::generated` seams to generated code.
- CRM classes use plain names without an `I` prefix; resource implementations use domain names, with `{ContractName}Impl` allowed for generated code.

## Stateful RPC for scientific computation

C-Two resources hold state and calls are often non-idempotent and caller-ordered, so stateless-RPC shortcuts are wrong here:

- Never turn a completed call into an unknown outcome. A failure fails only the call it belongs to; its peer calls on the same connection fail only when connection framing can no longer be trusted.
- C-Two never abandons a dispatched call on its own. Deactivation stops new calls and loans on a connection while allowing already-sent unary calls and open streams to continue; eviction also lets open streams continue while stopping new calls and draining already-sent unary calls. Route unregistration, Runtime shutdown, and relay shutdown stop new calls, drain already-sent unary calls, and end open server streams between steps: the running step finishes, produced items are delivered, cleanup runs, and the stream ends with `CallCancelled` naming the cause. A caller stops waiting only on its own call deadline or a genuine transport failure (peer end, broken framing), reported as dispatch-uncertain.
- Only pre-dispatch failures are retry-safe. Dispatch-uncertain calls are never retried, replayed, or hedged automatically; explicit keyed unary deduplication, recovery, and outcome queries are opt-in and scoped to one registration.
- Lifecycle reports are truthful: `completed` means the real terminal state, a caller's budget bounds only its own wait and never cancels cleanup, and a stopped or stuck peer keeps its loans until it releases them or its connection ends, with no block reused without that proof.
- Do not size waits, payloads, or budgets for the "usual" case; expose workload-scaled limits through the existing configuration or per-call options.

## Build, Test, And Run

Use `uv` (never direct `pip`), `maturin`, and Rust 1.95 or newer. Share one Cargo target directory across all workspaces in a checkout (`export CARGO_TARGET_DIR="$PWD/core/target"`). Core and Rust SDK tests link FastDB in `system` mode; deployable CLI and Python extension builds use `FASTDB_PAYLOAD_LINK_MODE=source` (see [development](docs/reference/development.md) for CoreSDK setup, examples, and standalone `.venv-py310` commands).

```bash
export CARGO_TARGET_DIR="$PWD/core/target"

# Build or rebuild the Python native extension and test helpers
FASTDB_PAYLOAD_LINK_MODE=source uv sync
FASTDB_PAYLOAD_LINK_MODE=source uv sync --reinstall-package c-two
python tools/dev/build_route_scope_attestor.py

# Native Rust tests embedding Python (forwards interpreter library and venv paths)
FASTDB_PAYLOAD_LINK_MODE=source uv run --no-sync python tools/dev/test_native.py

# Full Python suite (clear inherited relay anchor; requires `hey` v0.1.4 on PATH)
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest sdk/python/tests/ -q --timeout=30

# Build c3/c4 into the shared CARGO_TARGET_DIR when needed by tests or examples
FASTDB_PAYLOAD_LINK_MODE=source cargo build --manifest-path cli/Cargo.toml
cargo build --manifest-path conduit/Cargo.toml

# Rust Core and Rust SDK suites (with FASTDB_PAYLOAD_LINK_MODE=system configured)
cargo test --manifest-path core/Cargo.toml --workspace
cargo test --manifest-path sdk/rust/Cargo.toml --all-features
```

- The 18-row compiled Rust/Python portable matrix and receipt check are normal gates, not opt-in tests; see [sdk/python/tests/README.md](sdk/python/tests/README.md) and [development](docs/reference/development.md#portable-payload-matrix) for commands.
- Python 3.10 is the supported minimum alongside 3.14t free-threading validation (check C extensions, shared state, and GIL assumptions). A skipped 3.10 check is not a passing compatibility result; on Windows, syntax-only 3.10 checks use `3.10-windows-x86_64-none` while runtime tests require the native architecture.
- Runnable examples, single-test commands, and `c3`/`c4` workflows live in [examples/README.md](examples/README.md), [sdk/rust/README.md](sdk/rust/README.md), [conduit/README.md](conduit/README.md), and [development](docs/reference/development.md).

## Architecture and invariants

The language-neutral Rust workspace is `core/`; CLI, conduit daemon, and language SDKs sit outside `core/` as thin facades or deployable binaries.

| Layer | Crate / Package | Purpose |
| --- | --- | --- |
| foundation | `c2-contract` | `c-two.contract.v2` validation, canonical descriptor hashing, release identity, opaque nested-spec extraction |
| foundation | `c2-codegen` | FastDB Core delegation and deterministic multi-owner artifact composition/publication (Rust, Python, TypeScript, Java) |
| foundation | `c2-config` | Shared Core, client, and Host configuration resolvers |
| foundation | `c2-error` | Canonical error registry and versioned `C2E1` wire codec |
| foundation | `c2-local-security` | User-scoped OS object security: Windows TokenUser identity, ACLs, pipe-owner checks, native peer identity failures |
| foundation | `c2-mem` | Buddy allocator, SHM regions, unified memory pool |
| foundation | `c2-mem-ffi` | Node C ABI boundary projecting `c2-core` client operations; lives in `foundation/` but depends on `c2-core` and `c2-ipc` and serves Node only |
| protocol | `c2-wire` | Wire protocol codec, frames, chunk assembler, chunk registry |
| transport | `c2-local` | Async Unix UDS / Windows Named Pipe streams, listener ownership, cancellation |
| transport | `c2-ipc` | Async IPC client, local streams, SHM, chunked transfer |
| transport | `c2-server` | Local server with per-connection state and peer SHM lazy-open |
| transport | `c2-http` | HTTP/HTTPS client, relay-aware client, and `/_c2/*` wire codecs |
| transport | `c2-mesh` | Relay server, iroh mesh, and private bridge runtime and config |
| runtime | `c2-core` | Language-neutral runtime, route transactions, client pools, relay projection, error normalization |
| cli | `cli/` (`c2-cli` → `c3`) | Development and operations CLI (`contract`, `endpoint`, `registry`) |
| conduit | `conduit/` (`c2-conduit` → `c4`) | Standalone pure-Rust `c4 relay` and `c4 bridge` daemon (no `c2-core`, `c2-codegen`, or FastDB) |
| sdk/rust | `sdk/rust/` (`c-two` / `c_two`) | User-facing Rust facade, FastDB adapter, checked held/borrowed owners |
| sdk/java | `sdk/java/` + `sdk/java/native/` | Java 17 SDK facade (`c-two-sdk`) and JNI projection (`c2-java-native`) |
| sdk/python | `sdk/python/` + `sdk/python/native/` | Python SDK (`c_two`) and PyO3 projection (`c2-python-native` → `c_two._native`) |

- Rust Core owns generic runtime, transport, resolver, route, retry, error, deadline, readiness, registration, and lifecycle mechanisms; SDKs own language glue and domain authoring. Never treat the Python SDK as the reference implementation for language-neutral behavior, and never retain a second state machine in an SDK.
- Direct IPC remains a complete standalone mode when relay is unset or unavailable. When touching registration, routing, or runtime session code, verify explicit `ipc://` calls with relay unset or unavailable.
- Route acquisition and dispatch validate route name, complete CRM identity, ABI hash, and signature hash in Rust.
- Payload lifetime and copy boundaries stay explicit across three stages: on send, direct-build-eligible Python `BuildPlan` values write straight into `WritableSlab` SHM when a suitable SHM slab is acquired (`0` staging copies; small payloads, HTTP, client-stream inputs, and allocation fallbacks materialize, and Rust send-side direct `BuildPlan` is not yet wired) and already-owned inline frames move without copying except when the server merges a `RELEASE` prefix; on receive, peer SHM and reassembled payloads copy once into warm-recycled local `RecycledBytes` and release the transport lease before entering a resource method or a hold (PyO3 moves that buffer without a second copy and exposes a Python `memoryview`); on decode, Python and Rust both open local buffers zero-copy via FastDB `ExternalBytes`. When touching wire, SHM, scheduler, or native callback code, preserve the copy-before-release ordering and never overclaim end-to-end zero-copy across peer SHM or equate Rust send-side direct-build capability with Python.
- `c2-core` does not depend on FastDB; Rust users name `fastdb::Payload`, and Rust and Python expose the same portable capabilities.
- Ordinary direct same-process Python calls without a call ID pass Python objects directly and skip serialization (except `BuildPlan` inputs, which materialize into `Payload`); keyed unary calls (`with_call_id`), recovery, and outcome queries on a registered route go through local IPC, and topic publishing delivers immutable snapshots.
- Standalone release Cargo entry points keep aligned optimizing/LTO/symbol-stripped release profiles with default `panic = "unwind"` for daemon isolation and FFI safety, Node packaging (`c2-mem-ffi`) ships the release `cdylib`, and artifacts must avoid duplicate major versions of heavy crates (such as `reqwest` or `base64`) or a second TLS crypto provider; see [development](docs/reference/development.md#release-build-profiles).

## Documentation rules and routing

**Instruction size.** Keep this file comfortably under ~22 KiB (hard limit 32 KiB enforced by `tests/repo/test_docs_hygiene.py`) so harnesses with smaller prompt-injection windows never truncate the trailing working rules. Mechanism detail belongs in `docs/reference/`, routed from the table below.

**Read and sync.** Before changing files under a path below, read its owning documents and update them in the same change. Amend ADRs in `docs/decisions/` with dated notes rather than rewriting them; move valid content into its owning page before deleting a superseded doc. Use `~` or placeholders rather than local home or workspace paths. Keep each Markdown prose paragraph on one physical line (no hard-wrapping prose outside tables, lists, or code blocks).

**Terms.** [`CONTEXT.md`](CONTEXT.md) is the glossary. Use its words in code, comments, documentation, and messages; update `CONTEXT.md` and current uses together when defining or renaming a term (frozen `docs/acceptance/` records and past release notes keep their wording). See [docs/README.md](docs/README.md) for the full documentation index.

| Path or mechanism | Owning documents to read before changing |
| --- | --- |
| `core/foundation/c2-mem/`, `core/foundation/c2-mem-ffi/` | [Memory policy](docs/reference/memory-policy.md), [C ABI](docs/reference/c-abi.md), [payload lifetimes](docs/reference/payload-lifetime.md), [Node / TypeScript binding](core/foundation/c2-mem-ffi/bindings/typescript/README.md) |
| `core/transport/c2-local/`, `core/foundation/c2-local-security/`, endpoint parts of `core/foundation/c2-config/` | [Local endpoint lifecycle](docs/reference/local-endpoint-lifecycle.md), [Windows native implementation](docs/reference/windows-native-implementation.md), [configuration](docs/reference/configuration.md) |
| `core/protocol/c2-wire/`, `core/transport/c2-ipc/`, `core/transport/c2-server/` | [IPC handshake](docs/reference/ipc-handshake.md), [memory policy](docs/reference/memory-policy.md), [payload lifetimes](docs/reference/payload-lifetime.md), [Runtime lifecycle](docs/reference/runtime-lifecycle.md) |
| `core/transport/c2-http/` | [Contracts and routing](docs/reference/contracts-and-routing.md), [errors](docs/reference/errors.md), [configuration](docs/reference/configuration.md) |
| `core/transport/c2-mesh/`, `conduit/` | [Contracts and routing](docs/reference/contracts-and-routing.md), [configuration](docs/reference/configuration.md), [c4](conduit/README.md) |
| `core/runtime/c2-core/` | [Runtime lifecycle](docs/reference/runtime-lifecycle.md), [contracts and routing](docs/reference/contracts-and-routing.md), [errors](docs/reference/errors.md) |
| `core/foundation/c2-contract/`, `core/foundation/c2-codegen/` | [Contracts and routing](docs/reference/contracts-and-routing.md), [c3 portable contracts](cli/README.md#portable-contracts) |
| `core/foundation/c2-error/` | [Errors](docs/reference/errors.md) |
| `sdk/python/` | [Python usage](docs/reference/python-usage.md), [Runtime lifecycle](docs/reference/runtime-lifecycle.md), [payload lifetimes](docs/reference/payload-lifetime.md), [errors](docs/reference/errors.md) |
| `sdk/rust/` | [Rust SDK](sdk/rust/README.md), [contracts and routing](docs/reference/contracts-and-routing.md), [payload lifetimes](docs/reference/payload-lifetime.md) |
| `sdk/java/` | [Java SDK](sdk/java/README.md), [contracts and routing](docs/reference/contracts-and-routing.md), [Runtime lifecycle](docs/reference/runtime-lifecycle.md), [payload lifetimes](docs/reference/payload-lifetime.md) |
| `cli/` | [c3](cli/README.md), [configuration](docs/reference/configuration.md) |
| Configuration in `core/foundation/c2-config/`, `.env.example` | [Configuration](docs/reference/configuration.md), [Runtime lifecycle](docs/reference/runtime-lifecycle.md) |
| Build, CI, and local runners | [Development](docs/reference/development.md), [CI and release qualification](docs/reference/ci-cd.md), [local development testing](docs/reference/local-development-testing.md), [Windows usage](docs/reference/windows-native-usage.md) |
| Releases, milestones, completed capabilities, and open work | [Roadmap](docs/design/roadmap.md) ([中文](docs/design/roadmap.zh-CN.md)), [backlog](docs/design/backlog.md), [unreleased notes](docs/releases/unreleased.md) |

## Agent Working Rules

- Open work, priority, progress, and pending decisions live only in `docs/design/backlog.md`, and the 0.x baseline and capability exit criteria live in `docs/design/roadmap.md` and `docs/design/roadmap.zh-CN.md`. Read `backlog.md` before starting work and update it whenever an item's status changes (removing finished items and noting them in acceptance or release records); refresh both roadmap files in the same change whenever a release cuts, a capability ships, or a milestone boundary changes, keeping implemented-on-`main` status distinct from published releases. Do not keep a second todo list elsewhere.
- Remove rebuildable build/test artifacts once no active or planned step needs them; preserve source, Git state, test logs, receipts, retained deliverables, IPC directories, and coordination files.
- For bug fixes and behavior changes, add or update focused tests first when feasible, then implement production-grade fixes without phase-boundary shims. When work is split into phases, document phase boundaries and exit criteria in the plan and record remaining open items in `docs/design/backlog.md`.
- Run `npm` only through repository scripts or with `--prefix` pointing inside the checkout (never run `npm ci` or `npm install` at a worktree root: `npm` walks up to the nearest `package.json` outside the checkout and `npm ci` first deletes that directory's `node_modules`). For the sibling FastDB checkout, use the repository's CI or local test scripts.
- Do not revert unrelated changes in a dirty worktree or run destructive Git commands unless explicitly asked.
- For reviews, lead with concrete findings ordered by severity and include file and line references.
