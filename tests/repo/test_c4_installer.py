from __future__ import annotations

import hashlib
import http.server
import json
import os
import socketserver
import subprocess
import threading
from pathlib import Path

import pytest

from posix_shell import posix_shell, shell_environment, shell_path

ROOT = Path(__file__).resolve().parents[2]
INSTALLER = ROOT / "conduit/install-c4.sh"
TARGET = "x86_64-unknown-linux-gnu"
ASSET = f"c4-{TARGET}"
API_PATH = "/releases?per_page=100"
VERSION_OUTPUT = b"#!/bin/sh\nprintf 'c4 0.10.0\\n'\n"

RELEASES = [
    {"tag_name": "c4-v0.10.0", "draft": False, "prerelease": False},
    {"tag_name": "c4-v0.2.0", "draft": False, "prerelease": False,
     "body": 'escaped " and \\ before "tag_name": "c4-v99.0.0" / "draft": false } ]',
     "assets": [{"tag_name": "c4-v999.0.0", "draft": False, "prerelease": False}]},
    {"tag_name": "c4-v50.0.0", "draft": True, "prerelease": False,
     "author": {"draft": False, "prerelease": False, "tag_name": "c4-v900.0.0"}},
    {"tag_name": "c4-v49.0.0-rc.1", "draft": False, "prerelease": True},
    {"tag_name": "c4-v48.0.0", "draft": False, "prerelease": True},
    {"tag_name": "c3-v100.0.0", "draft": False, "prerelease": False},
    {"tag_name": "C4-v100.0.0", "draft": False, "prerelease": False},
    {"tag_name": "c4-v100.00.0", "draft": False, "prerelease": False},
    {"tag_name": "c4-v101.0.0", "draft": "false", "prerelease": False},
    {"tag_name": "c4-v102.0.0", "draft": False, "author": {"prerelease": False}},
]


