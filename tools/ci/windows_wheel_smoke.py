"""Install exact wheels outside the checkout and exercise native IPC and relay."""
from __future__ import annotations

import argparse
import ctypes
from email.parser import Parser
import hashlib
import json
import os
from pathlib import Path
import platform
import queue
import shutil
import socket
import subprocess
import sys
import sysconfig
import tempfile
import threading
import time
import zipfile


# Run before installing the optional extra, in the same isolated environment.
BASE_CONSUMER = r'''
import importlib.util
import json
from pathlib import Path
import sys

for name in ("fastdb4py", "numpy"):
    assert importlib.util.find_spec(name) is None, name
import c_two as cc
assert Path(cc.__file__).resolve().is_relative_to(Path(sys.prefix).resolve())

@cc.crm(namespace="ci.base-wheel", version="1.0.0")
class Echo:
    def echo(self, value: str) -> str: ...

class Resource:
    def echo(self, value: str) -> str:
        return value

try:
    cc.register(Echo, Resource(), name="plain")
    with cc.connect(Echo, name="plain") as direct:
        assert direct.echo("thread") == "thread"
    with cc.connect(Echo, name="plain", address=cc.server_address()) as ipc:
        assert ipc.client._mode == "ipc"
        assert ipc.echo("ipc") == "ipc"
finally:
    assert cc.shutdown()["completed"]

try:
    @cc.crm(namespace="ci.base-wheel.missing", version="1.0.0")
    class Missing:
        @cc.transfer(input={})
        def echo(self, value: bytes) -> bytes: ...
except ImportError as error:
    assert "c-two[fastdb]" in str(error)
else:
    raise AssertionError("missing FastDB extra was accepted")
assert not any(name.split(".")[0] in {"fastdb4py", "numpy"} for name in sys.modules)
print(json.dumps({"status": "passed", "transports": ["thread", "ipc"],
                  "optional_dependencies_present": False,
                  "optional_modules_loaded": False}))
'''


