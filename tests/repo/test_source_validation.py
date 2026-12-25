from __future__ import annotations

import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import shutil
import signal
import socket
import sys
from types import SimpleNamespace

import pytest


def _runner():
    path = Path(__file__).resolve().parents[2] / "tools/ci/source_validation.py"
    spec = importlib.util.spec_from_file_location("source_validation", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _benchmark():
    path = Path(__file__).resolve().parents[2] / "tools/benchmarks/ipc_memory.py"
    spec = importlib.util.spec_from_file_location("_ipc_memory_benchmark_gate_test", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_failure_keeps_exit_code_and_does_not_prevent_next_gate(tmp_path):
    runner = _runner()
    arguments = {"cwd": tmp_path, "output": tmp_path, "environment": os.environ.copy()}
    failure = runner.run_step("fails", [sys.executable, "-c", "print('compiler evidence'); raise SystemExit(7)"], **arguments)
    success = runner.run_step("next", [sys.executable, "-c", "print('next gate ran')"], **arguments)
    assert failure["status"] == "failed" and failure["exit_code"] == 7
    assert "compiler evidence" in (tmp_path / "fails.log").read_text()
    assert success["status"] == "passed" and success["exit_code"] == 0


def test_workspace_failure_survives_later_successful_crate_output(tmp_path, capsys):
    summary = tmp_path / "step-summary.md"
    assertion = "ClientCacheCloseReport { unconfirmed: [\"malformed-no-io\"] }"
    diagnostic = "thread 'observed_close' panicked at pool.rs:2651:13:\n" + assertion
    child = tmp_path / "workspace_output.py"
    child.write_text(f"print({diagnostic!r})\nprint('later crate passed\\n' * 3000)\nraise SystemExit(101)\n")
    record = _runner().run_step(
        "core-test",
        [sys.executable, str(child)],
        cwd=tmp_path, output=tmp_path,
        environment=os.environ.copy(), summary=summary,
    )
    assert record["status"] == "failed" and record["exit_code"] == 101
    assert assertion in capsys.readouterr().out
    assert assertion in summary.read_text()
    assert assertion in (tmp_path / "core-test.failure.txt").read_text()
    assert (tmp_path / "core-test.log").read_text().count("later crate passed") == 3000


def test_timeout_records_failure_and_reaps_child(tmp_path):
    record = _runner().run_step(
        "timeout", [sys.executable, "-c", "import time; print('started', flush=True); time.sleep(60)"],
        cwd=tmp_path, output=tmp_path, environment=os.environ.copy(), timeout=0.3,
    )
    assert record["status"] == "timed_out"
    assert record["process_exited"] is True
    assert record["exit_code"] != 0
    assert "started" in (tmp_path / "timeout.log").read_text()


@pytest.mark.skipif(os.name != "posix", reason="POSIX process-session cancellation")
@pytest.mark.parametrize("driver", ["python-suite", "ipc-memory-matrix"])
def test_timeout_reaps_independent_session_owned_by_nested_driver(tmp_path, driver):
    root = Path(__file__).resolve().parents[2]
    ready = tmp_path / "ready.json"
    child = tmp_path / "owned_child.py"
    child.write_text(
        "import json, os, signal, socket, time\n"
        "from pathlib import Path\n"
        "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
        "listener = socket.socket(); listener.bind(('127.0.0.1', 0)); listener.listen()\n"
        f"Path({str(ready)!r}).write_text(json.dumps([os.getpid(), listener.getsockname()[1]]))\n"
        "while True: time.sleep(1)\n"
    )
    controller = tmp_path / "controller.py"
    common = f"import os, sys\nfrom pathlib import Path\nsys.path.insert(0, {str(root)!r})\n"
    if driver == "python-suite":
        body = (
            "from tools.dev.test_python import run_step\n"
            f"run_step([sys.executable, {str(child)!r}], Path({str(tmp_path / 'nested')!r}), os.environ.copy(), 60)\n"
        )
    else:
        body = (
            "from types import SimpleNamespace\n"
            "from tools.benchmarks import ipc_memory as matrix\n"
            "original_spawn = matrix.subprocess.Popen\n"
            "def spawn(command, *args, **kwargs):\n"
            f"    if kwargs.get('start_new_session'): command = [sys.executable, {str(child)!r}]\n"
            "    return original_spawn(command, *args, **kwargs)\n"
            "matrix.subprocess.Popen = spawn\n"
            f"matrix.run_matrix(SimpleNamespace(output_dir=Path({str(tmp_path / 'nested')!r}), "
            "only='idle_small_rpc_roomy_memory', python=sys.executable, memory_stats=False, "
            "require_memory_stats=False, allow_unavailable_stats_after_shutdown=False, "
            "child_timeout=60, row_timeout=60))\n"
        )
    controller.write_text(common + body)
    command = [sys.executable, str(controller)]
    if driver == "ipc-memory-matrix":
        uv = shutil.which("uv")
        assert uv is not None, "the source runner requires uv"
        command = [uv, "run", "--no-project", "--no-sync", "--python", sys.executable,
                   "python", str(controller)]
    try:
        result = _runner().run_step(
            driver, command, cwd=tmp_path,
            output=tmp_path, environment=os.environ.copy(), timeout=2,
        )
        assert result["status"] == "timed_out" and result["process_exited"]
        pid, port = json.loads(ready.read_text())
        # This listener stays open for the child's entire lifetime. Parent
        # exit alone cannot make the bind succeed while that child survives.
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", port))
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
    finally:
        # The failing baseline must not leak the test's own escaped session.
        if ready.exists():
            pid, _ = json.loads(ready.read_text())
            try:
                if os.getpgid(pid) == pid:
                    os.killpg(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


def test_failed_prerequisite_marks_scope_failed_and_runs_independent_gate(tmp_path, monkeypatch):
    runner = _runner()
    # Exercise the Windows evidence orchestration with real portable child
    # commands; this test does not claim to execute a Windows native backend.
    monkeypatch.setattr(runner, "os", SimpleNamespace(name="nt", environ=os.environ, walk=os.walk))
    monkeypatch.setattr(runner.platform, "machine", lambda: "AMD64")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    monkeypatch.setattr(runner, "gates", lambda python, output, scope: [
        ("wheel", [sys.executable, "-c", "print('wheel built')"], ()),
        ("install", [sys.executable, "-c", "raise SystemExit(7)"], ()),
        ("dependent", [sys.executable, "-c", "raise AssertionError('must not run')"], ("wheel", "install")),
        ("independent", [sys.executable, "-c", "print('independent executed')"], ()),
    ])
    output = tmp_path / "evidence"
    result = runner.main([
        "--scope", "local-platform", "--output", str(output),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
    ])
    evidence = json.loads((output / "run-evidence.json").read_text())
    assert result == 1
    assert evidence["status"] == "failed"
    assert evidence["scope"] == "local-platform"
    assert evidence["applicable_gates"] == ["wheel", "install", "dependent", "independent"]
    assert [step["status"] for step in evidence["steps"]] == ["passed", "failed", "not_run", "passed"]
    assert evidence["steps"][1]["exit_code"] == 7
    assert not (output / "dependent.log").exists()
    assert "independent executed" in (output / "independent.log").read_text()


def test_aggregate_deadline_bounds_children_and_retains_failure_evidence(tmp_path, monkeypatch):
    runner = _runner()
    clock = [0.0]
    started = []
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    monkeypatch.setattr(runner, "gates", lambda *args: [
        ("first", ["first"], ()), ("later", ["later"], ()),
    ])

    def run(name, command, **kwargs):
        started.append((name, kwargs["timeout"]))
        clock[0] += kwargs["timeout"]
        return {"id": name, "status": "timed_out", "exit_code": -9}

    monkeypatch.setattr(runner, "run_step", run)
    output = tmp_path / "evidence"
    result = runner.main([
        "--scope", "local-platform", "--timeout", "10", "--output", str(output),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
    ])
    evidence = json.loads((output / "run-evidence.json").read_text())
    assert result == 1 and evidence["status"] == "failed"
    assert started == [("first", 10.0)]
    assert evidence["steps"][1]["status"] == "not_run"
    assert "deadline exhausted" in evidence["steps"][1]["reason"]


@pytest.mark.parametrize("target,machine,scopes", [
    ("linux", "x86_64", ("rust", "py312", "py310", "java", "python")),
    ("macos", "arm64", ("rust", "py312", "java")),
    ("windows", "AMD64", ("rust", "py312", "java", "wheel")),
    ("windows", "ARM64", ("rust", "py312", "wheel")),
])
def test_source_scopes_preserve_coverage_and_reuse_prepared_outputs(monkeypatch, target, machine, scopes):
    runner = _runner()
    monkeypatch.setattr(runner.platform, "machine", lambda: machine)
    for scope in scopes:
        gates = runner.gates(sys.executable, Path("evidence"), scope, target_platform=target)
        commands = {name: command for name, command, _ in gates}
        dependencies = {name: set(required) for name, _, required in gates}
        assert runner.source_mode_gates(scope, target) <= commands.keys()
        assert len(commands) == len(gates)
        preceding = set()
        for name, command, required in gates:
            assert set(required) <= preceding, (target, scope, name)
            preceding.add(name)
            if name in runner.INDEPENDENT_SETUP_GATES:
                assert not required
        for app in ("cli", "conduit"):
            artifact = f"{app}-artifact"
            if artifact in commands:
                producer = "test" if scope in {"rust", "python"} else "build"
                assert dependencies[artifact] == {f"{app}-{producer}"}
                after_artifact = list(commands)[list(commands).index(artifact) + 1:]
                assert all(f"{app}/Cargo.toml" not in commands[name] for name in after_artifact)
        assert ("core-check" in commands) == (scope == "rust" and target == "linux")
        assert ("windows-pipe-identity-test" in commands) == (scope == "rust" and target == "windows")
        assert ("wheel-consumer" in commands) == (scope == "wheel" or (scope == "rust" and target == "linux"))
        assert ("windows-standard-user-consumer" in commands) == (scope == "wheel")
        assert ("source-harness-tests" in commands) == (scope == "rust" and target == "windows")
        assert (runner.IPC_MEMORY_GATE in commands) == (scope == "py312")
        if scope == "rust":
            assert commands["core-test"][-2:] == ["--workspace", "--no-fail-fast"]
            if target == "linux":
                assert "--all-targets" in commands["core-check"]
            assert "--all-features" in commands["rust-sdk-test"]
            assert dependencies["core-test"] == {"fastdb-npm-install", "c2-mem-npm-install"}
            assert all("--ignore-scripts" in commands[name] for name in dependencies["core-test"])
            assert {"fastdb-wasm-build", "fastdb-npm-build", "c2-mem-build"}.isdisjoint(commands)
        else:
            assert {"core-test", "rust-sdk-test"}.isdisjoint(commands)
        if scope in {"py312", "py310", "python"}:
            assert "--ignore-scripts" in commands["c2-mem-node-tests"]
            assert "--ignore-scripts" in commands["c2-mem-npm-install"]
            assert "--prepared" in commands["c2-mem-node-package"]
        if scope in {"py312", "python"}:
            assert {"cli-smoke", "conduit-smoke", "python-native-test", "typescript-packages"} <= commands.keys()
            assert {"python-build", "cli-artifact", "conduit-artifact", "python310-install", "typescript-packages"} <= dependencies["python-suite"]
            python_command = commands["python-suite"]
            assert "--workers" in python_command and "--fastdb-package" in python_command
            suffix = ".exe" if target == "windows" else ""
            assert Path(python_command[python_command.index("--c3") + 1]) == Path("evidence/cli") / f"c3{suffix}"
            assert Path(python_command[python_command.index("--c4") + 1]) == Path("evidence/conduit") / f"c4{suffix}"
        if "wheel-consumer" in commands:
            assert "conduit-artifact" in dependencies["wheel-consumer"]
            assert "--c4" in commands["wheel-consumer"] and "--c3" not in commands["wheel-consumer"]
            assert "fastdb4py==0.4.1" in commands["fastdb-wheel-build"]
        if "source-harness-tests" in commands:
            assert dependencies["source-harness-tests"] == {"cli-artifact", "conduit-artifact"}
            assert "--only-group" in commands["source-harness-tests"] and "ci-policy" in commands["source-harness-tests"]
            assert {arg for arg in commands["source-harness-tests"] if arg.startswith("tests/")} == {
                "tests/repo/test_windows_wheel_smoke.py",
                "tests/repo/test_install_c3_powershell.py",
                "tests/repo/test_install_c4_powershell.py",
            }


def test_local_platform_scope_keeps_native_integration_coverage():
    runner = _runner()
    local = runner.gates(sys.executable, Path("evidence"), runner.LOCAL_PLATFORM_SCOPE, target_platform="linux")
    assert [name for name, _, _ in local] == ["local-platform-tests"]
    assert "c2-core" in local[0][1] and "c2-mesh" in local[0][1] and "--lib" not in local[0][1]
    windows_local = runner.gates(sys.executable, Path("evidence"), runner.LOCAL_PLATFORM_SCOPE, target_platform="windows")
    assert [name for name, _, _ in windows_local] == ["local-platform-tests", "windows-pipe-identity-test"]
    assert windows_local[1][1][-4:] == [
        "foreign_object_owner_rejects_connect_and_listener_join", "--", "--ignored", "--exact",
    ]


@pytest.mark.parametrize("target,machine", [("linux", "x86_64"), ("macos", "arm64"), ("windows", "AMD64")])
def test_java_gate_uses_same_job_peers_and_builds_its_own_rust_peer(tmp_path, monkeypatch, target, machine):
    runner = _runner()
    monkeypatch.setattr(runner.platform, "machine", lambda: machine)
    gates = runner.gates(sys.executable, tmp_path, "java", target_platform=target)
    [(_, command, dependencies)] = [gate for gate in gates if gate[0] == "java-validation"]
    assert set(dependencies) == {"python-build", "cli-artifact", "conduit-artifact"}
    assert command[:2] == [sys.executable, str(runner.ROOT / "tools/ci/test_java.py")]
    suffix = ".exe" if target == "windows" else ""
    assert Path(command[command.index("--c3") + 1]) == tmp_path / "cli" / f"c3{suffix}"
    assert Path(command[command.index("--c4") + 1]) == tmp_path / "conduit" / f"c4{suffix}"
    assert command[-2:] == ["--output", str(tmp_path / "java-validation")]


@pytest.mark.parametrize("target,machine,scope", [
    ("windows", "ARM64", "java"), ("windows", "aarch64", "java"),
    ("linux", "aarch64", "py310"), ("macos", "x86_64", "py310"), ("windows", "AMD64", "py310"),
    ("macos", "arm64", "wheel"), ("linux", "x86_64", "full"),
])
def test_unsupported_scope_is_rejected(tmp_path, monkeypatch, target, machine, scope):
    runner = _runner()
    monkeypatch.setattr(runner.platform, "machine", lambda: machine)
    with pytest.raises(ValueError, match="Unsupported source scope"):
        runner.gates(sys.executable, tmp_path, scope, target_platform=target)


def test_retained_java_evidence_excludes_tmp(tmp_path):
    evidence = tmp_path / "java-validation"
    scratch = evidence / "tmp"
    scratch.mkdir(parents=True)
    receipt = evidence / "java-validation-receipt.v1.json"
    log = evidence / "java.log"
    for path in (scratch / "native.dll", receipt, log):
        path.touch()
    assert set(_runner().retained_artifacts(tmp_path)) == {receipt, log}


def test_python310_runtime_gate_runs_ordinary_suite(monkeypatch, tmp_path):
    runner = _runner()
    monkeypatch.setattr(runner.platform, "machine", lambda: "x86_64")
    selected = runner.gates(sys.executable, tmp_path, "py310", target_platform="linux")
    commands = {name: command for name, command, _ in selected}
    dependencies = {name: set(required) for name, _, required in selected}
    assert "python310-install" not in commands
    assert commands["python310-build"] == ["uv", "sync", "--locked", "--python", sys.executable]
    assert dependencies["python310-build"] == set()
    suite = commands["python310-suite"]
    assert suite[suite.index("--python") + 1] == str(tmp_path / ".venv-py310/bin/python")
    assert suite[suite.index("--output") + 1] == str(tmp_path / "python310-suite")
    assert "--ordinary-only" in suite
    assert {"python310-build", "cli-artifact", "conduit-artifact", "typescript-packages", "route-scope-attestor-build"} <= dependencies["python310-suite"]
    assert "python-suite" not in commands
    assert 0 < runner.GATE_TIMEOUT_S["python310-suite"] < float("inf")


@pytest.mark.parametrize("target_platform,scope", [
    ("linux", "py312"), ("linux", "py310"), ("linux", "python"),
    ("macos", "py312"), ("windows", "py312"),
])
def test_node_fixtures_fetch_core_lock_before_offline_builds(monkeypatch, target_platform, scope):
    runner = _runner()
    monkeypatch.setattr(runner.platform, "machine", lambda: "x86_64")
    gates = runner.gates(sys.executable, Path("evidence"), scope, target_platform=target_platform)
    names = [name for name, _, _ in gates]
    commands = {name: command for name, command, _ in gates}
    dependencies = {name: set(required) for name, _, required in gates}
    assert commands["core-dependencies"] == [
        "cargo", "fetch", "--locked", "--manifest-path", "core/Cargo.toml",
    ]
    assert "core-dependencies" in dependencies["c2-mem-build"]
    for gate in ("c2-mem-build", "c2-mem-node-tests", "c2-mem-node-package"):
        assert names.index("core-dependencies") < names.index(gate)


def test_ipc_memory_matrix_gate_runs_full_required_stats_bounded_matrix():
    runner = _runner()
    gate_list = runner.gates(sys.executable, Path("evidence"), "py312")
    command, dependencies = next(
        (command, deps) for name, command, deps in gate_list if name == runner.IPC_MEMORY_GATE
    )
    # The driver runs inside the python-build venv, so its default --python
    # (sys.executable) gives every spawned worker the same venv interpreter.
    assert command[:5] == ["uv", "run", "--no-sync", "python",
                           str(runner.ROOT / "tools/benchmarks/ipc_memory.py")]
    assert "--python" not in command
    def flag(name):
        return command[command.index(name) + 1]
    assert flag("--mode") == "matrix"
    assert Path(flag("--output-dir")) == Path("evidence") / runner.IPC_MEMORY_EVIDENCE_DIR
    assert "--memory-stats" in command
    assert "--require-memory-stats" in command
    # The complete table must run: no subset selector, no post-shutdown exemption.
    assert "--only" not in command
    assert "--allow-unavailable-stats-after-shutdown" not in command
    assert dependencies == ("python-build",)
    child_timeout = float(flag("--child-timeout"))
    row_timeout = float(flag("--row-timeout"))
    benchmark = _benchmark()
    rows = benchmark.matrix_rows()
    assert len(rows) == 9
    assert 0 < child_timeout <= benchmark.MAX_CHILD_TIMEOUT_S
    assert 0 < row_timeout <= benchmark.MAX_ROW_TIMEOUT_S
    step_timeout = runner.GATE_TIMEOUT_S[runner.IPC_MEMORY_GATE]
    assert math.isfinite(step_timeout)
    assert math.isfinite(runner.STEP_TIMEOUT_S)
    # The step bound must cover every row consuming its whole row budget.
    assert step_timeout >= len(rows) * row_timeout


def test_gate_environment_selects_system_mode_except_for_app_gates(tmp_path):
    runner = _runner()
    lib_dir = tmp_path / "coresdk" / "lib"
    lib_dir.mkdir(parents=True)
    base = {
        "FASTDB_PAYLOAD_LINK_MODE": "system",
        "FASTDB_PAYLOAD_SYSTEM_LIB_DIR": "/ambient/runner/lib",
        "PATH": "/usr/bin",
    }
    source_gates = frozenset().union(*runner.SOURCE_MODE_GATES.values())
    system = runner.gate_environment("core-test", base, lib_dir, source_gates)
    assert system["FASTDB_PAYLOAD_LINK_MODE"] == "system"
    assert system["FASTDB_PAYLOAD_SYSTEM_LIB_DIR"] == str(lib_dir)
    assert system["PATH"].startswith(f"{lib_dir}{runner.os.pathsep}")
    for gate in source_gates:
        child = runner.gate_environment(gate, base, lib_dir, source_gates)
        assert child["FASTDB_PAYLOAD_LINK_MODE"] == "source", gate
        assert "FASTDB_PAYLOAD_SYSTEM_LIB_DIR" not in child, gate
        assert child["PATH"] == "/usr/bin"
    assert runner.gate_environment("core-test", base, None, source_gates) == base


def test_validate_system_lib_dir_requires_absolute_directory_with_library(tmp_path):
    runner = _runner()
    prepared = tmp_path / "coresdk" / "lib"
    prepared.mkdir(parents=True)
    (prepared / runner.platform_fastdb_library()).write_bytes(b"host library")
    resolved, problem = runner.validate_system_lib_dir(prepared)
    assert problem is None and resolved is not None
    relative = runner.validate_system_lib_dir(Path("coresdk/lib"))
    assert relative[0] is None and "absolute" in relative[1]
    empty = runner.validate_system_lib_dir(tmp_path / "missing")
    assert empty[0] is None and "missing" in empty[1]
    without_library = tmp_path / "empty-lib"
    without_library.mkdir()
    result = runner.validate_system_lib_dir(without_library)
    assert result[0] is None and "missing" in result[1]


def test_rust_scope_requires_prepared_system_sdk(tmp_path, monkeypatch):
    runner = _runner()
    monkeypatch.setattr(runner, "os", SimpleNamespace(name="nt", environ=os.environ, walk=os.walk))
    monkeypatch.setattr(runner.platform, "machine", lambda: "AMD64")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    monkeypatch.setattr(runner, "gates", lambda python, output, scope: [
        (name, [sys.executable, "-c", "print('gate')"], ()) for name in runner.source_mode_gates("rust", "windows")
    ])
    output = tmp_path / "evidence"
    result = runner.main([
        "--scope", "rust", "--output", str(output),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
    ])
    evidence = json.loads((output / "run-evidence.json").read_text())
    assert result == 1
    assert evidence["status"] == "failed"
    assert "--fastdb-system-lib-dir" in evidence["error"]
    assert evidence["fastdb_sdk"]["system_lib_dir"] is None


def test_rust_scope_rejects_sdk_without_the_platform_library(tmp_path, monkeypatch):
    runner = _runner()
    monkeypatch.setattr(runner, "os", SimpleNamespace(name="nt", environ=os.environ, walk=os.walk))
    monkeypatch.setattr(runner.platform, "machine", lambda: "AMD64")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    monkeypatch.setattr(runner, "gates", lambda python, output, scope: [
        (name, [sys.executable, "-c", "print('gate')"], ()) for name in runner.source_mode_gates("rust", "windows")
    ])
    prepared = tmp_path / "coresdk" / "lib"
    prepared.mkdir(parents=True)
    output = tmp_path / "evidence"
    result = runner.main([
        "--scope", "rust", "--output", str(output),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
        "--fastdb-system-lib-dir", str(prepared),
    ])
    evidence = json.loads((output / "run-evidence.json").read_text())
    assert result == 1
    assert "fastdb.lib" in evidence["error"]


def test_rust_scope_children_receive_split_link_modes(tmp_path, monkeypatch):
    runner = _runner()
    monkeypatch.setattr(runner, "os", SimpleNamespace(name="nt", environ=os.environ, walk=os.walk))
    monkeypatch.setattr(runner.platform, "machine", lambda: "AMD64")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    probe = "import os; print(os.environ.get('FASTDB_PAYLOAD_LINK_MODE')); print(os.environ.get('FASTDB_PAYLOAD_SYSTEM_LIB_DIR'))"
    stubbed = [("core-test", [sys.executable, "-c", probe], ())]
    stubbed += [
        (name, [sys.executable, "-c", probe if name == "cli-build" else "print('source gate')"], ())
        for name in sorted(runner.source_mode_gates("rust", "windows"))
    ]
    monkeypatch.setattr(runner, "gates", lambda python, output, scope: stubbed)
    prepared = tmp_path / "coresdk" / "lib"
    prepared.mkdir(parents=True)
    (prepared / "fastdb.lib").write_bytes(b"import library")
    output = tmp_path / "evidence"
    result = runner.main([
        "--scope", "rust", "--output", str(output),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
        "--fastdb-system-lib-dir", str(prepared),
    ])
    assert result == 0
    core_log = (output / "core-test.log").read_text()
    assert core_log.splitlines()[:2] == ["system", str(prepared.resolve())]
    cli_log = (output / "cli-build.log").read_text()
    assert cli_log.splitlines()[:2] == ["source", "None"]


def test_rust_scope_fails_when_source_mode_gate_names_disappear(tmp_path, monkeypatch):
    runner = _runner()
    monkeypatch.setattr(runner, "os", SimpleNamespace(name="nt", environ=os.environ, walk=os.walk))
    monkeypatch.setattr(runner.platform, "machine", lambda: "AMD64")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    real_gates = runner.gates
    renamed = [
        (name if name != "cli-build" else "cli-compile", command, dependencies)
        for name, command, dependencies in real_gates(sys.executable, Path("evidence"), "rust")
    ]
    monkeypatch.setattr(runner, "gates", lambda python, output, scope: renamed)
    prepared = tmp_path / "coresdk" / "lib"
    prepared.mkdir(parents=True)
    (prepared / "fastdb.lib").write_bytes(b"import library")
    output = tmp_path / "evidence"
    result = runner.main([
        "--scope", "rust", "--output", str(output),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
        "--fastdb-system-lib-dir", str(prepared),
    ])
    evidence = json.loads((output / "run-evidence.json").read_text())
    assert result == 1
    assert "cli-build" in evidence["error"] and "no longer exist" in evidence["error"]


def _stub_windows_main(monkeypatch, runner, tmp_path, stubbed, output_name="evidence"):
    """Run main() on Windows with stubbed gates and a prepared system CoreSDK."""
    monkeypatch.setattr(runner, "os", SimpleNamespace(name="nt", environ=os.environ, walk=os.walk))
    monkeypatch.setattr(runner.platform, "machine", lambda: "AMD64")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda command, cwd: {"exit_code": 0, "output": "a" * 40})
    monkeypatch.setattr(runner, "gates", lambda python, output, scope: stubbed)
    prepared = tmp_path / "coresdk" / "lib"
    prepared.mkdir(parents=True, exist_ok=True)
    (prepared / "fastdb.lib").write_bytes(b"import library")
    return [
        "--scope", "py312", "--output", str(tmp_path / output_name),
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
        "--fastdb-system-lib-dir", str(prepared),
    ]


def test_ipc_memory_matrix_gate_only_requires_python_build(tmp_path, monkeypatch):
    runner = _runner()
    launched = []
    real_run_step = runner.run_step

    def spy(name, command, **kwargs):
        launched.append(name)
        return real_run_step(name, command, **kwargs)

    monkeypatch.setattr(runner, "run_step", spy)
    stubbed = [
        ("python-build", [sys.executable, "-c", "print('venv built')"], ()),
        ("source-harness-tests", [sys.executable, "-c", "raise SystemExit(3)"], ("python-build",)),
        (runner.IPC_MEMORY_GATE,
         [sys.executable, "-c", "print('benchmark launched')"],
         ("python-build",)),
        ("independent-after-matrix", [sys.executable, "-c", "print('still executed')"], ()),
    ]
    stubbed += [
        (name, [sys.executable, "-c", "print('source gate')"], ())
        for name in sorted(runner.SOURCE_MODE_GATES["py312"] - {"python-build"})
    ]
    result = runner.main(_stub_windows_main(monkeypatch, runner, tmp_path, stubbed))
    output = tmp_path / "evidence"
    evidence = json.loads((output / "run-evidence.json").read_text())
    assert result == 1 and evidence["status"] == "failed"
    steps = {step["id"]: step for step in evidence["steps"]}
    assert steps["source-harness-tests"]["status"] == "failed"
    assert steps["source-harness-tests"]["exit_code"] == 3
    assert steps[runner.IPC_MEMORY_GATE]["status"] == "failed"
    assert steps[runner.IPC_MEMORY_GATE]["exit_code"] == 0
    assert steps["independent-after-matrix"]["status"] == "passed"
    assert runner.IPC_MEMORY_GATE in launched
    assert "benchmark launched" in (output / f"{runner.IPC_MEMORY_GATE}.log").read_text()
    assert "still executed" in (output / "independent-after-matrix.log").read_text()


def test_ipc_memory_matrix_gate_status_binds_full_required_stats_evidence(tmp_path, monkeypatch):
    runner = _runner()
    benchmark = _benchmark()
    digest = "f" * 64

    def complete_body():
        specs = benchmark.matrix_rows()
        rows = [
            {"name": spec["name"], "workload": spec["workload"], "config": spec["config"],
             "ok": True, "terminated_by_matrix": False, "exit_code": 0,
             "worker_count": spec["workers"], "native_sha256": digest,
             "result_file": f"rows/{spec['name']}.json"}
            for spec in specs
        ]
        return {
            "schema": "c-two.ipc-memory-matrix.v1", "complete": True,
            "memory_stats": True, "require_memory_stats": True,
            "allow_unavailable_stats_after_shutdown": False,
            "rows": rows, "rows_not_selected": [], "failures": [],
            "totals": {"rows_total": len(rows), "rows_selected": len(rows),
                       "rows_not_selected": 0, "passed": len(rows), "failed": 0},
            "native": {"per_row": {spec["name"]: digest for spec in specs},
                       "rows_missing_provenance": [], "rows_inconsistent": [],
                       "single_installed_hash": digest, "agreement": True},
        }

    def mutated(change):
        body = complete_body()
        change(body)
        return body

    def mark_missing_native(body):
        name = body["rows"][0]["name"]
        body["native"]["per_row"][name] = None
        body["native"].update(rows_missing_provenance=[name], agreement=False, single_installed_hash=None)

    def mark_inconsistent_native(body):
        name = body["rows"][0]["name"]
        body["rows"][0]["native_sha256"] = "a" * 64
        body["native"]["per_row"][name] = f"inconsistent:{digest},{'a' * 64}"
        body["native"].update(rows_inconsistent=[name], agreement=False, single_installed_hash=None)

    header_only = {key: value for key, value in complete_body().items() if key in {
        "schema", "complete", "memory_stats", "require_memory_stats",
        "allow_unavailable_stats_after_shutdown",
    }}
    full_writer = (
        "import json, pathlib, sys; "
        "target = pathlib.Path(sys.argv[1]); target.mkdir(parents=True, exist_ok=True); "
        "matrix = json.loads(sys.argv[2]); "
        "(target / 'matrix.json').write_text(json.dumps(matrix)); "
        "rows_dir = target / 'rows'; rows_dir.mkdir(exist_ok=True); "
        "[(rows_dir / (row['name'] + '.json')).write_text(json.dumps(row)) for row in matrix.get('rows', [])]"
    )
    decoy_writer = (
        "import json, pathlib, sys; "
        "target = pathlib.Path(sys.argv[1]); target.mkdir(parents=True, exist_ok=True); "
        "matrix = json.loads(sys.argv[2]); "
        "(target / 'matrix.json').write_text(json.dumps(matrix)); "
        "rows_dir = target / 'rows'; rows_dir.mkdir(exist_ok=True); "
        "[(rows_dir / (row['name'] + '.json')).write_text(json.dumps(row)) for row in matrix.get('rows', [])]; "
        "(rows_dir / 'decoy.json').write_text('{}')"
    )
    matrix_only_writer = (
        "import json, pathlib, sys; "
        "target = pathlib.Path(sys.argv[1]); target.mkdir(parents=True, exist_ok=True); "
        "(target / 'matrix.json').write_text(json.dumps(json.loads(sys.argv[2])))"
    )
    empty_writer = "import pathlib, sys; pathlib.Path(sys.argv[1]).mkdir(parents=True, exist_ok=True)"

    variants = {
        "complete": (complete_body(), "passed", full_writer),
        "windows_result_paths": (mutated(lambda body: [
            row.update(result_file=row["result_file"].replace("/", "\\"))
            for row in body["rows"]
        ]), "passed", full_writer),
        # Header flags alone prove nothing: the pre-fix acceptance hole.
        "header_only": (header_only, "failed", full_writer),
        "only_subset": (mutated(lambda body: body.update(complete=False)), "failed", full_writer),
        "stats_optional": (mutated(lambda body: body.update(memory_stats=False)), "failed", full_writer),
        "stats_unrequired": (mutated(lambda body: body.update(require_memory_stats=False)), "failed", full_writer),
        "shutdown_exempt": (mutated(lambda body: body.update(allow_unavailable_stats_after_shutdown=True)), "failed", full_writer),
        "empty_rows": (mutated(lambda body: body.update(rows=[])), "failed", full_writer),
        "missing_row": (mutated(lambda body: body["rows"].pop()), "failed", full_writer),
        "duplicate_row": (mutated(lambda body: body["rows"].append(dict(body["rows"][0]))), "failed", full_writer),
        "failed_row": (mutated(lambda body: body["rows"][0].update(ok=False)), "failed", full_writer),
        "terminated_row": (mutated(lambda body: body["rows"][0].update(terminated_by_matrix=True)), "failed", full_writer),
        "bool_exit_code": (mutated(lambda body: body["rows"][0].update(exit_code=False)), "failed", full_writer),
        "float_exit_code": (mutated(lambda body: body["rows"][0].update(exit_code=0.0)), "failed", full_writer),
        "bool_totals": (mutated(lambda body: body["totals"].update(passed=True)), "failed", full_writer),
        "native_absent": (mutated(mark_missing_native), "failed", full_writer),
        "native_inconsistent": (mutated(mark_inconsistent_native), "failed", full_writer),
        "escaping_result_file": (mutated(lambda body: body["rows"][0].update(result_file="../matrix.json")), "failed", full_writer),
        "escaping_windows_result_file": (mutated(lambda body: body["rows"][0].update(result_file="..\\matrix.json")), "failed", full_writer),
        "row_files_absent": (complete_body(), "failed", matrix_only_writer),
        "wrong_result_file": (mutated(lambda body: body["rows"][0].update(result_file="rows/decoy.json")), "failed", decoy_writer),
        "missing_result_file": (mutated(lambda body: body["rows"][0].update(result_file="rows/absent.json")), "failed", full_writer),
        "matrix_json_absent": (complete_body(), "failed", empty_writer),
    }

    timeouts = {}
    real_run_step = runner.run_step

    def spy(name, command, **kwargs):
        timeouts[name] = kwargs["timeout"]
        return real_run_step(name, command, **kwargs)

    monkeypatch.setattr(runner, "run_step", spy)
    expected_names = [spec["name"] for spec in benchmark.matrix_rows()]
    for label, (body, expected_status, writer) in variants.items():
        # Fresh output per variant so stale evidence files cannot leak between runs.
        output = tmp_path / f"evidence-{label}"
        stubbed = [
            ("python-build", [sys.executable, "-c", "print('venv built')"], ()),
            (runner.IPC_MEMORY_GATE,
             [sys.executable, "-c", writer, str(output / runner.IPC_MEMORY_EVIDENCE_DIR), json.dumps(body)],
             ("python-build",)),
        ]
        stubbed += [
            (name, [sys.executable, "-c", "print('source gate')"], ())
            for name in sorted(runner.SOURCE_MODE_GATES["py312"] - {"python-build"})
        ]
        # Leave the aggregate budget above this phase cap; the deadline test
        # separately verifies that a shorter remaining budget bounds children.
        result = runner.main(_stub_windows_main(monkeypatch, runner, tmp_path, stubbed, output_name=f"evidence-{label}")
                             + ["--timeout", "7200"])
        evidence = json.loads((output / "run-evidence.json").read_text())
        step = next(s for s in evidence["steps"] if s["id"] == runner.IPC_MEMORY_GATE)
        assert step["status"] == expected_status, label
        assert (result == 0) == (expected_status == "passed"), label
        # The benchmark exit alone never decides acceptance: every negative here
        # exits 0 and must still be recorded as a failed gate.
        assert step["exit_code"] == 0, label
        assert timeouts[runner.IPC_MEMORY_GATE] == runner.IPC_MEMORY_STEP_TIMEOUT_S, label
        if expected_status == "passed":
            assert "evidence_problem" not in step
            matrix_artifact = [a for a in evidence["artifacts"]
                               if a["path"] == f"{runner.IPC_MEMORY_EVIDENCE_DIR}/matrix.json"]
            assert len(matrix_artifact) == 1
            matrix_bytes = (output / runner.IPC_MEMORY_EVIDENCE_DIR / "matrix.json").read_bytes()
            assert matrix_artifact[0]["sha256"] == hashlib.sha256(matrix_bytes).hexdigest()
            row_artifacts = {a["path"] for a in evidence["artifacts"]
                             if a["path"].startswith(f"{runner.IPC_MEMORY_EVIDENCE_DIR}/rows/")}
            assert row_artifacts == {
                f"{runner.IPC_MEMORY_EVIDENCE_DIR}/rows/{name}.json" for name in expected_names
            }
        else:
            assert step["evidence_problem"], label


def test_independent_setup_overlaps_but_consumers_wait(tmp_path, monkeypatch):
    import threading
    runner = _runner()
    first, second = threading.Event(), threading.Event()
    completed = []
    stubbed = [("python310-install", [], ()), ("fastdb-npm-install", [], ()),
               ("consumer", [], ("python310-install", "fastdb-npm-install"))]
    stubbed += [(name, [], ()) for name in sorted(runner.SOURCE_MODE_GATES["py312"])]
    args = _stub_windows_main(monkeypatch, runner, tmp_path, stubbed)
    def execute(name, command, **kwargs):
        if name == "python310-install":
            first.set()
            assert second.wait(2), "independent npm setup was serialized"
        elif name == "fastdb-npm-install":
            second.set()
            assert first.wait(2), "independent Python setup was serialized"
        elif name == "consumer":
            assert {"python310-install", "fastdb-npm-install"} <= set(completed)
        completed.append(name)
        return {"id": name, "status": "passed", "exit_code": 0}
    monkeypatch.setattr(runner, "run_step", execute)
    assert runner.main(args) == 0


def test_artifact_inventory_retains_proofs_without_disposable_build_trees(tmp_path):
    paths = ["cli/c3", "conduit/c4", "python-suite/run.json", "python-suite/portable-matrix-receipt.v4.json",
             "python-suite/ordinary/junit.xml", "python-suite/typescript/output.log",
             "python310-suite/ordinary/junit.xml", "python310-suite/collection/ordinary/collected-master.json",
             "python-suite/portable/tmp/build/unneeded", "python-suite/typescript/tmp/node_modules/typescript/index.js",
             "python310-suite/ordinary/tmp/unneeded", ".venv-py310/bin/python"]
    for name in paths:
        p = tmp_path / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text("evidence")
    retained = {p.relative_to(tmp_path).as_posix() for p in _runner().retained_artifacts(tmp_path)}
    assert retained == set(paths[:8])


@pytest.mark.parametrize("build_failed,cleanup_confirmed", [(False, True), (True, True), (False, False)])
def test_python310_build_env_is_scoped_and_scratch_is_removed(tmp_path, monkeypatch, build_failed, cleanup_confirmed):
    runner = _runner()
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "capture", lambda *args: {"exit_code": 0, "output": "a" * 40})
    output = tmp_path / "output"
    prepared = tmp_path / "lib"
    prepared.mkdir()
    (prepared / runner.platform_fastdb_library()).write_bytes(b"library")
    selected = [("cli-build", [], ()),
                 ("python310-install", [], ()), ("python310-build", [], ("python310-install",)),
                 ("python310-suite", [], ("python310-build",))]
    monkeypatch.setattr(runner, "gates", lambda *args: selected)
    observed = []
    def execute(name, command, *, environment, **kwargs):
        observed.append(name)
        if name == "python310-build":
            assert environment["UV_PROJECT_ENVIRONMENT"] == str(output / ".venv-py310")
            assert environment[runner.FASTDB_LINK_MODE_ENV] == "source"
            assert runner.FASTDB_SYSTEM_LIB_DIR_ENV not in environment
            (output / ".venv-py310").mkdir()
        else:
            assert "UV_PROJECT_ENVIRONMENT" not in environment
        if name == "python310-suite":
            (output / "python310-suite/ordinary/tmp").mkdir(parents=True)
            (output / "python310-suite/run.json").write_text(json.dumps({
                "status": "passed" if cleanup_confirmed else "failed",
                "steps": [{"cleanup_confirmed": cleanup_confirmed, "process_exited": True}],
            }))
        failed = name == "python310-build" and build_failed or name == "python310-suite" and not cleanup_confirmed
        return {"id": name, "status": "failed" if failed else "passed", "exit_code": int(failed)}
    monkeypatch.delenv("UV_PROJECT_ENVIRONMENT", raising=False)
    monkeypatch.setattr(runner, "run_step", execute)
    assert runner.main([
        "--expected-c-two-sha", "a" * 40, "--expected-fastdb-sha", "a" * 40,
        "--scope", "py310", "--output", str(output), "--fastdb-system-lib-dir", str(prepared),
    ]) == int(build_failed or not cleanup_confirmed)
    assert ("python310-suite" in observed) is not build_failed
    assert (output / ".venv-py310").exists() is not cleanup_confirmed
    assert (output / "python310-suite/ordinary/tmp").exists() is not cleanup_confirmed


def test_wasm_build_keeps_tracked_loader_and_installs_matching_dist_pair(tmp_path, monkeypatch):
    import subprocess
    path = Path(__file__).resolve().parents[2] / "tools/ci/source_prerequisites.py"
    spec = importlib.util.spec_from_file_location("source_prerequisites", path)
    assert spec is not None and spec.loader is not None
    prerequisites = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(prerequisites)
    root = tmp_path / 'c-two'
    root.mkdir()
    fastdb = tmp_path / 'fastdb'
    original = fastdb / 'ts/fastdb4ts/src/wasm/fastdb4ts.js'
    original.parent.mkdir(parents=True)
    original.write_text('tracked loader')
    subprocess.run(['git', 'init', '-q', str(fastdb)], check=True)
    subprocess.run(['git', '-C', str(fastdb), 'add', '.'], check=True)
    subprocess.run(['git', '-C', str(fastdb), '-c', 'user.name=CI Test', '-c', 'user.email=ci@example.test', 'commit', '-qm', 'fixture'], check=True)
    monkeypatch.setattr(prerequisites, 'ROOT', root)
    monkeypatch.setenv('EMSDK', str(tmp_path / 'emsdk'))
    actual_run = prerequisites.run
    builds = []
    def simulated_compile(command, *, cwd, **kwargs):
        if command[0] == 'git':
            return actual_run(command, cwd=cwd, **kwargs)
        if command[0] == 'cmake':
            generated = cwd / 'ts/fastdb4ts/src/wasm'
            (generated / 'fastdb4ts.js').write_text('platform loader')
            (generated / 'fastdb4ts.wasm').write_bytes(b'matching wasm')
            builds.append(cwd)
        elif '--prefix' in command:
            dist = fastdb / 'ts/fastdb4ts/dist/wasm'
            dist.mkdir(parents=True)
            (dist / 'fastdb4ts.js').write_text(original.read_text())
        return None
    monkeypatch.setattr(prerequisites, 'run', simulated_compile)
    prerequisites.wasm()
    monkeypatch.delenv("EMSDK")
    prerequisites.wasm()  # A complete pinned cache works without Emscripten.
    assert len(builds) == 1 and builds[0] != fastdb
    assert original.read_text() == 'tracked loader'
    prerequisites.fastdb_package()
    dist = fastdb / 'ts/fastdb4ts/dist/wasm'
    assert (dist / 'fastdb4ts.js').read_text() == 'platform loader'
    assert (dist / 'fastdb4ts.wasm').read_bytes() == b'matching wasm'
    assert original.read_text() == 'tracked loader'


def test_loopback_http_fixture_does_not_require_reverse_dns(monkeypatch):
    from http.client import HTTPConnection
    from http.server import BaseHTTPRequestHandler
    import socket
    import threading
    path = Path(__file__).resolve().parents[2] / 'sdk/python/tests/fixtures/http_server.py'
    spec = importlib.util.spec_from_file_location('loopback_http_fixture', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    def unavailable(*args):
        raise AssertionError('numeric loopback fixture attempted reverse DNS')
    monkeypatch.setattr(socket, 'getfqdn', unavailable)
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'ok')
        def log_message(self, *args):
            pass
    server = module.LoopbackHTTPServer(('127.0.0.1', 0), Handler)
    worker = threading.Thread(target=server.serve_forever)
    worker.start()
    client = HTTPConnection('127.0.0.1', server.server_port, timeout=2)
    try:
        client.request('GET', '/')
        response = client.getresponse()
        assert response.status == 200 and response.read() == b'ok'
        assert server.server_name == '127.0.0.1'
    finally:
        client.close()
        server.shutdown()
        server.server_close()
        worker.join(timeout=2)
    assert not worker.is_alive()
