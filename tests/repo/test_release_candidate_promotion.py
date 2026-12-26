"""Byte-exact candidate promotion and environment-protected publish contracts.

Network-free fixtures exercise candidate bytes, receipts and remote state;
source proof is selected using shared tree-bound metadata verification.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import stat
import subprocess
import sys
import urllib.error
import urllib.request
import zipfile
from email.message import Message
from pathlib import Path
from typing import Any

import pytest

from posix_shell import posix_shell, shell_environment

_ROOT = next(
    parent
    for parent in Path(__file__).resolve().parents
    if (parent / ".github" / "scripts" / "promote_release_candidate.py").is_file()
)

import importlib.util

_spec = importlib.util.spec_from_file_location(
    "promote_release_candidate",
    _ROOT / ".github" / "scripts" / "promote_release_candidate.py",
)
assert _spec is not None and _spec.loader is not None
promote = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(promote)

from source_evidence import REQUIRED_JOBS, SOURCE_JOBS

REPOSITORY = "world-in-progress/c-two"
from release_candidate_fixture import (
    CandidateBuilder, CLI_TARGETS, C3_VERSION, C4_VERSION, C_TWO_VERSION, FASTDB_CORE_VERSION,
    FASTDB_JAVA_VERSION, FASTDB_PIN, FASTDB_VERSION,
    FASTDB_SOURCE_REV, JAVA_VERSION, OTHER_SHA, PLATFORM_TAGS, PYTHONS_BY_TARGET, SOURCE_SHA,
    WINDOWS_TARGET, WINDOWS_ARM64_TARGET,
    _cli_name, _conduit_name, _digest, _fastdb_wheel_name, _sha, _wheel_name,
)


def _run(run_id: int, name: str, sha: str = SOURCE_SHA, **overrides: Any) -> dict[str, Any]:
    run = {
        "id": run_id,
        "name": name,
        # Candidates exist only as explicit main dispatches; source gates are
        # canonical main pushes by default (dispatch variants are built per test).
        "event": "workflow_dispatch" if name == "Release Candidate" else "push",
        "head_branch": "main",
        "head_sha": sha,
        "status": "completed",
        "conclusion": "success",
        "run_number": run_id,
        "path": ".github/workflows/" + ("release-candidate.yml" if name == "Release Candidate" else "ci.yml"),
        "repository": {"full_name": REPOSITORY},
        "head_repository": {"full_name": REPOSITORY},
        "html_url": f"https://github.com/{REPOSITORY}/actions/runs/{run_id}",
    }
    run.update(overrides)
    return run


def _zip_bytes(members: dict[str, bytes]) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        for name, data in members.items():
            archive.writestr(name, data)
    return buffer.getvalue()


class FakeResponse:
    def __init__(self, status: int, body: bytes) -> None:
        self.status = status
        self._body = body

    def read(self) -> bytes:
        return self._body

    def __enter__(self) -> "FakeResponse":
        return self

    def __exit__(self, *args: Any) -> None:
        return None


class FakeApi(promote.GitHubApi):
    """Canned, network-free API responses recording every read access."""

    def __init__(self, world: "World") -> None:
        super().__init__("https://api.test.invalid", REPOSITORY, "test-token")
        self.world = world
        self.paths: list[str] = []

    def get_json(self, path: str) -> tuple[int, Any]:
        self.paths.append(path)
        world = self.world
        repo = f"/repos/{REPOSITORY}"
        if "/git/commits/" in path:
            return 200, {"tree": {"sha": "c" * 40}}
        if "/commits/" in path and "/pulls?" in path:
            return 200, []
        if "/actions/workflows/" in path and "/runs?" in path:
            workflow_file = path.split("/actions/workflows/", 1)[1].split("/runs", 1)[0]
            params = dict(
                param.split("=", 1)
                for param in path.split("/runs?", 1)[1].split("&"))
            runs = world.runs_by_workflow.get(workflow_file, [])

            def matches(run: dict[str, Any]) -> bool:
                if "event" in params and run.get("event") != params["event"]:
                    return False
                if "branch" in params and run.get("head_branch") != params["branch"]:
                    return False
                if "head_sha" in params and run.get("head_sha") != params["head_sha"]:
                    return False
                return True

            return 200, {"workflow_runs": [dict(run) for run in runs if matches(run)]}
        if "/actions/runs/" in path and "/jobs?" in path:
            run_id = int(path.split("/actions/runs/", 1)[1].split("/jobs", 1)[0])
            run = world.runs_by_id[run_id]
            if run["name"] == "Release Candidate":
                names = ["context", "manifest"]
            else:
                names = REQUIRED_JOBS
            jobs = getattr(world, "jobs_by_run", {}).get(run_id, [
                {"name": name, "status": "completed", "conclusion": "success", "run_attempt": 1} for name in names])
            return 200, {"jobs": jobs}
        if "/actions/runs/" in path and "/artifacts" in path:
            run_id = int(path.split("/actions/runs/", 1)[1].split("/artifacts", 1)[0])
            return 200, {"artifacts": [dict(entry) for entry in world.artifacts_by_run.get(run_id, [])]}
        match = re.fullmatch(re.escape(repo) + r"/actions/runs/(\d+)", path)
        if match:
            run = world.runs_by_id.get(int(match.group(1)))
            return (200, dict(run)) if run else (404, None)
        if path.startswith(f"{repo}/git/ref/tags/"):
            reference = world.tag_refs.get(path.rsplit("/", 1)[1])
            return (200, dict(reference)) if reference else (404, None)
        if path.startswith(f"{repo}/git/tags/"):
            annotated = world.annotated_tags.get(path.rsplit("/", 1)[1])
            return (200, dict(annotated)) if annotated else (404, None)
        if path == f"{repo}/releases/latest":
            latest = world.latest_release
            return (200, json.loads(json.dumps(latest))) if latest else (404, None)
        if path.startswith(f"{repo}/releases/tags/"):
            release = world.releases.get(path.rsplit("/", 1)[1])
            return (200, json.loads(json.dumps(release))) if release else (404, None)
        raise AssertionError(f"unexpected GitHub API JSON path: {path}")

    def get_bytes(self, path: str, accept: str = "application/vnd.github+json") -> tuple[int, bytes]:
        self.paths.append(path)
        repo = f"/repos/{REPOSITORY}"
        if "/actions/artifacts/" in path and path.endswith("/zip"):
            blob = self.world.artifact_zips.get(
                int(path.split("/actions/artifacts/", 1)[1].split("/zip", 1)[0]))
            return (200, blob) if blob is not None else (410, b"expired")
        if path.startswith(f"{repo}/releases/assets/"):
            blob = self.world.release_asset_bytes.get(int(path.rsplit("/", 1)[1]))
            assert blob is not None, "unexpected release asset download"
            return 200, blob
        raise AssertionError(f"unexpected GitHub API byte path: {path}")


class FakeUrlOpen:
    def __init__(self, world: "World | None") -> None:
        self.world = world

    def __call__(self, request: Any, timeout: int = 0) -> FakeResponse:
        url = getattr(request, "full_url", str(request))
        assert url.startswith("https://pypi.org/"), f"unexpected network request: {url}"
        if self.world is None or self.world.pypi is None:
            raise urllib.error.HTTPError(url, 404, "Not Found", None, io.BytesIO(b"{}"))
        return FakeResponse(200, json.dumps(self.world.pypi).encode())


class World:
    """Everything the promotion script reads: runs, artifacts, remote state."""

    def __init__(self, candidate: CandidateBuilder | None = None) -> None:
        self.candidate = candidate or CandidateBuilder()
        candidate_run = _run(101, "Release Candidate")
        self.runs_by_workflow: dict[str, list[dict[str, Any]]] = {
            "release-candidate.yml": [candidate_run],
            "ci.yml": [],
        }
        self.runs_by_id: dict[int, dict[str, Any]] = {101: candidate_run}
        self.artifacts_by_run: dict[int, list[dict[str, Any]]] = {}
        self.artifact_zips: dict[int, bytes] = {}
        self.tag_refs: dict[str, dict[str, Any]] = {}
        self.annotated_tags: dict[str, dict[str, Any]] = {}
        self.releases: dict[str, dict[str, Any]] = {}
        self.latest_release: dict[str, Any] | None = None
        self.release_asset_bytes: dict[int, bytes] = {}
        self.pypi: dict[str, Any] | None = None
        self._add_candidate_artifacts()

    def set_source_runs(self, *runs: dict[str, Any]) -> None:
        self.runs_by_workflow["ci.yml"] = list(runs)
        for run in runs:
            self.runs_by_id[run["id"]] = run
            if run.get("status", "completed") == "completed":
                for index, stem in enumerate(SOURCE_JOBS.values()):
                    self.artifacts_by_run.setdefault(run["id"], []).append({
                        "id": 9000 + run["id"] * len(SOURCE_JOBS) + index,
                        "name": f"{stem}-{run['head_sha']}-a1", "expired": False,
                    })

    def _register_artifact(self, run_id: int, artifact_id: int, name: str,
                           members: dict[str, bytes]) -> None:
        blob = _zip_bytes(members)
        self.artifact_zips[artifact_id] = blob
        self.artifacts_by_run.setdefault(run_id, []).append({
            "id": artifact_id, "name": name, "size_in_bytes": len(blob),
            "digest": f"sha256:{_sha(blob)}", "expired": False,
        })

    def _add_candidate_artifacts(self) -> None:
        builder = self.candidate
        manifest = builder.manifest()
        manifest_bytes = json.dumps(manifest, indent=2, sort_keys=True).encode() + b"\n"
        manifest_members = {
            "rc-manifest.json": manifest_bytes,
            "rc-manifest.json.sha256": f"{_sha(manifest_bytes)}  rc-manifest.json\n".encode(),
        }
        context_names = (
            "rc-context.json", "rc-fastdb-public.json", "fastdb-sdist.json",
            "fastdb-LICENSE", "fastdb-THIRD_PARTY_NOTICES.txt",
            builder.fastdb_sdist_name, *promote.EXPECTED_INSTALLER_NAMES,
        )
        context_members = {
            name: builder.members[name]
            for name in (*context_names, *(f"{n}.sha256" for n in context_names))
            if name in builder.members
        }
        bulk_members = {
            name: data for name, data in builder.members.items()
            if name not in context_members and name not in manifest_members
        }
        self._register_artifact(101, 8001, "rc-context", context_members)
        self._register_artifact(101, 8002, "rc-bulk", bulk_members)
        self._register_artifact(101, 8003, "rc-receipt", manifest_members)
        self.manifest = manifest

    def replace_manifest(self, manifest: dict[str, Any]) -> None:
        self.manifest = manifest
        manifest_bytes = json.dumps(manifest, indent=2, sort_keys=True).encode() + b"\n"
        members = {
            "rc-manifest.json": manifest_bytes,
            "rc-manifest.json.sha256": f"{_sha(manifest_bytes)}  rc-manifest.json\n".encode(),
        }
        self.artifact_zips[8003] = _zip_bytes(members)
        for entry in self.artifacts_by_run[101]:
            if entry["id"] == 8003:
                entry["digest"] = f"sha256:{_sha(self.artifact_zips[8003])}"


def _default_world() -> World:
    world = World()
    world.set_source_runs(
        _run(201, "Source Validation"),
    )
    return world


def _published_release_inventory(tag_sha: str) -> dict[str, Any]:
    """A realistic published rc-manifest.json plus the exact API asset
    metadata (size, sha256 digest) its bytes bind: the six CLI executables,
    the canonical installers, the FastDB license evidence from fastdb_proof,
    the six canonical sidecars, and the manifest itself."""
    cli = []
    for target in CLI_TARGETS:
        name = _cli_name(target)
        data = f"published-cli-bytes-{target}".encode()
        cli.append({"name": name, "sha256": _sha(data), "bytes": len(data)})
    installers = []
    for name, data in (
        ("c3-installer.sh", b"#!/bin/sh\n# published installer\n"),
        ("c3-installer.ps1", b"# published windows installer\n"),
    ):
        installers.append({"name": name, "sha256": _sha(data), "bytes": len(data)})
    licenses = {
        "fastdb-LICENSE": b"published fastdb license\n",
        "fastdb-THIRD_PARTY_NOTICES.txt": b"published fastdb notices\n",
    }
    manifest = {
        "schema": promote.MANIFEST_SCHEMA,
        "source_commit_sha": tag_sha,
        "event": "push",
        "ref": "refs/heads/main",
        "meta": {
            "c_two_version": C_TWO_VERSION,
            "c3_version": C3_VERSION,
            "fastdb_version": FASTDB_VERSION,
            "fastdb_core_version": FASTDB_CORE_VERSION,
            "fastdb_java_version": FASTDB_JAVA_VERSION,
            "fastdb_source_rev": FASTDB_SOURCE_REV,
        },
        "cli": cli,
        "installers": installers,
        "fastdb_proof": [
            {"name": f"fastdb4py-{FASTDB_VERSION}.tar.gz",
             "sha256": _sha(b"published fastdb sdist"), "bytes": 22},
            *[{"name": name, "sha256": _sha(data), "bytes": len(data)}
              for name, data in sorted(licenses.items())],
        ],
    }
    manifest_bytes = json.dumps(manifest, indent=2, sort_keys=True).encode() + b"\n"
    api: dict[str, dict[str, Any]] = {
        promote.MANIFEST_NAME: {
            "size": len(manifest_bytes), "digest": f"sha256:{_sha(manifest_bytes)}"},
    }
    for entry in [*cli, *installers]:
        api[entry["name"]] = {"size": entry["bytes"], "digest": f"sha256:{entry['sha256']}"}
    for name, data in licenses.items():
        api[name] = {"size": len(data), "digest": f"sha256:{_sha(data)}"}
    for entry in cli:
        newline = "\r\n" if entry["name"] == _cli_name(WINDOWS_TARGET) else "\n"
        sidecar = f"{entry['sha256']}  {entry['name']}{newline}".encode()
        api[f"{entry['name']}.sha256"] = {
            "size": len(sidecar), "digest": f"sha256:{_sha(sidecar)}"}
    return {"manifest": manifest, "manifest_bytes": manifest_bytes, "api": api}


def _canonical_release_asset_names() -> set[str]:
    """The canonical asset population of one published c3 release, by name."""
    names = {
        name
        for target in CLI_TARGETS
        for name in (_cli_name(target), f"{_cli_name(target)}.sha256")
    }
    names.update(("c3-installer.sh", "c3-installer.ps1"))
    names.update(("fastdb-LICENSE", "fastdb-THIRD_PARTY_NOTICES.txt"))
    names.add(promote.MANIFEST_NAME)
    return names


def _published_release_world(*, tag_sha: str = OTHER_SHA) -> World:
    """c3 0.2.0 already fully released from another commit: the tag points at
    `tag_sha` and the published release carries exactly the canonical asset
    names, each bound through size and API digest to the release's retained
    rc-manifest.json, which is itself bound to that commit."""
    world = _default_world()
    world.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": tag_sha, "type": "commit"}}
    inventory = _published_release_inventory(tag_sha)
    world.release_asset_bytes[4100] = inventory["manifest_bytes"]
    assets = []
    for index, name in enumerate(sorted(_canonical_release_asset_names())):
        metadata = inventory["api"][name]
        assets.append({
            "id": 4100 if name == promote.MANIFEST_NAME else 4000 + index,
            "name": name, "size": metadata["size"], "digest": metadata["digest"],
        })
    world.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0",
        "draft": False, "prerelease": False, "assets": assets,
    }
    return world


def _published_pypi_world() -> World:
    """c-two 0.6.0 already fully published on PyPI with bytes from another
    source (every digest differs from the candidate's)."""
    world = _default_world()
    urls = [
        {"filename": _wheel_name(target, python), "digests": {"sha256": _digest("e")}}
        for target in CLI_TARGETS
        for python in PYTHONS_BY_TARGET[target]
    ]
    urls.append({"filename": f"c_two-{C_TWO_VERSION}.tar.gz",
                 "digests": {"sha256": _digest("e")}})
    world.pypi = {"urls": urls}
    return world


@pytest.fixture()
def environment(monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setenv("GITHUB_REPOSITORY", REPOSITORY)
    monkeypatch.setenv("GITHUB_REF", "refs/heads/main")
    monkeypatch.setenv("GITHUB_TOKEN", "test-token")

    def install(world: World) -> FakeApi:
        api = FakeApi(world)
        monkeypatch.setattr(promote, "GitHubApi", lambda *args: api)
        monkeypatch.setattr(promote.urllib.request, "urlopen", FakeUrlOpen(world))
        return api

    return install


def run_prepare(
    tmp_path: Path,
    *,
    target: str = "github-release",
    candidate_run_id: int = 101,
    extra: list[str] | None = None,
) -> tuple[int, Path, Path]:
    download_dir = tmp_path / "candidate-download"
    plan = tmp_path / "promotion-plan.json"
    body = tmp_path / "release-body.md"
    argv = ["prepare", "--target", target,
            "--download-dir", str(download_dir), "--plan-output", str(plan)]
    if target in ("github-release", "conduit-github-release"):
        argv += ["--release-body-output", str(body)]
    argv += ["--candidate-run-id", str(candidate_run_id)]
    argv += extra or []
    return promote.main(argv), plan, body


# ── Authenticated GitHub API redirects ────────────────────────────────────────


class RedirectResponse(io.BytesIO):
    def __init__(self, url: str, status: int, headers: dict[str, str], body: bytes) -> None:
        super().__init__(body)
        self.url = url
        self.status = self.code = status
        self.msg = "redirect" if status == 302 else "response"
        self.headers = Message()
        for name, value in headers.items():
            self.headers[name] = value

    def info(self) -> Message:
        return self.headers

    def geturl(self) -> str:
        return self.url


class RedirectTransport(urllib.request.BaseHandler):
    """Keep urllib's real redirect machinery while replacing network I/O."""

    handler_order = 0

    def __init__(self, reply) -> None:
        self.reply = reply
        self.requests: list[tuple[str, str | None]] = []

    def https_open(self, request: urllib.request.Request) -> RedirectResponse:
        authorization = request.get_header("Authorization")
        self.requests.append((request.full_url, authorization))
        status, headers, body = self.reply(request.full_url, authorization)
        return RedirectResponse(request.full_url, status, headers, body)

    http_open = https_open


def _install_redirect_transport(monkeypatch: pytest.MonkeyPatch, transport: RedirectTransport) -> None:
    build_opener = urllib.request.build_opener
    # Route either urllib entry point through the fake transport without network access.
    monkeypatch.setattr(urllib.request, "urlopen", build_opener(transport).open)
    monkeypatch.setattr(
        urllib.request, "build_opener",
        lambda *handlers: build_opener(transport, *handlers),
    )


def test_github_api_preserves_authentication_on_same_origin_redirect(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    api_url = "https://api.github.com/repos/world-in-progress/c-two/actions/runs/123"
    redirected_url = "https://api.github.com/repos/world-in-progress/c-two/actions/runs/123?next=1"

    def reply(url: str, authorization: str | None):
        if url == api_url:
            return 302, {"Location": redirected_url}, b""
        assert url == redirected_url
        assert authorization == "Bearer test-token"
        return 200, {}, b'{"ok": true}'

    transport = RedirectTransport(reply)
    _install_redirect_transport(monkeypatch, transport)
    api = promote.GitHubApi("https://api.github.com", REPOSITORY, "test-token")

    assert api.get_json(f"/repos/{REPOSITORY}/actions/runs/123") == (200, {"ok": True})
    assert transport.requests == [
        (api_url, "Bearer test-token"),
        (redirected_url, "Bearer test-token"),
    ]


def test_github_artifact_redirect_strips_auth_and_accepts_signed_zip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    api_url = f"https://api.github.com/repos/{REPOSITORY}/actions/artifacts/123/zip"
    signed_url = "https://productionresultssa11.blob.core.windows.net/results/signed.zip?sig=example"
    blob = _zip_bytes({"smoke.txt": b"signed artifact bytes"})

    def reply(url: str, authorization: str | None):
        if url == api_url:
            return 302, {"Location": signed_url}, b""
        assert url == signed_url
        if authorization is not None:
            return 401, {}, b"InvalidAuthenticationInfo"
        return 200, {}, blob

    transport = RedirectTransport(reply)
    _install_redirect_transport(monkeypatch, transport)
    api = promote.GitHubApi("https://api.github.com", REPOSITORY, "test-token")
    artifact = {"name": "rc-smoke-x86_64-apple-darwin", "id": 123,
                "digest": f"sha256:{_sha(blob)}"}

    assert api.get_bytes(f"/repos/{REPOSITORY}/actions/artifacts/123/zip") == (200, blob)
    promote.download_and_extract_artifact(api, artifact, tmp_path, {})

    assert transport.requests == 2 * [(api_url, "Bearer test-token"), (signed_url, None)]
    assert (tmp_path / "smoke.txt").read_bytes() == b"signed artifact bytes"


def test_github_artifact_redirect_refuses_http_downgrade(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    api_url = f"https://api.github.com/repos/{REPOSITORY}/actions/artifacts/123/zip"
    insecure_url = "http://productionresultssa11.blob.core.windows.net/results/signed.zip"

    def reply(url: str, authorization: str | None):
        assert url == api_url, "downgraded URL must never be requested"
        return 302, {"Location": insecure_url}, b""

    transport = RedirectTransport(reply)
    _install_redirect_transport(monkeypatch, transport)
    api = promote.GitHubApi("https://api.github.com", REPOSITORY, "test-token")

    with pytest.raises(promote.PromotionError, match="HTTPS"):
        api.get_bytes(f"/repos/{REPOSITORY}/actions/artifacts/123/zip")
    assert transport.requests == [(api_url, "Bearer test-token")]


# ── Sequencing and provenance ────────────────────────────────────────────────


def test_failed_or_missing_gate_fails_closed(tmp_path: Path, environment) -> None:
    world = World()
    world.set_source_runs(_run(201, "Source Validation", conclusion="failure"))
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()

    world = World()
    world.set_source_runs()
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_foreign_repository_refuses_before_any_api_call(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("GITHUB_REPOSITORY", "attacker/c-two")
    monkeypatch.setenv("GITHUB_REF", "refs/heads/main")
    monkeypatch.setenv("GITHUB_TOKEN", "test-token")

    def explode(*args: Any, **kwargs: Any) -> None:
        raise AssertionError("no API access is permitted from a foreign repository")

    monkeypatch.setattr(promote, "GitHubApi", explode)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_off_main_ref_refuses(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("GITHUB_REPOSITORY", REPOSITORY)
    monkeypatch.setenv("GITHUB_REF", "refs/heads/feature")
    monkeypatch.setenv("GITHUB_TOKEN", "test-token")
    monkeypatch.setattr(promote, "GitHubApi", lambda *args: pytest.fail("no API access off main"))
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_pull_request_candidates_are_rejected(tmp_path: Path, environment) -> None:
    world = _default_world()
    pr_run = _run(101, "Release Candidate", event="pull_request", head_branch="feature")
    world.runs_by_id[101] = pr_run
    world.runs_by_workflow["release-candidate.yml"] = [pr_run]
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()


def test_push_candidates_are_rejected(tmp_path: Path, environment) -> None:
    """Push-era candidate runs have no compatibility window: only explicit
    main dispatches may be promoted."""
    world = _default_world()
    push_run = _run(101, "Release Candidate", event="push")
    world.runs_by_id[101] = push_run
    world.runs_by_workflow["release-candidate.yml"] = [push_run]
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()


def test_source_sha_mismatch_between_requested_run_and_sha_fails(tmp_path: Path, environment) -> None:
    world = _default_world()
    other = _run(101, "Release Candidate", sha=OTHER_SHA)
    world.runs_by_id[101] = other
    world.runs_by_workflow["release-candidate.yml"] = [other]
    environment(world)
    code, plan, _ = run_prepare(tmp_path, extra=["--source-sha", SOURCE_SHA])
    assert code == 1


def test_candidate_run_id_resolves_source_sha(tmp_path: Path, environment) -> None:
    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    assert json.loads(plan.read_text())["source_sha"] == SOURCE_SHA


# ── ZIP safety and API digests ───────────────────────────────────────────────


def _zip_with_members(world: World, artifact_id: int, members: dict[str, bytes]) -> None:
    world.artifact_zips[artifact_id] = _zip_bytes(members)
    for entries in world.artifacts_by_run.values():
        for entry in entries:
            if entry["id"] == artifact_id:
                entry["digest"] = f"sha256:{_sha(world.artifact_zips[artifact_id])}"


@pytest.mark.parametrize("unsafe", ["absolute-path", "parent-escape", "backslash-member"])
def test_unsafe_candidate_zip_names_are_rejected(tmp_path: Path, environment, unsafe: str) -> None:
    world = _default_world()
    members = {
        "absolute-path": {"/etc/passwd": b"x"},
        "parent-escape": {"../escape": b"x"},
        "backslash-member": {"dir\\file": b"x"},
    }[unsafe]
    _zip_with_members(world, 8003, members)
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_duplicate_zip_members_are_rejected(tmp_path: Path, environment) -> None:
    world = _default_world()
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("rc-manifest.json", b"x")
        archive.writestr("rc-manifest.json", b"y")
    world.artifact_zips[8003] = buffer.getvalue()
    for entries in world.artifacts_by_run.values():
        for entry in entries:
            if entry["id"] == 8003:
                entry["digest"] = f"sha256:{_sha(world.artifact_zips[8003])}"
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_symlink_zip_members_are_rejected(tmp_path: Path, environment) -> None:
    world = _default_world()
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        info = zipfile.ZipInfo("rc-manifest.json")
        info.create_system = 3
        info.external_attr = (stat.S_IFLNK | 0o777) << 16
        archive.writestr(info, "target-file")
    world.artifact_zips[8003] = buffer.getvalue()
    for entries in world.artifacts_by_run.values():
        for entry in entries:
            if entry["id"] == 8003:
                entry["digest"] = f"sha256:{_sha(world.artifact_zips[8003])}"
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_api_digest_mismatch_is_rejected(tmp_path: Path, environment) -> None:
    world = _default_world()
    world.artifact_zips[8002] = world.artifact_zips[8002] + b"tampered"
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_expired_source_validation_artifact_fails_closed(tmp_path: Path, environment) -> None:
    world = _default_world()
    for run_id, entries in world.artifacts_by_run.items():
        if run_id >= 200:
            for entry in entries:
                entry["expired"] = True
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_divergent_duplicate_members_across_artifacts_are_rejected(
    tmp_path: Path, environment
) -> None:
    world = _default_world()
    builder = world.candidate
    blob = _zip_bytes({builder.fastdb_sdist_name: b"fastdb-sdist-DIVERGENT"})
    world.artifact_zips[8004] = blob
    world.artifacts_by_run[101].append({
        "id": 8004, "name": "rc-fastdb-sdist-copy", "size_in_bytes": len(blob),
        "digest": f"sha256:{_sha(blob)}", "expired": False,
    })
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


@pytest.mark.parametrize("target", ["github-release", "pypi"])
def test_candidate_collection_ignores_non_candidate_artifacts(
    tmp_path: Path, environment, target: str,
) -> None:
    world = _default_world()
    for artifact_id, platform in ((9001, "aarch64"), (9002, "x86_64")):
        blob = _zip_bytes({"diagnostic.txt": platform.encode()})
        world.artifact_zips[artifact_id] = blob
        world.artifacts_by_run[101].append({
            "id": artifact_id, "name": f"diagnostic-{platform}",
            "size_in_bytes": len(blob), "digest": f"sha256:{_sha(blob)}",
            "expired": False,
        })
    api = environment(world)
    code, plan_path, _ = run_prepare(tmp_path, target=target)
    assert code == 0
    assert json.loads(plan_path.read_text())["source_sha"] == SOURCE_SHA
    assert not (tmp_path / "candidate-download/candidate/diagnostic.txt").exists()
    assert not any(f"/artifacts/{artifact_id}/zip" in path
                   for artifact_id in (9001, 9002) for path in api.paths)


# ── Plan content and wheel-row coverage ─────────────────────────────────────


def test_happy_path_github_release_plan(tmp_path: Path, environment) -> None:
    api = environment(_default_world())
    code, plan_path, body_path = run_prepare(tmp_path)
    assert code == 0
    plan = json.loads(plan_path.read_text())
    assert plan["schema"] == "c-two.release-promotion-plan.v1"
    assert plan["versions"] == {"c_two_version": C_TWO_VERSION, "c3_version": C3_VERSION,
                                "c4_version": C4_VERSION,
                                "java_version": JAVA_VERSION,
                                "fastdb_version": FASTDB_VERSION,
                                "fastdb_core_version": FASTDB_CORE_VERSION,
                                "fastdb_java_version": FASTDB_JAVA_VERSION,
                                "fastdb_source_rev": FASTDB_SOURCE_REV}
    release = plan["github_release"]
    assert release["tag"] == "c3-v0.2.0"
    assert release["title"] == "c3 0.2.0"
    assert release["tag_exists"] is False and release["release_exists"] is False
    assert release["action"] == "upload"
    expected_assets = [
        name
        for target in CLI_TARGETS
        for name in (_cli_name(target), f"{_cli_name(target)}.sha256")
    ] + ["c3-installer.sh", "c3-installer.ps1",
         "fastdb-LICENSE", "fastdb-THIRD_PARTY_NOTICES.txt", "rc-manifest.json"]
    assert [asset["name"] for asset in release["assets"]] == expected_assets
    for asset in release["assets"]:
        staged = tmp_path / "candidate-download" / asset["staged_path"]
        assert staged.is_file()
        assert _sha(staged.read_bytes()) == asset["sha256"]
    assert plan["source_validation"]["run_id"] == 201
    assert set(plan["source_validation"]["artifacts"]) == set(SOURCE_JOBS)
    assert plan["source_validation"]["job_attempts"] == dict.fromkeys(REQUIRED_JOBS, 1)
    # Source proof is checked via metadata only; only candidate ZIPs download.
    assert not any("/actions/artifacts/" in path and int(path.split("/actions/artifacts/")[1].split("/")[0]) >= 9000
                   for path in api.paths)
    body = body_path.read_text()
    assert "actions/runs/101" in body
    assert "Source Validation run:" in body and "actions/runs/201" in body
    assert "Windows 11 ARM64 CI runners" in body
    assert "35 executed Python ABI rows" in body
    assert "debug c3 build" in body
    assert api.paths
    assert all(path.startswith("/repos/") for path in api.paths)


@pytest.mark.parametrize("version,prerelease", [("0.1.0", False), (C4_VERSION, True)])
def test_conduit_plan_has_only_c4_assets_and_never_checks_latest(
    tmp_path, environment, version, prerelease,
):
    world = World(candidate=CandidateBuilder(c4_version=version))
    world.set_source_runs(_run(201, "Source Validation"))
    api = environment(world)
    summary = tmp_path / "summary.md"
    code, plan_path, body_path = run_prepare(
        tmp_path, target="conduit-github-release", extra=["--summary-output", str(summary)],
    )
    assert code == 0
    plan = json.loads(plan_path.read_text())
    release = plan["conduit_github_release"]
    assert plan["versions"]["c4_version"] == version
    assert plan["channels"]["c4_prerelease"] is prerelease
    assert release["tag"] == f"c4-v{version}"
    assert release["title"] == f"c4 {version}"
    assert release["prerelease"] is prerelease
    assert release["make_latest"] is False
    assert release["action"] == "upload"
    assert not any(path.endswith("/releases/latest") for path in api.paths)
    binaries = {_conduit_name(target) for target in CLI_TARGETS}
    expected = binaries | {f"{name}.sha256" for name in binaries} | {
        "c4-installer.sh", "c4-installer.ps1", "rc-manifest.json",
    }
    assert {entry["name"] for entry in release["assets"]} == expected
    staging = tmp_path / "candidate-download" / "staging"
    assert {path.name for path in staging.iterdir()} == expected
    for entry in release["assets"]:
        assert entry["sha256"] == _sha((staging / entry["name"]).read_bytes())
    body = body_path.read_text(encoding="utf-8")
    for text in (
        f"/c4-installer.sh | sh -s -- --version {version}", f"-Version {version}",
        "no FastDB dependency", "Latest release remains assigned to c3", "Windows 11 ARM64",
        SOURCE_SHA, plan["manifest_sha256"], plan["candidate_run"]["url"],
        plan["source_validation"]["run_url"], plan["source_validation"]["tree_sha"],
    ):
        assert text in body
    assert "Make latest: `False`" in summary.read_text(encoding="utf-8")


@pytest.mark.parametrize("problem,error", [
    ("moved-tag", "refusing to move an existing tag"),
    ("draft", "is a draft"),
    ("channel", "has prerelease=False"),
    ("foreign", "carries foreign assets"),
    ("changed", "already exists with different bytes"),
    (None, None),
])
def test_conduit_existing_release_is_bound_to_source_channel_and_bytes(problem, error):
    world = _default_world()
    api = FakeApi(world)
    tag, title = f"c4-v{C4_VERSION}", f"c4 {C4_VERSION}"
    name = _conduit_name(CLI_TARGETS[0])
    payload = b"same asset"
    world.tag_refs[tag] = {"object": {"sha": OTHER_SHA if problem == "moved-tag" else SOURCE_SHA,
                                      "type": "commit"}}
    world.releases[tag] = {
        "name": title, "draft": problem == "draft", "prerelease": problem != "channel",
        "assets": [{"name": "c3-installer.sh" if problem == "foreign" else name, "id": 5001}],
    }
    world.release_asset_bytes[5001] = b"different asset" if problem == "changed" else payload
    assets = [{"name": name, "sha256": _sha(payload)}]
    kwargs = {"prerelease": True, "tag_prefix": promote.CONDUIT_TAG_PREFIX}
    if error:
        with pytest.raises(promote.PromotionError, match=error):
            promote.github_release_state(api, tag, title, SOURCE_SHA, assets, **kwargs)
    else:
        release = promote.github_release_state(api, tag, title, SOURCE_SHA, assets, **kwargs)
        assert release["action"] == "none"
        assert release["assets"][0]["disposition"] == "verified-existing"
        assert release["make_latest"] is False
    assert not any(path.endswith("/releases/latest") for path in api.paths)


def test_c_two_wheels_still_require_a_single_target() -> None:
    name = f"c_two-{C_TWO_VERSION}-cp312-cp312-macosx_15_0_universal2.whl"
    with pytest.raises(promote.PromotionError, match="exactly one CLI target"):
        promote.map_wheel_rows([name], C_TWO_VERSION)


@pytest.mark.parametrize("source_drift", [False, True])
def test_promotion_requires_the_checkout_fastdb_pin(tmp_path, environment, monkeypatch, source_drift):
    builder = CandidateBuilder()
    if source_drift:
        from dataclasses import replace
        monkeypatch.setattr(promote, "load_fastdb_pin", lambda: replace(FASTDB_PIN, source_rev=OTHER_SHA))
    environment(_default_world() if not source_drift else World(candidate=builder))
    code, plan_path, body_path = run_prepare(tmp_path)
    assert code == (1 if source_drift else 0)
    if not source_drift:
        assert json.loads(plan_path.read_text())["versions"]["fastdb_version"] == FASTDB_PIN.python_version
        body = body_path.read_text()
        assert f"Native FastDB Core: `{FASTDB_PIN.core_version}`" in body
        assert f"Optional Python FastDB: `fastdb4py=={FASTDB_PIN.python_version}`" in body
        assert f"Java SDK candidate: `io.github.world-in-progress:c-two-sdk:{JAVA_VERSION}`" in body


def test_free_threaded_wheel_rows_use_real_tag_pairs(tmp_path: Path, environment) -> None:
    """cp314-cp314t is the published free-threaded style; invented
    cp314t-cp314t names are rejected."""
    builder = CandidateBuilder()
    victim = builder.wheel_by_row["x86_64-pc-windows-msvc/3.14t"]
    invented = (f"c_two-{C_TWO_VERSION}-cp314t-cp314t-"
                f"{PLATFORM_TAGS['x86_64-pc-windows-msvc']}.whl")
    data = builder.wheel_data.pop(victim)
    builder.members.pop(victim)
    builder.members.pop(victim + ".sha256")
    builder.wheel_data[invented] = data
    builder._put(invented, data)
    builder.wheels[:] = [e for e in builder.wheels if e["name"] != victim] + [
        e for e in builder.wheels if e["name"] == invented]
    world = World(candidate=builder)
    world.set_source_runs(
        _run(201, "Source Validation"),
    )
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()


def test_wheel_rows_must_cover_the_exact_35_row_matrix(tmp_path: Path, environment) -> None:
    builder = CandidateBuilder()
    assert set(CLI_TARGETS) == {
        "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin",
        "x86_64-apple-darwin", "x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"}
    assert len(builder.wheels) == 35 and len(builder.fastdb_proof) == 9
    # Swap the macOS arm64 3.14 row for a second linux x86_64 3.14 wheel:
    # still 35 unique filenames, but one platform/ABI row is left uncovered.
    victim = builder.wheel_by_row["aarch64-apple-darwin/3.14"]
    builder.drop_member(victim)
    duplicate = (f"c_two-{C_TWO_VERSION}-cp314-cp314-"
                 f"manylinux_2_17_aarch64.manylinux2014_aarch64.whl")
    entry = builder._put(duplicate, b"wheel-bytes-duplicate-row")
    builder.wheels.append(entry)
    world = World(candidate=builder)
    world.set_source_runs(
        _run(201, "Source Validation"),
    )
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


@pytest.mark.parametrize("mutation", [
    "missing-cli", "missing-conduit", "missing-wheel", "wrong-platform", "python-3.10", "missing-fastdb-proof",
    "missing-fastdb-receipt", "missing-standard-user", "missing-wrapper", "missing-abi",
])
def test_windows_arm64_inventory_deviations_fail_closed(tmp_path, environment, capsys, mutation):
    builder = CandidateBuilder()
    target = WINDOWS_ARM64_TARGET
    wheel = builder.wheel_by_row[f"{target}/3.11"]
    missing = {
        "missing-cli": _cli_name(target), "missing-wheel": wheel,
        "missing-conduit": _conduit_name(target),
        "missing-fastdb-proof": _fastdb_wheel_name(target, "3.12"),
        "missing-fastdb-receipt": f"fastdb-{target}.json",
        "missing-standard-user": f"standard-user-{target}.json",
        "missing-wrapper": f"standard-user-{target}.json.wrapper.json", "missing-abi": f"abi-{target}-3.11.json",
    }
    if mutation in missing:
        builder.drop_member(missing[mutation])
    else:
        # Keep 35 unique, hash-bound wheel filenames so the exact matrix,
        # rather than a count or sidecar check, must reject the replacement.
        builder.drop_member(wheel)
        replacement = (wheel.replace("-cp311-cp311-win_arm64", "-1-cp311-cp311-win_amd64")
                       if mutation == "wrong-platform" else wheel.replace("cp311", "cp310"))
        builder.wheels.append(builder._put(replacement, b"incorrect ARM64 row"))
    world = World(candidate=builder)
    world.set_source_runs(_run(201, "Source Validation"))
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1 and not plan.exists()
    error = capsys.readouterr().err
    if mutation == "missing-conduit":
        assert "conduit inventory" in error
    if mutation == "wrong-platform":
        assert "duplicate wheel row" in error
    elif mutation == "python-3.10":
        assert "outside the expected platform/ABI matrix" in error


# ── Inventory and manifest deviations ────────────────────────────────────────


@pytest.mark.parametrize(
    "mutation",
    [
        "drop-one-wheel",
        "duplicate-wheel-row",
        "wrong-cli-name",
        "fastdb-license-missing",
        "missing-installers",
        "manifest-digest-lies",
        "receipt-counts-tampered",
        "foreign-member",
        "pr-candidate-context",
        "push-manifest-event",
        "push-context-event",
        "old-context-schema",
        "two-fastdb-sdists",
    ],
)
def test_inventory_and_manifest_deviations_fail_closed(
    tmp_path: Path, environment, mutation: str
) -> None:
    builder = CandidateBuilder()
    manifest = builder.manifest()
    if mutation == "drop-one-wheel":
        builder.drop_member(manifest["wheels"][0]["name"])
    elif mutation == "duplicate-wheel-row":
        removed = manifest["wheels"].pop()
        builder.drop_member(removed["name"])
        manifest["wheels"].append(dict(manifest["wheels"][0]))
    elif mutation == "wrong-cli-name":
        manifest["cli"][0]["name"] = "c3-unexpected-target"
    elif mutation == "fastdb-license-missing":
        manifest["fastdb_proof"] = [
            entry for entry in manifest["fastdb_proof"] if entry["name"] != "fastdb-LICENSE"]
    elif mutation == "missing-installers":
        builder.drop_member("c4-installer.ps1")
    elif mutation == "manifest-digest-lies":
        manifest["wheels"][3]["sha256"] = _digest("0")
    elif mutation == "receipt-counts-tampered":
        manifest["counts"]["receipts_by_prefix"]["abi-"] = 34
    elif mutation == "foreign-member":
        builder.members["rogue-file.txt"] = b"unreviewed"
    elif mutation == "pr-candidate-context":
        context = json.loads(builder.members["rc-context.json"])
        context["pull_request_head_sha"] = OTHER_SHA
        builder._rewrite_json("rc-context.json", context)
    elif mutation == "push-manifest-event":
        manifest["event"] = "push"
    elif mutation == "push-context-event":
        context = json.loads(builder.members["rc-context.json"])
        context["event"] = "push"
        builder._rewrite_json("rc-context.json", context)
    elif mutation == "old-context-schema":
        context = json.loads(builder.members["rc-context.json"])
        context["schema"] = "c-two.release-candidate.context.v1"
        builder._rewrite_json("rc-context.json", context)
    elif mutation == "two-fastdb-sdists":
        extra = builder._put("fastdb4py-0.2.1.post.tar.gz", b"second sdist")
        manifest["fastdb_proof"].append(extra)

    world = World(candidate=builder)
    world.set_source_runs(
        _run(201, "Source Validation"),
    )
    if mutation in ("wrong-cli-name", "fastdb-license-missing", "manifest-digest-lies",
                    "receipt-counts-tampered", "duplicate-wheel-row", "drop-one-wheel",
                    "push-manifest-event", "two-fastdb-sdists"):
        world.replace_manifest(manifest)
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()


# ── Receipt and Source Validation gate deviations ──────────────────────────────


def test_missing_abi_receipt_fails_closed(tmp_path: Path, environment) -> None:
    builder = CandidateBuilder()
    builder.drop_member("abi-x86_64-unknown-linux-gnu-3.11.json")
    world = World(candidate=builder)
    world.set_source_runs(
        _run(201, "Source Validation"),
    )
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


# ── Idempotency and remote conflicts ────────────────────────────────────────


def test_release_idempotency_skips_only_identical_assets(tmp_path: Path, environment) -> None:
    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    assets = json.loads(plan.read_text())["github_release"]["assets"]

    published = _default_world()
    published.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    published.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "draft": False, "prerelease": False, "assets": []}
    for index, asset in enumerate(assets):
        published.releases["c3-v0.2.0"]["assets"].append(
            {"id": 5000 + index, "name": asset["name"]})
        published.release_asset_bytes[5000 + index] = (
            tmp_path / "candidate-download" / asset["staged_path"]).read_bytes()
    api = environment(published)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    rerun = json.loads(plan.read_text())
    assert rerun["github_release"]["action"] == "none"
    assert all(a["disposition"] == "verified-existing" for a in rerun["github_release"]["assets"])
    assert any("/releases/assets/" in path for path in api.paths)


def test_release_partial_state_stages_only_missing_uploads(tmp_path: Path, environment) -> None:
    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    assets = json.loads(plan.read_text())["github_release"]["assets"]

    partial = _default_world()
    partial.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    partial.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "draft": False, "prerelease": False, "assets": []}
    kept = assets[:5]
    for index, asset in enumerate(kept):
        partial.releases["c3-v0.2.0"]["assets"].append(
            {"id": 5100 + index, "name": asset["name"]})
        partial.release_asset_bytes[5100 + index] = (
            tmp_path / "candidate-download" / asset["staged_path"]).read_bytes()
    environment(partial)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    rerun = json.loads(plan.read_text())
    release = rerun["github_release"]
    assert release["release_exists"] is True
    assert release["action"] == "upload"
    assert {a["name"] for a in release["assets"] if a["disposition"] == "upload"} == \
        {a["name"] for a in assets} - {a["name"] for a in kept}


def test_release_conflicts_fail_closed(tmp_path: Path, environment) -> None:
    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    first = json.loads(plan.read_text())["github_release"]["assets"][0]
    first_bytes = (tmp_path / "candidate-download" / first["staged_path"]).read_bytes()

    conflicting = _default_world()
    conflicting.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    conflicting.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "draft": False, "prerelease": False,
        "assets": [{"id": 6001, "name": first["name"]}],
    }
    conflicting.release_asset_bytes[6001] = first_bytes + b"different"
    environment(conflicting)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1

    moved_tag = _default_world()
    moved_tag.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": OTHER_SHA, "type": "commit"}}
    environment(moved_tag)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1

    foreign = _default_world()
    foreign.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    foreign.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "draft": False, "prerelease": False,
        "assets": [{"id": 7001, "name": "rogue-asset.bin"}],
    }
    foreign.release_asset_bytes[7001] = b"rogue"
    environment(foreign)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1


def test_pypi_idempotency_is_byte_exact_and_stages_only_missing(
    tmp_path: Path, environment
) -> None:
    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 0
    files = json.loads(plan.read_text())["pypi"]["files"]
    assert len(files) == 36
    assert all(entry["name"].startswith("c_two-0.6.0") for entry in files)
    staged_dir = tmp_path / "candidate-download/staging/dist"
    assert sorted(path.name for path in staged_dir.iterdir()) == \
        sorted(entry["name"] for entry in files)

    identical = _default_world()
    identical.pypi = {"urls": [
        {"filename": entry["name"], "digests": {"sha256": entry["sha256"]}} for entry in files]}
    environment(identical)
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 0
    rerun = json.loads(plan.read_text())
    assert rerun["pypi"]["action"] == "none"
    assert all(entry["disposition"] == "verified-existing" for entry in rerun["pypi"]["files"])
    # Verified-existing copies are removed from staging; the sources stay.
    assert not any(staged_dir.iterdir())
    extraction = tmp_path / "candidate-download/candidate"
    assert (extraction / files[0]["name"]).is_file()

    partial = _default_world()
    partial.pypi = {"urls": [
        {"filename": files[0]["name"], "digests": {"sha256": files[0]["sha256"]}}]}
    environment(partial)
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 0
    partial_plan = json.loads(plan.read_text())
    missing = [entry["name"] for entry in partial_plan["pypi"]["files"]
               if entry["disposition"] == "upload"]
    assert missing == [entry["name"] for entry in files[1:]]
    assert sorted(path.name for path in staged_dir.iterdir()) == sorted(missing)

    conflicting = _default_world()
    conflicting.pypi = {"urls": [
        {"filename": files[0]["name"], "digests": {"sha256": _digest("0")}}]}
    environment(conflicting)
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 1

    foreign = _default_world()
    foreign.pypi = {"urls": [
        {"filename": "foreign-0.6.0-py3-none-any.whl", "digests": {"sha256": _digest("1")}}]}
    environment(foreign)
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 1


def test_prepare_performs_the_full_read_only_remote_comparison(
    tmp_path: Path, environment
) -> None:
    world = _default_world()
    world.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    world.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "draft": False, "prerelease": False, "assets": []}
    api = environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    payload = json.loads(plan.read_text())
    assert payload["github_release"]["release_exists"] is True
    assert payload["github_release"]["action"] == "upload"
    assert any("/releases/tags/" in path for path in api.paths)
    assert any("/git/ref/tags/" in path for path in api.paths)


# ── Remote collisions with published versions ───────────────────────────────


def test_collision_with_release_published_from_older_source_fails_closed(
    tmp_path: Path, environment
) -> None:
    """A version already released from a different source is a hard collision:
    the tag must never move and the promotion fails closed."""
    environment(_published_release_world())
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()


def test_collision_with_pypi_version_published_from_other_bytes_fails_closed(
    tmp_path: Path, environment
) -> None:
    """A published registry version is immutable: differing bytes can never be
    completed from this candidate and the collision fails closed."""
    environment(_published_pypi_world())
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 1
    assert not plan.exists()


def test_remote_classifiers_fail_closed_on_published_versions(
    tmp_path: Path, environment
) -> None:
    """The remote-state classifiers themselves never clobber: a tag moved to
    another commit and registry files held under different bytes both refuse."""
    api = environment(_published_release_world())
    assets = [
        {"name": name, "staged_path": f"staging/{name}", "sha256": _digest("9"), "bytes": 1}
        for name in sorted(_canonical_release_asset_names())
    ]
    with pytest.raises(promote.PromotionError, match="refusing to move an existing tag"):
        promote.github_release_state(api, "c3-v0.2.0", "c3 0.2.0", SOURCE_SHA, assets)

    environment(_published_pypi_world())
    files = [
        {"name": _wheel_name(target, python),
         "staged_path": f"staging/dist/{_wheel_name(target, python)}",
         "sha256": _digest("8"), "bytes": 1}
        for target in CLI_TARGETS
        for python in PYTHONS_BY_TARGET[target]
    ]
    files.append({"name": f"c_two-{C_TWO_VERSION}.tar.gz",
                  "staged_path": f"staging/dist/c_two-{C_TWO_VERSION}.tar.gz",
                  "sha256": _digest("8"), "bytes": 1})
    with pytest.raises(promote.PromotionError, match="refusing to clobber"):
        promote.pypi_state("c-two", C_TWO_VERSION, files)


# ── Publish layout roundtrip and fake-gh harness ────────────────────────────


def _workflow_text(name: str) -> str:
    return (_ROOT / ".github" / "workflows" / name).read_text(encoding="utf-8")


def _extract_step(text: str, step_name: str) -> dict[str, str]:
    """Extract one workflow step's `if:` and `run: |` script by name marker."""
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if line.strip() == f"- name: {step_name}":
            condition = ""
            script: list[str] = []
            collecting = False
            for follower in lines[index + 1:]:
                stripped = follower.strip()
                if not collecting:
                    if stripped.startswith("if:"):
                        condition = stripped[3:].strip()
                    elif stripped.startswith("run:"):
                        collecting = True
                    elif stripped.startswith("- name:") or stripped.startswith("uses:"):
                        break
                else:
                    if not follower.strip():
                        script.append("")
                    elif follower.startswith("          "):
                        script.append(follower[10:])
                    else:
                        break
            return {"if": condition, "run": "\n".join(script).strip()}
    raise AssertionError(f"step not found: {step_name}")


_FAKE_GH = """#!/usr/bin/env python3
import os, sys
with open(os.environ["GH_LOG"], "a", encoding="utf-8", newline="\\n") as log:
    log.write("\\0".join(sys.argv[1:]) + "\\n")
if len(sys.argv) >= 2 and sys.argv[1] == "api":
    endpoint = sys.argv[-1]
    if "/releases/latest" in endpoint:
        latest = os.environ.get("GH_LATEST_JSON", "")
        if latest:
            sys.stdout.write(latest)
            sys.exit(0)
        sys.stderr.write("gh: Not Found (HTTP 404)\\n")
        sys.exit(1)
    if "/releases?" in endpoint or endpoint.endswith("/releases"):
        sys.stdout.write(os.environ.get("GH_RELEASES_JSON", "[]"))
        sys.exit(0)
sys.exit(0)
"""


def _simulate_staging_roundtrip(tmp_path: Path, destination: Path) -> None:
    """Mirror upload/download-artifact v4 layout semantics: the upload root
    (the staging directory) is stripped from members, so downloading into
    ``destination`` restores the staged tree underneath it."""
    source_root = tmp_path / "candidate-download/staging"
    for file in source_root.rglob("*"):
        if not file.is_file():
            continue
        relative = file.relative_to(source_root)
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(file.read_bytes())


@pytest.mark.parametrize("version,prerelease", [("0.1.0", "false"), (C4_VERSION, "true")])
@pytest.mark.parametrize("draft_exists", [False, True])
def test_conduit_publish_checks_all_release_pages_and_leaves_latest_to_c3(
    tmp_path, version, prerelease, draft_exists,
):
    workflow = _workflow_text("conduit-release.yml")
    create = _extract_step(workflow, "Create the release when the plan says it is missing")
    upload = _extract_step(workflow, "Upload the verified candidate bytes as release assets")
    assert create["if"] == "needs.prepare.outputs.release_exists == 'false'"
    assert upload["if"] == "needs.prepare.outputs.release_exists == 'true'"
    tag = f"c4-v{version}"
    pages = [
        [{"tag_name": "c3-v1.0.0"}, {"tag_name": None, "draft": True}],
        [{"tag_name": tag, "draft": True}] if draft_exists else [],
    ]
    bin_dir = tmp_path / "bin"
    env = shell_environment(bin_dir)
    gh = bin_dir / "gh"
    gh.write_bytes(_FAKE_GH.encode("utf-8"))
    gh.chmod(0o755)
    if sys.platform == "win32":
        (bin_dir / "gh.cmd").write_text(f'@"{sys.executable}" "%~dp0gh" %*\r\n', encoding="utf-8")
    log = tmp_path / "gh.log"
    env.update({
        "GH_LOG": str(log), "REPO": REPOSITORY, "TAG": tag, "TITLE": f"c4 {version}",
        "SOURCE_SHA": SOURCE_SHA, "TAG_EXISTS": "false", "PRERELEASE": prerelease,
        "GH_RELEASES_JSON": json.dumps(pages),
    })
    (tmp_path / "release-body.md").write_text("c4 release", encoding="utf-8")
    (tmp_path / "promotion-plan.json").write_text(json.dumps({
        "conduit_github_release": {"assets": [
            {"staged_path": "staging/c4-missing", "disposition": "upload"},
            {"staged_path": "staging/c4-existing", "disposition": "verified-existing"},
        ]},
    }), encoding="utf-8")

    result = subprocess.run(
        [posix_shell(), "-c", create["run"]], cwd=tmp_path, env=env, capture_output=True,
        text=True, timeout=30,
    )
    calls = [line.split("\0") for line in log.read_text().splitlines()]
    assert calls[0] == ["api", "--paginate", "--slurp", f"repos/{REPOSITORY}/releases?per_page=100"]
    if draft_exists:
        assert result.returncode != 0 and "refusing to create duplicate" in result.stderr
        assert len(calls) == 1
        return
    assert result.returncode == 0, result.stderr
    assert len(calls) == 2
    assert calls[1][:3] == ["release", "create", tag]
    assert "--latest=false" in calls[1] and "--latest" not in calls[1]
    assert ("--prerelease" in calls[1]) == (prerelease == "true")
    # Atomic creation passes verified upload assets directly to gh release create.
    assert "staging/c4-missing" in calls[1]
    assert "staging/c4-existing" not in calls[1]

    # Resuming a partial existing release (release_exists == 'true') runs only upload.
    result = subprocess.run(
        [posix_shell(), "-c", upload["run"]], cwd=tmp_path, env=env, capture_output=True,
        text=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
    assert log.read_text().splitlines()[-1].split("\0") == [
        "release", "upload", tag, "--repo", REPOSITORY, "staging/c4-missing",
    ]


def test_cli_publish_harness_roundtrip(tmp_path: Path, environment) -> None:
    """Drive the workflow's actual publish shell against a fake gh after
    simulating the GitHub artifact roundtrip; a partial existing release
    receives no create and only the missing asset uploads."""
    workflow = _workflow_text("cli-release.yml")
    create_step = _extract_step(workflow, "Create the release when the plan says it is missing")
    upload_step = _extract_step(workflow, "Upload the verified candidate bytes as release assets")
    assert "needs.prepare.outputs.release_exists == 'false'" in create_step["if"]
    assert "--repo" in create_step["run"] and "--repo" in upload_step["run"]
    assert "--clobber" not in upload_step["run"]
    download = re.search(
        r"actions/download-artifact@v4\n\s+with:\n\s+name: promotion-staging\n\s+path: (\S+)",
        workflow)
    assert download is not None and download.group(1) == "staging"

    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path)
    assert code == 0
    original_plan = plan.read_text()
    plan_data = json.loads(original_plan)
    assets = plan_data["github_release"]["assets"]

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "gh").write_bytes(_FAKE_GH.encode("utf-8"))
    (bin_dir / "gh").chmod(0o755)

    staging_root = tmp_path / "roundtrip-staging"
    _simulate_staging_roundtrip(tmp_path, staging_root)

    def run_publish(
        *,
        release_exists: str,
        tag_exists: str,
        prerelease: str = "false",
        make_latest: str = "true",
        gh_releases_json: str = "[]",
        gh_latest_json: str = "",
        expect_rc: int = 0,
        label: str = "",
    ) -> tuple[list[list[str]], str]:
        suffix = f"-{label}" if label else ""
        workspace = tmp_path / f"publish-{release_exists}-{tag_exists}-{prerelease}-{make_latest}{suffix}"
        workspace.mkdir()
        (workspace / "promotion-plan.json").write_text(plan.read_text())
        (workspace / "release-body.md").write_text("body")
        for file in staging_root.rglob("*"):
            if file.is_file():
                destination = workspace / "staging" / file.relative_to(staging_root)
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_bytes(file.read_bytes())
        log = workspace / "gh.log"
        env = shell_environment(bin_dir)
        env.update({
            "GH_LOG": str(log),
            "GH_TOKEN": "test-token",
            "REPO": REPOSITORY,
            "TAG": plan_data["github_release"]["tag"],
            "TITLE": plan_data["github_release"]["title"],
            "SOURCE_SHA": plan_data["source_sha"],
            "RELEASE_EXISTS": release_exists,
            "TAG_EXISTS": tag_exists,
            "PRERELEASE": prerelease,
            "MAKE_LATEST": make_latest,
            "GH_RELEASES_JSON": gh_releases_json,
            "GH_LATEST_JSON": gh_latest_json,
        })
        stderr = ""
        for step in (create_step, upload_step):
            if step["if"] and release_exists != "false":
                continue
            result = subprocess.run(
                [posix_shell(), "-c", step["run"]], cwd=workspace, env=env,
                capture_output=True, text=True, encoding="utf-8", timeout=30,
            )
            stderr += result.stderr
            if expect_rc != 0:
                assert result.returncode == expect_rc, result.stderr
                break
            assert result.returncode == 0, result.stderr
        if not log.exists():
            return [], stderr
        return [line.split("\0") for line in log.read_text().splitlines()], stderr

    def uploads(invocations: list[list[str]]) -> set[str]:
        return {arg for args in invocations
                if args[:3] == ["release", "upload", "c3-v0.2.0"]
                for arg in args if arg.startswith("staging/")}

    # Missing release and tag: create targets the candidate source commit.
    invocations, _ = run_publish(release_exists="false", tag_exists="false")
    create_calls = [a for a in invocations if a[:3] == ["release", "create", "c3-v0.2.0"]]
    assert len(create_calls) == 1
    assert "--target" in create_calls[0] and plan_data["source_sha"] in create_calls[0]
    assert "--repo" in create_calls[0] and REPOSITORY in create_calls[0]
    assert "--latest" in create_calls[0]
    assert "--prerelease" not in create_calls[0]
    assert uploads(invocations) == {a["staged_path"] for a in assets}

    # Pre-release channel always passes --prerelease --latest=false.
    invocations, _ = run_publish(
        release_exists="false", tag_exists="false", prerelease="true", make_latest="false",
    )
    create_calls = [a for a in invocations if a[:3] == ["release", "create", "c3-v0.2.0"]]
    assert "--prerelease" in create_calls[0]
    assert "--latest=false" in create_calls[0]
    assert "--latest" not in create_calls[0]

    # Backfilling an older stable release passes --latest=false without --prerelease.
    invocations, _ = run_publish(
        release_exists="false", tag_exists="false", prerelease="false", make_latest="false",
    )
    create_calls = [a for a in invocations if a[:3] == ["release", "create", "c3-v0.2.0"]]
    assert "--latest=false" in create_calls[0]
    assert "--prerelease" not in create_calls[0]
    assert "--latest" not in create_calls[0]

    # Re-running publish after a newer stable release published in between must
    # re-check remote Latest live and NOT roll Latest back to 0.2.0.
    invocations, _ = run_publish(
        release_exists="false",
        tag_exists="false",
        prerelease="false",
        make_latest="true",
        gh_latest_json=json.dumps({"tag_name": "c3-v0.9.0", "draft": False, "prerelease": False}),
        label="live-latest-advanced",
    )
    create_calls = [a for a in invocations if a[:3] == ["release", "create", "c3-v0.2.0"]]
    assert len(create_calls) == 1
    assert "--latest=false" in create_calls[0]
    assert "--latest" not in create_calls[0]

    # A draft release carrying the same tag (hidden from GET /releases/tags/{tag})
    # must fail closed before gh release create is invoked.
    invocations, stderr = run_publish(
        release_exists="false",
        tag_exists="false",
        gh_releases_json=json.dumps([
            {"tag_name": "c3-v0.2.0", "draft": True, "prerelease": False},
        ]),
        expect_rc=1,
        label="draft-collision",
    )
    assert not any(a[:2] == ["release", "create"] for a in invocations)
    assert "draft=True" in stderr

    # Existing tag, missing release: create guards with --verify-tag.
    invocations, _ = run_publish(release_exists="false", tag_exists="true")
    create_calls = [a for a in invocations if a[:3] == ["release", "create", "c3-v0.2.0"]]
    assert "--verify-tag" in create_calls[0]
    assert "--target" not in create_calls[0]

    # Partial existing release: no create at all, and only the missing
    # assets are uploaded — never the verified-existing ones.
    for asset in assets[:5]:
        asset["disposition"] = "verified-existing"
    plan.write_text(json.dumps(plan_data, indent=2, sort_keys=True) + "\n")
    invocations, _ = run_publish(release_exists="true", tag_exists="true")
    assert not any(a[:3] == ["release", "create", "c3-v0.2.0"] for a in invocations)
    expected = {a["staged_path"] for a in assets if a["disposition"] == "upload"}
    assert uploads(invocations) == expected
    assert not uploads(invocations) & {a["staged_path"] for a in assets[:5]}