# The embedded consumer is copied outside the source checkout and executed
# only with the new environment's interpreter and installed SDKs.
CONSUMER = r'''
import importlib.metadata
import importlib.util
import hashlib
import json
from pathlib import Path
import os
import sys
from urllib.parse import urlparse
from urllib.request import url2pathname

assert importlib.util.find_spec("numpy") is None, "numpy must not be installed"

import c_two as cc
from c_two.observe import memory_stats
import c_two._native
import fastdb4py
from fastdb4py.payload import Builder, BuildPolicy, CompiledSpec, Payload, PayloadError
from fastdb4py.payload import _ffi

def assert_no_numpy():
    assert importlib.util.find_spec("numpy") is None, "numpy must not be installed"
    assert not any(name.split(".")[0] == "numpy" for name in sys.modules), "numpy was imported"
    assert "fastdb4py.core._swig" not in sys.modules, "fastdb4py.core._swig was imported"

assert_no_numpy()

SPEC = {"schema":"fastdb.payload.v1", "profile":"record.v1",
        "entries":[{"id":"data", "cardinality":"one",
                    "type":{"kind":"bytes", "nullable":False}}], "components":[]}
DATA = bytes(range(256)) * 4096

@cc.crm(namespace="ci.installed-wheels", version="1.0.0")
class Echo:
    @cc.transfer(input=SPEC)
    def push(self, payload: Payload) -> None: ...

    @cc.transfer(output=SPEC)
    def pull(self) -> Payload: ...

    @cc.transfer(input=SPEC, output=SPEC)
    def echo(self, payload: Payload) -> Payload: ...

class Resource:
    def __init__(self):
        self.inputs = []

    def push(self, payload: Payload) -> None:
        inspect(payload).close()
        return None

    def pull(self) -> Payload:
        return build()

    def echo(self, payload: Payload) -> Payload:
        self.inputs.append(payload)
        return payload

    def verify_borrowed_inputs(self):
        assert len(self.inputs) == 4
        for payload in self.inputs:
            try:
                payload.entry_view(0)
                raise AssertionError("borrowed input remained valid after callback")
            except PayloadError as error:
                assert error.symbol == "VIEW_INVALIDATED", error
        return len(self.inputs)

def origins():
    assert_no_numpy()
    root = Path(sys.prefix).resolve()
    paths = {"c_two": cc.__file__, "c_two._native": c_two._native.__file__,
             "fastdb4py": fastdb4py.__file__, "fastdb_library": _ffi.library()._name}
    for name, value in paths.items():
        path = Path(value).resolve()
        if not path.is_relative_to(root):
            raise RuntimeError(f"{name} escaped isolated environment: {path}")
    installed_wheels = {}
    for expected in json.loads(Path(sys.argv[-1]).read_text(encoding="utf-8")):
        distribution = importlib.metadata.distribution(expected["distribution"])
        direct = json.loads(distribution.read_text("direct_url.json"))
        url = urlparse(direct["url"])
        assert url.scheme == "file" and not url.netloc, direct
        source = Path(url2pathname(url.path)).resolve()
        digest = hashlib.sha256(source.read_bytes()).hexdigest()
        assert source == Path(expected["path"]).resolve()
        assert digest == expected["sha256"] and distribution.version == expected["version"]
        installed_wheels[expected["distribution"]] = {"direct_url":direct, "sha256":digest}
    return {"paths":paths, "prefix":str(root), "pid":os.getpid(),
            "installed_wheels":installed_wheels,
            "versions":{name:importlib.metadata.version(name) for name in ("c-two","fastdb4py")}}

def build():
    spec = CompiledSpec.compile(json.dumps(SPEC).encode())
    builder = Builder.create(spec)
    try:
        builder.entry_begin(0, 1).value_bytes(DATA)
        plan = builder.freeze()
        try:
            return plan.execute(BuildPolicy.ALLOW_STAGING).payload
        finally:
            plan.close()
    finally:
        builder.close()
        spec.close()

def inspect(payload):
    with payload.entry_view(0) as sequence:
        root = sequence.at(0)
    with root.acquire() as access:
        assert access.bytes() == DATA
    return root

def emit(value):
    print("C2_WHEEL_RESULT=" + json.dumps(value), flush=True)

facts = origins()
if sys.argv[1] == "host":
    cc.set_server(memory_budget_bytes=32 * 1024 * 1024)
    cc.set_relay_anchor(sys.argv[2])
    resource = Resource()
    cc.register(Echo, resource, name="wheel-echo",
                input_lifetime={"echo":"borrowed"})
    emit({**facts, "address":cc.server_address(), "status":"ready"})
    try:
        assert sys.stdin.readline().strip() == "sample_direct_push"
        direct_push_server = memory_stats()["server"]
        direct_push_peak = direct_push_server["memory"]["peak_bytes"]
        direct_push_spill = direct_push_server["file_spill"]["peak_bytes"]
        assert len(DATA) <= direct_push_peak < 2 * len(DATA) and direct_push_spill == 0, direct_push_server
        emit({"status":"direct_push_sampled", "server_push_peak_bytes":direct_push_peak,
              "server_push_spill_peak_bytes":direct_push_spill})
        assert sys.stdin.readline().strip() == "sample_direct_pull"
        direct_pull_peak = memory_stats()["server"]["memory"]["peak_bytes"]
        assert direct_pull_peak >= len(DATA), direct_pull_peak
        emit({"status":"direct_pull_sampled", "server_pull_peak_bytes":direct_pull_peak})
        assert sys.stdin.readline().strip() == "stop"
        invalidated = resource.verify_borrowed_inputs()
        server_peak = memory_stats()["server"]["memory"]["peak_bytes"]
        assert server_peak >= len(DATA), server_peak
    finally:
        cc.shutdown()
    assert_no_numpy()
    emit({"status":"stopped", "borrowed_inputs_invalidated":invalidated,
          "server_memory_peak_bytes":server_peak})
elif sys.argv[1] == "push":
    cc.set_client(memory_budget_bytes=32 * 1024 * 1024)
    source = build()
    proxy = cc.connect(Echo, name="wheel-echo", address=sys.argv[2])
    try:
        assert proxy.client._mode == "ipc"
        assert proxy.push(source) is None
        stats = memory_stats()
        client_push_peak = stats["client"]["memory"]["peak_bytes"]
        assert client_push_peak >= 2 * len(DATA), stats
        assert_no_numpy()
        emit({**facts, "status":"passed", "transport":"direct_push",
              "observed_mode":proxy.client._mode, "payload_bytes":len(DATA),
              "client_push_peak_bytes":client_push_peak})
    finally:
        cc.close(proxy)
        source.close()
        cc.shutdown()
elif sys.argv[1] == "pull":
    cc.set_client(memory_budget_bytes=32 * 1024 * 1024)
    proxy = cc.connect(Echo, name="wheel-echo", address=sys.argv[2])
    try:
        assert proxy.client._mode == "ipc"
        pulled = proxy.pull()
        try:
            inspect(pulled).close()
        finally:
            pulled.close()
        stats = memory_stats()
        client_pull_peak = stats["client"]["memory"]["peak_bytes"]
        client_spill_peak = stats["client"]["file_spill"]["peak_bytes"]
        assert client_pull_peak == 0 and client_spill_peak == 0, stats
        assert_no_numpy()
        emit({**facts, "status":"passed", "transport":"direct_pull",
              "observed_mode":proxy.client._mode, "payload_bytes":len(DATA),
              "client_pull_peak_bytes":client_pull_peak,
              "client_spill_peak_bytes":client_spill_peak})
    finally:
        cc.close(proxy)
        cc.shutdown()
else:
    cc.set_client(memory_budget_bytes=32 * 1024 * 1024)
    source = build()
    proxy = cc.connect(Echo, name="wheel-echo", address=sys.argv[2])
    try:
        observed_mode = proxy.client._mode
        assert observed_mode == ("ipc" if sys.argv[3] == "direct" else "http")
        ordinary = proxy.echo(source)
        try:
            inspect(ordinary).close()
        finally:
            ordinary.close()
        with cc.hold(proxy.echo)(source) as held:
            retained = held.value
            view = inspect(retained)
            assert memory_stats()["holds"]["active_holds"] == 1
        try:
            with view.acquire():
                raise AssertionError("released checked view remained valid")
        except PayloadError as error:
            assert error.symbol == "VIEW_INVALIDATED", error
        finally:
            view.close()
            retained.close()
        stats = memory_stats()
        assert stats["holds"]["active_holds"] == 0
        memory = stats["client"]["memory"]
        client_peak = memory["peak_bytes"] if memory is not None else None
        if sys.argv[3] == "direct":
            assert client_peak is not None and client_peak >= 2 * len(DATA), client_peak
        assert_no_numpy()
        emit({**facts, "status":"passed", "transport":sys.argv[3],
              "observed_mode":observed_mode, "payload_bytes":len(DATA),
              "held_view_invalidated":True, "client_memory_peak_bytes":client_peak})
    finally:
        cc.close(proxy)
        source.close()
        cc.shutdown()
'''


