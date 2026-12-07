from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import sysconfig
import tomllib

import pytest

from test_c4_installer import API_PATH, RELEASES, ROOT, release_mirror, sidecar

PWSH = shutil.which("pwsh") or shutil.which("powershell")
INSTALLER = ROOT / "conduit/install-c4.ps1"
C4_VERSION = tomllib.loads((ROOT / "conduit/Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
ARCH = "aarch64" if sysconfig.get_platform() == "win-arm64" else "x86_64"
TARGET = f"{ARCH}-pc-windows-msvc"
ASSET = f"c4-{TARGET}.exe"
MAKE_BELIEVE_PE = b"MZ fixture, never executed"


def clean_environment():
    return {key: value for key, value in os.environ.items()
            if not key.startswith("C4_") and key != "GITHUB_TOKEN"}


def run_installer(*args, env=None, shell=PWSH, timeout=30):
    return subprocess.run(
        [str(shell), "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
         "-File", str(INSTALLER), *args],
        env={**clean_environment(), **(env or {})},
        capture_output=True, text=True, timeout=timeout,
    )


pytestmark = pytest.mark.skipif(PWSH is None, reason="PowerShell is not installed")


def test_powershell_installer_help():
    result = run_installer("-h")
    assert result.returncode == 0, result.stderr
    for option in ("Install the c4 conduit", "-BinDir", "-PrintTarget", "C4_RELEASES_API_URL"):
        assert option in result.stdout


@pytest.mark.parametrize("architecture,target", [("AMD64", "x86_64"), ("ARM64", "aarch64")])
def test_target_detection_overrides(architecture, target):
    result = run_installer("-PrintTarget", env={"C4_INSTALLER_OS": "windows", "C4_INSTALLER_ARCH": architecture})
    expected = f"{target}-pc-windows-msvc"
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == expected
    override = run_installer("-PrintTarget", "-Target", expected, env={"C4_INSTALLER_OS": "linux"})
    assert override.returncode == 0, override.stderr
    assert override.stdout.strip() == expected


@pytest.mark.parametrize("env,message", [
    ({"C4_INSTALLER_OS": "linux", "C4_INSTALLER_ARCH": "AMD64"}, "unsupported operating system"),
    ({"C4_INSTALLER_ARCH": "x86"}, "unsupported CPU architecture"),
])
def test_invalid_overrides(env, message):
    result = run_installer("-PrintTarget", env=env)
    assert result.returncode != 0 and message in result.stderr


@pytest.mark.skipif(sys.platform != "win32", reason="Windows PowerShell host architectures")
@pytest.mark.timeout(210)
@pytest.mark.parametrize("shell", ["pwsh", "System32", "SysWOW64"])
def test_powershell_selects_native_windows_target(shell):
    from pathlib import Path

    native_shell = (PWSH if shell == "pwsh" else
                    Path(os.environ["SystemRoot"]) / shell / "WindowsPowerShell/v1.0/powershell.exe")
    result = run_installer("-PrintTarget", shell=native_shell, timeout=180)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == TARGET


def native_payload():
    if sys.platform != "win32":
        return MAKE_BELIEVE_PE
    from pathlib import Path

    binary = os.environ.get("CTWO_TEST_C4_BIN")
    return Path(binary).read_bytes() if binary else None


@pytest.mark.parametrize("listing", [RELEASES, list(reversed(RELEASES)), RELEASES[:1]])
def test_latest_filters_and_sorts_semver(release_mirror, tmp_path, listing):
    base, files, requests, _ = release_mirror
    files[API_PATH] = json.dumps(listing).encode()
    path = f"/releases/download/c4-v0.10.0/{ASSET}"
    payload = native_payload()
    if payload is not None:
        files[path] = payload
        files[path + ".sha256"] = sidecar(payload, ASSET)
    result = run_installer("-BinDir", str(tmp_path), env={
        "C4_RELEASES_API_URL": base + API_PATH, "C4_TARGET": TARGET, "GITHUB_TOKEN": "fixture-token",
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download/",
    })
    assert requests, result.stderr
    assert requests[0][1]["Accept"] == "application/vnd.github+json"
    assert requests[0][1]["User-Agent"] == "c4-installer"
    # GITHUB_TOKEN must never be leaked to non-GitHub API mirrors.
    assert all("Authorization" not in headers for _, headers in requests)
    if payload is None:
        assert [requested for requested, _ in requests] == [API_PATH, path]
        assert result.returncode != 0 and "failed to download" in result.stderr
    elif sys.platform == "win32" and C4_VERSION != "0.10.0":
        # On Windows, executing the built c4.exe proves exact version matching rejects 0.10.0 mismatch.
        assert [requested for requested, _ in requests] == [API_PATH, path, path + ".sha256"]
        assert result.returncode != 0 and "expected 'c4 0.10.0'" in result.stderr
    else:
        assert [requested for requested, _ in requests] == [API_PATH, path, path + ".sha256"]
        assert result.returncode == 0, result.stderr
        assert (tmp_path / "c4.exe").read_bytes() == payload


def test_latest_follows_link_next_pagination(release_mirror, tmp_path):
    base, files, requests, headers = release_mirror
    page2 = "/releases?per_page=100&page=2"
    files[API_PATH] = json.dumps(RELEASES[1:]).encode()
    headers[API_PATH] = {"Link": f'<{base}{page2}>; rel="next", <{base}{page2}>; rel="last"'}
    files[page2] = json.dumps(RELEASES[:1]).encode()
    path = f"/releases/download/c4-v0.10.0/{ASSET}"
    payload = native_payload()
    if payload is not None:
        files[path] = payload
        files[path + ".sha256"] = sidecar(payload, ASSET)
    result = run_installer("-BinDir", str(tmp_path), env={
        "C4_RELEASES_API_URL": base + API_PATH, "C4_TARGET": TARGET,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download",
    })
    assert [requested for requested, _ in requests[:3]] == [API_PATH, page2, path]
    if sys.platform != "win32":
        assert result.returncode == 0, result.stderr
        assert (tmp_path / "c4.exe").read_bytes() == payload


def test_latest_rejects_single_json_object_response(release_mirror, tmp_path):
    base, files, requests, _ = release_mirror
    files[API_PATH] = json.dumps(RELEASES[0]).encode()
    result = run_installer("-BinDir", str(tmp_path), env={
        "C4_RELEASES_API_URL": base + API_PATH, "C4_TARGET": TARGET,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download",
    })
    assert result.returncode != 0 and "expected a JSON array" in result.stderr
    assert [path for path, _ in requests] == [API_PATH]


def test_no_stable_release_has_explicit_version_hint(release_mirror, tmp_path):
    base, files, requests, _ = release_mirror
    files[API_PATH] = json.dumps(RELEASES[2:]).encode()
    result = run_installer("-BinDir", str(tmp_path), env={
        "C4_RELEASES_API_URL": base + API_PATH,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download/",
    })
    assert result.returncode != 0
    assert "no stable c4 release found; pass -Version <version>" in result.stderr
    assert [path for path, _ in requests] == [API_PATH]


@pytest.mark.parametrize("version", [C4_VERSION, f"c4-v{C4_VERSION}"])
def test_explicit_version_constructs_asset_urls_without_an_api_request(release_mirror, tmp_path, version):
    base, files, requests, _ = release_mirror
    path = f"/releases/download/c4-v{C4_VERSION}/{ASSET}"
    payload = native_payload()
    if payload is not None:
        files[path] = payload
        files[path + ".sha256"] = sidecar(payload, ASSET)
    result = run_installer("-Version", version, "-BinDir", str(tmp_path), env={
        "C4_RELEASES_API_URL": base + API_PATH, "C4_TARGET": TARGET,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download/",
    })
    if payload is None:
        assert [requested for requested, _ in requests] == [path]
        assert result.returncode != 0 and "failed to download" in result.stderr
    else:
        assert result.returncode == 0, result.stderr
        assert [requested for requested, _ in requests] == [path, path + ".sha256"]
        assert (tmp_path / "c4.exe").read_bytes() == payload


def test_relative_bin_dir_after_set_location(release_mirror, tmp_path):
    base, files, _, _ = release_mirror
    payload = native_payload()
    if payload is None:
        pytest.skip("successful Windows install requires CTWO_TEST_C4_BIN")
    files[f"/{ASSET}"] = payload
    files[f"/{ASSET}.sha256"] = sidecar(payload, ASSET)
    workdir = tmp_path / "workdir"
    rel_bin = workdir / "rel-bin"
    rel_bin.mkdir(parents=True)
    (rel_bin / "c4.exe").write_bytes(b"previous installation")
    script = str(INSTALLER).replace("'", "''")
    workdir_ps = str(workdir).replace("'", "''")
    result = subprocess.run(
        [str(PWSH), "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command",
         f"Set-Location -LiteralPath '{workdir_ps}'; & '{script}' -BinDir 'rel-bin'"],
        env={**clean_environment(), "C4_RELEASE_BASE_URL": base, "C4_TARGET": TARGET},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
    assert (rel_bin / "c4.exe").read_bytes() == payload


@pytest.mark.parametrize("checksum, message", [
    (None, ".sha256"),
    (b"malformed\n", "does not contain a sha256 digest"),
    (sidecar(b"wrong contents", ASSET), "checksum mismatch"),
    (True, ""),
])
def test_mirror_verifies_before_replacing(release_mirror, tmp_path, checksum, message):
    base, files, requests, _ = release_mirror
    payload = native_payload() if not message else MAKE_BELIEVE_PE
    if payload is None:
        pytest.skip("successful Windows install requires CTWO_TEST_C4_BIN")
    files[f"/{ASSET}"] = payload
    if checksum is not None:
        files[f"/{ASSET}.sha256"] = sidecar(payload, ASSET) if checksum is True else checksum
    installed = tmp_path / "c4.exe"
    installed.write_bytes(b"previous installation")
    result = run_installer("-Version", C4_VERSION, "-BinDir", str(tmp_path), env={
        "C4_RELEASE_BASE_URL": base + "//", "C4_RELEASES_API_URL": base + API_PATH, "C4_TARGET": TARGET,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/unexpected-prefix",
    })
    assert [path for path, _ in requests] == [f"/{ASSET}", f"/{ASSET}.sha256"]
    if message:
        assert result.returncode != 0 and message in result.stderr
        assert installed.read_bytes() == b"previous installation"
    else:
        assert result.returncode == 0, result.stderr
        assert installed.read_bytes() == payload
    assert list(tmp_path.iterdir()) == [installed]


@pytest.mark.skipif(sys.platform != "win32", reason="Windows PowerShell 5.1 full install check")
def test_windows_powershell_51_installs_and_replaces(release_mirror, tmp_path):
    from pathlib import Path

    payload = native_payload()
    if payload is None:
        pytest.skip("successful Windows install requires CTWO_TEST_C4_BIN")
    base, files, requests, _ = release_mirror
    path = f"/releases/download/c4-v{C4_VERSION}/{ASSET}"
    files[path] = payload
    files[path + ".sha256"] = sidecar(payload, ASSET)
    installed = tmp_path / "c4.exe"
    installed.write_bytes(b"previous installation")
    ps51 = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    result = run_installer("-Version", C4_VERSION, "-BinDir", str(tmp_path), shell=ps51, env={
        "C4_TARGET": TARGET,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download",
    })
    assert result.returncode == 0, result.stderr
    assert [requested for requested, _ in requests] == [path, path + ".sha256"]
    assert installed.read_bytes() == payload