def test_python_publish_staging_layout_roundtrip(tmp_path: Path, environment) -> None:
    """The pypa publish step consumes staging/dist; after the GitHub artifact
    roundtrip it must hold exactly the registry-missing files."""
    workflow = _workflow_text("python-package-release.yml")
    download = re.search(
        r"actions/download-artifact@v4\n\s+with:\n\s+name: promotion-staging\n\s+path: (\S+)",
        workflow)
    assert download is not None and download.group(1) == "staging"
    packages_dir = re.search(r"packages-dir: (\S+)", workflow)
    assert packages_dir is not None and packages_dir.group(1) == "staging/dist"

    environment(_default_world())
    code, plan, _ = run_prepare(tmp_path, target="pypi")
    assert code == 0
    files = json.loads(plan.read_text())["pypi"]["files"]

    roundtrip = tmp_path / "roundtrip"
    _simulate_staging_roundtrip(tmp_path, roundtrip)
    dist = roundtrip / "dist"
    staged = sorted(path.name for path in dist.iterdir())
    expected = sorted(entry["name"] for entry in files if entry["disposition"] == "upload")
    assert staged == expected
    assert all(name.startswith("c_two-0.6.0") for name in staged)
    # FastDB proof inputs never reach the publish directory.
    assert not any(name.startswith("fastdb4py-") for name in staged)