def artifact(path: Path) -> dict[str, object]:
    return {"name": path.name, "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            "bytes": path.stat().st_size}


def windows_architecture(paths: tuple[Path, ...], python_platform: str) -> dict[str, object]:
    """Reject x64 binaries that could otherwise run under ARM64 emulation."""
    expected = {"win-amd64": 0x8664, "win-arm64": 0xAA64}[python_platform]
    machines = {}
    for path in paths:
        if path.suffix == ".whl":
            with zipfile.ZipFile(path) as archive:
                binaries = {name: archive.read(name) for name in archive.namelist()
                            if name.endswith((".pyd", ".dll"))}
        else:
            binaries = {path.name: path.read_bytes()}
        if not binaries:
            raise ValueError(f"No native binaries in {path.name}")
        for name, data in binaries.items():
            offset = int.from_bytes(data[60:64], "little")
            header = data[offset:offset + 6]
            if len(data) < 64 or data[:2] != b"MZ" or len(header) != 6 or header[:4] != b"PE\0\0":
                raise ValueError(f"Invalid PE header: {name}")
            machine = int.from_bytes(header[4:6], "little")
            if machine != expected:
                raise ValueError(f"PE machine {machine:#x} does not match {python_platform}: {name}")
            machines[f"{path.name}/{name}" if path.suffix == ".whl" else name] = machine
    return {"python_platform": python_platform, "pe_machines": machines}


def wheel(path: Path, distribution: str, *, fastdb_version: str | None = None) -> tuple[Path, dict[str, object]]:
    candidates = sorted(path.glob("*.whl")) if path.is_dir() else [path]
    if len(candidates) != 1 or not candidates[0].is_file():
        raise ValueError(f"Expected exactly one {distribution} wheel at {path}")
    selected = candidates[0].resolve()
    with zipfile.ZipFile(selected) as archive:
        names = [name for name in archive.namelist() if name.endswith(".dist-info/METADATA")]
        if len(names) != 1:
            raise ValueError(f"Ambiguous wheel metadata: {selected}")
        metadata = Parser().parsestr(archive.read(names[0]).decode("utf-8"))
    if metadata["Name"].replace("_", "-").lower() != distribution:
        raise ValueError(f"Unexpected distribution in {selected}: {metadata['Name']}")
    if distribution == "c-two":
        # This release has no default dependencies and one exact optional
        # dependency. Check the artifact before explicit wheel installation
        # can hide an empty or incorrectly declared extra.
        requirements = ["".join(value.split()).replace('"', "'")
                        for value in metadata.get_all("Requires-Dist", [])]
        if (fastdb_version is None or metadata.get_all("Provides-Extra", []) != ["fastdb"]
                or requirements != [f"fastdb4py=={fastdb_version};extra=='fastdb'"]):
            raise ValueError("C-Two wheel must have no default dependencies and exactly "
                             f"fastdb4py=={fastdb_version} in its fastdb extra")
    return selected, {**artifact(selected), "distribution": distribution, "version": metadata["Version"]}


def clean_environment() -> dict[str, str]:
    """Build the subprocess environment for the isolated consumer.

    External FastDB hints are removed so the self-contained app claim is
    actually tested: FASTDB_* variables (including FASTDB_SDK), macOS DYLD_*
    loaders, LD_LIBRARY_PATH, and PATH entries that live inside an exported
    FastDB SDK are dropped. Every other OS/Python PATH entry is preserved
    because Windows system DLLs and the toolchain still need them.
    PYTHON* variables, including inherited PYTHONUTF8, are removed so product
    processes use the platform's default encoding.
    """
    excluded = ("PYTHON", "C2_", "FASTDB_", "DYLD_", "LD_LIBRARY_PATH", "UV_", "PIP_", "CONDA_")
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith(excluded) and key != "VIRTUAL_ENV"}
    sdk_roots: list[Path] = []
    for key in os.environ:
        if key.startswith("FASTDB_") and key.endswith(("_SDK", "_HOME", "_ROOT", "_LIB_DIR")):
            value = os.environ.get(key) or ""
            if not value:
                continue
            candidate = Path(value).expanduser()
            try:
                candidate = candidate.resolve()
            except OSError:
                pass
            sdk_roots.append(candidate)
    if sdk_roots and environment.get("PATH"):
        kept = []
        for entry in environment["PATH"].split(os.pathsep):
            if not entry:
                continue
            candidate = Path(entry).expanduser()
            try:
                candidate = candidate.resolve()
            except OSError:
                pass
            if any(candidate == root or root in candidate.parents for root in sdk_roots):
                continue
            kept.append(entry)
        environment["PATH"] = os.pathsep.join(kept)
    environment.update({"C2_ENV_FILE":"", "C2_RELAY_ANCHOR_ADDRESS":""})
    return environment


