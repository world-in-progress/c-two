# Source development and testing

This guide owns source-checkout setup, toolchain prerequisites, and local-candidate provenance.

For a shared macOS/Windows local entry with explicit dependency preparation, capability checks and retained test evidence, see the [local development test sidecar](local-development-testing.md). The existing CI and release gates remain separate.

For source development, check out canonical main from [world-in-progress/c-two](https://github.com/world-in-progress/c-two). The c3 release's `rc-manifest.json` identifies that CLI release's source; Python patch-release provenance is recorded with its release notes and can name a later source. A development checkout is not a release artifact.

```bash
git clone https://github.com/world-in-progress/c-two.git
cd c-two
# Full interoperability tests, golden fixtures, and TypeScript fixtures also
# need the pinned FastDB source checkout as a sibling:
git clone --branch v0.4.1 --depth 1 https://github.com/world-in-progress/fastdb.git ../fastdb
# Core and Rust SDK tests use the published Rust bindings in system mode.
# Extract the matching Core SDK from the FastDB 0.4.1 release first:
export FASTDB_PAYLOAD_LINK_MODE=system
export FASTDB_PAYLOAD_SYSTEM_LIB_DIR=/absolute/path/to/fastdb-core-sdk/lib
case "$(uname -s)" in
  Darwin) export DYLD_LIBRARY_PATH="$FASTDB_PAYLOAD_SYSTEM_LIB_DIR${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" ;;
  Linux) export LD_LIBRARY_PATH="$FASTDB_PAYLOAD_SYSTEM_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
esac
FASTDB_PAYLOAD_LINK_MODE=source uv sync        # compile the Python extension with static FastDB
FASTDB_PAYLOAD_LINK_MODE=source uv sync --group examples  # optional: pandas
# Without CARGO_TARGET_DIR exported, c3_tool.py / c4_tool.py build and link into .bin/:
FASTDB_PAYLOAD_LINK_MODE=source python tools/dev/c3_tool.py --build --link
python tools/dev/c4_tool.py --build --link
# With shared CARGO_TARGET_DIR="$PWD/core/target" exported, build directly and expose $CARGO_TARGET_DIR/debug on PATH:
# FASTDB_PAYLOAD_LINK_MODE=source cargo build --manifest-path cli/Cargo.toml
# cargo build --manifest-path conduit/Cargo.toml && export PATH="$CARGO_TARGET_DIR/debug:$PATH"
python tools/dev/build_route_scope_attestor.py  # test-only registration attestor for relay control tests
cp .env.example .env                          # optional: local environment configuration
```

Requires [uv](https://github.com/astral-sh/uv) and Rust 1.95 or newer. The full Python suite also requires `hey` v0.1.4 on PATH (`go install github.com/rakyll/hey@v0.1.4`). The setup above uses the Core SDK for development and testing. Deployable CLI and Python-extension builds select `FASTDB_PAYLOAD_LINK_MODE=source` and statically link the same immutable FastDB 0.4.1 source; this is separate from the Core/Rust SDK system-link contract. Run the Python suite in one process with `C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest sdk/python/tests/ -q --timeout=30`. For parallel execution, `tools/dev/test_python.py` runs ordinary test files in parallel and the complete matrices serially; see [CONTRIBUTING.md](../../CONTRIBUTING.md) for usage. See the [test guide](../../sdk/python/tests/README.md) for focused commands and per-test timeout overrides. Run the Rust suites with `cargo test --manifest-path core/Cargo.toml --workspace` and `cargo test --manifest-path sdk/rust/Cargo.toml --all-features`. Python 3.10 remains the supported minimum. For broader Python 3.10 smoke coverage without replacing the default `.venv`, sync the separate environment in source mode first, then run with `--no-sync`: `FASTDB_PAYLOAD_LINK_MODE=source UV_PROJECT_ENVIRONMENT=.venv-py310 uv sync --locked --python 3.10 && UV_PROJECT_ENVIRONMENT=.venv-py310 C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync --python 3.10 pytest sdk/python/tests/unit/test_python_examples_syntax.py -q --timeout=30 -rs`. On Windows, follow the [Windows build guide](windows-native-usage.md).

The workspace dev group includes `c-two[fastdb]` and pins Python `fastdb4py==0.4.1` (without requiring `numpy` at runtime for `c-two[fastdb]`). Bare installs omit FastDB and NumPy; the native CoreSDK and Rust source pins above also select 0.4.1.

Banner generation uses the separate `banner` dependency group with patched Pillow 13 and Python 3.11+: `uv run --python 3.11 --group banner tools/dev/generate_banner.py`. Pillow is not required by the SDK or its test suite; those retain Python 3.10 support.

Full interoperability tests also require Node 22, CMake/Ninja and Emscripten 5.0.2 (with `emcmake` on `PATH`). Never run `npm ci` at a worktree root; either use `tools/dev/test_local.py` (which prepares prerequisites and prebuilt tarballs automatically) or build both Node bindings explicitly from the checkout root before running pytest:

```bash
npm ci --ignore-scripts --prefix core/foundation/c2-mem-ffi/bindings/typescript
node core/foundation/c2-mem-ffi/bindings/typescript/scripts/build-runtime.mjs
# With the pinned sibling ../fastdb checkout and Emscripten activated:
npm ci --prefix ../fastdb/ts/fastdb4ts
npm run build:wasm --prefix ../fastdb/ts/fastdb4ts
npm run build --prefix ../fastdb/ts/fastdb4ts
uv python install 3.10
```

The [CI setup](../../.github/workflows/ci.yml) records the pinned Emscripten setup and scopes FastDB system linking to Rust consumers. After building the Python extension, use `uv run --no-sync pytest ...` when running with that system-link environment so the test command does not rebuild the extension.

## Release build profiles

Every standalone release Cargo entry point (`core/`, `conduit/`, `cli/`, `sdk/python/native/`, `sdk/java/native/`) defines `[profile.release]` with `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, and `strip = "symbols"`, keeping default `panic = "unwind"` for daemon task isolation and FFI safety; Node packaging (`c2-mem-ffi`) ships the release `cdylib`. Avoid introducing duplicate major versions of heavy crates (such as `reqwest` or `base64`) or a second TLS crypto provider in a single release artifact.

## Native extension conventions

New PyO3 `#[pyclass]` types use `frozen` by default so mutation is explicit through an interior-mutability primitive chosen for its access pattern: atomics for independent flags or counters, a mutex for short exclusive updates, a read/write lock for shared reads, and an async mutex only when a guard must cross an await. Store Python object references as `Py<T>` and enter Python through a Python token when invoking callbacks. The two current non-frozen exceptions are `PyEndpointSweep`, whose iterator advances its owned sweep state, and `PyRouteConcurrencyGuard`, whose one-use guard is consumed on release; review either exception's mutation and thread boundary before extending it. The frozen session, memory pool and client wrappers keep their mutable native state behind locks.

## Relay slow-reader measurement

The run-ahead figures in [Runtime lifecycle](runtime-lifecycle.md#execution-admission) come from an ignored c2-mesh test that runs only on demand, because it streams hundreds of thousands of items for several minutes. The ordinary suite keeps a short regression that checks that large items stall the TCP writer and keep the producer's lead below the stream length. Run the full measurement with:

```bash
CARGO_TARGET_DIR="$PWD/core/target" cargo test --manifest-path core/Cargo.toml -p c2-mesh --lib \
  relay::stream_tests::slow_reader_records_real_tcp_stall_and_producer_distance \
  -- --exact --ignored --nocapture --test-threads=1
```

It prints one JSON row per carrier, repetition and item size, and the comment beside the test describes how producer and consumer progress are counted. The results depend on the operating system's TCP buffers.

## Portable payload matrix

The Rust/Python portable proof is the exact product of three payloads (`no-payload`, `record-v1`, `object-graph-v1`), three directions (Rust client to Rust host, Rust client to Python host, Python client to Rust host), and two transports (direct IPC and explicit HTTP relay): 18 required rows. `tools/local_rc/portable_matrix_receipt.py` defines the stable row IDs and verifies the `c-two.portable-matrix-receipt.v4` receipt, whose rows record the route name each row registered and called, and the `c4_sha256` of the daemon for each relay row (null for direct rows); the integration matrix executes those rows with installed SDKs. Relay rows must use a real `c4 relay`, contract-scoped resolution and its HTTP data plane, without a relay-aware local IPC shortcut. Direct and relay rows use the same descriptor, release identity, FastDB spec digest, inputs and expected logical results. Missing, duplicated, skipped, xfailed or unexpected rows cannot establish the matrix proof; record the source commit and run or artifact identity with any result.

## Local candidate evidence and provenance

The complete Phase 0B upstream local candidate is recorded in [`docs/acceptance/2026-07-24-rust-sdk-portable-payload-local-release-candidate.md`](../acceptance/2026-07-24-rust-sdk-portable-payload-local-release-candidate.md). Package inputs are C-Two implementation commit `bf6f5c950959bcd2723cf3c7bfe772c9ee91dc02` and FastDB implementation commit `7eb74734926bd8fe911229eee9744a6dd8172487`; later documentation-only commits are never artifact source commits.

The retained canonical manifest and receipts under `docs/acceptance/evidence/` prove 42 exact artifacts, 4/4 isolated Rust/Python/Node consumers, 18/18 Rust/Python direct/relay rows, 12/12 generated TypeScript Node rows, and the 12-row SDK parity inventory. They are evidence records only. Do not add package archives, local registries, wheelhouses, native libraries, generated trees, or build outputs to Git.

FastDB 0.4.1 is now published separately; its releases do not change these historical July candidate inputs or prove C-Two publication. Server streams (ADR 0003), resource-scoped topics (ADR 0005), registration-scoped keyed unary deduplication/recovery/outcome queries (ADR 0006), call metadata and Host admission hooks (ADR 0007), and TLS/H2 + `iroh` cross-NAT mesh with standalone `c4` (ADR 0008) are implemented on `main` (see [unreleased notes](../releases/unreleased.md)). Official Rust/TypeScript package distribution, browser/WebGPU runtime, C++ C-Two SDK, compatibility ranges, trust/signature/revocation, client/bidirectional streaming, TypeScript relay-HTTP stream consumption, and Toodle consumption remain open. Hosted evidence must name its actual source pair and passing gates; never infer it from the local candidate.
