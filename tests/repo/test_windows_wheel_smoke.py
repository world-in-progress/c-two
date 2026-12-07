"""Exercise the installed-consumer verifier's real subprocess failure path."""
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import zipfile

import pytest


def load_smoke():
    path = Path(__file__).resolve().parents[2] / "tools/ci/windows_wheel_smoke.py"
    spec = importlib.util.spec_from_file_location("wheel_smoke", path)
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    return smoke


@pytest.mark.parametrize("platform,machine", [("win-amd64", 0x8664), ("win-arm64", 0xAA64)])
def test_windows_architecture_checks_actual_pe_bytes(tmp_path, platform, machine):
    header = bytearray(70)
    header[:2] = b"MZ"
    header[60:64] = (64).to_bytes(4, "little")
    header[64:68] = b"PE\0\0"
    header[68:70] = machine.to_bytes(2, "little")
    cli = tmp_path / "c4.exe"
    cli.write_bytes(header)
    package = tmp_path / "misleading_name.whl"
    with zipfile.ZipFile(package, "w") as archive:
        archive.writestr("c_two/_native.pyd", header)
    smoke = load_smoke()
    facts = smoke.windows_architecture((cli, package), platform)
    assert set(facts["pe_machines"].values()) == {machine}
    header[68:70] = (0x8664 if machine == 0xAA64 else 0xAA64).to_bytes(2, "little")
    cli.write_bytes(header)
    with pytest.raises(ValueError, match="PE machine"):
        smoke.windows_architecture((cli, package), platform)
    cli.write_bytes(b"MZ truncated")
    with pytest.raises(ValueError, match="Invalid PE header"):
        smoke.windows_architecture((cli,), platform)


@pytest.mark.parametrize("declaration", [
    "Provides-Extra: fastdb\n",
    "Requires-Dist: fastdb4py==0.2.2\nProvides-Extra: fastdb\n",
    "Requires-Dist: fastdb4py==0.2.2; extra == 'fastdb'\n"
    "Requires-Dist: other-package\nProvides-Extra: fastdb\n",
    "Requires-Dist: fastdb4py==0.2.1; extra == 'fastdb'\nProvides-Extra: fastdb\n",
    "Requires-Dist: fastdb4py==0.2.2; extra == 'fastdb'\n",
])
def test_wheel_rejects_incorrect_optional_dependency_metadata(tmp_path, declaration):
    path = tmp_path / "c_two.whl"
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("c_two-0.7.5.dist-info/METADATA",
                         "Name: c-two\nVersion: 0.7.5\n" + declaration)
    with pytest.raises(ValueError, match="no default dependencies"):
        load_smoke().wheel(path, "c-two", fastdb_version="0.2.2")


@pytest.mark.parametrize("quote", ["'", '"'])
def test_wheel_accepts_exact_fastdb_extra(tmp_path, quote):
    path = tmp_path / "c_two.whl"
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("c_two-0.7.5.dist-info/METADATA",
                         "Name: c-two\nVersion: 0.7.5\nProvides-Extra: fastdb\n"
                         f"Requires-Dist: fastdb4py==0.2.2 ; extra == {quote}fastdb{quote}\n")
    _, metadata = load_smoke().wheel(path, "c-two", fastdb_version="0.2.2")
    assert metadata["version"] == "0.7.5"


@pytest.mark.parametrize("role", ["server", "client"])
def test_direct_smoke_evidence_requires_a_peak_covering_the_payload(role):
    smoke = load_smoke()
    key = f"{role}_memory_peak_bytes"
    payload_size = 1024 * 1024
    assert smoke.require_memory_peak({key: payload_size}, role, payload_size) == payload_size
    for incomplete in ({}, {key: None}, {key: payload_size - 1}):
        with pytest.raises(RuntimeError, match=key):
            smoke.require_memory_peak(incomplete, role, payload_size)