def run(command: list[str], cwd: Path, environment: dict[str, str], timeout: int = 120) -> str:
    result = subprocess.run(command, cwd=cwd, env=environment, capture_output=True,
                            text=True, encoding="utf-8", errors="replace", timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"Command failed ({result.returncode}): {command}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def read_result(output: str) -> dict[str, object]:
    lines = [line.removeprefix("C2_WHEEL_RESULT=") for line in output.splitlines()
             if line.startswith("C2_WHEEL_RESULT=")]
    if len(lines) != 1:
        raise RuntimeError(f"Expected one consumer result: {output}")
    return json.loads(lines[0])


def require_memory_peak(result: dict[str, object], role: str, minimum_bytes: int) -> int:
    key = f"{role}_memory_peak_bytes"
    peak = result.get(key)
    if type(peak) is not int or peak < minimum_bytes:
        raise RuntimeError(f"{key}={peak!r}, expected at least {minimum_bytes} bytes")
    return peak


def require_direct_shm_evidence(
    pull_client: dict[str, object],
    pull_host: dict[str, object],
    direct_client: dict[str, object],
    push_host: dict[str, object],
    payload_bytes: int,
) -> dict[str, int]:
    if pull_client.get("client_pull_peak_bytes") != 0 or pull_client.get("client_spill_peak_bytes") != 0:
        raise RuntimeError(f"direct pull fell back to client reassembly: {pull_client}")
    server_pull_peak = pull_host.get("server_pull_peak_bytes")
    if type(server_pull_peak) is not int or server_pull_peak < payload_bytes:
        raise RuntimeError(
            f"server_pull_peak_bytes={server_pull_peak!r}, expected at least {payload_bytes} bytes"
        )
    client_echo_peak = require_memory_peak(direct_client, "client", 2 * payload_bytes)
    server_push_peak = push_host.get("server_push_peak_bytes")
    server_push_spill = push_host.get("server_push_spill_peak_bytes")
    if (type(server_push_peak) is not int
            or not (payload_bytes <= server_push_peak < 2 * payload_bytes)
            or server_push_spill != 0):
        raise RuntimeError(
            f"direct push fell back to server reassembly: peak={server_push_peak!r}, spill={server_push_spill!r}"
        )
    return {
        "server_push_peak_bytes": server_push_peak,
        "server_push_spill_peak_bytes": 0,
        "server_pull_peak_bytes": server_pull_peak,
        "client_pull_peak_bytes": 0,
        "client_spill_peak_bytes": 0,
        "client_echo_peak_bytes": client_echo_peak,
    }


def stop(process: subprocess.Popen[str]) -> str:
    if process.poll() is not None:
        return "already_exited"
    process.terminate()
    try:
        process.wait(timeout=10)
        return "terminated"
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=10)
        return "killed"


