"""Tests for .github/scripts/release_candidate.py"""

from __future__ import annotations

import hashlib
import io
import json
import sys
import tarfile
from pathlib import Path

import pytest

from release_candidate_fixture import (
    CandidateBuilder, OTHER_SHA, WINDOWS_TARGET, WINDOWS_ARM64_TARGET, _digest,
    _fastdb_wheel_name, _smoke_body, seal_candidate,
)

_ROOT = next(
    parent
    for parent in Path(__file__).resolve().parents
    if (parent / ".github" / "scripts" / "release_candidate.py").is_file()
)
_SCRIPT_DIR = str(_ROOT / ".github" / "scripts")


@pytest.fixture(scope="module")
def rc():
    sys.path.insert(0, _SCRIPT_DIR)
    sys.modules.pop("release_candidate", None)
    import release_candidate

    yield release_candidate
    sys.path.remove(_SCRIPT_DIR)
    sys.modules.pop("release_candidate", None)


def write(tree: Path, name: str, payload: bytes) -> Path:
    path = tree / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(payload)
    return path


def sidecar(rc, path: Path) -> Path:
    sidecar_path = path.with_name(path.name + ".sha256")
    sidecar_path.write_text(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n",
                            encoding="utf-8")
    return sidecar_path


# ── checksum / verify ────────────────────────────────────────────────────────


def test_checksum_writes_portable_sidecars_and_verify_accepts_them(rc, tmp_path):
    artifact = write(tmp_path, "c3-x86_64-pc-windows-msvc.exe", b"binary")
    assert rc.main(["checksum", str(artifact)]) == 0
    digest = hashlib.sha256(b"binary").hexdigest()
    assert artifact.with_name(artifact.name + ".sha256").read_text(
        encoding="utf-8") == f"{digest}  c3-x86_64-pc-windows-msvc.exe\n"
    assert rc.main(["verify", str(artifact)]) == 0


def test_verify_fails_on_missing_sidecar_and_tampered_bytes(rc, tmp_path, capsys):
    untouched = write(tmp_path, "kept.bin", b"kept")
    sidecar(rc, untouched)

    no_sidecar = write(tmp_path, "lonely.bin", b"lonely")
    tampered = write(tmp_path, "changed.bin", b"original")
    sidecar(rc, tampered)
    tampered.write_bytes(b"mutated")

    assert rc.main(["verify", str(untouched), str(no_sidecar), str(tampered)]) == 1
    errors = capsys.readouterr().err
    assert "missing sidecar for lonely.bin" in errors
    assert "digest mismatch for changed.bin" in errors


def test_verify_rejects_malformed_sidecar_checksums(rc, tmp_path, capsys):
    artifact = write(tmp_path, "artifact.whl", b"wheel")
    artifact.with_name("artifact.whl.sha256").write_text("not-a-digest  artifact.whl\n",
                                                         encoding="utf-8")
    assert rc.main(["verify", str(artifact)]) == 1
    assert "Malformed sidecar" in capsys.readouterr().err


# ── inspect-sdist ────────────────────────────────────────────────────────────


def build_sdist(directory: Path, members: dict[str, bytes]) -> Path:
    archive = directory / "c_two-0.6.0.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for name, payload in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(payload)
            tar.addfile(info, io.BytesIO(payload))
    return archive


def good_members() -> dict[str, bytes]:
    """Mirror the member tree of the real maturin-built 0.6.0 sdist.

    Maturin rewrites ``manifest-path`` to the embedded crate tree, rewrites
    patched registry dependencies into in-archive path dependencies (the
    fastdb crates), prunes unreachable workspace members (c2-mem-ffi is
    listed by the embedded workspace manifest but absent), and leaves unused
    ``[workspace.dependencies]`` entries in place. The fastdb bindings
    workspace also carries ``[[test]]`` path entries that point outside the
    archive; they are not dependency edges and must not be followed.
    """
    return {
        "c_two-0.6.0/PKG-INFO": b"Metadata-Version: 2.1\nName: c-two\nVersion: 0.6.0\n\n",
        "c_two-0.6.0/pyproject.toml": (
            b"[project]\nname = 'c-two'\nversion = '0.6.0'\n\n"
            b"[tool.maturin]\nmanifest-path = 'c-two/sdk/python/native/Cargo.toml'\n"
        ),
        "c_two-0.6.0/c-two/sdk/python/native/Cargo.toml": (
            b"[package]\nname = 'c2-python-native'\n\n"
            b"[dependencies]\n"
            b"c2-codegen = { path = '../../../core/foundation/c2-codegen' }\n"
            b"c2-core = { path = '../../../core/runtime/c2-core' }\n"
        ),
        "c_two-0.6.0/c-two/sdk/python/native/src/lib.rs": b"pub fn native() {}\n",
        # The embedded workspace manifest lists the pruned c2-mem-ffi member
        # and an unused workspace dependency path; neither is reachable from
        # the maturin root crate, so neither may be required.
        "c_two-0.6.0/c-two/core/Cargo.toml": (
            b"[workspace]\nmembers = [\n"
            b"  'foundation/c2-codegen',\n"
            b"  'foundation/c2-contract',\n"
            b"  'foundation/c2-mem',\n"
            b"  'foundation/c2-mem-ffi',\n"
            b"  'runtime/c2-core',\n"
            b"]\n\n"
            b"[workspace.dependencies]\n"
            b"c2-mem-ffi = { path = 'foundation/c2-mem-ffi' }\n"
            b"c2-mem = { path = 'foundation/c2-mem' }\n"
        ),
        "c_two-0.6.0/c-two/core/foundation/c2-codegen/Cargo.toml": (
            b"[package]\nname = 'c2-codegen'\n\n"
            b"[dependencies]\n"
            # Maturin rewrote the patched crates.io fastdb dependency into an
            # in-archive path dependency.
            b"fastdb = { version = '0.2.1', path = '../../../../fastdb/bindings/rust/fastdb' }\n"
        ),
        "c_two-0.6.0/c-two/core/foundation/c2-codegen/src/lib.rs": b"pub fn codegen() {}\n",
        "c_two-0.6.0/c-two/core/foundation/c2-contract/Cargo.toml": b"[package]\nname = 'c2-contract'\n",
        "c_two-0.6.0/c-two/core/foundation/c2-contract/src/lib.rs": b"pub fn contract() {}\n",
        "c_two-0.6.0/c-two/core/foundation/c2-mem/Cargo.toml": b"[package]\nname = 'c2-mem'\n",
        "c_two-0.6.0/c-two/core/foundation/c2-mem/src/lib.rs": b"pub fn mem() {}\n",
        "c_two-0.6.0/c-two/core/runtime/c2-core/Cargo.toml": (
            b"[package]\nname = 'c2-core'\n\n"
            b"[dependencies]\n"
            b"c2-contract = { path = '../../foundation/c2-contract' }\n"
            b"c2-mem = { workspace = true }\n\n"
            b"[dev-dependencies]\n"
            # Transitive dev-only crates (like c2-mesh) are neither resolved
            # by Cargo when building the root package nor bundled by maturin.
            b"c2-mesh = { path = '../../transport/c2-mesh', features = ['test-support'] }\n"
        ),
        "c_two-0.6.0/c-two/core/runtime/c2-core/src/lib.rs": b"pub fn core() {}\n",
        "c_two-0.6.0/fastdb/bindings/rust/Cargo.toml": (
            b"[package]\nname = 'fastdb-payload-integration-tests'\npublish = false\n\n"
            b"[workspace]\nmembers = ['fastdb-sys', 'fastdb']\n\n"
            b"[[test]]\nname = 'payload'\n"
            # Not a dependency edge; the referenced tests are pruned from the
            # archive and following this path would falsely escape the root.
            b"path = '../../tests/rust/payload/tests/payload.rs'\n"
        ),
        "c_two-0.6.0/fastdb/bindings/rust/fastdb/Cargo.toml": (
            b"[package]\nname = 'fastdb'\n\n"
            b"[dependencies]\n"
            b"fastdb-sys = { version = '=0.2.0', path = '../fastdb-sys' }\n"
        ),
        "c_two-0.6.0/fastdb/bindings/rust/fastdb/src/lib.rs": b"pub fn fastdb() {}\n",
        "c_two-0.6.0/fastdb/bindings/rust/fastdb-sys/Cargo.toml": (
            b"[package]\nname = 'fastdb-sys'\n\n[lib]\npath = 'src/lib.rs'\n"
        ),
        "c_two-0.6.0/fastdb/bindings/rust/fastdb-sys/build.rs": b"fn main() {}\n",
        "c_two-0.6.0/fastdb/bindings/rust/fastdb-sys/src/lib.rs": b"pub fn sys() {}\n",
    }