def test_candidate_rejects_nested_basename_alias(tmp_path, environment):
    world = _default_world()
    _zip_with_members(world, 8003, {"rc-manifest.json": b"root", "nested/rc-manifest.json": b"alias"})
    artifact = next(a for entries in world.artifacts_by_run.values() for a in entries if a["id"] == 8003)
    with pytest.raises(promote.PromotionError, match="non-flat"):
        promote.download_and_extract_artifact(FakeApi(world), artifact, tmp_path / "extract", {})


def test_successful_run_cannot_hide_skipped_manifest_job(tmp_path, environment):
    world = _default_world()
    world.jobs_by_run = {101: [{"name": "context", "status": "completed", "conclusion": "success"},
                               {"name": "manifest", "status": "completed", "conclusion": "skipped"}]}
    environment(world)
    code, _, _ = run_prepare(tmp_path)
    assert code == 1


@pytest.mark.parametrize("workflow_file,workflow_name,run_id,allowed_events", [
    ("release-candidate.yml", "Release Candidate", 101, (promote.CANDIDATE_EVENT,))])
@pytest.mark.parametrize("override", [{"event": "pull_request"}, {"event": "merge_group"},
                                       {"head_branch": "feature"}, {"head_sha": OTHER_SHA},
                                       {"path": ".github/workflows/spoof.yml"}, {"name": "Windows Native"},
                                       {"repository": {"full_name": "attacker/c-two"}},
                                       {"head_repository": {"full_name": "attacker/c-two"}}])