def cleanup_processes(host, relay, reader=None) -> dict[str, object]:
    """Reap every owned process even when another stop or pipe close fails."""
    cleanup: dict[str, object] = {"errors": []}
    for name, process in (("relay", relay), ("host", host)):
        if process is not None:
            try:
                cleanup[f"{name}_stop"] = stop(process)
            except Exception as error:
                cleanup["errors"].append(f"{name}: {error}")
    if reader is not None:
        reader.join(timeout=5)
        if reader.is_alive():
            cleanup["errors"].append("host stdout reader did not stop")
    if host is not None:
        for stream in (host.stdin, host.stdout):
            if stream is not None:
                try:
                    stream.close()
                except Exception as error:
                    cleanup["errors"].append(f"host pipe close: {error}")
    cleanup["processes_exited"] = all(p is not None and p.poll() is not None for p in (host, relay))
    return cleanup


def host_result(messages: queue.Queue[str], log, timeout: float = 30) -> dict[str, object]:
    deadline = time.monotonic() + timeout
    while True:
        line = messages.get(timeout=max(0, deadline - time.monotonic()))
        if not line:
            raise RuntimeError("Host stdout closed before its result")
        if line.startswith("C2_WHEEL_RESULT="):
            return read_result(line)
        log.write(line)
        log.flush()