REACHABLE_CRATES = {
    "c_two-0.6.0/c-two/sdk/python/native",
    "c_two-0.6.0/c-two/core/foundation/c2-codegen",
    "c_two-0.6.0/c-two/core/foundation/c2-contract",
    "c_two-0.6.0/c-two/core/foundation/c2-mem",
    "c_two-0.6.0/c-two/core/runtime/c2-core",
    "c_two-0.6.0/fastdb/bindings/rust/fastdb",
    "c_two-0.6.0/fastdb/bindings/rust/fastdb-sys",
}


def test_inspect_sdist_accepts_the_reachable_maturin_closure(rc, tmp_path):
    report = rc.inspect_sdist(build_sdist(tmp_path, good_members()))
    assert report["status"] == "passed", report
    assert report["project"] == {"name": "c-two", "version": "0.6.0"}
    assert report["manifest_path"] == "c-two/sdk/python/native/Cargo.toml"
    embedded = {entry["directory"] for entry in report["path_dependencies"]}
    assert embedded == REACHABLE_CRATES - {"c_two-0.6.0/c-two/sdk/python/native"}
    # Pruned members, unused workspace paths, and transitive dev-dependencies never appear.
    assert not any("c2-mem-ffi" in directory for directory in embedded)
    assert not any("c2-mesh" in directory for directory in embedded)
    assert report["workspace_roots"] == ["c_two-0.6.0/c-two/core/Cargo.toml",
                                         "c_two-0.6.0/fastdb/bindings/rust/Cargo.toml"]
    assert report["cargo_manifests"] == len(REACHABLE_CRATES)
    inherited = [entry for entry in report["path_dependencies"]
                 if entry["from"].endswith("c2-core/Cargo.toml") and entry["name"] == "c2-mem"]
    assert inherited and inherited[0]["rust_sources"] == 1


def test_inspect_sdist_stamps_the_sealed_source_sha(rc, tmp_path):
    archive = build_sdist(tmp_path, good_members())
    assert rc.main(["inspect-sdist", str(archive), "--output", str(tmp_path / "r.json"),
                    "--source-sha", "a" * 40]) == 0
    report = json.loads((tmp_path / "r.json").read_text(encoding="utf-8"))
    assert report["source_commit_sha"] == "a" * 40


def test_inspect_sdist_fails_when_a_reachable_dependency_is_missing(rc, tmp_path, capsys):
    members = good_members()
    del members["c_two-0.6.0/fastdb/bindings/rust/fastdb/Cargo.toml"]
    del members["c_two-0.6.0/fastdb/bindings/rust/fastdb/src/lib.rs"]
    archive = build_sdist(tmp_path, members)
    assert rc.main(["inspect-sdist", str(archive)]) == 1
    report = rc.inspect_sdist(archive)
    assert report["status"] == "failed"
    assert any("fastdb" in missing for missing in report["missing"])


def test_inspect_sdist_fails_when_a_reachable_crate_has_no_sources(rc, tmp_path):
    members = good_members()
    del members["c_two-0.6.0/c-two/core/foundation/c2-contract/src/lib.rs"]
    report = rc.inspect_sdist(build_sdist(tmp_path, members))
    assert report["status"] == "failed"
    assert any("no .rs files" in error for error in report["errors"])


def test_inspect_sdist_fails_when_an_inherited_workspace_path_is_missing(rc, tmp_path):
    members = good_members()
    for name in list(members):
        if "/c2-mem/" in name:
            del members[name]
    report = rc.inspect_sdist(build_sdist(tmp_path, members))
    assert report["status"] == "failed"
    assert any("c2-mem" in missing for missing in report["missing"])


def test_inspect_sdist_still_requires_root_dev_and_transitive_build_dependencies(rc, tmp_path):
    missing_root_dev = good_members()
    missing_root_dev["c_two-0.6.0/c-two/sdk/python/native/Cargo.toml"] += (
        b"\n[dev-dependencies]\n"
        b"missing-root-dev = { path = '../../../core/transport/missing-root-dev' }\n"
    )
    report = rc.inspect_sdist(build_sdist(tmp_path, missing_root_dev))
    assert report["status"] == "failed"
    assert any("missing-root-dev" in missing for missing in report["missing"])

    missing_transitive_build = good_members()
    missing_transitive_build["c_two-0.6.0/c-two/core/runtime/c2-core/Cargo.toml"] += (
        b"\n[build-dependencies]\n"
        b"missing-build = { path = '../../foundation/missing-build' }\n"
    )
    report = rc.inspect_sdist(build_sdist(tmp_path, missing_transitive_build))
    assert report["status"] == "failed"
    assert any("missing-build" in missing for missing in report["missing"])


def test_inspect_sdist_rejects_paths_escaping_the_archive(rc, tmp_path):
    members = good_members()
    members["c_two-0.6.0/c-two/core/foundation/c2-contract/Cargo.toml"] = (
        b"[package]\nname = 'c2-contract'\n\n"
        b"[dependencies]\n"
        b"evil = { path = '../../../../../../../../evil' }\n"
    )
    report = rc.inspect_sdist(build_sdist(tmp_path, members))
    assert report["status"] == "failed"
    assert any("escapes the archive root" in error for error in report["errors"])


def test_inspect_sdist_requires_identity_members_and_matching_metadata(rc, tmp_path):
    missing_pkg_info = good_members()
    del missing_pkg_info["c_two-0.6.0/PKG-INFO"]
    assert rc.inspect_sdist(build_sdist(tmp_path, missing_pkg_info))["missing"] == ["PKG-INFO"]

    missing_manifest = good_members()
    del missing_manifest["c_two-0.6.0/c-two/sdk/python/native/Cargo.toml"]
    report = rc.inspect_sdist(build_sdist(tmp_path, missing_manifest))
    assert report["status"] == "failed"
    assert report["missing"] == ["c-two/sdk/python/native/Cargo.toml"]

    mismatched = good_members()
    mismatched["c_two-0.6.0/PKG-INFO"] = (
        b"Metadata-Version: 2.1\nName: c-two\nVersion: 0.5.0\n\n")
    report = rc.inspect_sdist(build_sdist(tmp_path, mismatched))
    assert report["status"] == "failed"
    assert any("differs from pyproject" in error for error in report["errors"])

    stray_root = good_members()
    stray_root["loose-file.txt"] = b"outside the root directory"
    with pytest.raises(rc.HelperError):
        rc.inspect_sdist(build_sdist(tmp_path, stray_root))


# ── manifest ─────────────────────────────────────────────────────────────────

SOURCE_SHA = "a" * 40
SDIST_PAYLOAD = b"fastdb-sdist"
SDIST_SHA = hashlib.sha256(SDIST_PAYLOAD).hexdigest()
# Three targets keep the fixture small while covering the Windows ARM64
# exclusion of Python 3.10 in the real 35-row matrix.
TARGETS = ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "aarch64-pc-windows-msvc")
PYTHONS = ("3.10", "3.11", "3.12")
ABI_ROWS = tuple((target, python) for target in TARGETS for python in PYTHONS
                 if (target, python) != ("aarch64-pc-windows-msvc", "3.10"))
PLATFORM_BY_TARGET = {
    "x86_64-unknown-linux-gnu": "manylinux_2_28_x86_64",
    "aarch64-apple-darwin": "macosx_11_0_arm64",
    "aarch64-pc-windows-msvc": "win_arm64",
}
# x86_64 rows consume published FastDB wheels; aarch64 rows (like Linux ARM64
# and macOS Intel in the real matrix) build the verified sdist per row.
FASTDB_MODE_BY_TARGET = {
    "x86_64-unknown-linux-gnu": "wheel",
    "aarch64-apple-darwin": "sdist",
    "aarch64-pc-windows-msvc": "wheel",
}