def test_direct_shm_evidence_rejects_inline_fallback_and_input_only_peaks():
    smoke = load_smoke()
    payload = 1024 * 1024
    pull_client = {"client_pull_peak_bytes": 0, "client_spill_peak_bytes": 0}
    pull_host = {"server_pull_peak_bytes": 2 * payload}
    direct_client = {"client_memory_peak_bytes": 2 * payload}
    push_host = {"server_push_peak_bytes": payload + 16384, "server_push_spill_peak_bytes": 0}
    assert smoke.require_direct_shm_evidence(
        pull_client, pull_host, direct_client, push_host, payload,
    ) == {
        "server_push_peak_bytes": payload + 16384,
        "server_push_spill_peak_bytes": 0,
        "server_pull_peak_bytes": 2 * payload,
        "client_pull_peak_bytes": 0,
        "client_spill_peak_bytes": 0,
        "client_echo_peak_bytes": 2 * payload,
    }
    with pytest.raises(RuntimeError, match="reassembly"):
        smoke.require_direct_shm_evidence(
            {**pull_client, "client_pull_peak_bytes": payload}, pull_host, direct_client, push_host, payload,
        )
    with pytest.raises(RuntimeError, match="server_pull_peak_bytes"):
        smoke.require_direct_shm_evidence(
            pull_client, {"server_pull_peak_bytes": 0}, direct_client, push_host, payload,
        )
    with pytest.raises(RuntimeError, match="client_memory_peak_bytes"):
        smoke.require_direct_shm_evidence(
            pull_client, pull_host, {"client_memory_peak_bytes": payload + 512}, push_host, payload,
        )
    # Reservation succeeded on client (>= 2 MiB), mmap failed, request fell back to chunks:
    with pytest.raises(RuntimeError, match="direct push fell back to server reassembly"):
        smoke.require_direct_shm_evidence(
            pull_client, pull_host, direct_client,
            {"server_push_peak_bytes": 2 * payload, "server_push_spill_peak_bytes": 0}, payload,
        )
    with pytest.raises(RuntimeError, match="direct push fell back to server reassembly"):
        smoke.require_direct_shm_evidence(
            pull_client, pull_host, direct_client,
            {"server_push_peak_bytes": payload, "server_push_spill_peak_bytes": payload}, payload,
        )


def test_dead_host_broken_stdin_does_not_leave_relay_alive():
    smoke = load_smoke()
    host = subprocess.Popen([sys.executable, "-c", "pass"], stdin=subprocess.PIPE, text=True)
    relay = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    try:
        host.wait(timeout=10)
        with pytest.raises(OSError):
            host.stdin.write("stop\n")
            host.stdin.flush()
        cleanup = smoke.cleanup_processes(host, relay)
        assert cleanup["processes_exited"] is True
        assert relay.poll() is not None
        assert host.stdin.closed
    finally:
        for child in (host, relay):
            if child.poll() is None:
                child.kill()
            child.wait(timeout=10)


def test_clean_environment_strips_fastdb_sdk_without_touching_other_paths(tmp_path, monkeypatch):
    smoke = load_smoke()
    sdk = tmp_path / "fastdb-sdk"
    (sdk / "bin").mkdir(parents=True)
    system_python = "/opt/toolchain/python/bin"
    system_bins = "/usr/local/bin:/usr/bin:/bin"
    environment = {
        "PATH": os.pathsep.join([str(sdk / "bin"), system_python, system_bins]),
        "FASTDB_SDK": str(sdk),
        "FASTDB_SDK_VERSION": "0.2.1",
        "DYLD_FALLBACK_LIBRARY_PATH": str(sdk / "lib"),
        "LD_LIBRARY_PATH": str(sdk / "lib"),
        "C2_RELAY_ANCHOR_ADDRESS": "http://relay.example:8080",
        "VIRTUAL_ENV": "/somewhere/else",
        "PYTHONUTF8": "1",
        "HOME": "/home/runner",
        "SYSTEMROOT": r"C:\Windows",
    }
    monkeypatch.setattr(smoke.os, "environ", environment)
    cleaned = smoke.clean_environment()
    assert "FASTDB_SDK" not in cleaned
    assert "FASTDB_SDK_VERSION" not in cleaned
    assert "DYLD_FALLBACK_LIBRARY_PATH" not in cleaned
    assert "LD_LIBRARY_PATH" not in cleaned
    # The relay anchor is neutralized to an explicit empty value, not removed.
    assert cleaned["C2_RELAY_ANCHOR_ADDRESS"] == ""
    assert "VIRTUAL_ENV" not in cleaned
    # Required OS/Python PATH entries and unrelated variables survive.
    path_entries = cleaned["PATH"].split(os.pathsep)
    assert str(sdk / "bin") not in path_entries
    assert system_python in path_entries
    assert cleaned["HOME"] == "/home/runner"
    assert cleaned["SYSTEMROOT"] == r"C:\Windows"
    assert cleaned["C2_ENV_FILE"] == ""
    assert "PYTHONUTF8" not in cleaned