def test_gate_rechecks_provenance_returned_by_the_api(
    override, workflow_file, workflow_name, run_id, allowed_events,
):
    world = _default_world()
    world.runs_by_id[run_id].update(override)
    with pytest.raises(promote.PromotionError):
        promote.validate_gate_run(
            FakeApi(world), world.runs_by_id[run_id], workflow_file, workflow_name,
            SOURCE_SHA, allowed_events)


def test_candidate_gate_rejects_push_events():
    world = _default_world()
    push_candidate = dict(world.runs_by_id[101], event="push")
    with pytest.raises(promote.PromotionError, match="event"):
        promote.validate_gate_run(
            FakeApi(world), push_candidate, "release-candidate.yml", "Release Candidate",
            SOURCE_SHA, (promote.CANDIDATE_EVENT,))


@pytest.mark.parametrize("workflow_name,group,collection,relative", [
    ("cli-release.yml", "github_release", "assets", "staging/c3-test"),
    ("conduit-release.yml", "conduit_github_release", "assets", "staging/c4-test"),
    ("python-package-release.yml", "pypi", "files", "staging/dist/c_two-test.whl"),
])
def test_publish_rechecks_downloaded_staging_bytes(tmp_path, workflow_name, group, collection, relative):
    import subprocess
    step = _extract_step(_workflow_text(workflow_name), "Recheck staged bytes before publication")
    path = tmp_path / relative
    path.parent.mkdir(parents=True)
    path.write_bytes(b"tested bytes")
    entry = {"staged_path": relative, "bytes": path.stat().st_size,
             "sha256": _sha(path.read_bytes()), "disposition": "upload"}
    (tmp_path / "promotion-plan.json").write_text(json.dumps({
        group: {collection: [entry], "action": "upload", "make_latest": False},
    }))
    command = [posix_shell(), "-euo", "pipefail", "-c", step["run"]]
    env = shell_environment(tmp_path / "bin")
    assert subprocess.run(command, cwd=tmp_path, env=env, capture_output=True, timeout=30).returncode == 0
    path.write_bytes(b"forged bytes")
    assert subprocess.run(command, cwd=tmp_path, env=env, capture_output=True, timeout=30).returncode != 0


