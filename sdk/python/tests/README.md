# Python tests and benchmarks

Run commands from the repository root. Follow the [development setup](../../../docs/reference/development.md) for the matching FastDB Core SDK, sibling source fixtures, Node/Emscripten and Python 3.10 prerequisites. The full Python suite also requires `hey` v0.1.4 on PATH (`go install github.com/rakyll/hey@v0.1.4`). Build the Python native extension and standalone C3 before relay tests:

```bash
FASTDB_PAYLOAD_LINK_MODE=source uv sync
FASTDB_PAYLOAD_LINK_MODE=source python tools/dev/c3_tool.py --build --link
python tools/dev/c4_tool.py --build --link
python tools/dev/build_route_scope_attestor.py
```

Relay control tests read a real registration identity through a test-only helper. The last command builds it into the shared `CARGO_TARGET_DIR` (default `core/target`) before pytest runs, so no test compiles anything; `CTWO_TEST_ROUTE_SCOPE_ATTESTOR_BIN` selects another build. `tools/dev/test_python.py` and CI build it in their preparation steps.

Tests start their own `c4 relay` processes. Set `CTWO_TEST_C4_BIN` to select a prebuilt daemon and `CTWO_TEST_C3_BIN` to select the CLI for registry commands. The portable matrix also accepts `C2_PORTABLE_MATRIX_C4_BIN` for relay startup and `C2_PORTABLE_MATRIX_C3_BIN` for contract code generation.

## Run the suite

Run the full suite in one process:

```bash
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest sdk/python/tests -q --timeout=30
```

The shared fixtures isolate IPC names by run and worker and lock relay startup only through readiness. For parallel execution, `tools/dev/test_python.py` runs ordinary test files in parallel and the complete matrices serially; see [CONTRIBUTING.md](../../../CONTRIBUTING.md) for usage. In PowerShell, clear inherited relay discovery with `$env:C2_RELAY_ANCHOR_ADDRESS = ''` before running the command.

The default timeout is 30 seconds per test. Tests that require longer waits declare their own timeout: the real idle-cleanup regression uses 240 seconds and waits through two actual 62-second idle periods. Portable interoperability gates use 300 seconds. Do not shorten those waits to test-only pool settings.

Run focused regressions after a relevant change:

```bash
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest \
  sdk/python/tests/unit/test_connect_timeout.py \
  sdk/python/tests/integration/test_connect_timeout.py \
  sdk/python/tests/integration/test_client_pool_idle_cleanup.py \
  sdk/python/tests/integration/test_typescript_persistent_ipc.py \
  -q --timeout=300

# One existing test file
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest sdk/python/tests/unit/test_wire.py -q --timeout=30

# Ensure the minimum-supported interpreter check runs.
uv python install 3.10
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest \
  sdk/python/tests/unit/test_python_examples_syntax.py::test_python_examples_compile_on_minimum_supported_python \
  -q --timeout=30 -rs
```

Python 3.10 is the supported minimum; a skipped interpreter check is not a passing compatibility result. For a broader 3.10 run, use a separate environment as described in the development guide.

## Coverage

| Location | Behavior |
| --- | --- |
| `unit/test_runtime_session.py`, `unit/test_runtime_session_lifecycle.py` | Native registry authority and lifecycle outcomes |
| `unit/test_call_options.py`, `integration/test_connect_timeout.py` | Call options and connection-acquisition deadlines |
| `integration/test_client_pool_idle_cleanup.py` | Two real processes, default idle grace and stable Unix socket counts |
| `integration/test_typescript_persistent_ipc.py` | Generated TypeScript bindings across route changes and reconnects |
| `integration/test_memory_capacity_errors.py`, `integration/test_memory_budget_lifetime.py` | Capacity errors, accounting and retained input/response lifetimes |
| `integration/test_http_relay.py`, `integration/test_relay_mesh.py` | External relay and mesh discovery/forwarding |
| `integration/test_portable_payload_cross_language.py`, `integration/test_portable_payload_matrix.py` | Rust/Python portable payloads and the exact 18-row matrix |
| `integration/test_typescript_real_calls.py` | Generated TypeScript calls and payload lifetimes |

The SDK socket-count regression runs on Unix. Rust pool tests use actual local streams and peer EOF on Unix and Windows Named Pipes; Windows evidence comes from the Windows Native workflow. `unique_ipc_address` supplies unique logical `ipc://` addresses. Same-process and HTTP cases have dedicated fixtures.

Temporary listeners must complete an explicit close, or be reaped through their captured native credential after cancellation and join. Check shutdown errors and endpoint removal; process exit alone does not prove cleanup. Restrict maintenance to the current test's endpoints and require no new socket or lease entries after the run.

Cross-language checks require the development prerequisites above:

```bash
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync pytest \
  sdk/python/tests/integration/test_portable_payload_cross_language.py \
  sdk/python/tests/integration/test_portable_payload_matrix.py \
  -q --timeout=300
uv run --no-sync pytest tests/repo/test_portable_matrix_receipt.py -q
cargo test --manifest-path core/Cargo.toml -p c2-ipc
```

See the [0.7.4 publication record](../../../docs/acceptance/0.7.4-publication.md) and [FD regression record](../../../docs/acceptance/0.7.4-fd-leak-regression.md) for executed source-specific evidence.

## Benchmarks

Benchmark scripts live in [benchmarks](../benchmarks). Run them from the repository root, for example:

```bash
C2_RELAY_ANCHOR_ADDRESS= uv run --no-sync python sdk/python/benchmarks/segment_size_benchmark.py
```

`thread_vs_ipc_benchmark.py` compares same-process and IPC calls; `chunked_benchmark.py` exercises chunking; `relay_qps_benchmark.py` measures relay load. Each script controls its own payload sizes and rounds. Benchmark timings do not replace correctness, cleanup or platform validation.