def test_clean_environment_keeps_path_when_no_fastdb_sdk_is_exported(monkeypatch, tmp_path):
    smoke = load_smoke()
    environment = {"PATH": "/usr/local/bin:/usr/bin", "HOME": str(tmp_path)}
    monkeypatch.setattr(smoke.os, "environ", environment)
    cleaned = smoke.clean_environment()
    assert cleaned["PATH"] == "/usr/local/bin:/usr/bin"
    assert cleaned["HOME"] == str(tmp_path)


def test_clean_environment_removes_the_core_sdk_library_directory(tmp_path, monkeypatch):
    smoke = load_smoke()
    sdk_lib = str(tmp_path / "sdk" / "lib")
    monkeypatch.setattr(smoke.os, "environ", {
        "FASTDB_PAYLOAD_SYSTEM_LIB_DIR": sdk_lib,
        "PATH": sdk_lib + os.pathsep + "/system/bin",
    })
    cleaned = smoke.clean_environment()
    assert cleaned["PATH"] == "/system/bin"
    assert "FASTDB_PAYLOAD_SYSTEM_LIB_DIR" not in cleaned


def test_standard_user_driver_forwards_source_identity(tmp_path):
    import json
    import subprocess
    import sys
    from pathlib import Path
    wrapper = (Path(__file__).resolve().parents[2] / "tools/ci/windows_standard_user.ps1").read_text()
    driver_source = wrapper.split("    @'\n", 1)[1].split("\n'@ | Set-Content", 1)[0]
    helper = tmp_path / "helper.py"
    receipt = tmp_path / "receipt.json"
    helper.write_text("import json, os, pathlib, sys\nassert 'PYTHONUTF8' not in os.environ\npathlib.Path(sys.argv[sys.argv.index('--receipt')+1]).write_text(json.dumps(sys.argv))\n")
    config = {"workspace": str(tmp_path), "staged": {"helper": str(helper), "fastdb": "fastdb.whl", "ctwo": "ctwo.whl", "conduit": "c4-platform.exe"},
              "receipt": str(receipt), "source_sha": "a" * 40}
    config_path = tmp_path / "inputs.json"
    config_path.write_text(json.dumps(config))
    driver = tmp_path / "driver.py"
    driver.write_text(driver_source)
    environment = dict(os.environ, SystemRoot=str(tmp_path / "windows"), PYTHONUTF8="1")
    subprocess.run([sys.executable, "-I", str(driver), str(config_path)], check=True, env=environment)
    args = json.loads(receipt.read_text())
    assert args[args.index("--source-sha") + 1] == "a" * 40
    assert args[args.index("--c4") + 1] == "c4-platform.exe"


@pytest.mark.parametrize("status,expected", [("passed", 0), ("failed", 1)])
def test_standard_user_wrapper_sets_its_own_exit_code(tmp_path, status, expected):
    import shutil
    from pathlib import Path
    pwsh = shutil.which("pwsh")
    if not pwsh:
        pytest.skip("PowerShell is required for wrapper exit-code execution")
    source = (Path(__file__).resolve().parents[2] / "tools/ci/windows_standard_user.ps1").read_text()
    tail = source[source.rindex('Write-Output "Standard-user wheel consumer:'):]
    wrapper = tmp_path / "wrapper.ps1"
    wrapper.write_text('$report = @{ status = $args[0] }\n' + tail)
    caller = tmp_path / "caller.ps1"
    caller.write_text('param($Wrapper, $Status)\n$global:LASTEXITCODE = 71\n& $Wrapper $Status\nexit $LASTEXITCODE\n')
    result = subprocess.run([pwsh, "-NoLogo", "-NoProfile", "-NonInteractive", "-File", str(caller), str(wrapper), status],
                            capture_output=True, text=True)
    assert result.returncode == expected, result.stdout + result.stderr