@pytest.mark.parametrize("workflow,target,step_name,group", [
    ("cli-release.yml", "github-release", "Verify the tested candidate and stage release bytes", "github_release"),
    ("conduit-release.yml", "conduit-github-release", "Verify the tested candidate and stage release bytes",
     "conduit_github_release"),
    ("python-package-release.yml", "pypi", "Verify the tested candidate and stage distribution files", "pypi"),
])
def test_prepare_summary_exposes_plan_before_environment_approval(
    tmp_path, environment, workflow, target, step_name, group,
):
    environment(_default_world())
    summary = tmp_path / "summary.md"
    summary.write_text("已有摘要\n", encoding="utf-8")
    code, plan_path, _ = run_prepare(tmp_path, target=target, extra=["--summary-output", str(summary)])
    assert code == 0
    plan = json.loads(plan_path.read_text())
    step = _extract_step(_workflow_text(workflow), step_name)
    assert '--summary-output "$GITHUB_STEP_SUMMARY"' in step["run"]
    assert "Publication plan" not in step["run"]
    script = step["run"].split("python - <<'PY'\n", 1)[1].split("\nPY", 1)[0]
    outputs = tmp_path / "outputs"
    result = subprocess.run(
        [sys.executable, "-c", script], cwd=tmp_path,
        env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary), "GITHUB_OUTPUT": str(outputs)},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
    text = summary.read_text(encoding="utf-8")
    assert text.startswith("已有摘要\n")
    assert plan["candidate_run"]["url"] in text and plan["source_sha"] in text
    source = plan["source_validation"]
    for value in (source["run_url"], source["tested_sha"], source["tree_sha"], source["event"]):
        assert value in text
    for job, attempt in source["job_attempts"].items():
        artifact = source["artifacts"].get(job)
        artifact_name = artifact["name"] if artifact else ""
        assert f"| {job} | {attempt} | {artifact_name} |" in text
    for entry in plan[group].get("assets", plan[group].get("files", [])):
        assert entry["name"] in text and entry["sha256"] in text and entry["disposition"] in text
    assert f"action={plan[group]['action']}\n" in outputs.read_text()


