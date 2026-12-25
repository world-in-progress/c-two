"""Run the shared source gates on Linux, macOS and Windows with retained evidence."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import subprocess
import sys
import sysconfig
import time
from typing import Any, Sequence


ROOT = Path(__file__).resolve().parents[2]
LOCAL_PLATFORM_SCOPE = "local-platform"
PYTHON_SCOPE = "python"
SCOPES = (LOCAL_PLATFORM_SCOPE, "rust", "py312", "py310", "java", "wheel", PYTHON_SCOPE)
SYSTEM_SDK_SCOPES = frozenset({"rust", "py312", "py310", "java", PYTHON_SCOPE})
Gate = tuple[str, list[str], tuple[str, ...]]
FASTDB_LINK_MODE_ENV = "FASTDB_PAYLOAD_LINK_MODE"
FASTDB_SYSTEM_LIB_DIR_ENV = "FASTDB_PAYLOAD_SYSTEM_LIB_DIR"
# These deployable workspaces statically link FastDB through their Git patches.
# The remaining consumers of FastDB use the prepared system CoreSDK.
SOURCE_MODE_GATES = {
    LOCAL_PLATFORM_SCOPE: frozenset(),
    "rust": frozenset({"cli-build", "cli-test", "python-wheel-build"}),
    "py312": frozenset({"cli-build", "python-build", "python-native-test"}),
    "py310": frozenset({"cli-build", "python310-build"}),
    "java": frozenset({"cli-build", "python-build"}),
    "wheel": frozenset({"python-wheel-build"}),
    PYTHON_SCOPE: frozenset({"cli-build", "cli-test", "python-build", "python-native-test"}),
}
IPC_MEMORY_GATE = "ipc-memory-matrix"
IPC_MEMORY_EVIDENCE_DIR = "ipc-memory-matrix"
IPC_MEMORY_BENCHMARK = ROOT / "tools/benchmarks/ipc_memory.py"
# Explicit finite join budgets for the benchmark's own validated --child-timeout
# and --row-timeout interface; the driver rejects anything unbounded.
IPC_MEMORY_CHILD_TIMEOUT_S = 120
IPC_MEMORY_ROW_TIMEOUT_S = 300
STEP_TIMEOUT_S = 1200
# Nine rows can each consume the whole row budget, so the matrix step is
# bounded above the summed row budget (9 x 300 s) plus startup margin instead
# of by the single-command default.
IPC_MEMORY_STEP_TIMEOUT_S = 3600
def source_mode_gates(scope: str, target_platform: str) -> frozenset[str]:
    required = SOURCE_MODE_GATES[scope]
    if scope == "rust" and target_platform != "linux":
        return required - {"python-wheel-build"}
    return required


GATE_TIMEOUT_S = {
    IPC_MEMORY_GATE: IPC_MEMORY_STEP_TIMEOUT_S,
    "python-suite": 7200,
    "python310-suite": 7200,
    "java-validation": 1800,
}
# These write disjoint trees and never invoke Cargo. The FastDB Python wheel
# can compile while Rust uses the shared target; consumers wait for its result.
INDEPENDENT_SETUP_GATES = frozenset({
    "python310-install", "fastdb-npm-install", "c2-mem-npm-install", "fastdb-wheel-build",
})


def capture(command: Sequence[str], cwd: Path) -> dict[str, Any]:
    try:
        result = subprocess.run(
            command, cwd=cwd, capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=30, check=False,
        )
        return {"exit_code": result.returncode, "output": (result.stdout + result.stderr).strip()}
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"exit_code": None, "error": str(error)}


def stop_process_tree(process: subprocess.Popen[bytes]) -> None:
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/PID", str(process.pid), "/T", "/F"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            timeout=30, check=False,
        )
    else:
        # Nested test drivers own separate sessions. Let their existing
        # cancellation handlers stop and reap those children before forcing
        # this group down. The CI step reserves time for this bounded cleanup.
        try:
            os.killpg(process.pid, signal.SIGINT)
        except ProcessLookupError:
            pass
        try:
            process.wait(timeout=40)
        except subprocess.TimeoutExpired:
            pass
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    if process.poll() is None:
        process.kill()
    process.wait(timeout=30)


def failure_excerpt(text: str) -> str:
    """Keep actual assertions even when later successful crates fill the tail."""
    lines = text.splitlines()
    marker = re.compile(r"panicked at|^failures:|^error(?:\[|:)|^FAILED |^E\s|^_{3,}.*_{3,}$")
    selected: set[int] = set()
    for index, line in enumerate(lines):
        if marker.search(line):
            selected.update(range(max(0, index - 2), min(len(lines), index + 18)))
    return "\n".join(lines[index] for index in sorted(selected))[:24000]


def run_step(
    name: str, command: Sequence[str], *, cwd: Path, output: Path,
    environment: dict[str, str], timeout: float = STEP_TIMEOUT_S,
    summary: Path | None = None,
) -> dict[str, Any]:
    """Execute one gate; a failed command remains a failed record and exit code."""
    log_path = output / f"{name}.log"
    started = time.monotonic()
    record: dict[str, Any] = {
        "id": name, "command": list(command), "status": "failed",
        "exit_code": None, "log": log_path.name,
    }
    print(f"::group::{name}", flush=True)
    print(subprocess.list2cmdline(command), flush=True)
    with log_path.open("wb") as log:
        process = None
        try:
            process = subprocess.Popen(
                command, cwd=cwd, env=environment, stdout=log,
                stderr=subprocess.STDOUT, start_new_session=os.name == "posix",
            )
            record["exit_code"] = process.wait(timeout=timeout)
            record["status"] = "passed" if process.returncode == 0 else "failed"
        except subprocess.TimeoutExpired:
            record["status"] = "timed_out"
            assert process is not None
            stop_process_tree(process)
            record["exit_code"] = process.returncode
        except OSError as error:
            record["error"] = str(error)
            log.write(str(error).encode("utf-8", errors="replace"))
        finally:
            record["duration_seconds"] = round(time.monotonic() - started, 3)
            record["process_exited"] = process is None or process.poll() is not None
    # Full output remains in the artifact; surface failures before the tail
    # so a workspace's last successful crate cannot hide the failing assertion.
    text = log_path.read_text(encoding="utf-8", errors="replace")
    if record["status"] != "passed":
        excerpt = failure_excerpt(text) or text[-16000:]
        (output / f"{name}.failure.txt").write_text(excerpt, encoding="utf-8")
        print(f"::error title={name}::{name}: {record['status']} (exit {record['exit_code']})", flush=True)
        print(excerpt, flush=True)
        if summary is not None:
            with summary.open("a", encoding="utf-8") as stream:
                stream.write(f"\n### Failed: {name}\n\nExit: {record['exit_code']}. Full log: `{log_path.name}`.\n\n")
                stream.write("```text\n" + excerpt.replace("```", "~~~") + "\n```\n")
    else:
        print(text[-16000:], flush=True)
    print(f"{name}: {record['status']} (exit {record['exit_code']}, {record['duration_seconds']} s)", flush=True)
    print("::endgroup::", flush=True)
    return record


def accepted_matrix_row_names() -> list[str] | None:
    """Row names of the accepted benchmark's pure matrix_rows table.

    Derived from tools/benchmarks/ipc_memory.py itself so acceptance and
    execution share one row table instead of a drifting copy. Returns None
    when the table cannot be loaded or is not uniquely named; acceptance
    then fails closed.
    """
    try:
        spec = importlib.util.spec_from_file_location(
            "c-two-ipc-memory-benchmark-acceptance", IPC_MEMORY_BENCHMARK)
        if spec is None or spec.loader is None:
            return None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        names = [str(row["name"]) for row in module.matrix_rows()]
    except Exception:
        return None
    if not names or len(names) != len(set(names)):
        return None
    return names


def matrix_evidence_problem(evidence_dir: Path) -> str | None:
    """Explain why retained matrix evidence is not the required full stats run.

    A clean benchmark exit alone is not acceptance: an --only subset can also
    exit 0, and header flags alone do not prove any row ran. The evidence must
    carry the complete row table derived from the accepted benchmark, passing
    strict-integer totals, one agreed native hash mapped to every row, and
    existing per-row result files inside the evidence directory. Internal
    memory-snapshot and workload semantics stay owned by the benchmark and its
    harness tests; this is receipt validation, not a benchmark re-run.
    """
    expected = accepted_matrix_row_names()
    if expected is None:
        return "accepted benchmark row table is unavailable; cannot validate matrix completeness"
    try:
        matrix = json.loads((evidence_dir / "matrix.json").read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        return f"matrix evidence unreadable: {error}"
    if not isinstance(matrix, dict):
        return "matrix evidence is not a JSON object"
    if matrix.get("schema") != "c-two.ipc-memory-matrix.v1":
        return f"unexpected matrix evidence schema: {matrix.get('schema')!r}"
    if matrix.get("complete") is not True:
        return "matrix evidence is incomplete: an --only subset or interrupted rows must not pass"
    if matrix.get("memory_stats") is not True or matrix.get("require_memory_stats") is not True:
        return "matrix evidence was not produced with --memory-stats --require-memory-stats"
    if matrix.get("allow_unavailable_stats_after_shutdown") is not False:
        return "matrix evidence used the post-shutdown stats exemption"
    rows = matrix.get("rows")
    if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
        return "matrix evidence rows are not a list of objects"
    names = [row.get("name") for row in rows]
    if names != expected:
        return f"matrix rows {names!r} are not the complete unique accepted table {expected!r}"
    if matrix.get("rows_not_selected") != [] or matrix.get("failures") != []:
        return (
            "matrix evidence skipped rows or recorded driver failures: "
            f"rows_not_selected={matrix.get('rows_not_selected')!r} failures={matrix.get('failures')!r}"
        )
    totals = matrix.get("totals")
    if not isinstance(totals, dict):
        return "matrix evidence carries no totals object"
    for field, wanted in (
        ("rows_total", len(expected)), ("rows_selected", len(expected)),
        ("rows_not_selected", 0), ("passed", len(expected)), ("failed", 0),
    ):
        value = totals.get(field)
        # Receipt validation reads strict integers: True is not 1 here.
        if not isinstance(value, int) or isinstance(value, bool) or value != wanted:
            return f"matrix totals[{field}] is {value!r}, not the strict integer {wanted}"
    native = matrix.get("native")
    if not isinstance(native, dict) or native.get("agreement") is not True:
        return "matrix evidence lacks agreeing native provenance across rows"
    digest = native.get("single_installed_hash")
    if (
        not isinstance(digest, str) or len(digest) != 64
        or any(character not in "0123456789abcdef" for character in digest)
    ):
        return f"matrix native hash is not a SHA-256 digest: {digest!r}"
    if native.get("rows_missing_provenance") != [] or native.get("rows_inconsistent") != []:
        return "matrix evidence has rows with missing or inconsistent native provenance"
    per_row = native.get("per_row")
    if (
        not isinstance(per_row, dict) or sorted(per_row) != sorted(expected)
        or any(per_row.get(name) != digest for name in expected)
    ):
        return "matrix evidence does not map every row to the single agreed native hash"
    evidence_root = evidence_dir.resolve()
    for row in rows:
        name = row["name"]
        if row.get("ok") is not True:
            return f"matrix row {name!r} did not pass"
        exit_code = row.get("exit_code")
        if not isinstance(exit_code, int) or isinstance(exit_code, bool) or exit_code != 0:
            return f"matrix row {name!r} exit_code is {exit_code!r}, not integer 0"
        if row.get("terminated_by_matrix") is not False:
            return f"matrix row {name!r} was terminated by the matrix"
        result_file = row.get("result_file")
        expected_file = f"rows/{name}.json"
        # The benchmark records str(Path.relative_to(...)), so Windows
        # receipts use backslashes. Validate the exact portable relative
        # name before resolving it, including when auditing them on Unix.
        if not isinstance(result_file, str) or result_file.replace("\\", "/") != expected_file:
            return f"matrix row {name!r} result_file is {result_file!r}, not {expected_file}"
        result_path = evidence_dir / expected_file
        if not result_path.resolve().is_relative_to(evidence_root):
            return f"matrix row {name!r} result file is not inside the evidence directory: {result_file!r}"
        if not result_path.is_file():
            return f"matrix row {name!r} result file is missing: {result_file!r}"
    return None


def npm_command(*arguments: str) -> list[str]:
    if os.name != "nt":
        return ["npm", *arguments]
    # CreateProcess does not execute npm.cmd directly. Use the JavaScript entry
    # point bundled beside setup-node's node.exe without introducing a shell.
    node = Path(shutil.which("node") or "node.exe")
    script = node.parent / "node_modules/npm/bin/npm-cli.js"
    return [str(node), str(script), *arguments]


def platform_fastdb_library() -> str:
    if os.name == "nt":
        return "fastdb.lib"
    if sys.platform == "darwin":
        return "libfastdb.dylib"
    return "libfastdb.so"


def validate_system_lib_dir(raw: Path) -> tuple[Path | None, str | None]:
    """Resolve and validate the prepared CoreSDK lib directory, or explain why."""
    if not raw.is_absolute():
        return None, f"{FASTDB_SYSTEM_LIB_DIR_ENV} must be an absolute path: {raw}"
    resolved = raw.resolve()
    if not resolved.is_dir():
        return None, f"prepared FastDB CoreSDK lib directory is missing: {resolved}"
    library = resolved / platform_fastdb_library()
    if not library.is_file():
        return None, f"prepared FastDB CoreSDK is missing {library.name}: {library}"
    return resolved, None


def system_mode_environment(base: dict[str, str], lib_dir: Path) -> dict[str, str]:
    """Link core/RustSDK consumers against the published system CoreSDK."""
    environment = dict(base)
    environment[FASTDB_LINK_MODE_ENV] = "system"
    environment[FASTDB_SYSTEM_LIB_DIR_ENV] = str(lib_dir)
    # System-linked consumer binaries resolve fastdb.dll through PATH.
    separator = ";" if os.name == "nt" else ":"
    path_keys = [key for key in environment if key.upper() == "PATH"]
    existing = environment[path_keys[0]] if path_keys else ""
    for key in path_keys:
        environment.pop(key)
    environment["PATH"] = f"{lib_dir}{separator}{existing}" if existing else str(lib_dir)
    if os.name != "nt":
        loader = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        environment[loader] = str(lib_dir) + ":" + environment.get(loader, "")
    return environment


def source_mode_environment(base: dict[str, str]) -> dict[str, str]:
    """Drop system-mode overrides so app workspaces use their Git-patch source builds."""
    environment = dict(base)
    environment[FASTDB_LINK_MODE_ENV] = "source"
    environment.pop(FASTDB_SYSTEM_LIB_DIR_ENV, None)
    # Use Ninja on MSVC for the statically linked app workspaces.
    if os.name == "nt":
        environment["CMAKE_GENERATOR"] = "Ninja"
    return environment


def gate_environment(
    name: str, base: dict[str, str], system_lib_dir: Path | None, source_gates: frozenset[str]
) -> dict[str, str]:
    if name in source_gates:
        environment = source_mode_environment(base)
        if name == "python-native-test":
            environment["PYO3_PYTHON"] = str(ROOT / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python"))
        return environment
    return system_mode_environment(base, system_lib_dir) if system_lib_dir is not None else dict(base)


def source_platform() -> str:
    return "windows" if os.name == "nt" else "macos" if sys.platform == "darwin" else "linux"


def gates(python: str, output: Path, scope: str, *, target_platform: str | None = None) -> list[Gate]:
    target_platform = target_platform or source_platform()
    if target_platform not in {"linux", "macos", "windows"}:
        raise ValueError(f"Unsupported source platform: {target_platform}")
    suffix = ".exe" if target_platform == "windows" else ""
    executable = f"c3{suffix}"
    retained_cli = output / "cli" / executable
    conduit_executable = f"c4{suffix}"
    retained_conduit = output / "conduit" / conduit_executable
    attestor = ROOT / "core/target/debug" / ("c2-route-scope-attestor.exe" if target_platform == "windows" else "c2-route-scope-attestor")
    venv_python = ROOT / ".venv" / ("Scripts/python.exe" if target_platform == "windows" else "bin/python")
    def cargo(name: str, manifest: str, *arguments: str) -> Gate:
        return name, ["cargo", "test", "--locked", "--manifest-path", manifest, *arguments], ()

    # This actual foreign-owner fixture needs an elevated Windows token. Keep
    # ordinary-user cargo tests usable, but run it explicitly on hosted native
    # Windows lanes instead of leaving its ignored marker as a coverage gap.
    windows_identity = [cargo(
        "windows-pipe-identity-test", "core/Cargo.toml", "-p", "c2-local",
        "--test", "windows_identity",
        "foreign_object_owner_rejects_connect_and_listener_join",
        "--", "--ignored", "--exact",
    )] if target_platform == "windows" else []

    if scope == LOCAL_PLATFORM_SCOPE:
        # Include native integration tests and Core
        # call-state tests at each implementation stage, without SDK matrices.
        return [cargo("local-platform-tests", "core/Cargo.toml", "--no-fail-fast",
                      "-p", "c2-config", "-p", "c2-error", "-p", "c2-local-security", "-p", "c2-local",
                      "-p", "c2-mem", "-p", "c2-mem-ffi", "-p", "c2-wire",
                      "-p", "c2-ipc", "-p", "c2-server", "-p", "c2-http", "-p", "c2-mesh", "-p", "c2-core"), *windows_identity]
    is_windows_arm = target_platform == "windows" and platform.machine().lower() in {"arm64", "aarch64"}
    if (scope not in SCOPES
            or (scope == "java" and is_windows_arm)
            or (scope == "py310" and (target_platform != "linux" or platform.machine().lower() not in {"x86_64", "amd64"}))
            or (scope == "wheel" and target_platform != "windows")):
        raise ValueError(f"Unsupported source scope {scope!r} on {target_platform}/{platform.machine()}")

    test_applications = scope in {"rust", PYTHON_SCOPE}
    fastdb_typescript = "../fastdb/ts/fastdb4ts"
    c2_mem_typescript = "core/foundation/c2-mem-ffi/bindings/typescript"
    selected = [
        # Syntax-only coverage uses x64 on Windows; no native ARM64 3.10
        # interpreter exists. All runtime gates use the selected native Python.
        ("python310-install", ["uv", "python", "install", "3.10-windows-x86_64-none" if target_platform == "windows" else "3.10"], ()),
        ("fastdb-npm-install", npm_command("ci", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline", "--prefix", fastdb_typescript), ()),
        # The persistent generated-client regression is part of the ordinary
        # suite, before the payload matrix's independent WASM/package build.
        ("fastdb-wasm-build", [python, str(ROOT / "tools/ci/source_prerequisites.py"), "wasm"], ()),
        ("fastdb-npm-build", [python, str(ROOT / "tools/ci/source_prerequisites.py"), "fastdb"], ("fastdb-npm-install", "fastdb-wasm-build")),
        ("c2-mem-npm-install", npm_command("ci", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline", "--prefix", c2_mem_typescript), ()),
        # The Node tests' native peer is a Core workspace member and builds
        # offline. Building c2-mem-ffi alone does not fetch the server's
        # dependencies.
        ("core-dependencies", ["cargo", "fetch", "--locked", "--manifest-path", "core/Cargo.toml"], ()),
        ("c2-mem-build", ["node", f"{c2_mem_typescript}/scripts/build-runtime.mjs"], ("c2-mem-npm-install", "core-dependencies")),
        ("c2-mem-node-tests", npm_command("test", "--ignore-scripts", "--prefix", c2_mem_typescript), ("c2-mem-build",)),
        ("c2-mem-node-package", npm_command("run", "pack:check", "--prefix", c2_mem_typescript, "--", "--prepared"), ("c2-mem-build",)),
        ("core-check", ["cargo", "check", "--locked", "--manifest-path", "core/Cargo.toml", "--workspace", "--all-targets"], ()),
        # This subsumes the focused local-platform gate and integration targets.
        ("core-test", ["cargo", "test", "--locked", "--manifest-path", "core/Cargo.toml", "--workspace", "--no-fail-fast"],
         ("fastdb-npm-install", "c2-mem-npm-install")),
        ("cli-build", ["cargo", "build", "--locked", "--manifest-path", "cli/Cargo.toml", "--bins"], ()),
        ("route-scope-attestor-build", [python, str(ROOT / "tools/dev/build_route_scope_attestor.py")], ("core-dependencies",)),
        cargo("cli-test", "cli/Cargo.toml"),
        # Retain the CLI only after every gate that can relink it has run.
        # Windows relinks are not byte-stable, so a copy taken before cli-test
        # would not match the binary every later gate and receipt actually uses.
        ("cli-artifact", [python, "-c",
                          "from pathlib import Path; import shutil, sys; "
                          "target = Path(sys.argv[2]); target.parent.mkdir(parents=True, exist_ok=True); "
                          "shutil.copy2(sys.argv[1], target)",
                          str(ROOT / "core/target/debug" / executable), str(retained_cli)],
         ("cli-test" if test_applications else "cli-build",)),
        ("cli-smoke", [python, "-c",
                       "from pathlib import Path; import os, subprocess, sys, sysconfig; "
                       "sys.path.insert(0, str(Path.cwd())); "
                       "from tools.ci.windows_wheel_smoke import clean_environment, windows_architecture; "
                       "binary = Path(sys.argv[1]); "
                       "os.name == 'nt' and windows_architecture((binary,), sysconfig.get_platform()); "
                       "env = clean_environment(); "
                       "[subprocess.run([str(binary), *args], env=env, check=True) for args in "
                       "[ ['--version'], ['--help'], ['contract','--help'], ['endpoint','--help'], ['registry','--help'] ]]", str(retained_cli)], ("cli-artifact",)),
        ("conduit-build", ["cargo", "build", "--locked", "--manifest-path", "conduit/Cargo.toml", "--bins"], ()),
        ("conduit-test", ["cargo", "test", "--locked", "--manifest-path", "conduit/Cargo.toml"], ("conduit-build",)),
        ("conduit-artifact", [python, "-c",
                              "from pathlib import Path; import shutil, sys; "
                              "target = Path(sys.argv[2]); target.parent.mkdir(parents=True, exist_ok=True); "
                              "shutil.copy2(sys.argv[1], target)",
                              str(ROOT / "core/target/debug" / conduit_executable), str(retained_conduit)],
         ("conduit-test" if test_applications else "conduit-build",)),
        ("conduit-smoke", [python, "-c",
                            "import subprocess,sys; [subprocess.run([sys.argv[1],*args],check=True) for args in "
                            "[ ['--version'], ['--help'], ['relay','--help'], ['bridge','--help'] ]]",
                            str(retained_conduit)], ("conduit-artifact",)),
        ("rust-sdk-test", ["cargo", "test", "--locked", "--manifest-path", "sdk/rust/Cargo.toml", "--all-features"],
         ("conduit-artifact",)),
        ("fastdb-wheel-build", ["uv", "run", "--isolated", "--no-project", "--python", python, "--with", "pip", "python", "-m", "pip", "wheel", "--no-deps", "--wheel-dir", str(output / "wheels/fastdb"), "fastdb4py==0.4.1"], ()),
        ("python-wheel-build", ["uv", "build", "--wheel", "--python", python, "--out-dir", str(output / "wheels/c-two"), "--no-create-gitignore", "sdk/python"], ()),
        ("wheel-consumer", [python, str(ROOT / "tools/ci/windows_wheel_smoke.py"),
                                    "--fastdb-wheel", str(output / "wheels/fastdb"),
                                    "--c-two-wheel", str(output / "wheels/c-two"),
                                    "--c4", str(retained_conduit),
                                    "--receipt", str(output / "installed-wheel-full-receipt.v1.json")],
         ("fastdb-wheel-build", "python-wheel-build", "conduit-artifact")),
        ("windows-standard-user-consumer", ["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-File",
                                             str(ROOT / "tools/ci/windows_standard_user.ps1"),
                                             "-PythonExecutable", python,
                                             "-UvExecutable", shutil.which("uv") or "uv",
                                             "-Helper", str(ROOT / "tools/ci/windows_wheel_smoke.py"),
                                             "-FastdbWheel", str(output / "wheels/fastdb"),
                                             "-CTwoWheel", str(output / "wheels/c-two"),
                                             "-C4", str(retained_conduit),
                                             "-Receipt", str(output / "installed-wheel-standard-user-full-receipt.v1.json")],
         ("wheel-consumer", "conduit-artifact")),
        ("python-build", ["uv", "sync", "--locked", "--python", python], ()),
        ("python-native-test", [str(venv_python), "tools/dev/test_native.py"], ("python-build",)),
        ("source-harness-tests", ["uv", "run", "--locked", "--only-group", "ci-policy", "--python", python,
                                   "pytest", "--confcutdir=tests/repo",
                                   "tests/repo/test_windows_wheel_smoke.py", "tests/repo/test_install_c3_powershell.py",
                                   "tests/repo/test_install_c4_powershell.py",
                                   "-q", "--timeout=30", f"--junitxml={output / 'source-harness-tests.xml'}"],
         ("cli-artifact", "conduit-artifact")),
        # The matrix launches workers using the venv established by python-build.
        # The artifact manifest binds the matrix evidence to this run.
        (IPC_MEMORY_GATE, ["uv", "run", "--no-sync", "python", str(IPC_MEMORY_BENCHMARK),
                           "--mode", "matrix", "--output-dir", str(output / IPC_MEMORY_EVIDENCE_DIR),
                           "--memory-stats", "--require-memory-stats",
                           "--child-timeout", str(IPC_MEMORY_CHILD_TIMEOUT_S),
                           "--row-timeout", str(IPC_MEMORY_ROW_TIMEOUT_S)],
         ("python-build",)),
        ("typescript-packages", [python, str(ROOT / "tools/ci/source_prerequisites.py"), "packages", "--output", str(output / "npm")],
         ("fastdb-npm-build", "c2-mem-node-tests", "c2-mem-node-package")),
        ("python-suite", [python, str(ROOT / "tools/dev/test_python.py"),
                          "--python", str(venv_python), "--c3", str(retained_cli), "--c4", str(retained_conduit),
                          "--route-scope-attestor", str(attestor),
                          "--workers", "2", "--output", str(output / "python-suite"),
                          "--fastdb-package", str(output / "npm/fastdb4ts.tgz"),
                          "--c2-mem-package", str(output / "npm/c2-mem-ffi.tgz"),
                          "--typescript-package", str(output / "npm/typescript.tgz")],
         ("python-build", "fastdb-npm-build", "c2-mem-node-tests", "cli-artifact", "conduit-artifact", "python310-install", "typescript-packages", "route-scope-attestor-build")),
    ]
    app_artifacts = {"cli-build", "cli-artifact", "conduit-build", "conduit-artifact"}
    app_smokes = {"cli-smoke", "conduit-smoke"}
    app_tests = {"cli-test", "conduit-test"}
    node_install = {"fastdb-npm-install", "c2-mem-npm-install"}
    node_gates = node_install | {
        "fastdb-wasm-build", "fastdb-npm-build", "core-dependencies", "c2-mem-build",
        "c2-mem-node-tests", "c2-mem-node-package", "typescript-packages",
    }
    python_gates = node_gates | app_artifacts | {"python310-install", "route-scope-attestor-build"}
    wheel_gates = {"fastdb-wheel-build", "python-wheel-build", "wheel-consumer"}

    if scope == "rust":
        included = app_artifacts | app_smokes | app_tests | node_install | {"core-test", "rust-sdk-test"}
        if target_platform == "linux":
            included |= wheel_gates | {"core-check"}
        if target_platform == "windows":
            included.add("source-harness-tests")
        return [gate for gate in selected if gate[0] in included] + windows_identity
    if scope == "wheel":
        included = wheel_gates | {"conduit-build", "conduit-artifact", "conduit-smoke", "windows-standard-user-consumer"}
    elif scope == "java":
        included = app_artifacts | {"python-build", "java-validation"}
        selected.append(
            ("java-validation", [python, str(ROOT / "tools/ci/test_java.py"),
                                 "--python", str(venv_python), "--c3", str(retained_cli), "--c4", str(retained_conduit),
                                 "--output", str(output / "java-validation")],
             ("python-build", "cli-artifact", "conduit-artifact"))
        )
    elif scope == "py310":
        included = (python_gates - {"python310-install"}) | {"python310-build", "python310-suite"}
        python310 = output / ".venv-py310" / "bin/python"
        selected.extend([
            ("python310-build", ["uv", "sync", "--locked", "--python", python], ()),
            ("python310-suite", [python, str(ROOT / "tools/dev/test_python.py"),
                                 "--python", str(python310), "--c3", str(retained_cli), "--c4", str(retained_conduit),
                                 "--route-scope-attestor", str(attestor),
                                 "--ordinary-only", "--workers", "2", "--output", str(output / "python310-suite"),
                                 "--fastdb-package", str(output / "npm/fastdb4ts.tgz"),
                                 "--c2-mem-package", str(output / "npm/c2-mem-ffi.tgz"),
                                 "--typescript-package", str(output / "npm/typescript.tgz")],
             ("python310-build", "cli-artifact", "conduit-artifact", "typescript-packages", "route-scope-attestor-build")),
        ])
    else:
        included = python_gates | app_smokes | {"python-build", "python-native-test", "python-suite"}
        if scope == PYTHON_SCOPE:
            included |= app_tests
        else:
            included.add(IPC_MEMORY_GATE)
    return [gate for gate in selected if gate[0] in included]



def retained_artifacts(output: Path):
    # pytest's basetemp contains disposable npm installs and compiled harness
    # trees. Keep receipts, plans, node IDs, logs and JUnit, as in the old gates.
    scratch_parents = {"python-suite/ordinary", "python-suite/portable", "python-suite/typescript", "python310-suite/ordinary", "java-validation"}
    for directory, children, files in os.walk(output):
        parent = Path(directory)
        if parent == output and ".venv-py310" in children:
            children.remove(".venv-py310")
        if parent.relative_to(output).as_posix() in scratch_parents and "tmp" in children:
            children.remove("tmp")
        for filename in sorted(files):
            if filename != "run-evidence.json":
                yield parent / filename


def write_evidence(output: Path, evidence: dict[str, Any]) -> None:
    temporary = output / "run-evidence.json.tmp"
    temporary.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    temporary.replace(output / "run-evidence.json")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected-c-two-sha", required=True)
    parser.add_argument("--expected-fastdb-sha", required=True)
    parser.add_argument("--fastdb-system-lib-dir", type=Path, default=None,
                        help="absolute lib directory of the verified official FastDB "
                             "CoreSDK; supplies system link mode to core/RustSDK "
                             "consumer gates while app gates keep source mode")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--scope", choices=SCOPES, required=True)
    parser.add_argument("--timeout", type=float, default=2700,
                        help="aggregate validation budget in seconds; leaves time for CI evidence upload")
    options = parser.parse_args(argv)
    if not 0 < options.timeout <= 7200:
        parser.error("--timeout must be positive and at most 7200 seconds")
    deadline = time.monotonic() + options.timeout
    output = options.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    environment = os.environ.copy()
    # All workspaces share dependencies. Consumers use a retained CLI so
    # later Cargo invocations cannot silently change the tested bytes.
    environment["CARGO_TARGET_DIR"] = str(ROOT / "core/target")
    suffix = ".exe" if source_platform() == "windows" else ""
    executable = f"c3{suffix}"
    retained_cli = output / "cli" / executable
    conduit_executable = f"c4{suffix}"
    retained_conduit = output / "conduit" / conduit_executable
    environment.update({
        "C2_ENV_FILE": "", "C2_RELAY_ANCHOR_ADDRESS": "", "PYTHONUTF8": "1",
        # All consumers use the retained CLI; the Python executor creates
        # and validates its own complete matrix receipts under python-suite/.
        "C2_PORTABLE_MATRIX_C3_BIN": str(retained_cli),
        "CTWO_TEST_C3_BIN": str(retained_cli),
        "CTWO_TEST_C4_BIN": str(retained_conduit),
        "C2_PORTABLE_MATRIX_C4_BIN": str(retained_conduit),
    })
    sources = {}
    for name, path, expected in (
        ("c-two", ROOT, options.expected_c_two_sha),
        ("fastdb", ROOT.parent / "fastdb", options.expected_fastdb_sha),
    ):
        result = capture(["git", "rev-parse", "HEAD"], path)
        sources[name] = {"expected_sha": expected, "actual_sha": result.get("output"), "verified": result.get("exit_code") == 0 and result.get("output") == expected}
    target_platform = source_platform()
    selected_gates = gates(sys.executable, output, options.scope)
    applicable = {name for name, _, _ in selected_gates}
    source_gates = source_mode_gates(options.scope, target_platform)
    system_lib_dir: Path | None = None
    fastdb_sdk_error: str | None = None
    if options.fastdb_system_lib_dir is not None:
        system_lib_dir, fastdb_sdk_error = validate_system_lib_dir(options.fastdb_system_lib_dir)
    elif options.scope in SYSTEM_SDK_SCOPES:
        fastdb_sdk_error = (
            f"{options.scope} scope requires --fastdb-system-lib-dir from "
            ".github/scripts/prepare_fastdb_sdk.py"
        )
    missing_source_gates = sorted(source_gates - applicable)
    if missing_source_gates:
        fastdb_sdk_error = f"source-mode gate names no longer exist: {', '.join(missing_source_gates)}"
    toolchains = {
        "python": [sys.executable, "--version"], "rustc": ["rustc", "-vV"],
        "cargo": ["cargo", "--version"],
        "msvc": ["cl"] if os.name == "nt" else ["false"],
        "identity": ["whoami", "/all"] if os.name == "nt" else ["id"],
    }
    if options.scope != LOCAL_PLATFORM_SCOPE:
        toolchains.update({
            "uv": ["uv", "--version"], "cmake": ["cmake", "--version"],
            "swig": ["swig", "-version"],
        })
    if "fastdb-npm-install" in applicable:
        toolchains.update({
            "node": ["node", "-p", "JSON.stringify({version:process.version,arch:process.arch})"],
            "npm": npm_command("--version"),
        })
    if "fastdb-wasm-build" in applicable and os.environ.get("EMSDK"):
        toolchains["emscripten"] = [
            sys.executable, str(Path(os.environ["EMSDK"]) / "upstream/emscripten/emcc.py"), "--version",
        ]
    if "java-validation" in applicable:
        toolchains.update({
            "java": ["java", "-version"],
            "javac": ["javac", "-version"],
            "mvn": [shutil.which("mvn.cmd" if os.name == "nt" else "mvn") or shutil.which("mvn") or "mvn", "--version"],
        })
    evidence: dict[str, Any] = {
        "schema": "c-two.source-run-evidence.v1",
        "platform": source_platform(),
        "scope": options.scope,
        "applicable_gates": [name for name, _, _ in selected_gates],
        "started_at": datetime.now(timezone.utc).isoformat(),
        "status": "running", "sources": sources,
        "fastdb_sdk": {
            "system_lib_dir": str(system_lib_dir) if system_lib_dir else None,
            "expected_library": platform_fastdb_library(),
            "source_mode_gates": sorted(source_gates & applicable),
        },
        "workflow_sha": os.environ.get("C2_WORKFLOW_SHA"),
        "run_id": os.environ.get("GITHUB_RUN_ID"),
        "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
        "runner": {"requested_label": os.environ.get("C2_RUNNER_LABEL"), "os": platform.platform(), "machine": platform.machine(), "python_platform": sysconfig.get_platform(), "image": os.environ.get("ImageOS"), "image_version": os.environ.get("ImageVersion")},
        "toolchains": {name: capture(command, ROOT) for name, command in toolchains.items()},
        "steps": [], "artifacts": [],
    }
    write_evidence(output, evidence)
    if not all(source["verified"] for source in sources.values()):
        evidence["error"] = "Checked-out source SHA does not match the requested immutable source."
    elif fastdb_sdk_error is not None:
        evidence["error"] = fastdb_sdk_error
    else:
        def execute(name: str, command: Sequence[str]) -> dict[str, Any]:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return {"id": name, "command": list(command), "status": "not_run",
                        "reason": "aggregate validation deadline exhausted"}
            child_environment = gate_environment(name, environment, system_lib_dir, source_gates)
            if name == "python310-build":
                child_environment["UV_PROJECT_ENVIRONMENT"] = str(output / ".venv-py310")
            return run_step(name, command, cwd=ROOT, output=output,
                            environment=child_environment,
                            timeout=min(remaining, GATE_TIMEOUT_S.get(name, STEP_TIMEOUT_S)),
                            summary=Path(environment["GITHUB_STEP_SUMMARY"])
                            if environment.get("GITHUB_STEP_SUMMARY") else None)

        with ThreadPoolExecutor(max_workers=4) as setup:
            pending = {name: setup.submit(execute, name, command)
                       for name, command, dependencies in selected_gates
                       if name in INDEPENDENT_SETUP_GATES and not dependencies}
            for name, command, dependencies in selected_gates:
                passed = {step["id"] for step in evidence["steps"] if step["status"] == "passed"}
                missing = [dependency for dependency in dependencies if dependency not in passed]
                if missing:
                    record = {"id": name, "command": command, "status": "not_run", "reason": f"prerequisites did not pass: {', '.join(missing)}"}
                else:
                    record = pending[name].result() if name in pending else execute(name, command)
                    if name == IPC_MEMORY_GATE and record["status"] == "passed":
                        problem = matrix_evidence_problem(output / IPC_MEMORY_EVIDENCE_DIR)
                        if problem is not None:
                            record["status"] = "failed"
                            record["evidence_problem"] = problem
                            print(f"::error title={name} evidence::{problem}", flush=True)
                            if environment.get("GITHUB_STEP_SUMMARY"):
                                with Path(environment["GITHUB_STEP_SUMMARY"]).open("a", encoding="utf-8") as summary:
                                    summary.write(f"\n### Failed: {name} evidence\n\n{problem}\n")
                evidence["steps"].append(record)
                write_evidence(output, evidence)
                if name == "python310-suite":
                    receipt = output / "python310-suite/run.json"
                    cleanup_confirmed = record["status"] == "not_run"
                    if receipt.is_file():
                        suite = json.loads(receipt.read_text(encoding="utf-8"))
                        cleanup_confirmed = suite["status"] in {"passed", "failed"} and all(
                            step["cleanup_confirmed"] and step["process_exited"] for step in suite["steps"]
                        )
                    if cleanup_confirmed:
                        for scratch in (output / ".venv-py310", output / "python310-suite/ordinary/tmp"):
                            if scratch.is_dir():
                                shutil.rmtree(scratch)
                    record["scratch_cleanup"] = "completed" if cleanup_confirmed else "retained_unconfirmed"
    evidence["status"] = "passed" if evidence["steps"] and all(step["status"] == "passed" for step in evidence["steps"]) and "error" not in evidence else "failed"
    for artifact in retained_artifacts(output):
        if artifact.is_file():
            evidence["artifacts"].append({"path": artifact.relative_to(output).as_posix(), "sha256": hashlib.sha256(artifact.read_bytes()).hexdigest(), "bytes": artifact.stat().st_size})
    evidence["finished_at"] = datetime.now(timezone.utc).isoformat()
    write_evidence(output, evidence)
    print(f"Run evidence: {output / 'run-evidence.json'} ({evidence['status']})", flush=True)
    return 0 if evidence["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
