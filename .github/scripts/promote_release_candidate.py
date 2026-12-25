"""Prepare a read-only promotion of exact, verified Release Candidate bytes.

Only explicit successful canonical-main candidates qualify. Source Validation
is selected by matching Git trees and checking the latest required jobs and
attempt-bound artifacts. Candidate API digests, manifests, receipts and remote
publication state are verified before staging; publication belongs to the
calling workflow's publish job.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import stat
import sys
import urllib.error
import urllib.request
import zipfile
from collections.abc import Iterable
from pathlib import Path
from typing import Any

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from safe_zip import CandidateError, checked_relative_path, sha256_bytes, zip_inventory  # noqa: E402
from source_evidence import GitHubApi, PromotionError, find_source_evidence  # noqa: E402
import release_candidate as rc_helper  # noqa: E402
import maven_publish  # noqa: E402
from packaging.utils import InvalidWheelFilename, parse_wheel_filename  # noqa: E402

EXPECT_REPOSITORY = "world-in-progress/c-two"
EXPECT_REF = "refs/heads/main"
CANDIDATE_WORKFLOW_FILE = "release-candidate.yml"
CANDIDATE_WORKFLOW_NAME = "Release Candidate"
CANDIDATE_EVENT = "workflow_dispatch"
MANIFEST_SCHEMA = "c-two.release-candidate.v1"
MANIFEST_NAME = "rc-manifest.json"
CONTEXT_SCHEMA = "c-two.release-candidate.context.v2"
PLAN_SCHEMA = "c-two.release-promotion-plan.v1"
PYPI_HOST = "https://pypi.org"

CLI_TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
)
CONDUIT_TARGETS = CLI_TARGETS
WINDOWS_TARGETS = ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")
EXPECTED_CLI_NAMES = tuple(
    f"c3-{target}{'.exe' if target in WINDOWS_TARGETS else ''}" for target in CLI_TARGETS
)
EXPECTED_CONDUIT_NAMES = tuple(
    f"c4-{target}{'.exe' if target in WINDOWS_TARGETS else ''}" for target in CONDUIT_TARGETS
)
EXPECTED_PYTHONS = ("3.10", "3.11", "3.12", "3.13", "3.14", "3.14t")
# Advertised row -> exact tag pair. A free-threaded 3.14t wheel is
# interpreter cp314 with ABI cp314t (c_two-...-cp314-cp314t-<plat>.whl); it
# must never be confused with the GIL build's cp314-cp314 pair.
PYTHON_ABI_PAIRS = {
    "3.10": ("cp310", "cp310"),
    "3.11": ("cp311", "cp311"),
    "3.12": ("cp312", "cp312"),
    "3.13": ("cp313", "cp313"),
    "3.14": ("cp314", "cp314"),
    "3.14t": ("cp314", "cp314t"),
}
EXPECTED_ABI_ROWS = {(target, python) for target in CLI_TARGETS for python in EXPECTED_PYTHONS
                     if rc_helper.target_supports_python(target, python)}
EXPECTED_RECEIPT_PREFIX_COUNTS = {
    "java-inspect": 1,
    "java-smoke-": 3,
    "rc-context": 1,
    "rc-fastdb-public": 1,
    "fastdb-": 7,
    "smoke-": 6,
    "abi-": 35,
    "standard-user-": 4,
    "sdist-": 2,
}
# Installers are retained by the candidate under their canonical release
# asset names; the promotion publishes those exact bytes under the same names.
EXPECTED_C3_INSTALLER_NAMES = ("c3-installer.sh", "c3-installer.ps1")
EXPECTED_C4_INSTALLER_NAMES = ("c4-installer.sh", "c4-installer.ps1")
EXPECTED_INSTALLER_NAMES = (*EXPECTED_C3_INSTALLER_NAMES, *EXPECTED_C4_INSTALLER_NAMES)
FASTDB_LICENSE_ASSETS = ("fastdb-LICENSE", "fastdb-THIRD_PARTY_NOTICES.txt")
FASTDB_CORE_VERSION = "0.4.1"
FASTDB_SOURCE_REV = "9323e79a5cc7cc2baa5c5306597d5d5f0f2f9057"
SMOKE_SCHEMA = "c-two.installed-wheel-smoke.v1"
STANDARD_USER_WRAPPER_SCHEMA = "c-two.standard-user-wrapper.v1"
SDIST_INSPECT_SCHEMA = "c-two.release-candidate.sdist-inspection.v1"
SDIST_PROOF_SCHEMA = "c-two.release-candidate.sdist-proof.v1"
TAG_PREFIX = "c3-v"
CONDUIT_TAG_PREFIX = "c4-v"
SHA_PATTERN = re.compile(r"^[0-9a-f]{40}$")


def _sidecar_name(name: str) -> str:
    return f"{name}.sha256"


def _load_json_file(path: Path) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8-sig"))
    except (OSError, UnicodeError, json.JSONDecodeError) as error:
        raise PromotionError(f"invalid JSON {path.name}: {error}") from error


def _require(condition: object, message: str) -> None:
    if not condition:
        raise PromotionError(message)


def validate_gate_run(
    api: GitHubApi, run: dict[str, Any], workflow_file: str, workflow_name: str,
    source_sha: str, allowed_events: tuple[str, ...],
) -> None:
    """Fail closed unless this run is a canonical-main gate run for the exact SHA."""
    run_id = run.get("id")
    _require(run.get("name") == workflow_name,
             f"{workflow_name} run {run_id} has unexpected name {run.get('name')!r}")
    _require(run.get("event") in allowed_events,
             f"{workflow_name} run {run_id} event {run.get('event')!r} is not one of "
             f"{list(allowed_events)}")
    _require(run.get("head_branch") == "main" and run.get("head_sha") == source_sha,
             f"{workflow_name} run {run_id} provenance mismatch")
    _require(str(run.get("path", "")).split("@", 1)[0] == f".github/workflows/{workflow_file}",
             f"{workflow_name} run {run_id} workflow path mismatch")
    _require(run.get("repository", {}).get("full_name") == api.repository
             and run.get("head_repository", {}).get("full_name") == api.repository,
             f"{workflow_name} run {run_id} repository mismatch")


def require_gate_success(workflow_name: str, run: dict[str, Any]) -> None:
    """A gate must have completed successfully; a pending gate is an explicit failure."""
    run_id = run.get("id")
    status = run.get("status")
    _require(status == "completed",
             f"{workflow_name} run {run_id} is still {status!r}; the gate is incomplete — "
             "promotion never reports success while a gate is pending; rerun it after the "
             "run finishes")
    _require(run.get("conclusion") == "success",
             f"{workflow_name} run {run_id} conclusion {run.get('conclusion')!r} is not success")


def require_passed_jobs(api: GitHubApi, run_id: int, names: set[str]) -> None:
    jobs = api.run_jobs(run_id)
    for name in names:
        matches = [job for job in jobs if job.get("name") == name]
        _require(len(matches) == 1 and matches[0].get("status") == "completed"
                 and matches[0].get("conclusion") == "success",
                 f"run {run_id} required job {name!r} did not complete successfully")


def download_and_extract_artifact(
    api: GitHubApi, artifact: dict[str, Any], destination: Path,
    seen_members: dict[str, tuple[str, str]],
) -> None:
    """Download one artifact ZIP, verify its API digest, and safely extract it flat.

    The candidate pipeline's merged flat tree can legitimately contain the
    same file in two artifacts (the published FastDB sdist retained by the
    context job alongside a receipt's decision copy). A repeated member name
    is accepted only when its SHA-256 is identical; divergent bytes stay a
    fail-closed condition.
    """
    name = artifact.get("name")
    artifact_id = artifact.get("id")
    _require(isinstance(name, str) and isinstance(artifact_id, int), f"malformed artifact entry: {artifact!r}")
    _require(not artifact.get("expired"), f"artifact {name} has expired; rerun the candidate gates")
    digest = artifact.get("digest")
    _require(
        isinstance(digest, str) and digest.startswith("sha256:"),
        f"artifact {name} lacks an API SHA-256 digest",
    )
    status, blob = api.get_bytes(f"/repos/{api.repository}/actions/artifacts/{artifact_id}/zip")
    if status != 200:
        raise PromotionError(
            f"artifact {name} download returned HTTP {status}; expired artifacts fail closed"
        )
    actual = sha256_bytes(blob)
    _require(
        actual == digest[len("sha256:"):],
        f"artifact {name} API digest mismatch: api {digest}, actual sha256:{actual}",
    )
    archive_path = destination / f"artifact-{artifact_id}.zip"
    destination.mkdir(parents=True, exist_ok=True)
    archive_path.write_bytes(blob)
    try:
        records = zip_inventory(archive_path, label=name)
    except CandidateError as error:
        raise PromotionError(f"artifact {name} failed safe-ZIP validation: {error}") from error
    by_relative = {record["path"]: record for record in records}
    with zipfile.ZipFile(archive_path) as archive:
        for info in archive.infolist():
            if info.is_dir():
                continue
            relative = checked_relative_path(info.filename)
            _require("/" not in relative,
                     f"candidate artifact {name} contains a non-flat member {relative!r}")
            record = by_relative[relative]
            member_mode = (info.external_attr >> 16) & 0xFFFF
            _require(
                not member_mode or not stat.S_ISLNK(member_mode),
                f"artifact {name} contains symbolic-link member {info.filename!r}",
            )
            previous = seen_members.get(relative)
            if previous is not None:
                owner, previous_digest = previous
                _require(
                    previous_digest == record["sha256"],
                    f"candidate member {relative!r} appears in both {owner} and {name} "
                    "with different bytes",
                )
                continue
            seen_members[relative] = (name, record["sha256"])
            target = destination / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(info) as source, target.open("wb") as sink:
                for chunk in iter(lambda: source.read(1 << 20), b""):
                    sink.write(chunk)
            _require(
                rc_helper.sha256_file(target) == record["sha256"] and target.stat().st_size == record["bytes"],
                f"extracted member {relative} does not match its verified inventory record",
            )
    archive_path.unlink()


def verify_sidecars(extraction: Path) -> list[Path]:
    files = sorted(
        path for path in extraction.rglob("*")
        if path.is_file() and not path.name.endswith(".sha256")
    )
    _require(files, "candidate extraction is empty")
    code = rc_helper.command_verify(argparse.Namespace(files=[str(path) for path in files]))
    _require(code == 0, "candidate sidecar verification failed")
    return files


def python_abi_pair(python: str) -> tuple[str, str]:
    """Map an advertised CPython row (``3.14``, ``3.14t``) to its exact tag pair."""
    value = str(python).strip().lower()
    if not re.fullmatch(r"3\.\d{2}t?", value):
        raise PromotionError(f"unsupported advertised Python row: {python!r}")
    interpreter = "cp" + value.removesuffix("t").replace(".", "")
    return interpreter, interpreter + ("t" if value.endswith("t") else "")


def wheel_platform_matches_target(platform: str, target: str) -> bool:
    """Match a wheel platform's compatibility to a candidate target."""
    if target == "x86_64-pc-windows-msvc":
        return platform == "win_amd64"
    if target == "aarch64-pc-windows-msvc":
        return platform == "win_arm64"
    architectures = {
        "x86_64-unknown-linux-gnu": ("linux", "x86_64"),
        "aarch64-unknown-linux-gnu": ("linux", "aarch64"),
        "x86_64-apple-darwin": ("macos", "x86_64"),
        "aarch64-apple-darwin": ("macos", "arm64"),
    }
    expected = architectures.get(target)
    if expected is None:
        return False
    system, architecture = expected
    prefix_ok = (
        platform.startswith(("linux_", "manylinux")) if system == "linux"
        else platform.startswith("macosx_")
    )
    return prefix_ok and (
        platform.endswith("_" + architecture)
        or (system == "macos" and platform.endswith("_universal2"))
    )


def verify_manifest_binding(
    manifest: dict[str, Any], extraction: Path, source_sha: str,
) -> dict[str, Any]:
    """Re-hash every candidate entry and enforce the source-bound inventory."""
    _require(manifest.get("schema") == MANIFEST_SCHEMA,
             f"rc-manifest schema {manifest.get('schema')!r} is not {MANIFEST_SCHEMA}")
    _require(manifest.get("source_commit_sha") == source_sha,
             f"rc-manifest source {manifest.get('source_commit_sha')!r} does not match {source_sha}")
    _require(manifest.get("event") == CANDIDATE_EVENT,
             f"rc-manifest event {manifest.get('event')!r} is not a {CANDIDATE_EVENT} candidate")
    _require(manifest.get("ref") == EXPECT_REF,
             f"rc-manifest ref {manifest.get('ref')!r} is not {EXPECT_REF}")
    meta = manifest.get("meta")
    _require(isinstance(meta, dict), "rc-manifest meta is missing")
    for key in ("c_two_version", "c3_version", "c4_version", "java_version", "fastdb_version",
                "fastdb_source_rev", "fastdb_sdist_sha256"):
        _require(isinstance(meta.get(key), str) and meta[key], f"rc-manifest meta.{key} is missing")
    _require(meta.get("fastdb_source_rev") == FASTDB_SOURCE_REV,
             "rc-manifest FastDB source differs from the verified source pair")
    _require(meta["fastdb_version"] == FASTDB_CORE_VERSION,
             "rc-manifest FastDB version differs from the pinned release")
    c_two_version, c3_version, c4_version = (meta[key] for key in ("c_two_version", "c3_version", "c4_version"))
    try:
        rc_helper.validate_c_two_version(c_two_version)
        rc_helper.validate_c3_version(c3_version)
        rc_helper.validate_c4_version(c4_version)
    except rc_helper.HelperError as error:
        raise PromotionError(str(error)) from error

    extracted = {}
    for path in extraction.rglob("*"):
        if path.is_file():
            _require(path.parent == extraction and path.name not in extracted,
                     f"candidate contains a non-flat or colliding member {path}")
            extracted[path.name] = path
    classified: dict[str, str] = {}

    def rehash(entries: Any, kind: str) -> list[dict[str, Any]]:
        _require(isinstance(entries, list), f"rc-manifest {kind} list is missing")
        for entry in entries:
            _require(isinstance(entry, dict), f"rc-manifest {kind} entry is not an object")
            name = entry.get("name")
            _require(isinstance(name, str), f"rc-manifest {kind} entry has no name")
            previous = classified.get(name)
            _require(previous is None, f"rc-manifest lists {name} under both {previous} and {kind}")
            classified[name] = kind
            path = extracted.get(name)
            _require(path is not None, f"rc-manifest {kind} entry {name} is absent from the artifacts")
            _require(path.stat().st_size == entry.get("bytes"),
                     f"rc-manifest {kind} entry {name} size differs from extracted bytes")
            _require(rc_helper.sha256_file(path) == entry.get("sha256"),
                     f"rc-manifest {kind} entry {name} SHA-256 differs from extracted bytes")
            sidecar = extracted.get(_sidecar_name(name))
            _require(sidecar is not None, f"missing sidecar for candidate file {name}")
        return entries

    cli = rehash(manifest.get("cli"), "cli")
    conduit = rehash(manifest.get("conduit"), "conduit")
    wheels = rehash(manifest.get("wheels"), "wheels")
    sdist = rehash(manifest.get("sdist"), "sdist")
    fastdb_proof = rehash(manifest.get("fastdb_proof"), "fastdb_proof")
    installers = rehash(manifest.get("installers"), "installers")
    receipts = rehash(manifest.get("receipts"), "receipts")
    java = rehash(manifest.get("java"), "java")
    try:
        java_receipts = {entry["name"]: _load_json_file(extraction / entry["name"])
                         for entry in receipts
                         if entry["name"].startswith(("java-inspect", "java-smoke-"))}
        rc_helper.verify_java_receipts(java, java_receipts, meta, source_sha)
    except rc_helper.HelperError as error:
        raise PromotionError(str(error)) from error

    _require({entry["name"] for entry in cli} == set(EXPECTED_CLI_NAMES),
             f"CLI inventory is not exactly {sorted(EXPECTED_CLI_NAMES)}: "
             f"{sorted(entry['name'] for entry in cli)}")
    _require({entry["name"] for entry in conduit} == set(EXPECTED_CONDUIT_NAMES),
             f"conduit inventory is not exactly {sorted(EXPECTED_CONDUIT_NAMES)}: "
             f"{sorted(entry['name'] for entry in conduit)}")
    wheel_names = [entry["name"] for entry in wheels]
    _require(len(wheel_names) == len(EXPECTED_ABI_ROWS)
             and len(set(wheel_names)) == len(EXPECTED_ABI_ROWS),
             f"expected {len(EXPECTED_ABI_ROWS)} unique wheels, found {len(wheel_names)} "
             f"({len(set(wheel_names))} unique)")
    wheel_prefix = f"c_two-{c_two_version}-"
    for name in wheel_names:
        _require(name.startswith(wheel_prefix) and name.endswith(".whl"),
                 f"wheel {name} does not match {wheel_prefix}*.whl")
    _require(len(sdist) == 1 and sdist[0]["name"] == f"c_two-{c_two_version}.tar.gz",
             f"sdist inventory must be exactly c_two-{c_two_version}.tar.gz: {sdist}")
    installer_names = {entry["name"] for entry in installers}
    if installer_names != set(EXPECTED_INSTALLER_NAMES):
        missing = sorted(set(EXPECTED_INSTALLER_NAMES) - installer_names)
        raise PromotionError(
            "candidate does not stage the canonical installer assets "
            f"{missing or sorted(installer_names)}; the Release Candidate context job must "
            "retain all c3 and c4 installers and include them in rc-manifest.json"
        )
    proof_names = {entry["name"] for entry in fastdb_proof}
    _require(len(proof_names) == 9,
             f"expected 9 FastDB proof artifacts, found {len(proof_names)}")
    for license_name in FASTDB_LICENSE_ASSETS:
        _require(license_name in proof_names,
                 f"FastDB upstream license evidence {license_name} is missing from the candidate")
    retained_sdists = [entry for entry in fastdb_proof
                       if entry["name"].startswith("fastdb4py-") and entry["name"].endswith(".tar.gz")]
    _require(len(retained_sdists) == 1,
             f"expected exactly one retained FastDB sdist, found "
             f"{[entry['name'] for entry in retained_sdists]}")

    counts = manifest.get("counts")
    _require(isinstance(counts, dict), "rc-manifest counts are missing")
    _require(counts.get("conduit") == len(conduit), "rc-manifest conduit artifact count mismatch")
    _require(counts.get("java") == len(java), "rc-manifest Java artifact count mismatch")
    _require(counts.get("receipts_by_prefix") == EXPECTED_RECEIPT_PREFIX_COUNTS,
             f"receipt prefix counts {counts.get('receipts_by_prefix')!r} do not match "
             f"{EXPECTED_RECEIPT_PREFIX_COUNTS}")
    actual_receipt_counts = {prefix: sum(entry["name"].startswith(prefix) for entry in receipts)
                             for prefix in EXPECTED_RECEIPT_PREFIX_COUNTS}
    _require(actual_receipt_counts == EXPECTED_RECEIPT_PREFIX_COUNTS,
             f"retained receipt prefix counts {actual_receipt_counts!r} do not match "
             f"{EXPECTED_RECEIPT_PREFIX_COUNTS}")

    unclassified = sorted(
        name for name in extracted
        if name != MANIFEST_NAME and not name.endswith(".sha256") and name not in classified
    )
    _require(not unclassified, f"unclassified candidate files: {unclassified}")

    context = _load_json_file(extraction / "rc-context.json")
    _require(isinstance(context, dict) and context.get("schema") == CONTEXT_SCHEMA,
             "rc-context.json schema mismatch")
    _require(context.get("source_commit_sha") == source_sha, "rc-context source SHA mismatch")
    _require(context.get("event") == CANDIDATE_EVENT,
             f"rc-context event {context.get('event')!r} is not a {CANDIDATE_EVENT} candidate")
    _require(context.get("ref") == EXPECT_REF,
             f"rc-context ref {context.get('ref')!r} is not {EXPECT_REF}")
    _require(context.get("c_two_version") == c_two_version, "rc-context c_two_version mismatch")
    _require(context.get("c3_version") == c3_version, "rc-context c3_version mismatch")
    _require(context.get("c4_version") == c4_version, "rc-context c4_version mismatch")
    _require(context.get("java_version") == meta["java_version"], "rc-context java_version mismatch")
    _require(context.get("fastdb_version") == meta["fastdb_version"],
             "rc-context fastdb_version mismatch")
    _require(context.get("fastdb_source_rev") == meta["fastdb_source_rev"],
             "rc-context fastdb_source_rev mismatch")
    _require(context.get("pull_request_head_sha") is None,
             "rc-context records a pull_request_head_sha; only main dispatch candidates "
             "are promotable")
    versions = {"c_two_version": c_two_version, "c3_version": c3_version,
                "c4_version": c4_version, "java_version": meta["java_version"],
                "fastdb_version": meta["fastdb_version"],
                "fastdb_source_rev": meta["fastdb_source_rev"]}
    return versions


def map_wheel_rows(
    wheel_names: Iterable[str], c_two_version: str,
) -> dict[tuple[str, str, str], str]:
    """Map each wheel filename to its exact ``(target, interpreter, abi)`` row.

    Shared by the verified-manifest inventory and the registry comparison: any
    name that is not exactly one advertised row of the version's
    35-row matrix — an invalid filename, wrong distribution or
    version, an ambiguous tag pair or platform, or a duplicate row — fails
    closed. Rows are keyed by the exact ``(interpreter, abi)`` tag pair so
    the GIL ``cp314-cp314`` and free-threaded ``cp314-cp314t`` builds stay
    distinct.
    """
    allowed_pairs = set(PYTHON_ABI_PAIRS.values())
    expected_rows = {(target, *PYTHON_ABI_PAIRS[python]) for target, python in EXPECTED_ABI_ROWS}
    by_row: dict[tuple[str, str, str], str] = {}
    for name in wheel_names:
        try:
            distribution, version, _, tags = parse_wheel_filename(name)
        except (InvalidWheelFilename, ValueError) as error:
            raise PromotionError(f"wheel {name} is not a valid wheel filename: {error}") from error
        _require(distribution.replace("_", "-").lower() == "c-two",
                 f"unexpected wheel distribution {name}")
        _require(str(version) == c_two_version,
                 f"wheel {name} version {version} is not {c_two_version}")
        pairs = {(tag.interpreter, tag.abi) for tag in tags} & allowed_pairs
        tag_pairs = sorted(f"{tag.interpreter}-{tag.abi}" for tag in tags)
        _require(len(pairs) == 1,
                 f"wheel {name} does not carry exactly one advertised ABI pair: {tag_pairs}")
        pair = pairs.pop()
        targets = {target for target in CLI_TARGETS
                   if any(wheel_platform_matches_target(tag.platform, target) for tag in tags)}
        _require(len(targets) == 1,
                 f"wheel {name} does not map to exactly one CLI target platform")
        key = (targets.pop(), *pair)
        _require(key in expected_rows,
                 f"wheel {name} is outside the expected platform/ABI matrix")
        _require(key not in by_row,
                 f"duplicate wheel row for {key[0]} {key[1]}-{key[2]}")
        by_row[key] = name
    return by_row


def verify_wheel_rows(wheels: list[dict[str, Any]], c_two_version: str) -> dict[str, str]:
    """Require 35 wheel rows: six ABIs per target except Windows ARM64's five."""
    by_row = map_wheel_rows((entry["name"] for entry in wheels), c_two_version)
    python_by_pair = {pair: python for python, pair in PYTHON_ABI_PAIRS.items()}
    coverage = EXPECTED_ABI_ROWS
    have = {(target, python_by_pair[(interpreter, abi)])
            for target, interpreter, abi in by_row}
    _require(have == coverage,
             f"wheel rows are not the exact 35-row matrix; missing {sorted(coverage - have)}, "
             f"unexpected {sorted(have - coverage)}")
    return {f"{target}/{python}": by_row[(target, *PYTHON_ABI_PAIRS[python])]
            for target, python in coverage}


def _receipt_artifact(receipt_name: str, artifacts: Any, predicate, label: str) -> dict[str, Any]:
    _require(isinstance(artifacts, list), f"receipt {receipt_name} has no artifact inventory")
    matches = [entry for entry in artifacts if isinstance(entry, dict) and predicate(entry)]
    _require(len(matches) == 1, f"receipt {receipt_name} does not bind exactly one {label}")
    return matches[0]


def _verify_lifecycle_cleanup(
    receipt_name: str,
    payload: dict[str, Any],
    *,
    expected_c_two_version: str | None = None,
) -> None:
    """Lifecycle receipts must prove orderly shutdown and full cleanup."""
    base = payload.get("base_install") or {}
    _require(base.get("status") == "passed"
             and base.get("transports") == ["thread", "ipc"]
             and base.get("optional_dependencies_present") is False
             and base.get("optional_modules_loaded") is False,
             f"receipt {receipt_name} does not prove a dependency-free base installation")
    checks = payload.get("checks")
    _require(isinstance(checks, list) and len(checks) == 2,
             f"receipt {receipt_name} does not record both consumer checks")
    transports = set()
    for check in checks:
        _require(isinstance(check, dict) and check.get("status") == "passed",
                 f"receipt {receipt_name} has a non-passing consumer check")
        transport = check.get("transport")
        transports.add(transport)
        _require(transport in ("direct", "relay"),
                 f"receipt {receipt_name} check transport {transport!r} is invalid")
        _require(check.get("observed_mode") == ("ipc" if transport == "direct" else "http"),
                 f"receipt {receipt_name} {transport} observed_mode is inconsistent")
        _require(check.get("held_view_invalidated") is True,
                 f"receipt {receipt_name} {transport} did not invalidate held views")
        if expected_c_two_version is not None:
            installed_versions = check.get("versions")
            actual_version = (
                installed_versions.get("c-two")
                if isinstance(installed_versions, dict)
                else None
            )
            _require(
                actual_version == expected_c_two_version,
                f"receipt {receipt_name} {transport} installed c-two version {actual_version!r} "
                f"does not match candidate version {expected_c_two_version!r}",
            )
    _require(transports == {"direct", "relay"},
             f"receipt {receipt_name} transports are not direct+relay")
    _require(payload.get("borrowed_inputs_invalidated") == 4,
             f"receipt {receipt_name} borrowed_inputs_invalidated "
             f"{payload.get('borrowed_inputs_invalidated')!r} is not 4")
    cleanup = payload.get("cleanup")
    _require(isinstance(cleanup, dict), f"receipt {receipt_name} has no cleanup record")
    for key in ("host_orderly_shutdown", "processes_exited", "temporary_directory_removed"):
        _require(cleanup.get(key) is True, f"receipt {receipt_name} cleanup.{key} is not true")
    _require(not cleanup.get("errors"), f"receipt {receipt_name} cleanup errors {cleanup.get('errors')!r}")


def _validate_fastdb_decision(receipt_name: str, decision: Any, context: dict[str, Any]) -> None:
    """Bind one receipt's FastDB decision to the verified published metadata."""
    _require(isinstance(decision, dict) and "sha256" in decision and "mode" in decision,
             f"receipt {receipt_name} has no FastDB decision")
    mode = decision["mode"]
    listing = context["fastdb_listing"]
    retained_sdist = context["retained_fastdb_sdist"]
    if mode == "wheel":
        _require(listing.get(decision.get("filename")) == decision.get("sha256"),
                 f"receipt {receipt_name} fastdb wheel {decision.get('filename')} is not the "
                 "verified published file from rc-fastdb-public.json")
    elif mode == "sdist":
        _require(retained_sdist["sha256"] == decision.get("sha256"),
                 f"receipt {receipt_name} fastdb sdist sha256 does not match the single "
                 "retained verified sdist")
        built = decision.get("built_wheel")
        _require(isinstance(built, dict) and "name" in built and "sha256" in built,
                 f"receipt {receipt_name} sdist decision has no built_wheel")
        _require(built.get("derived_from_sdist_sha256") == decision.get("sha256"),
                 f"receipt {receipt_name} built-wheel derivation does not match its own sdist sha256")
    else:
        raise PromotionError(f"receipt {receipt_name} fastdb decision has no wheel/sdist mode")


def _verify_windows_architecture(receipt_name: str, payload: dict[str, Any], python_platform: str) -> None:
    facts = payload.get("native_architecture", {})
    _require(facts.get("python_platform") == python_platform,
             f"{receipt_name} did not use native {python_platform} Python")
    expected = {"win-amd64": 0x8664, "win-arm64": 0xAA64}[python_platform]
    machines = facts.get("pe_machines")
    _require(isinstance(machines, dict) and machines and set(machines.values()) == {expected},
             f"{receipt_name} PE machines do not match {python_platform}")
    for artifact in payload["artifacts"]:
        name = artifact["name"]
        _require(any(member == name or member.startswith(name + "/") for member in machines),
                 f"{receipt_name} lacks native PE evidence for {name}")


def _bind_conduit_artifact(
    receipt_name: str, payload: dict[str, Any], manifest: dict[str, Any], conduit_name: str,
) -> None:
    conduit = _receipt_artifact(
        receipt_name, payload.get("artifacts"),
        lambda entry: str(entry.get("name", "")).startswith("c4-"), "c4 executable")
    _require(conduit.get("name") == conduit_name,
             f"receipt {receipt_name} conduit artifact {conduit.get('name')!r} is not {conduit_name}")
    inventory = {entry["name"]: entry["sha256"] for entry in manifest["conduit"]}
    _require(conduit_name in inventory and inventory[conduit_name] == conduit.get("sha256"),
             f"receipt {receipt_name} conduit bytes do not match the retained {conduit_name}")
    expected_version = f"c4 {manifest['meta']['c4_version']}"
    _require(payload.get("conduit_version") == expected_version,
             f"receipt {receipt_name} conduit_version {payload.get('conduit_version')!r} "
             f"does not match {expected_version!r}")
    if conduit_name.endswith("-pc-windows-msvc.exe"):
        _verify_windows_architecture(receipt_name, payload,
                                     "win-arm64" if "aarch64" in conduit_name else "win-amd64")


def _bind_smoke_artifacts(
    receipt_name: str, payload: dict[str, Any], manifest: dict[str, Any],
    context: dict[str, Any], *, conduit_name: str, wheel_name: str | None,
    decision: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Bind a lifecycle receipt's wheel/conduit/FastDB artifact entries to retained bytes.

    ABI-row receipts (and the sdist proof) carry an explicit FastDB decision;
    plain smoke receipts record only the consumed artifact entry, which must
    be one of the retained FastDB proof wheels.
    """
    artifacts = payload.get("artifacts")
    ctwo = _receipt_artifact(
        receipt_name, artifacts,
        lambda entry: entry.get("distribution") == "c-two", "c-two wheel")
    fastdb = _receipt_artifact(
        receipt_name, artifacts,
        lambda entry: entry.get("distribution") == "fastdb4py", "fastdb4py wheel")
    wheels_by_identity = {(entry["name"], entry["sha256"]): entry for entry in manifest["wheels"]}
    identity = (ctwo.get("name"), ctwo.get("sha256"))
    _require(identity in wheels_by_identity,
             f"receipt {receipt_name} c-two wheel {identity[0]} is not a retained wheel "
             "with those bytes")
    expected_c_two_version = manifest["meta"]["c_two_version"]
    _require(ctwo.get("version") == expected_c_two_version,
             f"receipt {receipt_name} c-two wheel metadata version {ctwo.get('version')!r} "
             f"does not match candidate version {expected_c_two_version!r}")
    if wheel_name is not None:
        _require(ctwo.get("name") == wheel_name,
                 f"receipt {receipt_name} consumed wheel {ctwo.get('name')!r}, expected {wheel_name}")
    _bind_conduit_artifact(receipt_name, payload, manifest, conduit_name)
    if decision is not None:
        _validate_fastdb_decision(receipt_name, decision, context)
        if decision["mode"] == "wheel":
            expected = (decision.get("filename"), decision.get("sha256"))
        else:
            built = decision["built_wheel"]
            expected = (built.get("name"), built.get("sha256"))
        _require((fastdb.get("name"), fastdb.get("sha256")) == expected,
                 f"receipt {receipt_name} consumed fastdb wheel differs from its decision")
    else:
        proof_identities = {(entry["name"], entry["sha256"]) for entry in manifest["fastdb_proof"]}
        _require((fastdb.get("name"), fastdb.get("sha256")) in proof_identities,
                 f"receipt {receipt_name} consumed fastdb wheel {fastdb.get('name')} is not a "
                 "retained proof wheel with those bytes")
    return ctwo


def verify_candidate_receipts(
    extraction: Path, manifest: dict[str, Any], source_sha: str,
    wheel_by_row: dict[str, str],
) -> None:
    """Re-validate the receipts that bind the retained bytes to executed tests."""
    context: dict[str, Any] = {
        "fastdb_listing": {},
        "retained_fastdb_sdist": next(
            entry for entry in manifest["fastdb_proof"]
            if entry["name"].startswith("fastdb4py-") and entry["name"].endswith(".tar.gz")),
    }
    listing_payload = _load_json_file(extraction / "rc-fastdb-public.json")
    if isinstance(listing_payload, dict):
        context["fastdb_listing"] = {
            file["filename"]: file["sha256"]
            for file in listing_payload.get("files", [])
            if isinstance(file, dict) and "filename" in file and "sha256" in file
        }
    _require(context["fastdb_listing"], "rc-fastdb-public.json has no verified published listing")
    _require(
        context["fastdb_listing"].get(context["retained_fastdb_sdist"]["name"])
        == context["retained_fastdb_sdist"]["sha256"],
        "retained FastDB sdist does not match the verified published listing",
    )
    built_identities: set[tuple[str, str]] = set()
    proof_wheels = {entry["name"]: entry["sha256"] for entry in manifest["fastdb_proof"]
                    if entry["name"].endswith(".whl")}
    _require(len(proof_wheels) == len(CLI_TARGETS),
             "FastDB proof wheels must cover every CLI target exactly once on cp312")

    def load(name: str) -> dict[str, Any]:
        payload = _load_json_file(extraction / name)
        _require(isinstance(payload, dict), f"receipt {name} is not an object")
        return payload

    # Provisioning wheels and per-ABI wheels are separate builds. Bind each
    # retained provisioning wheel to its own source-checked decision receipt.
    for receipt_name in ("fastdb-sdist.json", *(f"fastdb-{target}.json" for target in CLI_TARGETS)):
        decision = load(receipt_name)
        _require(decision.get("schema") == "c-two.fastdb-release.resolution.v1"
                 and decision.get("project") == "fastdb4py"
                 and decision.get("version") == manifest["meta"]["fastdb_version"],
                 f"{receipt_name} provisioning identity mismatch")
        if receipt_name == "fastdb-sdist.json":
            _require(decision.get("mode") == "sdist" and
                     decision.get("sha256") == context["retained_fastdb_sdist"]["sha256"],
                     "source-only FastDB receipt does not bind the retained sdist")
        else:
            _validate_fastdb_decision(receipt_name, decision, context)
            if decision["mode"] == "sdist":
                built = decision["built_wheel"]
                built_identities.add((built["name"], built["sha256"]))
                name, digest = built["name"], built["sha256"]
            else:
                name, digest = decision["filename"], decision["sha256"]
            _require(name in proof_wheels and proof_wheels.pop(name) == digest,
                     f"FastDB proof wheel {name} is not a distinct retained wheel bound by {receipt_name}")
            try:
                distribution, version, _, tags = parse_wheel_filename(name)
            except InvalidWheelFilename as error:
                raise PromotionError(f"invalid FastDB proof wheel {name}: {error}") from error
            target = receipt_name.removeprefix("fastdb-").removesuffix(".json")
            _require(distribution == "fastdb4py" and str(version) == manifest["meta"]["fastdb_version"],
                     f"FastDB proof wheel {name} distribution/version mismatch")
            _require(any((tag.interpreter, tag.abi) == ("cp312", "cp312")
                         and wheel_platform_matches_target(tag.platform, target) for tag in tags),
                     f"FastDB proof wheel {name} does not support the cp312 target {target}")

    c_two_version = manifest["meta"]["c_two_version"]

    # 35 executed ABI rows: installed-wheel-smoke receipts bound to their row.
    rows: dict[tuple[str, str], str] = {}
    for path in sorted(extraction.glob("abi-*.json")):
        payload = load(path.name)
        _require(payload.get("schema") == SMOKE_SCHEMA,
                 f"receipt {path.name} schema {payload.get('schema')!r} is not {SMOKE_SCHEMA}")
        _require(payload.get("status") == "passed",
                 f"receipt {path.name} status {payload.get('status')!r} is not passed")
        _require(payload.get("source_commit_sha") == source_sha,
                 f"receipt {path.name} source_commit_sha is not the candidate source")
        row = payload.get("row")
        _require(isinstance(row, dict)
                 and row.get("target") in CLI_TARGETS and row.get("python") in EXPECTED_PYTHONS
                 and (row.get("target"), row.get("python")) in EXPECTED_ABI_ROWS,
                 f"receipt {path.name} row {row!r} is outside the expected matrix")
        key = (row["target"], row["python"])
        _require(key not in rows, f"duplicate ABI row receipt for {key[0]}/{key[1]}")
        rows[key] = path.name
        expected_pair = python_abi_pair(key[1])
        recorded_abi = payload.get("wheel_abi")
        _require(isinstance(recorded_abi, dict)
                 and (recorded_abi.get("interpreter"), recorded_abi.get("abi")) == expected_pair,
                 f"receipt {path.name} wheel_abi {recorded_abi!r} differs from row python "
                 f"{expected_pair[0]}-{expected_pair[1]}")
        _verify_lifecycle_cleanup(path.name, payload, expected_c_two_version=c_two_version)
        decision = payload.get("fastdb")
        ctwo = _bind_smoke_artifacts(
            path.name, payload, manifest, context,
            conduit_name=f"c4-{key[0]}{'.exe' if key[0] in WINDOWS_TARGETS else ''}",
            wheel_name=wheel_by_row[f"{key[0]}/{key[1]}"],
            decision=decision,
        )
        _, _, _, wheel_tags = parse_wheel_filename(ctwo["name"])
        _require(any((tag.interpreter, tag.abi) == expected_pair for tag in wheel_tags),
                 f"receipt {path.name} wheel does not carry the row's "
                 f"{expected_pair[0]}-{expected_pair[1]} tag")
        _require(any(wheel_platform_matches_target(tag.platform, key[0]) for tag in wheel_tags),
                 f"receipt {path.name} wheel platform does not match row target {key[0]}")
        if decision["mode"] == "sdist":
            built = decision["built_wheel"]
            built_identities.add((built["name"], built["sha256"]))
    expected_rows = EXPECTED_ABI_ROWS
    _require(set(rows) == expected_rows,
             f"ABI rows cover {len(rows)} of {len(expected_rows)}; missing "
             f"{sorted(expected_rows - set(rows))}")

    # 6 lifecycle smokes on the cp312 wheel of each target.
    for target in CLI_TARGETS:
        receipt_name = f"smoke-{target}.json"
        payload = load(receipt_name)
        _require(payload.get("schema") == SMOKE_SCHEMA, f"{receipt_name} schema mismatch")
        _require(payload.get("status") == "passed",
                 f"{receipt_name} status {payload.get('status')!r} is not passed")
        _require(payload.get("source_commit_sha") == source_sha,
                 f"{receipt_name} source_commit_sha is not the candidate source")
        _verify_lifecycle_cleanup(receipt_name, payload, expected_c_two_version=c_two_version)
        _bind_smoke_artifacts(
            receipt_name, payload, manifest, context,
            conduit_name=f"c4-{target}{'.exe' if target in WINDOWS_TARGETS else ''}",
            wheel_name=wheel_by_row[f"{target}/3.12"],
        )

    # Windows standard-user lifecycle/cleanup, ordinary + wrapper.
    for target in WINDOWS_TARGETS:
        receipt_name = f"standard-user-{target}.json"
        standard = load(receipt_name)
        _require(standard.get("schema") == SMOKE_SCHEMA, "standard-user receipt schema mismatch")
        _require(standard.get("status") == "passed",
                 f"standard-user receipt status {standard.get('status')!r} is not passed")
        _require(standard.get("source_commit_sha") == source_sha,
                 "standard-user receipt source_commit_sha is not the candidate source")
        identity = standard.get("identity")
        _require(isinstance(identity, dict) and identity.get("administrator") is False,
                 "standard-user receipt was not run by a non-administrator identity")
        _verify_lifecycle_cleanup(receipt_name, standard, expected_c_two_version=c_two_version)
        _bind_smoke_artifacts(
            receipt_name, standard, manifest, context,
            conduit_name=f"c4-{target}.exe",
            wheel_name=wheel_by_row[f"{target}/3.12"],
        )
        wrapper = load(receipt_name + ".wrapper.json")
        _require(wrapper.get("schema") == STANDARD_USER_WRAPPER_SCHEMA,
                 "standard-user wrapper schema mismatch")
        _require(wrapper.get("status") == "passed",
                 f"standard-user wrapper status {wrapper.get('status')!r} is not passed")
        _require(not wrapper.get("errors"), f"standard-user wrapper errors {wrapper.get('errors')!r}")
        wrapper_cleanup = wrapper.get("cleanup")
        _require(isinstance(wrapper_cleanup, dict), "standard-user wrapper has no cleanup record")
        for key in ("processes_exited", "workspace_removed", "account_removed"):
            _require(wrapper_cleanup.get(key) is True,
                     f"standard-user wrapper cleanup.{key} is not true")

    # sdist member-tree inspection plus the isolated repaired-wheel proof.
    sdist_entry = manifest["sdist"][0]
    inspect = load("sdist-inspect.json")
    _require(inspect.get("schema") == SDIST_INSPECT_SCHEMA, "sdist-inspect schema mismatch")
    _require(inspect.get("status") == "passed", "sdist-inspect status is not passed")
    _require(inspect.get("archive") == sdist_entry["name"], "sdist-inspect archive mismatch")
    _require(inspect.get("source_commit_sha") == source_sha,
             "sdist-inspect source_commit_sha is not the candidate source")
    inspect_project = inspect.get("project")
    _require(
        isinstance(inspect_project, dict)
        and isinstance(inspect_project.get("name"), str)
        and inspect_project["name"].replace("_", "-").lower() == "c-two"
        and inspect_project.get("version") == c_two_version,
        f"sdist-inspect project metadata {inspect_project!r} does not match c-two {c_two_version}",
    )
    proof = load("sdist-proof.json")
    _require(proof.get("schema") == SDIST_PROOF_SCHEMA, "sdist-proof schema mismatch")
    _require(proof.get("status") == "executed", "sdist-proof status is not executed")
    _require(proof.get("source_commit_sha") == source_sha,
             "sdist-proof source_commit_sha is not the candidate source")
    proven = proof.get("sdist")
    _require(isinstance(proven, dict) and proven.get("name") == sdist_entry["name"]
             and proven.get("sha256") == sdist_entry["sha256"],
             "sdist-proof does not bind the manifest sdist bytes")
    isolated = proof.get("isolated_wheel")
    _require(isinstance(isolated, dict) and isolated.get("name") and isolated.get("sha256"),
             "sdist-proof does not record the isolated repaired wheel")
    try:
        isolated_dist, isolated_version, _, _ = parse_wheel_filename(str(isolated["name"]))
    except (InvalidWheelFilename, ValueError) as error:
        raise PromotionError(
            f"sdist-proof isolated_wheel {isolated['name']!r} is not a valid wheel filename: {error}"
        ) from error
    _require(
        str(isolated["name"]).startswith(f"c_two-{c_two_version}-")
        and isolated_dist.replace("_", "-").lower() == "c-two"
        and str(isolated_version) == c_two_version,
        f"sdist-proof isolated_wheel {isolated['name']!r} does not match c-two {c_two_version}",
    )
    _require(proof.get("link_mode") == "system",
             "sdist-proof link_mode is not the packaged-consumer system mode")
    _require(proof.get("standalone_import") == "passed",
             "sdist-proof standalone import did not pass")
    lifecycle = proof.get("lifecycle")
    _require(isinstance(lifecycle, dict) and lifecycle.get("status") == "passed",
             "sdist-proof embedded lifecycle did not pass")
    _require(lifecycle.get("schema") == SMOKE_SCHEMA
             and lifecycle.get("source_commit_sha") == source_sha,
             "sdist-proof embedded lifecycle schema/source mismatch")
    _verify_lifecycle_cleanup("sdist-proof lifecycle", lifecycle, expected_c_two_version=c_two_version)
    artifacts = lifecycle.get("artifacts")
    derived = _receipt_artifact("sdist-proof", artifacts,
                               lambda entry: entry.get("distribution") == "c-two", "derived wheel")
    _require((derived.get("name"), derived.get("sha256")) == (isolated["name"], isolated["sha256"]),
             "sdist-proof lifecycle did not consume the recorded derived wheel")
    _require(derived.get("version") == c_two_version,
             f"sdist-proof derived wheel version {derived.get('version')!r} does not match "
             f"{c_two_version!r}")
    _bind_conduit_artifact("sdist-proof lifecycle", lifecycle, manifest, "c4-x86_64-unknown-linux-gnu")
    decision = proof.get("fastdb")
    _validate_fastdb_decision("sdist-proof.json", decision, context)
    fastdb = _receipt_artifact("sdist-proof", artifacts,
                              lambda entry: entry.get("distribution") == "fastdb4py", "FastDB wheel")
    _require(decision["mode"] == "wheel" and
             (fastdb.get("name"), fastdb.get("sha256")) == (decision["filename"], decision["sha256"]),
             "sdist-proof lifecycle FastDB bytes differ")
    sdk = proof.get("sdk") or {}
    _require(sdk.get("version") == FASTDB_CORE_VERSION
             and sdk.get("source_sha") == FASTDB_SOURCE_REV,
             "sdist-proof Core SDK source/version mismatch")
    bundled = proof.get("bundled_fastdb_libs")
    elf = proof.get("elf_dynamic") or {}
    runpath = elf.get("runpath")
    _require(isinstance(bundled, list) and bundled
             and any("libfastdb" in entry for entry in elf.get("needed", [])),
             "sdist-proof has no bundled FastDB runtime dependency")
    _require(isinstance(runpath, str) and runpath
             and all(part.startswith("$ORIGIN/") for part in runpath.split(":")),
             "sdist-proof runtime search paths are not wheel-relative")

    # Every retained FastDB wheel must be published or receipt-built.
    for entry in manifest["fastdb_proof"]:
        if not entry["name"].endswith(".whl"):
            continue
        published = context["fastdb_listing"].get(entry["name"]) == entry["sha256"]
        referenced = (entry["name"], entry["sha256"]) in built_identities
        _require(published or referenced,
                 f"retained FastDB wheel {entry['name']} is neither the verified published "
                 "file nor a receipt-built wheel")


def _stage_release_assets(
    extraction: Path, staging: Path, staged_root: Path, names: list[str],
) -> list[dict[str, Any]]:
    staging.mkdir(parents=True, exist_ok=True)
    assets: list[dict[str, Any]] = []
    for name in names:
        source = extraction / name
        _require(source.is_file(), f"missing staged file {name}")
        target = staging / name
        shutil.copyfile(source, target)
        assets.append({
            "name": name,
            "staged_path": target.relative_to(staged_root).as_posix(),
            "sha256": rc_helper.sha256_file(target),
            "bytes": target.stat().st_size,
        })
    return assets


def stage_github_release_assets(
    extraction: Path, manifest: dict[str, Any], staging: Path, staged_root: Path
) -> list[dict[str, Any]]:
    """Stage c3 binaries and their sidecars, installers, licenses and manifest."""
    names = [name for entry in manifest["cli"] for name in (entry["name"], _sidecar_name(entry["name"]))]
    return _stage_release_assets(extraction, staging, staged_root,
                                 [*names, *EXPECTED_C3_INSTALLER_NAMES, *FASTDB_LICENSE_ASSETS, MANIFEST_NAME])


def stage_conduit_release_assets(
    extraction: Path, manifest: dict[str, Any], staging: Path, staged_root: Path
) -> list[dict[str, Any]]:
    """Stage c4 binaries and their sidecars, installers and manifest."""
    names = [name for entry in manifest["conduit"] for name in (entry["name"], _sidecar_name(entry["name"]))]
    return _stage_release_assets(extraction, staging, staged_root,
                                 [*names, *EXPECTED_C4_INSTALLER_NAMES, MANIFEST_NAME])


def stage_pypi_files(
    extraction: Path, manifest: dict[str, Any], staging: Path, staged_root: Path
) -> list[dict[str, Any]]:
    """Stage only c_two wheels and the sdist; FastDB proof inputs are never staged."""
    staging.mkdir(parents=True, exist_ok=True)
    files: list[dict[str, Any]] = []
    for entry in [*manifest["wheels"], *manifest["sdist"]]:
        source = extraction / entry["name"]
        _require(source.is_file(), f"missing dist file {entry['name']}")
        _require(
            entry["name"].startswith("c_two-") and not entry["name"].startswith("fastdb4py-"),
            f"refusing to publish {entry['name']} as a C-Two package",
        )
        target = staging / entry["name"]
        target.write_bytes(source.read_bytes())
        files.append({"name": entry["name"], "staged_path": target.relative_to(staged_root).as_posix(),
                      "sha256": rc_helper.sha256_file(target), "bytes": target.stat().st_size})
    _require(len(files) == 36, f"expected 36 PyPI files, staged {len(files)}")
    return files


def resolve_tag_commit(api: GitHubApi, tag: str) -> str | None:
    status, reference = api.get_json(f"/repos/{api.repository}/git/ref/tags/{tag}")
    if status == 404:
        return None
    _require(isinstance(reference, dict), f"malformed tag reference for {tag}")
    obj = reference.get("object")
    _require(isinstance(obj, dict), f"tag {tag} reference has no object")
    if obj.get("type") == "commit":
        return obj.get("sha")
    if obj.get("type") == "tag":
        status, annotated = api.get_json(f"/repos/{api.repository}/git/tags/{obj.get('sha')}")
        _require(status == 200 and isinstance(annotated, dict), f"cannot resolve annotated tag {tag}")
        inner = annotated.get("object")
        _require(isinstance(inner, dict) and inner.get("type") == "commit",
                 f"annotated tag {tag} does not point at a commit")
        return inner.get("sha")
    raise PromotionError(f"tag {tag} points at unsupported object type {obj.get('type')!r}")


def github_release_state(
    api: GitHubApi,
    tag: str,
    title: str,
    source_sha: str,
    assets: list[dict[str, Any]],
    *,
    prerelease: bool = False,
    c3_version: str | None = None,
    tag_prefix: str = TAG_PREFIX,
) -> dict[str, Any]:
    """Classify each planned asset against the existing release; never clobber or move tags."""
    _require(tag_prefix in (TAG_PREFIX, CONDUIT_TAG_PREFIX), f"unknown release prefix {tag_prefix!r}")
    product = "c4" if tag_prefix == CONDUIT_TAG_PREFIX else "c3"
    validator = rc_helper.validate_c4_version if product == "c4" else rc_helper.validate_c3_version
    _require(tag.startswith(tag_prefix), f"release tag {tag!r} must start with {tag_prefix!r}")
    resolved_version = c3_version if c3_version is not None else tag.removeprefix(tag_prefix)
    _require(
        tag == f"{tag_prefix}{resolved_version}",
        f"release tag {tag!r} does not match {product} version {resolved_version!r}",
    )
    try:
        derived_prerelease = validator(resolved_version)
    except rc_helper.HelperError as error:
        raise PromotionError(str(error)) from error
    _require(
        derived_prerelease is prerelease,
        f"release channel prerelease={prerelease!r} conflicts with {product} version {resolved_version!r}",
    )
    tag_commit = resolve_tag_commit(api, tag)
    if tag_commit is not None and tag_commit != source_sha:
        raise PromotionError(
            f"tag {tag} already points at {tag_commit}, not the candidate source {source_sha}; "
            "refusing to move an existing tag"
        )
    status, release = api.get_json(f"/repos/{api.repository}/releases/tags/{tag}")
    release_exists = status == 200
    if release_exists:
        if tag_prefix == CONDUIT_TAG_PREFIX:
            _require(tag_commit == source_sha, f"release {tag} has no tag at the candidate source")
        _require(isinstance(release, dict), f"malformed release for {tag}")
        _require(release.get("name") == title,
                 f"existing release for {tag} is named {release.get('name')!r}, expected {title!r}")
        _require(
            release.get("draft") is False,
            f"existing release for {tag} is a draft (draft={release.get('draft')!r}); "
            "refusing to treat an unpublished draft as a release",
        )
        _require(
            release.get("prerelease") is prerelease,
            f"existing release for {tag} has prerelease={release.get('prerelease')!r}, "
            f"expected {prerelease!r}",
        )
        remote_assets = {
            asset.get("name"): asset
            for asset in release.get("assets", [])
            if isinstance(asset, dict)
        }
        planned_names = {asset["name"] for asset in assets}
        foreign = sorted(set(remote_assets) - planned_names)
        _require(not foreign, f"release {tag} carries foreign assets {foreign}; refusing to touch them")
        for asset in assets:
            remote = remote_assets.get(asset["name"])
            if remote is None:
                asset["disposition"] = "upload"
                continue
            status, blob = api.get_bytes(
                f"/repos/{api.repository}/releases/assets/{remote.get('id')}",
                accept="application/octet-stream",
            )
            _require(status == 200,
                     f"cannot download existing asset {asset['name']} for byte comparison")
            if sha256_bytes(blob) == asset["sha256"]:
                asset["disposition"] = "verified-existing"
            else:
                raise PromotionError(
                    f"release {tag} asset {asset['name']} already exists with different bytes; "
                    "refusing to clobber"
                )
    else:
        for asset in assets:
            asset["disposition"] = "upload"
    if tag_prefix == CONDUIT_TAG_PREFIX or prerelease or release_exists:
        make_latest = False
    else:
        latest_status, latest_release = api.get_json(f"/repos/{api.repository}/releases/latest")
        if latest_status == 404:
            make_latest = True
        else:
            _require(
                latest_status == 200 and isinstance(latest_release, dict),
                f"cannot query latest release for {api.repository}: HTTP {latest_status}",
            )
            latest_tag = latest_release.get("tag_name")
            _require(
                isinstance(latest_tag, str) and latest_tag.startswith(TAG_PREFIX),
                f"latest release tag {latest_tag!r} does not start with {TAG_PREFIX!r}",
            )
            latest_version = latest_tag.removeprefix(TAG_PREFIX)
            try:
                latest_is_prerelease = rc_helper.validate_c3_version(latest_version)
            except rc_helper.HelperError as error:
                raise PromotionError(
                    f"latest release tag {latest_tag!r} has invalid c3 version: {error}"
                ) from error
            _require(
                not latest_is_prerelease,
                f"latest release tag {latest_tag!r} is a pre-release version; "
                "refusing to compare Latest against a non-stable baseline",
            )
            make_latest = (
                rc_helper.c3_version_sort_key(resolved_version)
                >= rc_helper.c3_version_sort_key(latest_version)
            )
    to_upload = [asset["name"] for asset in assets if asset["disposition"] == "upload"]
    return {
        "tag": tag,
        "title": title,
        "prerelease": prerelease,
        "make_latest": make_latest,
        "tag_exists": tag_commit is not None,
        "tag_commit": tag_commit,
        "release_exists": release_exists,
        "action": "none" if release_exists and not to_upload else "upload",
        "assets": assets,
    }


def _pypi_version_listing(project: str, version: str) -> dict[str, str] | None:
    """Fetch the published filename -> sha256 listing for one version (None on 404)."""
    url = f"{PYPI_HOST}/pypi/{project}/{version}/json"
    request = urllib.request.Request(url, headers={"User-Agent": "c-two-release-promotion"})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise PromotionError(f"PyPI check for {project} {version} returned HTTP {error.code}") from error
    except (urllib.error.URLError, OSError, UnicodeError, json.JSONDecodeError) as error:
        raise PromotionError(f"PyPI check for {project} {version} failed: {error}") from error
    published: dict[str, str] = {}
    for entry in payload.get("urls", []):
        if isinstance(entry, dict) and isinstance(entry.get("filename"), str):
            digests = entry.get("digests")
            sha256 = digests.get("sha256") if isinstance(digests, dict) else None
            _require(
                isinstance(sha256, str) and re.fullmatch(r"[0-9a-f]{64}", sha256),
                f"PyPI file {entry['filename']} has no valid sha256 digest",
            )
            published[entry["filename"]] = sha256
    return published


def pypi_state(
    project: str, version: str, files: list[dict[str, Any]],
) -> dict[str, Any]:
    """Compare the staged dist files with the registry; only byte-equal files may be skipped."""
    try:
        prerelease = rc_helper.validate_c_two_version(version)
    except rc_helper.HelperError as error:
        raise PromotionError(str(error)) from error
    published = _pypi_version_listing(project, version)
    if published is None:
        for entry in files:
            entry["disposition"] = "upload"
        return {
            "project": project,
            "version": version,
            "prerelease": prerelease,
            "action": "upload",
            "files": files,
        }
    planned_names = {entry["name"] for entry in files}
    foreign = sorted(set(published) - planned_names)
    _require(not foreign,
             f"PyPI {project} {version} already publishes foreign files {foreign}")
    for entry in files:
        remote = published.get(entry["name"])
        if remote is None:
            entry["disposition"] = "upload"
        elif remote == entry["sha256"]:
            entry["disposition"] = "verified-existing"
        else:
            entry["disposition"] = "conflict"
    conflicts = [entry for entry in files if entry["disposition"] == "conflict"]
    if conflicts:
        # A published PyPI version is immutable: files the registry already
        # holds under different bytes can never be completed from this
        # candidate, so the collision always fails closed.
        first = conflicts[0]
        raise PromotionError(
            f"PyPI {project} {version} already publishes {first['name']} with different "
            f"bytes (pypi {published[first['name']]}, candidate {first['sha256']}); "
            "refusing to clobber"
        )
    to_upload = [entry["name"] for entry in files if entry["disposition"] == "upload"]
    return {
        "project": project,
        "version": version,
        "prerelease": prerelease,
        "action": "upload" if to_upload else "none",
        "files": files,
    }


def maven_central_state(
    extraction: Path, entries: list[dict[str, Any]], staging: Path, download_dir: Path,
    version: str, resume_id: str | None,
) -> dict[str, Any]:
    if resume_id:
        maven_publish.deployment_id(resume_id)
    remote = {}
    for entry in entries:
        name = entry["name"]
        digest = maven_publish.remote_digest(version, name)
        _require(digest is None or digest == entry["sha256"],
                 f"Maven Central file {name} differs from the retained candidate SHA-256")
        remote[name] = digest
    present = sum(digest is not None for digest in remote.values())
    _require(bool(resume_id) or present in {0, len(entries)},
             f"Maven Central Java version {version} is partially published")
    action = "noop" if present == len(entries) else "upload"
    files = []
    for entry in entries:
        disposition = "verified-existing" if remote[entry["name"]] is not None else "upload"
        file = {**entry, "disposition": disposition}
        if action == "upload" or resume_id:
            staging.mkdir(parents=True, exist_ok=True)
            destination = staging / entry["name"]
            shutil.copyfile(extraction / entry["name"], destination)
            file["staged_path"] = destination.relative_to(download_dir).as_posix()
        files.append(file)
    return {
        "action": action,
        "version": version,
        "coordinate": f"{rc_helper.MAVEN_GROUP}:{rc_helper.JAVA_ARTIFACT}",
        "prerelease": rc_helper.validate_java_version(version),
        "files": files,
    }


def write_release_body(path: Path, plan: dict[str, Any], manifest_sha: str) -> None:
    versions = plan["versions"]
    candidate = plan["candidate_run"]
    release = plan["github_release"]
    prerelease = bool(release.get("prerelease"))
    lines = [
        f"# {release['title']}",
        "",
    ]
    if prerelease:
        lines += [
            "> **Pre-release**: this release is published to the pre-release channel and does not update `latest`.",
            "",
            "Install this pre-release explicitly:",
            "",
            "```bash",
            f"curl -fsSL https://github.com/world-in-progress/c-two/releases/download/{release['tag']}/c3-installer.sh | sh -s -- --version {versions['c3_version']}",
            f'uv add "c-two=={versions["c_two_version"]}"',
            "```",
            "",
        ]
    lines += [
        "Promoted from the exact tested release-candidate bytes; nothing was rebuilt for this release.",
        "",
        f"- Channel: `{'pre-release' if prerelease else 'stable'}`",
        f"- c3 version: `{versions['c3_version']}` (Python package `c-two=={versions['c_two_version']}`)",
        f"- Java SDK candidate: `{rc_helper.MAVEN_GROUP}:{rc_helper.JAVA_ARTIFACT}:{versions['java_version']}`",
        f"- Source commit: `{plan['source_sha']}` (Release Candidate dispatch on canonical `main`)",
        f"- Native FastDB Core: `{FASTDB_CORE_VERSION}`, statically linked "
        f"from source `{versions['fastdb_source_rev']}`",
        f"- Optional Python FastDB: `fastdb4py=={versions['fastdb_version']}`; "
        "its upstream LICENSE and THIRD_PARTY_NOTICES are attached verbatim",
        f"- Release-candidate manifest: `rc-manifest.json` (SHA-256 `{manifest_sha}`)",
        "",
        "Validation provenance:",
        "",
        f"- Release Candidate run: {candidate['url']}",
        f"- Source Validation run: {plan['source_validation']['run_url']}",
        f"- Source Validation tested commit: `{plan['source_validation']['tested_sha']}` "
        f"({plan['source_validation']['event']}, same tree as the release source)",
    ]
    for name, attempt in sorted(plan["source_validation"]["job_attempts"].items()):
        lines.append(f"- {name}: attempt {attempt}")
    lines += [
        "",
        "Validated coverage: 35 executed Python ABI rows (6 platforms, with Python 3.10–3.14 "
        "and free-threaded cp314-cp314t except Windows ARM64 starts at 3.11), "
        "6 installed-wheel lifecycle smokes, "
        "4 Windows standard-user lifecycle/cleanup receipts, an isolated auditwheel-repaired "
        "sdist build/import/lifecycle proof, and the 18-row Rust/Python portable matrix plus "
        "12-row TypeScript real-call receipt on Ubuntu 24.04, macOS 15, Windows Server 2025 "
        "and Windows 11 ARM64 CI runners "
        "(the Source Validation gates exercise each lane's own debug c3 build; the released executables "
        "are the exact tested release candidates).",
        "",
    ]
    path.write_text("\n".join(lines), encoding="utf-8")


def write_conduit_release_body(path: Path, plan: dict[str, Any], manifest_sha: str) -> None:
    release = plan["conduit_github_release"]
    version = plan["versions"]["c4_version"]
    base_url = f"https://github.com/{EXPECT_REPOSITORY}/releases/download/{release['tag']}"
    evidence = plan["source_validation"]
    channel = "pre-release" if release["prerelease"] else "stable"
    lines = [
        f"# {release['title']}",
        "",
        f"c4 is the pure Rust conduit for relay and bridge deployments. This {channel} "
        "has no FastDB dependency. The repository's Latest release remains assigned to c3.",
        "",
        "Install this version on Linux or macOS:",
        "",
        "```sh",
        f"curl -fsSL {base_url}/c4-installer.sh | sh -s -- --version {version}",
        "```",
        "",
        "Install this version on Windows:",
        "",
        "```powershell",
        f"Invoke-WebRequest -UseBasicParsing -Uri '{base_url}/c4-installer.ps1' -OutFile .\\c4-installer.ps1",
        f"powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\\c4-installer.ps1 -Version {version}",
        "```",
        "",
        f"- Source commit `{plan['source_sha']}` on canonical `main`",
        f"- Release Candidate run {plan['candidate_run']['url']}",
        f"- Manifest `rc-manifest.json` with SHA-256 `{manifest_sha}`",
        f"- Source Validation run {evidence['run_url']} (`{evidence['event']}`)",
        f"- Source Validation tested commit `{evidence['tested_sha']}` with matching Git tree `{evidence['tree_sha']}`",
    ]
    for name, attempt in sorted(evidence["job_attempts"].items()):
        lines.append(f"- {name}, attempt {attempt}")
    lines += [
        "",
        "The candidate ran the retained c4 executables on Linux, macOS and Windows "
        "for x64 and ARM64. It checked version, help and relay and bridge dry runs. "
        "The 35 installed-wheel ABI rows and six lifecycle smokes bind to those exact c4 bytes. "
        "The Windows Server 2025 x64 and Windows 11 ARM64 lanes also verify PE architecture "
        "and run as standard users. Windows ARM64 covers Python 3.11–3.14 and 3.14t. "
        "The Linux x64 sdist proof exercises the same retained c4 with a wheel built from the sdist.",
        "",
    ]
    path.write_text("\n".join(lines), encoding="utf-8")


def write_promotion_summary(path: Path, plan: dict[str, Any]) -> None:
    github_release = plan["target"] in ("github-release", "conduit-github-release")
    group = plan[plan["target"].replace("-", "_")]
    entries = group["assets"] if github_release else group["files"]
    evidence = plan["source_validation"]
    channel = "pre-release" if group.get("prerelease") else "stable"
    with path.open("a", encoding="utf-8") as summary:
        summary.write(f"## Publication plan\n\nCandidate: {plan['candidate_run']['url']}\n\n")
        summary.write(f"Source: `{plan['source_sha']}`\n\nVersions: `{plan['versions']}`\n\n")
        summary.write(f"Channels: `{plan['channels']}`\n\n")
        summary.write(f"Channel: **{channel}**\n\n")
        if github_release:
            summary.write(f"Make latest: `{group['make_latest']}`\n\n")
        summary.write(f"Source Validation: {evidence['run_url']} ({evidence['event']})\n\n")
        summary.write(f"Tested commit: `{evidence['tested_sha']}`; tree: `{evidence['tree_sha']}`\n\n")
        summary.write(f"Action: **{group['action']}**\n\n")
        summary.write("| Required job | Attempt | Source artifact |\n| --- | --- | --- |\n")
        for name, attempt in sorted(evidence["job_attempts"].items()):
            artifact = evidence["artifacts"].get(name)
            artifact_name = artifact["name"] if artifact else ""
            summary.write(f"| {name} | {attempt} | {artifact_name} |\n")
        summary.write("\n| File | Disposition | SHA-256 |\n| --- | --- | --- |\n")
        for entry in entries:
            summary.write(f"| {entry['name']} | {entry['disposition']} | `{entry['sha256']}` |\n")


def command_prepare(options: argparse.Namespace) -> int:
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    if repository != options.expect_repository:
        print(
            f"error: refusing to promote from repository {repository!r}; "
            f"promotion is only valid on {options.expect_repository}",
            file=sys.stderr,
        )
        return 1
    # Promotion is an explicit canonical-main dispatch; no workflow_run
    # listener reaches this code anymore.
    ref = os.environ.get("GITHUB_REF", "")
    if ref != EXPECT_REF:
        print(
            f"error: refusing to promote from ref {ref!r}; only {EXPECT_REF} may publish",
            file=sys.stderr,
        )
        return 1
    token = os.environ.get("GITHUB_TOKEN", "")
    if not token:
        print("error: GITHUB_TOKEN is required for authenticated artifact provenance", file=sys.stderr)
        return 1
    api = GitHubApi(
        os.environ.get("GITHUB_API_URL", "https://api.github.com"), repository, token
    )

    candidate_run_id = options.candidate_run_id
    status, run = api.get_json(f"/repos/{repository}/actions/runs/{candidate_run_id}")
    _require(status == 200 and isinstance(run, dict),
             f"candidate run {candidate_run_id} not found")
    run_sha = run.get("head_sha")
    _require(SHA_PATTERN.match(run_sha or ""), "candidate run head_sha is malformed")
    if options.source_sha:
        _require(options.source_sha == run_sha,
                 f"candidate run {candidate_run_id} source {run_sha} != requested {options.source_sha}")
    source_sha = run_sha
    validate_gate_run(api, run, CANDIDATE_WORKFLOW_FILE, CANDIDATE_WORKFLOW_NAME,
                      source_sha, (CANDIDATE_EVENT,))
    require_gate_success(CANDIDATE_WORKFLOW_NAME, run)
    candidate = run

    require_passed_jobs(api, candidate["id"], {"context", "manifest"})

    download_dir = Path(options.download_dir)
    extraction = download_dir / "candidate"
    extraction.mkdir(parents=True, exist_ok=True)
    seen_members: dict[str, tuple[str, str]] = {}
    for artifact in api.run_artifacts(candidate["id"]):
        # Match release-candidate.yml's rc-* collection, excluding diagnostics.
        if artifact["name"].startswith("rc-"):
            download_and_extract_artifact(api, artifact, extraction, seen_members)

    verify_sidecars(extraction)
    manifest = _load_json_file(extraction / MANIFEST_NAME)
    _require(isinstance(manifest, dict), "rc-manifest.json is not an object")
    versions = verify_manifest_binding(manifest, extraction, source_sha)
    manifest_sha = rc_helper.sha256_file(extraction / MANIFEST_NAME)
    wheel_by_row = verify_wheel_rows(manifest["wheels"], versions["c_two_version"])
    verify_candidate_receipts(extraction, manifest, source_sha, wheel_by_row)

    source_validation = find_source_evidence(api, source_sha)

    try:
        c_two_prerelease = rc_helper.validate_c_two_version(versions["c_two_version"])
        c3_prerelease = rc_helper.validate_c3_version(versions["c3_version"])
        c4_prerelease = rc_helper.validate_c4_version(versions["c4_version"])
    except rc_helper.HelperError as error:
        raise PromotionError(str(error)) from error

    staging = download_dir / "staging"
    plan: dict[str, Any] = {
        "schema": PLAN_SCHEMA,
        "target": options.target,
        "repository": repository,
        "source_sha": source_sha,
        "versions": versions,
        "channels": {
            "c_two_prerelease": c_two_prerelease,
            "c3_prerelease": c3_prerelease,
            "c4_prerelease": c4_prerelease,
        },
        "candidate_run": {"id": candidate.get("id"), "url": candidate.get("html_url")},
        "source_validation": source_validation,
        "manifest_sha256": manifest_sha,
    }
    if options.target == "github-release":
        tag = f"{TAG_PREFIX}{versions['c3_version']}"
        title = f"c3 {versions['c3_version']}"
        assets = stage_github_release_assets(extraction, manifest, staging, download_dir)
        plan["github_release"] = github_release_state(
            api,
            tag,
            title,
            source_sha,
            assets,
            prerelease=c3_prerelease,
            c3_version=versions["c3_version"],
        )
    elif options.target == "conduit-github-release":
        tag = f"{CONDUIT_TAG_PREFIX}{versions['c4_version']}"
        title = f"c4 {versions['c4_version']}"
        assets = stage_conduit_release_assets(extraction, manifest, staging, download_dir)
        plan["conduit_github_release"] = github_release_state(
            api, tag, title, source_sha, assets, prerelease=c4_prerelease,
            tag_prefix=CONDUIT_TAG_PREFIX,
        )
    elif options.target == "pypi":
        files = stage_pypi_files(extraction, manifest, staging / "dist", download_dir)
        plan["pypi"] = pypi_state(options.pypi_project, versions["c_two_version"], files)
        # The publishing action consumes the staging directory directly, so it
        # must hold exactly the registry-missing files; verified-existing
        # copies are removed from staging, never from the extracted sources.
        for entry in plan["pypi"]["files"]:
            if entry["disposition"] == "verified-existing":
                staged_file = download_dir / entry["staged_path"]
                if staged_file.is_file():
                    staged_file.unlink()
        staged = sorted(path.name for path in (staging / "dist").iterdir())
        expected = sorted(entry["name"] for entry in plan["pypi"]["files"]
                          if entry["disposition"] == "upload")
        _require(staged == expected,
                 f"PyPI staging holds {staged}, expected exactly the missing files {expected}")

    else:
        plan["maven_central"] = maven_central_state(
            extraction, manifest["java"], staging / "maven", download_dir,
            versions["java_version"], options.deployment_id,
        )

    Path(options.plan_output).write_text(
        json.dumps(plan, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    if options.release_body_output and options.target == "github-release":
        write_release_body(Path(options.release_body_output), plan, manifest_sha)
    if options.release_body_output and options.target == "conduit-github-release":
        write_conduit_release_body(Path(options.release_body_output), plan, manifest_sha)
    if options.summary_output:
        write_promotion_summary(Path(options.summary_output), plan)
    summary = plan[options.target.replace("-", "_")]
    print(
        f"promotion plan {options.plan_output}: target={options.target} "
        f"source={source_sha[:12]} candidate_run={candidate.get('id')} action={summary['action']}"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    prepare = subparsers.add_parser(
        "prepare", help="Download, verify, and stage an exact-tested-candidate promotion"
    )
    prepare.add_argument("--target", choices=("github-release", "conduit-github-release", "pypi", "maven-central"), required=True)
    prepare.add_argument("--candidate-run-id", type=int, required=True,
                         help="The exact successful Release Candidate workflow_dispatch run "
                              "on canonical main whose retained bytes are promoted")
    prepare.add_argument("--source-sha", default=None,
                         help="Optional cross-check; must equal the candidate run's head SHA")
    prepare.add_argument("--expect-repository", default=EXPECT_REPOSITORY)
    prepare.add_argument("--download-dir", default="candidate-download")
    prepare.add_argument("--plan-output", default="promotion-plan.json")
    prepare.add_argument("--release-body-output", default=None)
    prepare.add_argument("--summary-output", default=None,
                         help="Append the publication plan summary as UTF-8 Markdown")
    prepare.add_argument("--pypi-project", default="c-two")
    prepare.add_argument("--deployment-id", default=None,
                         help="Stage verified Maven files when resuming a Central deployment")
    prepare.set_defaults(handler=command_prepare)
    options = parser.parse_args(argv)
    try:
        return options.handler(options)
    except (PromotionError, maven_publish.MavenPublishError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
