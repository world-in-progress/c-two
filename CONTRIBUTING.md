# Contributing to C-Two

Thanks for your interest in contributing! C-Two is a resource-oriented RPC framework with a Python front-end and Rust native layer. This guide covers everything you need to get started.

## Dev Setup

**Prerequisites:** Python ≥ 3.10, Rust ≥ 1.95, [uv](https://docs.astral.sh/uv/) package manager. The full Python suite also requires `hey` v0.1.4 on PATH (`go install github.com/rakyll/hey@v0.1.4`).

```bash
git clone https://github.com/world-in-progress/c-two.git
cd c-two
uv sync  # installs dependencies and builds the Python SDK native extension
```

Relay tests and examples use the standalone Rust `c4 relay` runtime. From a
source checkout, build and link the local `c4` binary before running relay flows:

```bash
python tools/dev/c4_tool.py --build --link
c4 relay --bind 127.0.0.1:8080
```

To force-rebuild after Rust source changes:

```bash
uv sync --reinstall-package c-two
```

## Running Tests

```bash
# Full Python test suite (set C2_RELAY_ANCHOR_ADDRESS= to avoid env interference).
# Relay control tests require the prebuilt registration attestor helper.
python tools/dev/build_route_scope_attestor.py
C2_RELAY_ANCHOR_ADDRESS= uv run pytest sdk/python/tests/ -q --timeout=30

# Single file / single test
uv run pytest sdk/python/tests/unit/test_wire.py -q
uv run pytest sdk/python/tests/unit/test_held_result.py::TestHeldResultBasic::test_access_value -q

# Rust core tests
cargo test --manifest-path core/Cargo.toml --workspace

# Python SDK native extension and tests
uv sync --reinstall-package c-two
python tools/dev/build_route_scope_attestor.py
C2_RELAY_ANCHOR_ADDRESS= uv run pytest sdk/python/tests -q --timeout=30
```

For local Unix validation with two Python workers, prepare the native extension, `c3`, `c4`, the registration attestor (`python tools/dev/build_route_scope_attestor.py`), Node 22 with Node-API 10 or newer, the pinned FastDB CoreSDK and TypeScript build inputs first, then use:

```bash
.venv/bin/python tools/dev/test_python.py --python .venv/bin/python \
  --c3 cli/target/debug/c3 --c4 conduit/target/debug/c4 --workers 2 --output /tmp/c-two-python-validation
```

The output directory must be new. Ordinary test files run in parallel; the complete Rust/Python and TypeScript matrices run serially and retain strict receipts. The runner rejects missing inputs, skips, omitted tests and failed cleanup. A test that applies to only one platform family uses `@pytest.mark.platform("windows")` or `@pytest.mark.platform("posix")`; that marker's skip is the only one the runner accepts. See [the validation guide](docs/acceptance/2026-10-02-python-parallel-validation.md) for preparation and evidence details. Windows uses its existing native gates.

All new code **must** include tests. Ensure the full suite passes before opening a PR.

## Submitting Changes

1. **Fork** the repository and clone your fork.
2. **Create a branch** from `main` with a descriptive name (e.g., `feat/grid-pagination`, `fix/shm-leak`).
3. Make your changes in small, focused commits.
4. Push to your fork and **open a Pull Request** against `main`.
5. Describe *what* and *why* in the PR body. Link related issues if applicable.

## Commit Messages

We encourage [Conventional Commits](https://www.conventionalcommits.org/):

```
feat: add chunked transfer support for large payloads
fix: prevent double-free in buddy allocator
docs: update CRM contract examples
test: add integration test for relay mesh
refactor: simplify MethodTable index lookup
```

## Code Style

### Python

- **Import alias:** always `import c_two as cc`.
- **Type hints required** — use modern syntax (`list[int]`, `str | None`). No `from __future__` needed (Python ≥ 3.10).
- **CRM contracts:** plain class names, **no `I` prefix** (`Grid`, not `IGrid`). Method bodies are `...` (ellipsis).
- **Resource classes:** named by domain semantics (`NestedGrid`), not by the contract.
- **Portable methods:** declare FastDB payloads with `@cc.transfer(input=..., output=...)`; FastDB Core owns the payload format.
- Follow existing formatting conventions in the file you're editing.

### Rust

- Code lives in `core/` (a Cargo workspace).
- Run `cargo test --manifest-path core/Cargo.toml --workspace` before submitting core changes.
- The Python SDK native extension lives in `sdk/python/native/`; rebuild it with `uv sync --reinstall-package c-two` before submitting Python SDK native changes.
- Prefer zero-copy and single-allocation patterns in wire/transport code.

## Project Structure

```
core/
├── foundation/
├── protocol/
├── transport/
└── runtime/
cli/
└── src/          # Native c3 CLI
conduit/
└── src/          # c4 relay and bridge
sdk/python/src/c_two/
├── crm/          # CRM contracts, @transfer, @stream, decorators
├── transport/    # Registry, proxy, server bridge, scheduler
├── mem/          # Python wrappers for Rust memory subsystem
├── error.py      # Public error hierarchy and native ErrorCode projection
├── endpoint.py   # Local endpoint maintenance facade (c_two.endpoint)
├── observe.py    # Runtime diagnostics facade (c_two.observe)
└── contract.py   # Contract descriptor and codegen facade (c_two.contract)
sdk/python/native/
└── src/          # PyO3 extension crate for c_two._native
sdk/python/tests/
├── unit/
├── integration/
└── fixtures/     # Shared test CRM contracts and resources
examples/python/
```

## Environment Variables

Tests may be affected by `C2_*` environment variables. Always prefix test runs with `C2_RELAY_ANCHOR_ADDRESS=` to isolate from your local environment. See `.env.example` for the full reference.

## Questions?

Open an issue or start a discussion on the repository. We're happy to help!