# ── Pre-release (RC) promotion, channel checks, and receipt version bindings ─


def _prerelease_world(
    c_two_version: str = "0.13.0rc1", c3_version: str = "0.9.0-rc.1",
) -> World:
    world = World(candidate=CandidateBuilder(
        c_two_version=c_two_version, c3_version=c3_version,
    ))
    world.set_source_runs(_run(201, "Source Validation"))
    return world


def test_prerelease_candidate_promotes_to_prerelease_channels(
    tmp_path: Path, environment,
) -> None:
    world = _prerelease_world()
    world.latest_release = {"tag_name": "c3-v0.8.0", "draft": False, "prerelease": False}
    environment(world)
    code, plan_path, body_path = run_prepare(tmp_path, target="github-release")
    assert code == 0
    plan = json.loads(plan_path.read_text())
    assert plan["channels"] == {"c_two_prerelease": True, "c3_prerelease": True, "c4_prerelease": True}
    release = plan["github_release"]
    assert release["tag"] == "c3-v0.9.0-rc.1"
    assert release["title"] == "c3 0.9.0-rc.1"
    assert release["prerelease"] is True
    assert release["make_latest"] is False
    assert release["action"] == "upload"
    body = body_path.read_text(encoding="utf-8")
    assert "Pre-release" in body
    assert "--version 0.9.0-rc.1" in body
    assert 'c-two==0.13.0rc1' in body

    pypi_dir = tmp_path / "pypi"
    pypi_dir.mkdir()
    code, pypi_plan_path, _ = run_prepare(pypi_dir, target="pypi")
    assert code == 0
    pypi_plan = json.loads(pypi_plan_path.read_text())
    assert pypi_plan["channels"] == {"c_two_prerelease": True, "c3_prerelease": True, "c4_prerelease": True}
    assert pypi_plan["pypi"]["version"] == "0.13.0rc1"
    assert pypi_plan["pypi"]["prerelease"] is True
    assert len(pypi_plan["pypi"]["files"]) == 36
    assert all(entry["name"].startswith("c_two-0.13.0rc1") for entry in pypi_plan["pypi"]["files"])