def windows_administrator() -> bool:
    """Check enabled token membership; an API failure is not a nonadmin pass."""
    api = ctypes.WinDLL("advapi32", use_last_error=True, winmode=0x00000800)
    create_sid = api.CreateWellKnownSid
    create_sid.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p,
                          ctypes.POINTER(ctypes.c_ulong)]
    create_sid.restype = ctypes.c_int
    sid = ctypes.create_string_buffer(68)  # SECURITY_MAX_SID_SIZE
    size = ctypes.c_ulong(len(sid))
    if not create_sid(26, None, sid, ctypes.byref(size)):  # WinBuiltinAdministratorsSid
        raise ctypes.WinError(ctypes.get_last_error())
    check = api.CheckTokenMembership
    check.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_int)]
    check.restype = ctypes.c_int
    member = ctypes.c_int()
    if not check(None, sid, ctypes.byref(member)):
        raise ctypes.WinError(ctypes.get_last_error())
    return bool(member.value)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fastdb-wheel", type=Path, required=True)
    parser.add_argument("--c-two-wheel", type=Path, required=True)
    parser.add_argument("--c4", type=Path, required=True)
    parser.add_argument("--receipt", type=Path, required=True)
    parser.add_argument("--require-standard-user", action="store_true")
    parser.add_argument("--source-sha", default=None,
                        help="Source commit sha this gate's bytes were built from; "
                             "recorded so the candidate manifest can cross-bind receipts")
    options = parser.parse_args()
    receipt = {"schema":"c-two.installed-wheel-smoke.v1", "status":"failed",
               "platform":platform.platform(), "interpreter":sys.version, "checks":[], "cleanup":{}}
    if options.source_sha:
        receipt["source_commit_sha"] = options.source_sha
    options.receipt = options.receipt.resolve()
    options.receipt.parent.mkdir(parents=True, exist_ok=True)
    host = relay = reader = None
    work = None
    try:
        administrator = windows_administrator() if os.name == "nt" else None
        receipt["identity"] = {"administrator": administrator}
        if options.require_standard_user and (os.name != "nt" or administrator):
            raise RuntimeError("This gate requires a Windows token without administrator membership")
        fastdb, fastdb_info = wheel(options.fastdb_wheel, "fastdb4py")
        ctwo, ctwo_info = wheel(options.c_two_wheel, "c-two", fastdb_version=str(fastdb_info["version"]))
        c4 = options.c4.resolve(strict=True)
        receipt["artifacts"] = [fastdb_info, ctwo_info, artifact(c4)]
        if os.name == "nt":
            receipt["native_architecture"] = windows_architecture((fastdb, ctwo, c4), sysconfig.get_platform())
        with tempfile.TemporaryDirectory(prefix="c-two wheel 安装 ") as directory:
            work = Path(directory)
            environment = clean_environment()
            venv = work / "venv"
            run(["uv", "--no-config", "venv", "--python", sys.executable, str(venv)], work, environment)
            python = venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
            run(["uv", "--no-config", "pip", "install", "--python", str(python), str(ctwo)],
                work, environment, timeout=300)
            receipt["base_install"] = json.loads(run(
                [str(python), "-c", BASE_CONSUMER], work, environment))
            run(["uv", "--no-config", "pip", "install", "--python", str(python),
                 str(fastdb), str(ctwo) + "[fastdb]"], work, environment, timeout=300)
            receipt["installed_packages"] = json.loads(run(
                ["uv", "--no-config", "pip", "list", "--python", str(python), "--format", "json"], work, environment))
            if any(
                str(pkg.get("name", "")).replace("_", "-").lower() == "numpy"
                for pkg in receipt["installed_packages"]
            ):
                raise RuntimeError(
                    f"c-two[fastdb] unexpectedly installed numpy: {receipt['installed_packages']}"
                )
            inputs = work / "inputs.json"
            inputs.write_text(json.dumps([{**info, "path":str(path)} for path, info in
                                          ((fastdb, fastdb_info), (ctwo, ctwo_info))]), encoding="utf-8")
            script = work / "consumer.py"
            script.write_text(CONSUMER, encoding="utf-8")
            executable = work / c4.name
            shutil.copy2(c4, executable)
            if os.name != "nt":
                # A downloaded artifact may arrive without the executable bit;
                # restoring it never changes the bytes the sidecar digest binds.
                executable.chmod(executable.stat().st_mode | 0o111)
            receipt["conduit_version"] = run([str(executable), "--version"], work, environment).strip()
            if not receipt["conduit_version"].startswith("c4 "):
                raise RuntimeError(f"Invalid c4 version response: {receipt['conduit_version']!r}")
            with socket.socket() as reservation:
                reservation.bind(("127.0.0.1", 0))
                port = reservation.getsockname()[1]
            url = f"http://127.0.0.1:{port}"
            with (work / "relay.log").open("w", encoding="utf-8") as relay_log, \
                    (work / "host.log").open("w", encoding="utf-8") as host_log:
                try:
                    relay = subprocess.Popen([str(executable), "relay", "--bind", f"127.0.0.1:{port}",
                                              "--advertise-url", url], cwd=work, env=environment,
                                             stdout=relay_log, stderr=subprocess.STDOUT, text=True, encoding="utf-8")
                    deadline = time.monotonic() + 30
                    while True:
                        if relay.poll() is not None:
                            raise RuntimeError("Isolated c4 exited before readiness")
                        try:
                            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                                break
                        except OSError:
                            if time.monotonic() >= deadline:
                                raise TimeoutError("Isolated c4 did not listen")
                            time.sleep(0.05)
                    host = subprocess.Popen([str(python), "-u", str(script), "host", url, str(inputs)],
                                            cwd=work, env=environment, stdin=subprocess.PIPE,
                                            stdout=subprocess.PIPE, stderr=host_log,
                                            text=True, encoding="utf-8")
                    messages: queue.Queue[str] = queue.Queue()
                    def read_lines() -> None:
                        for line in host.stdout:
                            messages.put(line)
                        messages.put("")
                    reader = threading.Thread(target=read_lines, daemon=True)
                    reader.start()
                    ready = host_result(messages, host_log)
                    if ready.get("status") != "ready":
                        raise RuntimeError(f"Host not ready: {ready}")
                    receipt["host"] = ready
                    push_result = read_result(run([str(python), str(script), "push", ready["address"], str(inputs)],
                                                  work, environment))
                    if push_result.get("status") != "passed" or push_result["pid"] == ready["pid"]:
                        raise RuntimeError(f"Invalid direct push consumer: {push_result}")
                    for info in (fastdb_info, ctwo_info):
                        if push_result["versions"][info["distribution"]] != info["version"]:
                            raise RuntimeError(f"Installed version differs from wheel: {push_result}")
                    host.stdin.write("sample_direct_push\n")
                    host.stdin.flush()
                    push_sampled = host_result(messages, host_log, timeout=5)
                    if push_sampled.get("status") != "direct_push_sampled":
                        raise RuntimeError(f"Host direct push sample failed: {push_sampled}")
                    pull_result = read_result(run([str(python), str(script), "pull", ready["address"], str(inputs)],
                                                  work, environment))
                    if pull_result.get("status") != "passed" or pull_result["pid"] == ready["pid"]:
                        raise RuntimeError(f"Invalid direct pull consumer: {pull_result}")
                    for info in (fastdb_info, ctwo_info):
                        if pull_result["versions"][info["distribution"]] != info["version"]:
                            raise RuntimeError(f"Installed version differs from wheel: {pull_result}")
                    host.stdin.write("sample_direct_pull\n")
                    host.stdin.flush()
                    pull_sampled = host_result(messages, host_log, timeout=5)
                    if pull_sampled.get("status") != "direct_pull_sampled":
                        raise RuntimeError(f"Host direct pull sample failed: {pull_sampled}")
                    direct_result: dict[str, object] | None = None
                    for mode, address in [("direct", ready["address"]), ("relay", url)]:
                        result = read_result(run([str(python), str(script), "client", address, mode, str(inputs)],
                                                 work, environment))
                        if result.get("status") != "passed" or result["pid"] == ready["pid"]:
                            raise RuntimeError(f"Invalid independent consumer: {result}")
                        for info in (fastdb_info, ctwo_info):
                            if result["versions"][info["distribution"]] != info["version"]:
                                raise RuntimeError(f"Installed version differs from wheel: {result}")
                        if mode == "direct":
                            direct_payload_bytes = result["payload_bytes"]
                            direct_result = result
                        receipt["checks"].append(result)
                    assert direct_result is not None
                    receipt["direct_shm_evidence"] = require_direct_shm_evidence(
                        pull_result, pull_sampled, direct_result, push_sampled, direct_payload_bytes,
                    )
                    host.stdin.write("stop\n")
                    host.stdin.flush()
                    host.wait(timeout=30)
                    stopped = host_result(messages, host_log, timeout=5)
                    if (host.returncode != 0 or stopped.get("status") != "stopped"
                            or stopped.get("borrowed_inputs_invalidated") != 4):
                        raise RuntimeError(f"Host shutdown failed: {stopped}, exit {host.returncode}")
                    receipt["server_memory_peak_bytes"] = require_memory_peak(stopped, "server", direct_payload_bytes)
                    receipt["cleanup"]["host_orderly_shutdown"] = True
                    receipt["borrowed_inputs_invalidated"] = stopped["borrowed_inputs_invalidated"]
                finally:
                    receipt["cleanup"].update(cleanup_processes(host, relay, reader))
                    host_log.flush()
                    relay_log.flush()
                    # Preserve only bounded diagnostics, never the environment
                    # or the temporary venv/native binaries in the receipt.
                    receipt["logs"] = {name:(work / name).read_text(encoding="utf-8", errors="replace")[-16000:]
                                       for name in ("host.log", "relay.log")}
            if receipt["cleanup"]["errors"] or not receipt["cleanup"]["processes_exited"]:
                raise RuntimeError(f"Process cleanup failed: {receipt['cleanup']}")
        receipt["cleanup"]["temporary_directory_removed"] = not work.exists()
        if not receipt["cleanup"]["temporary_directory_removed"]:
            raise RuntimeError("Temporary consumer directory remains")
        receipt["status"] = "passed"
    except Exception as error:
        receipt["error"] = f"{type(error).__name__}: {error}"
    finally:
        if work is not None:
            receipt["cleanup"]["temporary_directory_removed"] = not work.exists()
        options.receipt.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(f"Installed wheel smoke: {receipt['status']} ({options.receipt})")
    return 0 if receipt["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