def digest_of(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()


def sidecar_for_tree(path: Path) -> Path:
    path.with_name(path.name + ".sha256").write_text(
        f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n", encoding="utf-8")
    return path


def cli_name(target: str) -> str:
    return f"c3-{target}{'.exe' if target.endswith('windows-msvc') else ''}"


def conduit_name(target: str) -> str:
    return cli_name(target).replace("c3-", "c4-", 1)


def candidate_tree(tmp_path: Path) -> Path:
    """A coherent miniature candidate mirroring the real receipt shapes."""
    root = tmp_path / "candidate"
    payload_by_name: dict[str, bytes] = {}

    def retain(name: str, payload: bytes) -> None:
        payload_by_name[name] = payload
        sidecar_for_tree(write(root, name, payload))

    for target in TARGETS:
        retain(cli_name(target), f"cli:{target}".encode())
        retain(conduit_name(target), f"conduit:{target}".encode())

    wheel_sha: dict[str, str] = {}
    for target in TARGETS:
        for python in PYTHONS:
            if (target, python) not in ABI_ROWS:
                continue
            tag = "cp" + python.replace(".", "")
            name = f"c_two-0.6.0-{tag}-{tag}-{PLATFORM_BY_TARGET[target]}.whl"
            retain(name, f"wheel:{target}:{python}".encode())
            wheel_sha[name] = digest_of(payload_by_name[name])
    retain("c_two-0.6.0.tar.gz", b"sdist")

    listing_files: list[dict] = []
    published_fastdb_sha: dict[str, str] = {}
    for target, python in ABI_ROWS:
        if FASTDB_MODE_BY_TARGET[target] != "wheel":
            continue
        tag = "cp" + python.replace(".", "")
        name = f"fastdb4py-0.2.1-{tag}-{tag}-{PLATFORM_BY_TARGET[target]}.whl"
        payload = f"published:{target}:{python}".encode()
        published_fastdb_sha[name] = digest_of(payload)
        listing_files.append({"filename": name, "packagetype": "bdist_wheel",
                              "sha256": published_fastdb_sha[name]})
        # Only provisioning's cp312 wheels are retained; other ABI decisions
        # bind the published listing metadata.
        if python == "3.12":
            retain(name, payload)
    listing_files.append({"filename": "fastdb4py-0.2.1.tar.gz", "packagetype": "sdist",
                          "sha256": SDIST_SHA})
    retain("fastdb4py-0.2.1.tar.gz", SDIST_PAYLOAD)
    retain("fastdb-LICENSE", b"verbatim upstream license")
    retain("fastdb-THIRD_PARTY_NOTICES.txt", b"verbatim notices")

    # The cp312 aarch64 built wheel is the one sdist-built FastDB wheel the
    # provisioning job retains; its identity comes from a receipt decision.
    built_name = "fastdb4py-0.2.1-cp312-cp312-macosx_11_0_arm64.whl"
    retain(built_name, b"built-fastdb")
    built_sha = digest_of(payload_by_name[built_name])

    def fastdb_decision(target: str, python: str) -> dict:
        if FASTDB_MODE_BY_TARGET[target] == "wheel":
            tag = "cp" + python.replace(".", "")
            name = f"fastdb4py-0.2.1-{tag}-{tag}-{PLATFORM_BY_TARGET[target]}.whl"
            return {"mode": "wheel", "filename": name, "sha256": published_fastdb_sha[name]}
        decision = {"mode": "sdist", "filename": "fastdb4py-0.2.1.tar.gz", "sha256": SDIST_SHA}
        if python == "3.12":
            decision["built_wheel"] = {"name": built_name, "sha256": built_sha,
                                       "bytes": len(payload_by_name[built_name]),
                                       "derived_from_sdist_sha256": SDIST_SHA}
        else:
            tag = "cp" + python.replace(".", "")
            row_built = f"fastdb4py-0.2.1-{tag}-{tag}-macosx_11_0_arm64.whl"
            decision["built_wheel"] = {"name": row_built, "sha256": "c" * 64,
                                       "bytes": 7, "derived_from_sdist_sha256": SDIST_SHA}
        return decision

    for target in TARGETS:
        for python in PYTHONS:
            if (target, python) not in ABI_ROWS:
                continue
            tag = "cp" + python.replace(".", "")
            decision = fastdb_decision(target, python)
            if decision["mode"] == "wheel":
                fastdb_name, fastdb_sha = decision["filename"], decision["sha256"]
            else:
                fastdb_name = decision["built_wheel"]["name"]
                fastdb_sha = decision["built_wheel"]["sha256"]
            artifacts = [
                {"name": fastdb_name, "sha256": fastdb_sha, "bytes": 5,
                 "distribution": "fastdb4py", "version": "0.2.1"},
                {"name": f"c_two-0.6.0-{tag}-{tag}-{PLATFORM_BY_TARGET[target]}.whl",
                 "sha256": wheel_sha[f"c_two-0.6.0-{tag}-{tag}-{PLATFORM_BY_TARGET[target]}.whl"],
                 "bytes": 6, "distribution": "c-two", "version": "0.6.0"},
                {"name": conduit_name(target), "sha256": digest_of(f"conduit:{target}".encode()),
                 "bytes": 7},
            ]
            receipt = _smoke_body(artifacts=artifacts, c_two_version="0.6.0", c4_version="0.1.0-rc.1",
                                  administrator=False)
            receipt.update(source_commit_sha=SOURCE_SHA,
                           row={"target": target, "python": python, "fastdb_mode": decision["mode"]},
                           wheel_abi={"interpreter": tag, "abi": tag}, fastdb=decision)
            if python == "3.12" and target.endswith("-pc-windows-msvc"):
                name = f"standard-user-{target}.json"
                retain(name, json.dumps(receipt).encode())
                retain(name + ".wrapper.json", json.dumps({
                    "schema": "c-two.standard-user-wrapper.v1", "status": "passed",
                    "helper_receipt": name, "source_commit_sha": SOURCE_SHA, "errors": [],
                    "cleanup": dict.fromkeys(("processes_exited", "workspace_removed", "account_removed"), True),
                }).encode())
            retain(f"abi-{target}-{python}.json",
                   json.dumps(receipt, indent=2, sort_keys=True).encode())

    # Provisioning receipts: the wheel-mode target's published decision and
    # the sdist-mode target's built-wheel decision (which legitimizes the
    # retained built FastDB wheel in the proof inventory).
    base = {"schema": "c-two.fastdb-release.resolution.v1", "project": "fastdb4py", "version": "0.2.1"}
    for target in TARGETS:
        retain(f"fastdb-{target}.json", json.dumps({**base, **fastdb_decision(target, "3.12")}).encode())
    retain("fastdb-sdist.json", json.dumps({
        **base, "mode": "sdist", "filename": "fastdb4py-0.2.1.tar.gz", "sha256": SDIST_SHA,
    }).encode())

    retain("rc-context.json", json.dumps(
        {"schema": "c-two.release-candidate.context.v2",
         "source_commit_sha": SOURCE_SHA}).encode())
    retain("rc-fastdb-public.json", json.dumps(
        {"schema": "c-two.fastdb-release.listing.v1",
         "files": sorted(listing_files, key=lambda file: file["filename"])}).encode())
    retain("sdist-inspect.json", json.dumps(
        {"schema": "c-two.release-candidate.sdist-inspection.v1", "status": "passed",
         "source_commit_sha": SOURCE_SHA, "archive": "c_two-0.6.0.tar.gz",
         "project": {"name": "c-two", "version": "0.6.0"}}).encode())
    lifecycle = json.loads(payload_by_name["abi-x86_64-unknown-linux-gnu-3.12.json"])
    ctwo = lifecycle["artifacts"][1]
    ctwo.update(name="c_two-0.6.0-cp312-cp312-manylinux_2_39_x86_64.whl", sha256=digest_of(b"isolated"))
    retain("sdist-proof.json", json.dumps(
        {"schema": "c-two.release-candidate.sdist-proof.v1", "status": "executed",
         "source_commit_sha": SOURCE_SHA,
         "sdist": {"name": "c_two-0.6.0.tar.gz", "sha256": digest_of(b"sdist")},
         "isolated_wheel": {"name": ctwo["name"], "sha256": ctwo["sha256"]},
         "link_mode": "system", "standalone_import": "passed",
         "sdk": {"version": "0.2.1", "source_sha": SOURCE_SHA},
         "bundled_fastdb_libs": ["libfastdb.so"],
         "elf_dynamic": {"runpath": "$ORIGIN/../c_two.libs", "needed": ["libfastdb.so"]},
         "fastdb": lifecycle["fastdb"], "lifecycle": lifecycle}).encode())
    return root


def manifest_args(root: Path, output: Path) -> list[str]:
    args = [
        "manifest", "--root", str(root), "--output", str(output),
        "--source-sha", SOURCE_SHA,
        "--event", "push", "--ref", "refs/heads/dev-feature",
        "--meta", "c_two_version=0.6.0", "--meta", "c3_version=0.2.0",
        "--meta", "c4_version=0.1.0-rc.1",
        "--meta", "fastdb_version=0.2.1", "--meta", "fastdb_core_version=0.2.1",
        "--meta", f"fastdb_source_rev={SOURCE_SHA}",
        "--expect-cli", str(len(TARGETS)),
        "--expect-conduit", str(len(TARGETS)),
        "--expect-wheels", str(len(ABI_ROWS)),
        "--expect-sdist", "1",
        "--expect-fastdb-proof", "6",
        "--wheel-prefix", "c_two-0.6.0-",
        "--expect-wheel-name", "c_two",
        "--expect-wheel-version", "0.6.0",
    ]
    for target in TARGETS:
        args += ["--require-cli-name", cli_name(target), "--require-conduit-name", conduit_name(target)]
    for python in PYTHONS:
        args += ["--expect-abi-python", python]
    for prefix in ("rc-context", "abi-", "sdist-"):
        args += ["--require-source-sha-prefix", prefix]
    for prefix in ("rc-context", "rc-fastdb-public", "fastdb-", "standard-user-", "abi-", "sdist-"):
        args += ["--expect-json-prefix", prefix]
    args += [
        "--expect-json-count", "rc-context=1",
        "--expect-json-count", "rc-fastdb-public=1",
        "--expect-json-count", "fastdb-=4",
        "--expect-json-count", "standard-user-=2",
        "--expect-json-count", f"abi-={len(ABI_ROWS)}",
        "--expect-json-count", "sdist-=2",
    ]
    return args


def load_receipt(root: Path, name: str) -> dict:
    return json.loads((root / name).read_text(encoding="utf-8"))


def rewrite_receipt(root: Path, name: str, mutate) -> None:
    payload = load_receipt(root, name)
    mutate(payload)
    (root / name).write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n",
                             encoding="utf-8")
    sidecar_for_tree(root / name)


def test_manifest_binds_the_full_candidate_matrix(rc, tmp_path):
    root = candidate_tree(tmp_path)
    output = root / "rc-manifest.json"
    assert rc.main(manifest_args(root, output)) == 0
    manifest = json.loads(output.read_text(encoding="utf-8"))
    assert manifest["schema"] == "c-two.release-candidate.v1"
    assert manifest["source_commit_sha"] == SOURCE_SHA
    assert manifest["counts"]["cli"] == len(TARGETS)
    assert manifest["counts"]["conduit"] == len(TARGETS)
    assert manifest["counts"]["wheels"] == len(ABI_ROWS)
    assert manifest["counts"]["sdist"] == 1
    assert manifest["counts"]["fastdb_proof"] == 6
    assert manifest["counts"]["abi_rows"] == len(ABI_ROWS)
    # Product wheels are only the c_two ones; FastDB inputs stay separate.
    assert all(wheel["name"].startswith("c_two-0.6.0-") for wheel in manifest["wheels"])
    assert output.with_name("rc-manifest.json.sha256").is_file()


def test_manifest_classifies_installers_as_their_own_asset_kind(rc, tmp_path):
    root = candidate_tree(tmp_path)
    sidecar_for_tree(write(root, "c3-installer.sh", b"installer"))
    sidecar_for_tree(write(root, "c3-installer.ps1", b"installer"))
    sidecar_for_tree(write(root, "c4-installer.sh", b"installer"))
    sidecar_for_tree(write(root, "c4-installer.ps1", b"installer"))
    args = manifest_args(root, root / "rc-manifest.json") + ["--expect-installers", "4"]
    assert rc.main(args) == 0
    manifest = json.loads((root / "rc-manifest.json").read_text(encoding="utf-8"))
    assert sorted(entry["name"] for entry in manifest["installers"]) == \
        ["c3-installer.ps1", "c3-installer.sh", "c4-installer.ps1", "c4-installer.sh"]
    assert manifest["counts"]["cli"] == len(TARGETS)
    assert manifest["counts"]["conduit"] == len(TARGETS)


def test_manifest_fails_on_incomplete_inventory(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    (root / "c3-aarch64-apple-darwin").unlink()
    (root / "c3-aarch64-apple-darwin.sha256").unlink()
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    errors = capsys.readouterr().err
    assert f"expected {len(TARGETS)} cli artifacts, found {len(TARGETS) - 1}" in errors
    assert "missing required CLI artifact c3-aarch64-apple-darwin" in errors


def test_manifest_fails_on_missing_sidecar_unexpected_receipt_and_bad_wheel(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    (root / "rc-context.json.sha256").unlink()
    write(root, "surprise.json", b"{}")
    sidecar_for_tree(root / "surprise.json")
    write(root, "other-1.0-py3-none-any.whl", b"wheel")
    sidecar_for_tree(root / "other-1.0-py3-none-any.whl")
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    errors = capsys.readouterr().err
    assert "missing sidecar for rc-context.json" in errors
    assert "receipts without an expected prefix: ['surprise.json']" in errors
    assert "unexpected wheel name other-1.0-py3-none-any.whl" in errors


def test_manifest_fails_on_wrong_receipt_counts(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    args = manifest_args(root, root / "rc-manifest.json")
    args[args.index("--expect-json-count") + 1] = "fastdb-=5"
    assert rc.main(args) == 1
    assert "expected 5 receipts with prefix 'fastdb-', found 4" in capsys.readouterr().err


def test_manifest_fails_on_non_passing_receipt_status(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    rewrite_receipt(root, "abi-aarch64-apple-darwin-3.10.json",
                    lambda receipt: receipt.update(status="skipped"))
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "non-passing status 'skipped'" in capsys.readouterr().err


def test_manifest_fails_on_receipts_not_binding_the_source_sha(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    rewrite_receipt(root, "abi-x86_64-unknown-linux-gnu-3.11.json",
                    lambda receipt: receipt.update(source_commit_sha="0" * 40))
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "does not bind source sha" in capsys.readouterr().err


def test_manifest_fails_on_duplicate_and_missing_abi_rows(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    duplicate = load_receipt(root, "abi-x86_64-unknown-linux-gnu-3.10.json")
    write(root, "abi-x86_64-unknown-linux-gnu-3.10-again.json",
          json.dumps(duplicate, indent=2).encode())
    sidecar_for_tree(root / "abi-x86_64-unknown-linux-gnu-3.10-again.json")
    args = manifest_args(root, root / "rc-manifest.json")
    expected = f"abi-={len(ABI_ROWS)}"
    args[args.index(expected)] = f"abi-={len(ABI_ROWS) + 1}"
    assert rc.main(args) == 1
    assert "duplicate ABI row x86_64-unknown-linux-gnu/3.10" in capsys.readouterr().err

    root = candidate_tree(tmp_path)
    for path in root.glob("abi-aarch64-apple-darwin-3.12.json*"):
        path.unlink()
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "missing ABI row aarch64-apple-darwin/3.12" in capsys.readouterr().err


def test_manifest_fails_when_receipt_bytes_do_not_match_retained_artifacts(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)

    def wrong_wheel(receipt):
        receipt["artifacts"][1]["sha256"] = "0" * 64
    rewrite_receipt(root, "abi-x86_64-unknown-linux-gnu-3.10.json", wrong_wheel)
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "is not a retained wheel with those bytes" in capsys.readouterr().err

    root = candidate_tree(tmp_path)

    def wrong_conduit(receipt):
        receipt["artifacts"][2]["sha256"] = "0" * 64
    rewrite_receipt(root, "abi-aarch64-apple-darwin-3.11.json", wrong_conduit)
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "conduit bytes do not match" in capsys.readouterr().err

    root = candidate_tree(tmp_path / "bad-conduit-version")
    rewrite_receipt(root, "abi-x86_64-unknown-linux-gnu-3.12.json",
                    lambda receipt: receipt.update(conduit_version="c4 9.9.9"))
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "conduit_version" in capsys.readouterr().err

    root = candidate_tree(tmp_path / "bad-sdist")
    rewrite_receipt(root, "sdist-proof.json",
                    lambda receipt: receipt["lifecycle"]["artifacts"][2].update(sha256="0" * 64))
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "conduit bytes do not match" in capsys.readouterr().err


def test_manifest_fails_when_a_retained_wheel_is_not_consumed(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    extra = "c_two-0.6.0-cp313-cp313-manylinux_2_28_x86_64.whl"
    sidecar_for_tree(write(root, extra, b"wheel"))
    args = manifest_args(root, root / "rc-manifest.json")
    count_index = args.index("--expect-wheels")
    args[count_index + 1] = str(len(ABI_ROWS) + 1)
    assert rc.main(args) == 1
    assert f"retained wheel {extra} is not consumed by any ABI row" in capsys.readouterr().err


def test_manifest_fails_when_fastdb_proof_is_not_verified_metadata(rc, tmp_path, capsys):
    # A retained FastDB wheel that is neither the published file (per the
    # verified listing) nor referenced as a receipt-built wheel is rejected.
    root = candidate_tree(tmp_path)
    stray = "fastdb4py-0.2.1-cp313-cp313-manylinux_2_28_x86_64.whl"
    sidecar_for_tree(write(root, stray, b"stray"))
    args = manifest_args(root, root / "rc-manifest.json")
    args[args.index("--expect-fastdb-proof") + 1] = "7"
    assert rc.main(args) == 1
    errors = capsys.readouterr().err
    assert stray in errors
    assert "unbound by cp312 provisioning receipts" in errors

    # A retained sdist whose bytes disagree with the published listing is
    # rejected even though exactly one sdist is present.
    root = candidate_tree(tmp_path)
    (root / "fastdb4py-0.2.1.tar.gz").write_bytes(b"tampered")
    sidecar_for_tree(root / "fastdb4py-0.2.1.tar.gz")
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "does not match the verified published listing" in capsys.readouterr().err


def test_manifest_fails_when_a_decision_consumes_unpublished_bytes(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)

    def unpublished(receipt):
        receipt["fastdb"].update(filename="fastdb4py-0.2.1-cp312-cp312-win_amd64.whl")
        receipt["artifacts"][0].update(name="fastdb4py-0.2.1-cp312-cp312-win_amd64.whl",
                                       sha256="e" * 64)
    rewrite_receipt(root, "abi-x86_64-unknown-linux-gnu-3.12.json", unpublished)
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "is not the verified published file" in capsys.readouterr().err


def test_manifest_fails_on_wrong_wheel_identity_or_abi(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    args = manifest_args(root, root / "rc-manifest.json")
    args[args.index("--expect-wheel-version") + 1] = "0.5.0"
    assert rc.main(args) == 1
    assert "version is 0.6.0, expected 0.5.0" in capsys.readouterr().err

    root = candidate_tree(tmp_path)

    def wrong_abi(receipt):
        # Bind the retained cp311 wheel with its true bytes: the identity is
        # consistent, but the row advertises python 3.10.
        receipt["artifacts"][1].update(
            name="c_two-0.6.0-cp311-cp311-manylinux_2_28_x86_64.whl",
            sha256=digest_of("wheel:x86_64-unknown-linux-gnu:3.11".encode()))
    rewrite_receipt(root, "abi-x86_64-unknown-linux-gnu-3.10.json", wrong_abi)
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    errors = capsys.readouterr().err
    assert "does not carry the cp310-cp310 tag of row python 3.10" in errors


def test_manifest_rejects_unclassified_files(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    sidecar_for_tree(write(root, "release-notes.txt", b"notes"))
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "unclassified candidate file release-notes.txt" in capsys.readouterr().err


def test_free_threaded_row_uses_cpython_interpreter_with_t_abi(rc):
    from packaging.utils import parse_wheel_filename
    _, _, _, tags = parse_wheel_filename("c_two-0.6.0-cp314-cp314t-win_amd64.whl")
    pair = rc._python_abi_pair("3.14t")
    assert pair == ("cp314", "cp314t")
    assert pair in {(tag.interpreter, tag.abi) for tag in tags}


def test_manifest_rejects_a_wheel_for_another_target(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    name = "abi-x86_64-unknown-linux-gnu-3.12.json"
    other = load_receipt(root, "abi-aarch64-apple-darwin-3.12.json")
    foreign = next(a for a in other["artifacts"] if a.get("distribution") == "c-two")
    def swap(payload):
        payload["artifacts"] = [foreign if a.get("distribution") == "c-two" else a
                                for a in payload["artifacts"]]
    rewrite_receipt(root, name, swap)
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "wheel platform does not match" in capsys.readouterr().err


@pytest.mark.parametrize("mutation", ["missing-cli", "missing-abi", "wrong-platform", "python-3.10"])
def test_manifest_rejects_incomplete_or_invented_windows_arm64_rows(rc, tmp_path, capsys, mutation):
    root = candidate_tree(tmp_path)
    target = "aarch64-pc-windows-msvc"
    name = f"abi-{target}-3.11.json"
    args = manifest_args(root, root / "rc-manifest.json")
    if mutation in ("missing-cli", "missing-abi"):
        victim = cli_name(target) if mutation == "missing-cli" else name
        (root / victim).unlink()
        (root / f"{victim}.sha256").unlink()
        expected = (f"missing required CLI artifact {victim}" if mutation == "missing-cli"
                    else f"missing ABI row {target}/3.11")
    else:
        receipt = load_receipt(root, name)
        wheel = receipt["artifacts"][1]
        original = root / wheel["name"]
        replacement = (wheel["name"].replace("win_arm64", "win_amd64")
                       if mutation == "wrong-platform" else
                       wheel["name"].replace("cp311", "cp310"))
        sidecar_for_tree(write(root, replacement, original.read_bytes()))
        original.unlink()
        original.with_name(original.name + ".sha256").unlink()
        machines = receipt["native_architecture"]["pe_machines"]
        machines[replacement] = machines.pop(wheel["name"])
        wheel["name"] = replacement
        if mutation == "python-3.10":
            receipt["row"]["python"] = "3.10"
            receipt["wheel_abi"] = {"interpreter": "cp310", "abi": "cp310"}
        (root / name).write_text(json.dumps(receipt), encoding="utf-8")
        sidecar_for_tree(root / name)
        expected = ("wheel platform does not match row target" if mutation == "wrong-platform"
                    else f"unexpected ABI row {target}/3.10")
    assert rc.main(args) == 1
    assert expected in capsys.readouterr().err


def test_checksum_commands_need_only_the_standard_library(tmp_path):
    import subprocess
    import sys
    helper = Path(__file__).resolve().parents[2] / ".github/scripts/release_candidate.py"
    artifact = tmp_path / "c3-test"
    artifact.write_bytes(b"standalone CLI fixture")
    for command in ("checksum", "verify"):
        subprocess.run([sys.executable, "-S", str(helper), command, str(artifact)],
                       check=True, capture_output=True, text=True)


@pytest.mark.parametrize("mode", ["wheel", "sdist"])
@pytest.mark.parametrize("tampered", [False, True])
@pytest.mark.parametrize("abi_root", [".", "abi-inputs/3.12"])
def test_candidate_smoke_reuses_verified_abi_fastdb_bytes(rc, tmp_path, monkeypatch, mode, tampered, abi_root):
    import shutil
    import yaml
    from packaging.tags import sys_tags

    action = yaml.safe_load((_ROOT / ".github/actions/candidate-smoke/action.yml").read_text())
    script = next(step["run"] for step in action["runs"]["steps"]
                  if step.get("name") == "Stage the ABI row's verified FastDB proof")
    scripts = tmp_path / ".github/scripts"
    scripts.mkdir(parents=True)
    for name in ("release_candidate.py", "resolve_fastdb_release.py"):
        shutil.copy2(_ROOT / ".github/scripts" / name, scripts / name)
    target = "target-fixture"
    wheel_name = f"fastdb4py-0.2.0-{next(iter(sys_tags()))}.whl"
    wheel = write(tmp_path / abi_root, f"{'fastdb-built' if mode == 'sdist' else 'fastdb'}/{wheel_name}",
                  b"the ABI row's already tested wheel")
    digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
    decision = {"mode": mode, "filename": wheel_name, "sha256": digest}
    if mode == "sdist":
        sdist = write(tmp_path / abi_root, "fastdb/fastdb4py-0.2.0.tar.gz", b"shared sdist retained by context")
        decision.update(filename=sdist.name, sha256=hashlib.sha256(sdist.read_bytes()).hexdigest(),
                        built_wheel={"name": wheel_name, "sha256": digest,
                                     "bytes": wheel.stat().st_size,
                                     "derived_from_sdist_sha256": hashlib.sha256(sdist.read_bytes()).hexdigest()})
    write(tmp_path / "abi-staging", f"abi-{target}-3.12.json", json.dumps({
        "status": "passed", "source_commit_sha": "a" * 40,
        "row": {"target": target, "python": "3.12"}, "fastdb": decision,
    }).encode())
    monkeypatch.chdir(tmp_path)
    monkeypatch.syspath_prepend(str(scripts))
    monkeypatch.setenv("RC_TARGET", target)
    monkeypatch.setenv("SOURCE_SHA", "a" * 40)
    monkeypatch.setenv("ABI_ROOT", abi_root)
    monkeypatch.setenv("GITHUB_OUTPUT", str(tmp_path / "github-output"))
    if tampered:
        wheel.write_bytes(b"changed after the ABI receipt")
        with pytest.raises(AssertionError):
            exec(compile(script, "candidate-smoke/action.yml", "exec"), {})
        assert not (tmp_path / "fastdb-dist").exists()
        return
    exec(compile(script, "candidate-smoke/action.yml", "exec"), {})
    proof = tmp_path / "fastdb-dist"
    assert {path.name for path in proof.iterdir()} == {
        wheel_name, f"{wheel_name}.sha256", f"fastdb-{target}.json", f"fastdb-{target}.json.sha256",
    }
    assert (proof / wheel_name).read_bytes() == wheel.read_bytes()
    assert json.loads((proof / f"fastdb-{target}.json").read_text()) == decision
    assert rc.main(["verify", str(proof / wheel_name), str(proof / f"fastdb-{target}.json")]) == 0


def test_sdist_workflow_enables_maturin_pep517_repair(tmp_path, monkeypatch):
    import maturin
    import shlex
    import subprocess
    import yaml
    workflow = yaml.safe_load((Path(__file__).resolve().parents[2] /
                               ".github/workflows/release-candidate-linux.yml").read_text())
    step = next(s for s in workflow["jobs"]["sdist"]["steps"]
                if s.get("name") == "Isolated build of the wheel from the extracted sdist contents")
    setting = next(arg for arg in shlex.split(step["run"])
                   if arg.startswith("build-args="))
    name, value = setting.split("=", 1)
    built = tmp_path / "c_two-0.6.0-cp312-cp312-manylinux_2_39_x86_64.whl"
    built.write_bytes(b"backend command fixture")
    out = tmp_path / "out"
    out.mkdir()
    commands = []
    def invoke(command, **kwargs):
        commands.append(command)
        return subprocess.CompletedProcess(command, 0, stdout=(str(built) + "\n").encode())
    monkeypatch.setattr(maturin.subprocess, "run", invoke)
    monkeypatch.setattr(maturin, "_additional_pep517_args", lambda: [])
    maturin.build_wheel(str(out), {name: value})
    command = commands[-1]
    assert command[command.index("--compatibility") + 1] == "manylinux_2_39"
    assert command[command.index("--auditwheel") + 1] == "repair"
    assert "off" not in command
    assert (out / built.name).read_bytes() == built.read_bytes()


def test_target_workflows_keep_the_complete_abi_inventory_and_local_dependencies():
    import yaml

    root = yaml.safe_load((_ROOT / ".github/workflows/release-candidate.yml").read_text())
    versions = {"3.10", "3.11", "3.12", "3.13", "3.14", "3.14t"}
    targets = {"x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
               "x86_64-apple-darwin", "aarch64-apple-darwin", "x86_64-pc-windows-msvc",
               "aarch64-pc-windows-msvc"}
    rows = []
    for family, consumer in (("native", "abi-import-native"), ("linux", "abi-import-linux")):
        caller = root["jobs"][family]
        assert caller["needs"] == "context"
        assert caller["with"]["source-sha"] == "${{ needs.context.outputs.source_sha }}"
        workflow = yaml.safe_load((_ROOT / caller["uses"]).read_text())
        job = workflow["jobs"][consumer]
        assert job["needs"] == ["conduit", f"build-wheels-{family}"]
        build = workflow["jobs"][f"build-wheels-{family}"]
        assert "needs" not in build
        uploads = [step for step in job["steps"] if step.get("uses") == "actions/upload-artifact@v4"]
        assert job["steps"][-len(uploads):] == uploads
        assert all(step["with"]["overwrite"] for step in uploads)
        if family == "native":
            assert build["steps"][-1]["with"]["name"] == "rc-wheels-${{ inputs.target }}-${{ matrix.label }}"
            assert sum(step.get("uses") == "actions/upload-artifact@v4" for step in build["steps"]) == 1
        for builder, product in (("cli", "c3"), ("conduit", "c4")):
            binary = workflow["jobs"][builder]
            assert binary["name"] == product and "needs" not in binary
            assert binary["steps"][0]["with"]["ref"] == "${{ inputs.source-sha }}"
            assert binary["steps"][1]["uses"] == f"./.github/actions/candidate-{builder}"
            assert binary["steps"][1]["with"]["target"] == "${{ inputs.target }}"
        if family == "linux":
            assert workflow["jobs"]["sdist"]["needs"] == "conduit"
            conduit_action = workflow["jobs"]["conduit"]["steps"][1]
            assert conduit_action["with"]["manylinux-image"] == "${{ inputs.manylinux-image }}"
        for platform in caller["strategy"]["matrix"]["include"]:
            if family == "native":
                assert caller["with"]["abi-groups"] == "${{ toJSON(matrix.abi-groups) }}"
                assert job["strategy"]["matrix"]["include"] == "${{ fromJSON(inputs.abi-groups) }}"
                groups = platform["abi-groups"]
                group_count = (5 if platform["target"] == "aarch64-pc-windows-msvc" else
                               6 if platform["target"].endswith("windows-msvc") else 2)
                assert len(groups) == group_count
                actual_versions = [version for group in groups for version in group["versions"]]
                for abi_job, action in ((build, "candidate-native-abi"), (job, "candidate-smoke")):
                    calls = [step for step in abi_job["steps"] if step.get("uses") == f"./.github/actions/{action}"]
                    assert {step["with"]["python"] for step in calls} == versions
                    for step in calls:
                        version = step["with"]["python"]
                        assert step["if"] == f"contains(matrix.versions, '{version}')"
            else:
                actual_versions = job["strategy"]["matrix"]["python"]
            rows.extend((platform["target"], version) for version in actual_versions)
    expected = {(target, version) for target in targets for version in versions
                if (target, version) != ("aarch64-pc-windows-msvc", "3.10")}
    assert len(rows) == 35 and set(rows) == expected
    intel = next(platform for platform in root["jobs"]["native"]["strategy"]["matrix"]["include"]
                 if platform["target"] == "x86_64-apple-darwin")
    assert [len(group["versions"]) for group in intel["abi-groups"]] == [3, 3]
    assert set(root["jobs"]["manifest"]["needs"]) == {"context", "native", "linux", "java-smoke"}


def test_provisioning_receipt_cannot_change_its_sdist_derivation(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    rewrite_receipt(root, "fastdb-aarch64-apple-darwin.json",
                    lambda payload: payload["built_wheel"].update(derived_from_sdist_sha256="0" * 64))
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "built-wheel derivation" in capsys.readouterr().err


def test_candidate_context_starts_packaging_without_source_actions_authority():
    import yaml

    root = Path(__file__).resolve().parents[2]
    workflow = yaml.load((root / '.github/workflows/release-candidate.yml').read_text(), Loader=yaml.BaseLoader)
    context = workflow['jobs']['context']
    assert 'actions' not in context.get('permissions', {})
    assert 'actions' not in workflow['permissions']
    commands = '\n'.join(step.get('run', '') for step in context['steps'])
    assert 'promote_release_candidate.py' not in commands
    assert 'c-two.release-candidate.context.v2' in commands


# ── version validation & pre-release channels ────────────────────────────────


@pytest.mark.parametrize("version,expected_prerelease", [
    ("0.13.0", False),
    ("1.0.0", False),
    ("0.13.0a1", True),
    ("0.13.0b2", True),
    ("0.13.0rc0", True),
    ("0.13.0rc1", True),
    ("0.13.0rc12", True),
])
def test_validate_c_two_version_accepts_canonical_stable_and_prerelease(
    rc, version, expected_prerelease
):
    assert rc.validate_c_two_version(version) is expected_prerelease


@pytest.mark.parametrize("bad_version", [
    "",
    "0.13.0-rc.1",
    "0.13.0rc01",
    "0.13.0.rc1",
    "0.13.0.dev1",
    "0.13.0.post1",
    "0.13.0+local",
    "1!0.13.0",
    "0.13",
    "0.13.0.0",
    "０.13.0",
    "0.13.0rc١",
])
def test_validate_c_two_version_rejects_unnormalized_or_out_of_subset_versions(rc, bad_version):
    with pytest.raises(rc.HelperError):
        rc.validate_c_two_version(bad_version)


@pytest.mark.parametrize("version,expected_prerelease", [
    ("0.9.0", False),
    ("1.2.3", False),
    ("0.9.0-alpha.0", True),
    ("0.9.0-beta.2", True),
    ("0.9.0-rc.1", True),
    ("0.9.0-rc.12", True),
])
@pytest.mark.parametrize("product", ["c3", "c4"])
def test_rust_product_versions_accept_strict_ascii_semver(rc, version, expected_prerelease, product):
    assert getattr(rc, f"validate_{product}_version")(version) is expected_prerelease


@pytest.mark.parametrize("bad_version", [
    "",
    "0.09.0",
    "0.9.0-rc.01",
    "00.9.0",
    "0.9.0rc1",
    "0.9.0-dev.1",
    "0.9.0+build.1",
    "0.9",
    "0.9.0-rc.١",
    "０.9.0",
])
@pytest.mark.parametrize("product", ["c3", "c4"])
def test_rust_product_versions_reject_invalid_semver(rc, bad_version, product):
    with pytest.raises(rc.HelperError, match=f"{product} version"):
        getattr(rc, f"validate_{product}_version")(bad_version)


@pytest.mark.parametrize("product", ["c3", "c4"])
def test_rust_product_version_sort_key_orders_prereleases_before_stable(rc, product):
    ordered = [
        "0.8.0",
        "0.9.0-alpha.1",
        "0.9.0-beta.1",
        "0.9.0-rc.1",
        "0.9.0-rc.2",
        "0.9.0-rc.10",
        "0.9.0",
        "0.9.1",
    ]
    assert sorted(reversed(ordered), key=getattr(rc, f"{product}_version_sort_key")) == ordered


def test_read_repo_versions_uses_project_versions_in_all_four_manifests(rc, tmp_path):
    (tmp_path / "sdk" / "python").mkdir(parents=True)
    (tmp_path / "cli").mkdir(parents=True)
    (tmp_path / "sdk" / "python" / "pyproject.toml").write_text(
        '[project]\nname = "c-two"\nversion = "0.13.0rc1"\n',
        encoding="utf-8",
    )
    (tmp_path / "cli" / "Cargo.toml").write_text(
        '[dependencies]\nfoo = { version = "9.9.9" }\n\n'
        '[package]\nname = "c3"\nversion = "0.9.0-rc.1"\n',
        encoding="utf-8",
    )
    (tmp_path / "conduit").mkdir()
    (tmp_path / "conduit" / "Cargo.toml").write_text(
        '[package]\nname = "c2-conduit"\nversion = "0.1.0-rc.1"\n', encoding="utf-8",
    )
    java = tmp_path / "sdk/java"
    java.mkdir()
    (java / "pom.xml").write_text(
        '<project xmlns="http://maven.apache.org/POM/4.0.0">'
        '<parent><version>9.9.9</version></parent><version>0.13.0-rc.1</version></project>',
        encoding="utf-8",
    )
    assert rc.read_repo_versions(tmp_path) == ("0.13.0rc1", "0.9.0-rc.1", "0.1.0-rc.1", "0.13.0-rc.1")


def test_manifest_accepts_prerelease_versions_and_rejects_invalid_meta_versions(rc, tmp_path, capsys):
    root = candidate_tree(tmp_path)
    # Invalid c_two_version / c3_version in meta fails closed.
    bad_args = [
        "c_two_version=0.13.0-rc.1" if arg == "c_two_version=0.6.0" else arg
        for arg in manifest_args(root, root / "rc-manifest.json")
    ]
    assert rc.main(bad_args) == 1
    assert "not canonical PEP 440" in capsys.readouterr().err

    bad_c3 = [
        "c3_version=0.09.0-rc.01" if arg == "c3_version=0.2.0" else arg
        for arg in manifest_args(root, root / "rc-manifest.json")
    ]
    assert rc.main(bad_c3) == 1
    assert "strict ASCII SemVer 2.0" in capsys.readouterr().err

    # Mismatched ABI receipt wheel metadata version fails closed.
    rewrite_receipt(
        root,
        "abi-x86_64-unknown-linux-gnu-3.12.json",
        lambda payload: payload["artifacts"][1].update(version="0.5.9"),
    )
    assert rc.main(manifest_args(root, root / "rc-manifest.json")) == 1
    assert "c-two wheel version" in capsys.readouterr().err

    # Mismatched ABI conduit_version fails closed at candidate sealing.
    root2 = candidate_tree(tmp_path / "cli-mismatch")
    rewrite_receipt(
        root2,
        "abi-x86_64-unknown-linux-gnu-3.12.json",
        lambda payload: payload.update(conduit_version="c4 0.1.9"),
    )
    assert rc.main(manifest_args(root2, root2 / "rc-manifest.json")) == 1
    assert "conduit_version" in capsys.readouterr().err

    # Mismatched installed check version fails closed at candidate sealing.
    root3 = candidate_tree(tmp_path / "check-mismatch")
    rewrite_receipt(
        root3,
        "abi-x86_64-unknown-linux-gnu-3.12.json",
        lambda payload: payload["checks"][0]["versions"].update({"c-two": "0.5.9"}),
    )
    assert rc.main(manifest_args(root3, root3 / "rc-manifest.json")) == 1
    assert "installed c-two version" in capsys.readouterr().err

    # Missing sdist-inspect.json project metadata fails closed at candidate sealing.
    root4 = candidate_tree(tmp_path / "inspect-missing")
    rewrite_receipt(
        root4,
        "sdist-inspect.json",
        lambda payload: payload.pop("project", None),
    )
    assert rc.main(manifest_args(root4, root4 / "rc-manifest.json")) == 1
    assert "sdist-inspect.json project" in capsys.readouterr().err


def test_manifest_seals_all_54_candidate_receipts(rc, tmp_path):
    code, output = seal_candidate(rc, tmp_path / "candidate", CandidateBuilder())
    assert code == 0
    manifest = json.loads(output.read_text())
    assert manifest["counts"]["receipts"] == 54
    assert not any(entry["name"].startswith("smoke-") for entry in manifest["receipts"])


@pytest.mark.parametrize("target", ["aarch64-apple-darwin", WINDOWS_ARM64_TARGET])
def test_fastdb_provisioning_cannot_substitute_another_targets_proof(
    rc, tmp_path: Path, capsys, target: str,
) -> None:
    builder = CandidateBuilder()
    other = json.loads(builder.members["fastdb-x86_64-apple-darwin.json"])
    builder._rewrite_json(f"fastdb-{target}.json", other)
    code, plan = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1 and not plan.exists()
    assert "FastDB proof wheel" in capsys.readouterr().err


def test_fastdb_provisioning_missing_wheel_with_null_digest_is_rejected(
    rc, tmp_path: Path, capsys,
) -> None:
    builder = CandidateBuilder()
    receipt = f"fastdb-{WINDOWS_ARM64_TARGET}.json"
    decision = json.loads(builder.members[receipt])
    decision["filename"] = decision["filename"].replace("-cp312", "-1-cp312", 1)
    decision["sha256"] = None
    builder._rewrite_json(receipt, decision)
    code, plan = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1 and not plan.exists()
    assert "has no FastDB decision SHA-256" in capsys.readouterr().err


@pytest.mark.parametrize(
    ("receipt_name", "mutate"),
    [
        ("abi-x86_64-unknown-linux-gnu-3.11.json",
         lambda p: p["artifacts"][1].update(sha256=_digest("0"))),
        ("abi-x86_64-unknown-linux-gnu-3.11.json",
         lambda p: p["row"].update(python="3.12")),
        ("abi-x86_64-pc-windows-msvc-3.14t.json",
         lambda p: p["wheel_abi"].update(abi="cp314")),
        ("abi-x86_64-unknown-linux-gnu-3.10.json",
         lambda p: p["fastdb"].update(filename="fastdb4py-0.2.1-cp310-cp310-unheard-of.whl")),
        ("abi-x86_64-unknown-linux-gnu-3.10.json",
         lambda p: p.update(source_commit_sha=OTHER_SHA)),
        ("abi-x86_64-unknown-linux-gnu-3.12.json",
         lambda p: p.update(status="failed")),
        ("abi-x86_64-unknown-linux-gnu-3.12.json",
         lambda p: p["cleanup"].update(processes_exited=False)),
        ("abi-aarch64-apple-darwin-3.12.json",
         lambda p: p.update(borrowed_inputs_invalidated=0)),
        ("abi-x86_64-apple-darwin-3.12.json",
         lambda p: p["checks"][0].update(transport="relay")),
        ("standard-user-x86_64-pc-windows-msvc.json",
         lambda p: p["identity"].update(administrator=True)),
        ("standard-user-x86_64-pc-windows-msvc.json.wrapper.json",
         lambda p: p["cleanup"].update(account_removed=False)),
        ("standard-user-aarch64-pc-windows-msvc.json",
         lambda p: p["identity"].update(administrator=True)),
        ("standard-user-aarch64-pc-windows-msvc.json.wrapper.json",
         lambda p: p["cleanup"].update(account_removed=False)),
        ("abi-aarch64-pc-windows-msvc-3.11.json",
         lambda p: p["row"].update(python="3.10")),
        ("abi-x86_64-pc-windows-msvc-3.10.json", lambda p: p.pop("base_install")),
        ("abi-aarch64-apple-darwin-3.12.json", lambda p: p["base_install"].update(optional_modules_loaded=True)),
        ("abi-x86_64-unknown-linux-gnu-3.12.json", lambda p: p["base_install"].update(optional_dependencies_present=True)),
        ("sdist-proof.json", lambda p: p["lifecycle"]["base_install"].update(transports=["thread"])),
        ("sdist-proof.json", lambda p: p.update(standalone_import="failed")),
        ("sdist-proof.json", lambda p: p["lifecycle"].update(status="failed")),
        ("sdist-proof.json", lambda p: p["lifecycle"]["cleanup"].update(processes_exited=False)),
        ("sdist-proof.json", lambda p: p["lifecycle"]["artifacts"][2].update(sha256=_digest("0"))),
        ("sdist-proof.json", lambda p: p["elf_dynamic"].update(runpath="/tmp/sdk/lib")),
        ("sdist-proof.json", lambda p: p["sdist"].update(sha256=_digest("0"))),
    ],
)
def test_candidate_receipt_deviations_fail_closed(
    rc, tmp_path: Path, receipt_name: str, mutate
) -> None:
    builder = CandidateBuilder()
    payload = json.loads(builder.members[receipt_name])
    mutate(payload)
    builder._rewrite_json(receipt_name, payload)
    code, plan = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1
    assert not plan.exists()


@pytest.mark.parametrize("name,mutate,error", [
    ("abi-aarch64-pc-windows-msvc-3.12.json",
     lambda p: p["native_architecture"].update(python_platform="win-amd64"), "native win-arm64 Python"),
    ("abi-x86_64-pc-windows-msvc-3.12.json",
     lambda p: p["native_architecture"]["pe_machines"].pop(p["artifacts"][0]["name"]), "lacks native PE evidence"),
    ("standard-user-aarch64-pc-windows-msvc.json",
     lambda p: p["native_architecture"]["pe_machines"].update({"wrong.dll": 0x8664}), "PE machines"),
    ("abi-x86_64-unknown-linux-gnu-3.12.json",
     lambda p: p["checks"][1].update(observed_mode="ipc"), "observed_mode"),
    ("abi-x86_64-unknown-linux-gnu-3.12.json",
     lambda p: p["checks"][0].update(held_view_invalidated=False), "did not invalidate held views"),
    ("standard-user-aarch64-pc-windows-msvc.json",
     lambda p: p["cleanup"]["errors"].append("unexpected exit"), "cleanup errors"),
    ("standard-user-aarch64-pc-windows-msvc.json.wrapper.json",
     lambda p: p["errors"].append("unexpected exit"), "wrapper errors"),
    ("standard-user-aarch64-pc-windows-msvc.json.wrapper.json",
     lambda p: p.update(helper_receipt="standard-user-x86_64-pc-windows-msvc.json"), "helper_receipt"),
    ("standard-user-aarch64-pc-windows-msvc.json.wrapper.json",
     lambda p: p.update(source_commit_sha=OTHER_SHA), "does not bind source sha"),
    ("sdist-proof.json", lambda p: p["sdk"].update(version="0.0.0"), "Core SDK source/version mismatch"),
    ("sdist-proof.json", lambda p: p["sdk"].update(source_sha=OTHER_SHA), "Core SDK source/version mismatch"),
    ("sdist-proof.json", lambda p: p.update(link_mode="source"), "link_mode"),
    ("sdist-proof.json", lambda p: p.update(bundled_fastdb_libs=[]), "bundled FastDB runtime dependency"),
    ("sdist-proof.json", lambda p: p["elf_dynamic"].update(runpath="$ORIGIN/libs:/tmp/sdk/lib"),
     "runtime search paths"),
    ("fastdb-sdist.json", lambda p: p.update(filename="fastdb4py-0.0.0.tar.gz"),
     "does not bind the retained FastDB sdist"),
])
def test_manifest_reports_the_failing_proof_field(rc, tmp_path, capsys, name, mutate, error):
    builder = CandidateBuilder()
    payload = json.loads(builder.members[name])
    mutate(payload)
    builder._rewrite_json(name, payload)
    code, output = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1 and not output.exists()
    assert error in capsys.readouterr().err


def test_provisioning_receipt_must_derive_from_the_retained_source(rc, tmp_path, capsys):
    builder = CandidateBuilder()
    name = "fastdb-aarch64-unknown-linux-gnu.json"
    receipt = json.loads(builder.members[name])
    receipt["built_wheel"]["derived_from_sdist_sha256"] = _digest("0")
    builder._rewrite_json(name, receipt)
    code, plan = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1 and not plan.exists()
    assert "built-wheel derivation" in capsys.readouterr().err


@pytest.mark.parametrize("receipt_name,mutate", [
    ("abi-x86_64-unknown-linux-gnu-3.12.json",
     lambda p: p["artifacts"][1].update(version="0.5.9")),
    ("abi-x86_64-unknown-linux-gnu-3.12.json",
     lambda p: p.update(conduit_version="c4 0.1.9")),
    ("abi-x86_64-unknown-linux-gnu-3.12.json",
     lambda p: p["checks"][0]["versions"].update({"c-two": "0.5.9"})),
    ("abi-x86_64-unknown-linux-gnu-3.12.json",
     lambda p: p.update(conduit_version="c3 0.1.0-rc.1")),
    (f"standard-user-{WINDOWS_ARM64_TARGET}.json", lambda p: p.pop("conduit_version")),
    ("sdist-inspect.json",
     lambda p: p["project"].update(version="0.5.9")),
    ("sdist-proof.json",
     lambda p: p["lifecycle"].update(conduit_version="c4 0.1.9")),
    ("sdist-proof.json",
     lambda p: p["lifecycle"]["artifacts"][0].update(version="0.5.9")),
])
def test_manifest_rejects_receipt_version_mismatches(
    rc, tmp_path: Path, receipt_name: str, mutate,
) -> None:
    builder = CandidateBuilder()
    payload = json.loads(builder.members[receipt_name])
    mutate(payload)
    builder._rewrite_json(receipt_name, payload)
    code, plan = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1
    assert not plan.exists()


def test_sdist_proof_rejects_unnormalized_isolated_wheel_filename_spelling(
    rc, tmp_path: Path, capsys,
) -> None:
    builder = CandidateBuilder(c_two_version="0.13.0rc1", c3_version="0.9.0-rc.1")
    unnormalized = "c_two-0.13.0RC01-cp312-cp312-manylinux_2_39_x86_64.whl"
    proof = json.loads(builder.members["sdist-proof.json"])
    proof["isolated_wheel"]["name"] = unnormalized
    proof["lifecycle"]["artifacts"][0]["name"] = unnormalized
    builder._rewrite_json("sdist-proof.json", proof)
    code, plan_path = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1
    assert not plan_path.exists()
    assert "isolated_wheel" in capsys.readouterr().err


def test_manifest_rejects_java_smoke_for_different_jar(rc, tmp_path, capsys):
    builder = CandidateBuilder()
    name = "java-smoke-linux-x86_64.json"
    receipt = json.loads(builder.members[name])
    receipt["jar_sha256"] = "f" * 64
    builder._rewrite_json(name, receipt)
    status, output = seal_candidate(rc, tmp_path / "candidate", builder)
    assert status == 1 and not output.exists()
    assert f"{name} does not bind the retained main JAR" in capsys.readouterr().err


@pytest.mark.parametrize("mutation", ["renamed-fastdb-receipt", "wrong-fastdb-platform", "wrong-fastdb-abi"])
def test_manifest_rejects_wrong_fastdb_proof_rows(rc, tmp_path, capsys, mutation):
    builder = CandidateBuilder()
    target = WINDOWS_ARM64_TARGET
    if mutation == "renamed-fastdb-receipt":
        name = f"fastdb-{target}.json"
        decision = json.loads(builder.members[name])
        builder.drop_member(name)
        builder._record_receipt("fastdb-unrelated-target.json", decision)
    else:
        builder.drop_member(_fastdb_wheel_name(target, "3.12"))
        replacement = (_fastdb_wheel_name(WINDOWS_TARGET, "3.12").replace("-cp312", "-1-cp312", 1)
                       if mutation == "wrong-fastdb-platform" else _fastdb_wheel_name(target, "3.11"))
        entry = builder._put(replacement, b"incorrect FastDB proof row")
        builder.fastdb_proof.append(entry)
        # Keep provenance and receipt identities consistent so the row's
        # platform/ABI check, rather than a missing hash binding, rejects it.
        listing = json.loads(builder.members["rc-fastdb-public.json"])
        listing["files"].append({"filename": replacement, "sha256": entry["sha256"],
                                 "packagetype": "bdist_wheel"})
        builder._rewrite_json("rc-fastdb-public.json", listing)
        receipt_name = f"fastdb-{target}.json"
        decision = json.loads(builder.members[receipt_name])
        decision.update(filename=replacement, sha256=entry["sha256"])
        builder._rewrite_json(receipt_name, decision)
    code, manifest = seal_candidate(rc, tmp_path / "candidate", builder)
    assert code == 1 and not manifest.exists()
    assert ("provisioning receipts must be exactly" if mutation == "renamed-fastdb-receipt"
            else "does not support the cp312 target") in capsys.readouterr().err


def test_manifest_validates_independent_fastdb_core_and_java_versions(rc, tmp_path, capsys):
    builder = CandidateBuilder()
    proof = json.loads(builder.members["sdist-proof.json"])
    proof["sdk"]["version"] = "8.1.0"
    builder._rewrite_json("sdist-proof.json", proof)
    for name in ("java-inspect.json", *(f"java-smoke-{p}.json" for p in rc.JAVA_NATIVE_LIBRARIES)):
        receipt = json.loads(builder.members[name])
        receipt["fastdb_version"] = "9.2.0"
        builder._rewrite_json(name, receipt)

    def sealed_manifest(root: Path, *, core: str, java: str) -> tuple[int, Path]:
        orig = builder.manifest
        def patched():
            data = orig()
            data["meta"]["fastdb_core_version"] = core
            data["meta"]["fastdb_java_version"] = java
            return data
        builder.manifest = patched
        try:
            return seal_candidate(rc, root, builder)
        finally:
            builder.manifest = orig

    code, output = sealed_manifest(tmp_path / "ok", core="8.1.0", java="9.2.0")
    assert code == 0 and output.is_file()
    code, output = sealed_manifest(tmp_path / "bad-core", core="0.4.1", java="9.2.0")
    assert code == 1 and not output.exists()
    assert "Core SDK source/version mismatch" in capsys.readouterr().err
    code, output = sealed_manifest(tmp_path / "bad-java", core="8.1.0", java="0.4.1")
    assert code == 1 and not output.exists()
    assert "does not bind the passing Java and FastDB versions" in capsys.readouterr().err