def test_stable_backfill_does_not_hijack_latest_while_newer_stable_sets_latest(
    tmp_path: Path, environment,
) -> None:
    older = _default_world()
    older.latest_release = {"tag_name": "c3-v0.9.0", "draft": False, "prerelease": False}
    environment(older)
    code, plan_path, _ = run_prepare(tmp_path / "older", target="github-release")
    assert code == 0
    older_plan = json.loads(plan_path.read_text())
    assert older_plan["github_release"]["prerelease"] is False
    assert older_plan["github_release"]["make_latest"] is False

    newer = _default_world()
    newer.latest_release = {"tag_name": "c3-v0.1.9", "draft": False, "prerelease": False}
    environment(newer)
    code, plan_path, _ = run_prepare(tmp_path / "newer", target="github-release")
    assert code == 0
    newer_plan = json.loads(plan_path.read_text())
    assert newer_plan["github_release"]["prerelease"] is False
    assert newer_plan["github_release"]["make_latest"] is True


@pytest.mark.parametrize("bad_fields,error_fragment", [
    ({"draft": True, "prerelease": False}, "draft"),
    ({"draft": False, "prerelease": True}, "prerelease"),
])
def test_existing_github_release_draft_or_channel_mismatch_fails_closed(
    tmp_path: Path, environment, capsys, bad_fields, error_fragment,
) -> None:
    environment(_default_world())
    code, plan_path, _ = run_prepare(tmp_path / "seed")
    assert code == 0
    assets = json.loads(plan_path.read_text())["github_release"]["assets"]

    mismatched = _default_world()
    mismatched.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    mismatched.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "assets": [], **bad_fields}
    for index, asset in enumerate(assets):
        mismatched.releases["c3-v0.2.0"]["assets"].append(
            {"id": 5200 + index, "name": asset["name"]})
        mismatched.release_asset_bytes[5200 + index] = (
            tmp_path / "seed" / "candidate-download" / asset["staged_path"]).read_bytes()
    environment(mismatched)
    code, plan_out, _ = run_prepare(tmp_path / "retry")
    assert code == 1
    assert not plan_out.exists()
    assert error_fragment in capsys.readouterr().err