@pytest.fixture
def release_mirror():
    files = {}
    response_headers: dict[str, dict[str, str]] = {}
    requests = []

    class Server(http.server.ThreadingHTTPServer):
        def server_bind(self):
            socketserver.TCPServer.server_bind(self)
            self.server_name, self.server_port = self.server_address

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append((self.path, self.headers))
            body = files.get(self.path)
            if body is None:
                self.send_error(404)
                return
            self.send_response(200)
            kind = "application/vnd.github+json" if self.path.startswith("/releases?") else "application/octet-stream"
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(body)))
            for name, value in response_headers.get(self.path, {}).items():
                self.send_header(name, value)
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    with Server(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", files, requests, response_headers
        finally:
            server.shutdown()
            thread.join(timeout=5)


def sidecar(payload: bytes, asset: str) -> bytes:
    return f"{hashlib.sha256(payload).hexdigest()}  {asset}\n".encode()


def run_installer(*args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    merged = {key: value for key, value in shell_environment().items()
              if not key.startswith("C4_") and key != "GITHUB_TOKEN"}
    merged.update({"C4_INSTALLER_OS": "linux", "C4_INSTALLER_ARCH": "x86_64"})
    merged.update(env or {})
    return subprocess.run(
        [posix_shell("sh"), shell_path(INSTALLER), *args], env=merged,
        capture_output=True, text=True, encoding="utf-8", timeout=30,
    )


def test_help_and_missing_option():
    result = run_installer("--help")
    assert result.returncode == 0
    for option in ("-b, --bin-dir", "--target", "--print-target", "--version", "C4_RELEASES_API_URL"):
        assert option in result.stdout
    result = run_installer("--version")
    assert result.returncode != 0 and "--version requires a value" in result.stderr


@pytest.mark.parametrize("os_name,arch,target", [
    ("linux", "amd64", "x86_64-unknown-linux-gnu"),
    ("linux", "aarch64", "aarch64-unknown-linux-gnu"),
    ("Darwin", "arm64", "aarch64-apple-darwin"),
    ("Darwin", "x86_64", "x86_64-apple-darwin"),
])
def test_print_target(os_name, arch, target):
    result = run_installer("--print-target", env={"C4_INSTALLER_OS": os_name, "C4_INSTALLER_ARCH": arch})
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == target


@pytest.mark.parametrize("env,message", [
    ({"C4_INSTALLER_OS": "Windows"}, "unsupported operating system"),
    ({"C4_INSTALLER_ARCH": "i686"}, "unsupported CPU architecture"),
])
def test_unsupported_host(env, message):
    result = run_installer("--print-target", env=env)
    assert result.returncode != 0 and message in result.stderr


@pytest.mark.parametrize("indent, reverse", [(None, False), (2, True)])
def test_latest_filters_and_sorts_semver(release_mirror, tmp_path, indent, reverse):
    base, files, requests, _ = release_mirror
    listing = RELEASES[::-1] if reverse else RELEASES
    files[API_PATH] = json.dumps(listing, indent=indent, separators=(",", ":")).encode()
    binary = f"/releases/download/c4-v0.10.0/{ASSET}"
    files[binary] = VERSION_OUTPUT
    files[binary + ".sha256"] = sidecar(VERSION_OUTPUT, ASSET)
    bin_dir = tmp_path / "bin"
    result = run_installer("-b", shell_path(bin_dir), env={
        "C4_RELEASES_API_URL": base + API_PATH, "GITHUB_TOKEN": "fixture-token",
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download/",
    })
    assert result.returncode == 0, result.stderr
    assert (bin_dir / "c4").read_bytes() == VERSION_OUTPUT
    assert os.access(bin_dir / "c4", os.X_OK)
    assert [path for path, _ in requests] == [API_PATH, binary, binary + ".sha256"]
    assert requests[0][1]["Accept"] == "application/vnd.github+json"
    assert requests[0][1]["User-Agent"] == "c4-installer"
    # GITHUB_TOKEN must never be leaked to non-GitHub API mirrors.
    assert all("Authorization" not in headers for _, headers in requests)


def test_latest_follows_link_next_pagination(release_mirror, tmp_path):
    base, files, requests, headers = release_mirror
    page2 = "/releases?per_page=100&page=2"
    files[API_PATH] = json.dumps(RELEASES[1:]).encode()
    headers[API_PATH] = {"Link": f'<{base}{page2}>; rel="next", <{base}{page2}>; rel="last"'}
    files[page2] = json.dumps(RELEASES[:1]).encode()
    binary = f"/releases/download/c4-v0.10.0/{ASSET}"
    files[binary] = VERSION_OUTPUT
    files[binary + ".sha256"] = sidecar(VERSION_OUTPUT, ASSET)
    bin_dir = tmp_path / "bin"
    result = run_installer("-b", shell_path(bin_dir), env={
        "C4_RELEASES_API_URL": base + API_PATH,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download",
    })
    assert result.returncode == 0, result.stderr
    assert (bin_dir / "c4").read_bytes() == VERSION_OUTPUT
    assert [path for path, _ in requests] == [API_PATH, page2, binary, binary + ".sha256"]


def test_no_stable_release_requests_only_the_listing(release_mirror, tmp_path):
    base, files, requests, _ = release_mirror
    files[API_PATH] = json.dumps(RELEASES[2:]).encode()
    result = run_installer("--bin-dir", shell_path(tmp_path / "bin"),
                           env={"C4_RELEASES_API_URL": base + API_PATH,
                                "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download"})
    assert result.returncode != 0
    assert "no stable c4 release found; pass --version <version>" in result.stderr
    assert [path for path, _ in requests] == [API_PATH]


@pytest.mark.parametrize("version", ["0.1.0-rc.1", "c4-v0.1.0-rc.1"])
def test_explicit_version_constructs_asset_urls_without_an_api_request(release_mirror, tmp_path, version):
    base, files, requests, _ = release_mirror
    path = f"/releases/download/c4-v0.1.0-rc.1/{ASSET}"
    rc_binary = b"#!/bin/sh\nprintf 'c4 0.1.0-rc.1\\n'\n"
    files[path] = rc_binary
    files[path + ".sha256"] = sidecar(rc_binary, ASSET)
    result = run_installer("--version", version, env={
        "C4_RELEASES_API_URL": base + API_PATH,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download/",
        "C4_INSTALL_DIR": shell_path(tmp_path / "bin"),
    })
    assert result.returncode == 0, result.stderr
    assert (tmp_path / "bin" / "c4").read_bytes() == rc_binary
    assert [requested for requested, _ in requests] == [path, path + ".sha256"]


def test_explicit_version_rejects_mismatched_binary_version(release_mirror, tmp_path):
    base, files, requests, _ = release_mirror
    path = f"/releases/download/c4-v0.1.0-rc.1/{ASSET}"
    files[path] = VERSION_OUTPUT
    files[path + ".sha256"] = sidecar(VERSION_OUTPUT, ASSET)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    installed = bin_dir / "c4"
    installed.write_bytes(b"previous installation")
    result = run_installer("--version", "0.1.0-rc.1", "-b", shell_path(bin_dir), env={
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/releases/download",
    })
    assert result.returncode != 0
    assert "expected 'c4 0.1.0-rc.1'" in result.stderr
    assert installed.read_bytes() == b"previous installation"
    assert [requested for requested, _ in requests] == [path, path + ".sha256"]


@pytest.mark.parametrize("payload, checksum, message", [
    (VERSION_OUTPUT, "bad", "checksum mismatch"),
    (VERSION_OUTPUT, "missing", ".sha256"),
    (VERSION_OUTPUT, "malformed", "invalid SHA-256 sidecar"),
    (b"not executable\n", "good", "failed to run"),
    (b"#!/bin/sh\necho c3 0.1.0\n", "good", "did not report a c4 version"),
    (VERSION_OUTPUT, "good", ""),
])
def test_mirror_override_verifies_before_replacing(release_mirror, tmp_path, payload, checksum, message):
    base, files, requests, _ = release_mirror
    files[f"/{ASSET}"] = payload
    if checksum != "missing":
        files[f"/{ASSET}.sha256"] = (
            b"corrupt\n" if checksum == "malformed" else
            sidecar(payload if checksum == "good" else b"other bytes", ASSET)
        )
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    installed = bin_dir / "c4"
    installed.write_bytes(b"previous installation")
    result = run_installer("--target", TARGET, "-b", shell_path(bin_dir), env={
        "C4_RELEASE_BASE_URL": base + "//", "C4_RELEASES_API_URL": base + API_PATH,
        "C4_RELEASE_DOWNLOAD_BASE_URL": base + "/unexpected-prefix",
    })
    assert [path for path, _ in requests] == [f"/{ASSET}", f"/{ASSET}.sha256"]
    if message:
        assert result.returncode != 0
        assert message in result.stderr and installed.read_bytes() == b"previous installation"
    else:
        assert result.returncode == 0, result.stderr
        assert installed.read_bytes() == payload and os.access(installed, os.X_OK)
    assert list(bin_dir.iterdir()) == [installed]