@pytest.mark.parametrize("bad_c_two,bad_c3", [
    ("0.13.0-rc.1", "0.9.0-rc.1"),
    ("0.13.0rc1", "0.09.0-rc.01"),
])
def test_invalid_candidate_versions_fail_closed_at_promotion(
    tmp_path: Path, environment, bad_c_two: str, bad_c3: str,
) -> None:
    world = _prerelease_world(c_two_version=bad_c_two, c3_version=bad_c3)
    environment(world)
    code, plan, _ = run_prepare(tmp_path)
    assert code == 1
    assert not plan.exists()


def test_prerelease_latest_tag_fails_closed_and_existing_release_skips_latest_query(
    tmp_path: Path, environment, capsys,
) -> None:
    bad_latest = _default_world()
    bad_latest.latest_release = {"tag_name": "c3-v0.8.0-rc.1", "draft": False, "prerelease": False}
    environment(bad_latest)
    code, plan_path, _ = run_prepare(tmp_path / "bad-latest")
    assert code == 1
    assert not plan_path.exists()
    assert "pre-release version" in capsys.readouterr().err

    # Completing an already-existing stable release must not query /releases/latest
    # and therefore is not blocked by an unrelated latest tag.
    existing = _default_world()
    existing.tag_refs["c3-v0.2.0"] = {
        "ref": "refs/tags/c3-v0.2.0", "object": {"sha": SOURCE_SHA, "type": "commit"}}
    existing.releases["c3-v0.2.0"] = {
        "tag_name": "c3-v0.2.0", "name": "c3 0.2.0", "draft": False, "prerelease": False, "assets": []}
    existing.latest_release = {"tag_name": "unrelated-legacy-tag", "draft": False, "prerelease": False}
    api = environment(existing)
    code, plan_path, _ = run_prepare(tmp_path / "existing")
    assert code == 0
    assert not any(path.endswith("/releases/latest") for path in api.paths)


@pytest.mark.parametrize("existing, expected", [
    ("none", "upload"),
    ("all", "noop"),
    ("partial", "partially published"),
    ("mismatch", "differs from the retained candidate"),
])
def test_maven_promotion_stages_exact_candidate_bytes(tmp_path, environment, monkeypatch, existing, expected):
    world = _default_world()
    environment(world)
    files = {entry["name"]: entry["sha256"] for entry in world.candidate.java}
    main = world.candidate.java[0]["name"]
    remote = {"none": {}, "all": files, "partial": {main: files[main]}, "mismatch": {main: "f" * 64}}[existing]
    monkeypatch.setattr(promote.maven_publish, "remote_digest", lambda version, name: remote.get(name))
    if expected not in {"upload", "noop"}:
        with pytest.raises(promote.PromotionError, match=expected):
            promote.maven_central_state(
                tmp_path, world.candidate.java, tmp_path / "staging/maven",
                tmp_path, JAVA_VERSION, None,
            )
        return

    status, plan_path, _ = run_prepare(tmp_path, target="maven-central")
    assert status == 0
    plan = json.loads(plan_path.read_text())
    assert plan["maven_central"]["action"] == expected
    staging = tmp_path / "candidate-download/staging/maven"
    if expected == "noop":
        assert not staging.exists()
    else:
        assert {path.name: path.read_bytes() for path in staging.iterdir()} == {
            name: world.candidate.members[name] for name in files
        }
