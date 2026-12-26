"""Synthetic candidate artifacts and evidence shared by sealing and promotion tests."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / ".github" / "scripts"))
import promote_release_candidate as promote

SOURCE_SHA = "a" * 40
OTHER_SHA = "b" * 40
C_TWO_VERSION = "0.6.0"
C3_VERSION = "0.2.0"
C4_VERSION = "0.1.0-rc.1"
JAVA_VERSION = "0.13.0-rc.2"
FASTDB_PIN = promote.load_fastdb_pin()
FASTDB_VERSION = FASTDB_PIN.python_version
FASTDB_CORE_VERSION = FASTDB_PIN.core_version
FASTDB_JAVA_VERSION = FASTDB_PIN.java_version
FASTDB_SOURCE_REV = FASTDB_PIN.source_rev
CLI_TARGETS = promote.CLI_TARGETS
WINDOWS_TARGET = "x86_64-pc-windows-msvc"
WINDOWS_ARM64_TARGET = "aarch64-pc-windows-msvc"
WINDOWS_TARGETS = (WINDOWS_TARGET, WINDOWS_ARM64_TARGET)
PYTHONS = promote.EXPECTED_PYTHONS
PYTHONS_BY_TARGET = {target: PYTHONS[1:] if target == WINDOWS_ARM64_TARGET else PYTHONS
                     for target in CLI_TARGETS}
PLATFORM_TAGS = {
    "x86_64-unknown-linux-gnu": "manylinux_2_17_x86_64.manylinux2014_x86_64",
    "aarch64-unknown-linux-gnu": "manylinux_2_17_aarch64.manylinux2014_aarch64",
    "aarch64-apple-darwin": "macosx_11_0_arm64",
    "x86_64-apple-darwin": "macosx_11_0_x86_64",
    "x86_64-pc-windows-msvc": "win_amd64",
    "aarch64-pc-windows-msvc": "win_arm64",
}
# Targets whose FastDB dependency is built from the published sdist; the
# other targets consume published wheels directly.
SDIST_MODE_TARGETS = ("aarch64-unknown-linux-gnu", "x86_64-apple-darwin")


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _digest(character: str) -> str:
    return character * 64


def _cli_name(target: str) -> str:
    return f"c3-{target}{'.exe' if target in WINDOWS_TARGETS else ''}"


def _conduit_name(target: str) -> str:
    return f"c4-{target}{'.exe' if target in WINDOWS_TARGETS else ''}"


def _wheel_name(target: str, python: str, version: str = C_TWO_VERSION) -> str:
    interpreter, abi = promote.PYTHON_ABI_PAIRS[python]
    return f"c_two-{version}-{interpreter}-{abi}-{PLATFORM_TAGS[target]}.whl"


def _fastdb_wheel_name(target: str, python: str) -> str:
    interpreter, abi = promote.PYTHON_ABI_PAIRS[python]
    # The macOS Intel sdist build retains this tag; its receipt proves that target.
    platform = "macosx_15_0_universal2" if target == "x86_64-apple-darwin" else PLATFORM_TAGS[target]
    return f"fastdb4py-{FASTDB_VERSION}-{interpreter}-{abi}-{platform}.whl"


def _wheel_entry(name: str, data: bytes, distribution: str, version: str) -> dict[str, Any]:
    return {"name": name, "sha256": _sha(data), "bytes": len(data),
            "distribution": distribution, "version": version}


def _smoke_body(
    *,
    artifacts: list[dict[str, Any]],
    administrator: bool | None = None,
    c_two_version: str = C_TWO_VERSION,
    c4_version: str = C4_VERSION,
) -> dict[str, Any]:
    """A realistic installed-wheel-smoke receipt body (mirrors the runner output)."""
    installed = {
        entry["distribution"]: {
            "direct_url": {"url": f"file:///tmp/{entry['name']}", "archive_info": {}},
            "sha256": entry["sha256"],
        }
        for entry in artifacts if entry.get("distribution")
    }
    check = {
        "paths": {"c_two": "/tmp/venv/lib/c_two/__init__.py"},
        "prefix": "/tmp/venv",
        "pid": 111,
        "installed_wheels": installed,
        "versions": {"c-two": c_two_version, "fastdb4py": FASTDB_VERSION},
        "status": "passed",
        "transport": "direct",
        "observed_mode": "ipc",
        "payload_bytes": 1048576,
        "held_view_invalidated": True,
    }
    relay = dict(check, pid=112, transport="relay", observed_mode="http")
    windows_platform = "win-arm64" if any("win_arm64" in item["name"] for item in artifacts) else "win-amd64"
    machine = 0xAA64 if windows_platform == "win-arm64" else 0x8664
    return {
        "schema": "c-two.installed-wheel-smoke.v1",
        "status": "passed",
        "source_commit_sha": SOURCE_SHA,
        "platform": "TestPlatform-26.1-test",
        "interpreter": "3.12.3 (main, test)",
        "checks": [check, relay],
        "base_install": {"status": "passed", "transports": ["thread", "ipc"],
                         "optional_dependencies_present": False, "optional_modules_loaded": False},
        "cleanup": {"host_orderly_shutdown": True, "errors": [], "relay_stop": "terminated",
                    "host_stop": "already_exited", "processes_exited": True,
                    "temporary_directory_removed": True},
        "identity": {"administrator": administrator},
        "artifacts": artifacts,
        "native_architecture": {"python_platform": windows_platform,
                                "pe_machines": {item["name"]: machine for item in artifacts}},
        "installed_packages": [
            {"name": "c-two", "version": c_two_version},
            {"name": "fastdb4py", "version": FASTDB_VERSION},
        ],
        "conduit_version": f"c4 {c4_version}",
        "host": {"paths": {}, "prefix": "/tmp/venv", "pid": 110, "status": "ready"},
        "borrowed_inputs_invalidated": 4,
        "logs": {"host.log": "", "relay.log": ""},
    }


class CandidateBuilder:
    """Builds a structurally exact synthetic candidate plus its manifest."""

    def __init__(
        self, *, c_two_version: str = C_TWO_VERSION, c3_version: str = C3_VERSION, c4_version: str = C4_VERSION,
    ) -> None:
        self.c_two_version = c_two_version
        self.c3_version = c3_version
        self.c4_version = c4_version
        self.members: dict[str, bytes] = {}
        self.cli: list[dict[str, Any]] = []
        self.wheels: list[dict[str, Any]] = []
        self.sdist: list[dict[str, Any]] = []
        self.fastdb_proof: list[dict[str, Any]] = []
        self.installers: list[dict[str, Any]] = []
        self.java: list[dict[str, Any]] = []
        self.receipts: list[dict[str, Any]] = {}
        self.wheel_by_row: dict[str, str] = {}
        self.published_listing: dict[str, str] = {}
        self.conduit_by_name: dict[str, dict[str, Any]] = {}
        self.wheel_data: dict[str, bytes] = {}
        self._build()

    def _put(self, name: str, data: bytes) -> dict[str, Any]:
        self.members[name] = data
        self.members[f"{name}.sha256"] = f"{_sha(data)}  {name}\n".encode()
        return {"name": name, "bytes": len(data), "sha256": _sha(data)}

    def _put_json(self, name: str, payload: dict[str, Any]) -> dict[str, Any]:
        return self._put(name, json.dumps(payload, indent=2, sort_keys=True).encode() + b"\n")

    def _rewrite_json(self, name: str, payload: dict[str, Any]) -> None:
        entry = self._put_json(name, payload)
        self.receipts[name] = entry

    def _record_receipt(self, name: str, payload: dict[str, Any]) -> None:
        self.receipts[name] = self._put_json(name, payload)

    def _build(self) -> None:
        for target in CLI_TARGETS:
            entry = self._put(_cli_name(target), f"cli-bytes-{target}".encode())
            self.cli.append(entry)
            conduit = self._put(_conduit_name(target), f"conduit-bytes-{target}".encode())
            self.conduit_by_name[conduit["name"]] = conduit
        for target in CLI_TARGETS:
            for python in PYTHONS_BY_TARGET[target]:
                name = _wheel_name(target, python, self.c_two_version)
                data = f"wheel-bytes-{target}-{python}".encode()
                self.wheel_data[name] = data
                self.wheels.append(self._put(name, data))
                self.wheel_by_row[f"{target}/{python}"] = name
        self.sdist.append(self._put(f"c_two-{self.c_two_version}.tar.gz", b"sdist-bytes"))

        for name, data in (
            ("fastdb-LICENSE", b"fastdb upstream license\n"),
            ("fastdb-THIRD_PARTY_NOTICES.txt", b"fastdb upstream notices\n"),
        ):
            self.fastdb_proof.append(self._put(name, data))
        self.fastdb_sdist_name = f"fastdb4py-{FASTDB_VERSION}.tar.gz"
        self.fastdb_sdist_data = b"fastdb-sdist-bytes"
        self.fastdb_proof.append(self._put(self.fastdb_sdist_name, self.fastdb_sdist_data))
        self.published_listing[self.fastdb_sdist_name] = _sha(self.fastdb_sdist_data)

        # Retained proof wheels: the published cp312 wheel for wheel-mode
        # targets and the cp312 wheel built from the verified sdist for the
        # sdist-mode targets. Their digests feed the row decisions below.
        self.retained_fastdb: dict[str, dict[str, Any]] = {}
        for target in CLI_TARGETS:
            name = _fastdb_wheel_name(target, "3.12")
            data = f"fastdb-wheel-{target}".encode()
            self.fastdb_proof.append(self._put(name, data))
            self.retained_fastdb[target] = {"name": name, "sha256": _sha(data),
                                            "bytes": len(data)}
            if target not in SDIST_MODE_TARGETS:
                self.published_listing[name] = _sha(data)
        # Wheel-mode rows consume published wheels for every interpreter; the
        # cp312 entry keeps the retained proof wheel's digest.
        for target in CLI_TARGETS:
            if target in SDIST_MODE_TARGETS:
                continue
            for python in PYTHONS_BY_TARGET[target]:
                if python == "3.12":
                    continue
                name = _fastdb_wheel_name(target, python)
                self.published_listing[name] = _sha(f"published-{target}-{python}".encode())

        for name, data in (
            ("c3-installer.sh", b"#!/bin/sh\n# unix installer\n"),
            ("c3-installer.ps1", b"# windows installer\n"),
            ("c4-installer.sh", b"#!/bin/sh\n# conduit installer\n"),
            ("c4-installer.ps1", b"# windows conduit installer\n"),
        ):
            self.installers.append(self._put(name, data))

        for name in promote.rc_helper.java_filenames(JAVA_VERSION):
            self.java.append(self._put(name, name.encode()))
        java_identity = {"source_commit_sha": SOURCE_SHA, "version": JAVA_VERSION,
                         "fastdb_version": FASTDB_JAVA_VERSION, "status": "passed"}
        self._record_receipt("java-inspect.json", {
            **java_identity, "schema": promote.rc_helper.JAVA_INSPECT_SCHEMA,
            "files": {entry["name"]: entry["sha256"] for entry in self.java},
        })
        for platform in promote.rc_helper.JAVA_NATIVE_LIBRARIES:
            self._record_receipt(f"java-smoke-{platform}.json", {
                **java_identity, "schema": promote.rc_helper.JAVA_SMOKE_SCHEMA,
                "platform": platform, "jar_sha256": self.java[0]["sha256"],
            })

        self._record_receipt("rc-context.json", {
            "schema": "c-two.release-candidate.context.v2",
            "source_commit_sha": SOURCE_SHA,
            "event": "workflow_dispatch",
            "ref": "refs/heads/main",
            "pull_request_head_sha": None,
            "c_two_version": self.c_two_version,
            "c3_version": self.c3_version,
            "c4_version": self.c4_version,
            "java_version": JAVA_VERSION,
            "fastdb_version": FASTDB_VERSION,
            "fastdb_core_version": FASTDB_CORE_VERSION,
            "fastdb_java_version": FASTDB_JAVA_VERSION,
            "fastdb_source_rev": FASTDB_SOURCE_REV,
        })
        self._record_receipt("rc-fastdb-public.json", {
            "files": [
                {"filename": name, "sha256": sha,
                 "packagetype": "sdist" if name.endswith(".tar.gz") else "bdist_wheel"}
                for name, sha in sorted(self.published_listing.items())
            ],
        })
        base = {"schema": "c-two.fastdb-release.resolution.v1",
                "project": "fastdb4py", "version": FASTDB_VERSION}
        self._record_receipt("fastdb-sdist.json", {
            **base, "mode": "sdist", "filename": self.fastdb_sdist_name,
            "sha256": _sha(self.fastdb_sdist_data)})
        for target in CLI_TARGETS:
            retained = self.retained_fastdb[target]
            if target in SDIST_MODE_TARGETS:
                decision = {**base, "mode": "sdist", "filename": self.fastdb_sdist_name,
                            "sha256": _sha(self.fastdb_sdist_data),
                            "built_wheel": {**retained, "derived_from_sdist_sha256": _sha(self.fastdb_sdist_data)}}
            else:
                decision = {**base, "mode": "wheel", "filename": retained["name"], "sha256": retained["sha256"]}
            self._record_receipt(f"fastdb-{target}.json", decision)

        # 35 executed ABI rows: installed-wheel-smoke receipts bound to rows.
        for target in CLI_TARGETS:
            for python in PYTHONS_BY_TARGET[target]:
                conduit = self.conduit_by_name[_conduit_name(target)]
                ctwo_name = self.wheel_by_row[f"{target}/{python}"]
                ctwo_data = self.wheel_data[ctwo_name]
                if target in SDIST_MODE_TARGETS:
                    built_name = _fastdb_wheel_name(target, python)
                    built_data = f"built-{target}-{python}".encode()
                    built = (self.retained_fastdb[target] if python == "3.12" else
                             {"name": built_name, "sha256": _sha(built_data), "bytes": len(built_data)})
                    fastdb_artifact = {
                        "name": built["name"], "sha256": built["sha256"],
                        "bytes": built["bytes"], "distribution": "fastdb4py",
                        "version": FASTDB_VERSION,
                    }
                    decision = {
                        "mode": "sdist",
                        "filename": self.fastdb_sdist_name,
                        "sha256": _sha(self.fastdb_sdist_data),
                        "built_wheel": {
                            "name": built["name"], "sha256": built["sha256"],
                            "bytes": built["bytes"],
                            "derived_from_sdist_sha256": _sha(self.fastdb_sdist_data),
                        },
                    }
                else:
                    wheel_name = _fastdb_wheel_name(target, python)
                    wheel_sha = (self.retained_fastdb[target]["sha256"] if python == "3.12"
                                 else self.published_listing[wheel_name])
                    fastdb_artifact = {
                        "name": wheel_name, "sha256": wheel_sha, "bytes": 4096,
                        "distribution": "fastdb4py", "version": FASTDB_VERSION,
                    }
                    decision = {"mode": "wheel", "filename": wheel_name, "sha256": wheel_sha}
                interpreter, abi = promote.PYTHON_ABI_PAIRS[python]
                receipt = _smoke_body(
                    artifacts=[
                        fastdb_artifact,
                        _wheel_entry(ctwo_name, ctwo_data, "c-two", self.c_two_version),
                        {"name": conduit["name"], "sha256": conduit["sha256"], "bytes": conduit["bytes"]},
                    ],
                    c_two_version=self.c_two_version,
                    c4_version=self.c4_version,
                )
                receipt["row"] = {"target": target, "python": python,
                                  "fastdb_mode": decision["mode"]}
                receipt["wheel_abi"] = {"interpreter": interpreter, "abi": abi}
                receipt["fastdb"] = decision
                self._record_receipt(f"abi-{target}-{python}.json", receipt)

        # Windows standard-user lifecycle/cleanup, ordinary + wrapper.
        for target in WINDOWS_TARGETS:
            windows_conduit = self.conduit_by_name[_conduit_name(target)]
            windows_ctwo = self.wheel_by_row[f"{target}/3.12"]
            retained = self.retained_fastdb[target]
            standard = _smoke_body(
                administrator=False,
                artifacts=[
                    {"name": retained["name"], "sha256": retained["sha256"],
                     "bytes": retained["bytes"], "distribution": "fastdb4py",
                     "version": FASTDB_VERSION},
                    _wheel_entry(windows_ctwo, self.wheel_data[windows_ctwo], "c-two", self.c_two_version),
                    {"name": windows_conduit["name"], "sha256": windows_conduit["sha256"],
                     "bytes": windows_conduit["bytes"]},
                ],
                c_two_version=self.c_two_version,
                c4_version=self.c4_version,
            )
            self._record_receipt(f"standard-user-{target}.json", standard)
            self._record_receipt(f"standard-user-{target}.json.wrapper.json", {
                "schema": "c-two.standard-user-wrapper.v1",
                "status": "passed",
                "helper_receipt": f"standard-user-{target}.json",
                "source_commit_sha": SOURCE_SHA,
                "errors": [],
                "cleanup": {"processes_exited": True, "workspace_removed": True,
                            "account_removed": True},
                "account_sid": "S-1-5-21-test",
            })

        self._record_receipt("sdist-inspect.json", {
            "schema": "c-two.release-candidate.sdist-inspection.v1",
            "status": "passed",
            "source_commit_sha": SOURCE_SHA,
            "archive": f"c_two-{self.c_two_version}.tar.gz",
            "project": {"name": "c-two", "version": self.c_two_version},
        })
        linux_retained = self.retained_fastdb["x86_64-unknown-linux-gnu"]
        isolated_wheel_name = f"c_two-{self.c_two_version}-cp312-cp312-manylinux_2_39_x86_64.whl"
        self._record_receipt("sdist-proof.json", {
            "schema": "c-two.release-candidate.sdist-proof.v1",
            "status": "executed",
            "source_commit_sha": SOURCE_SHA,
            "sdist": dict(self.sdist[0]),
            "isolated_wheel": {"name": isolated_wheel_name,
                               "sha256": _sha(b"isolated-wheel")},
            "link_mode": "system",
            "sdk": {"version": FASTDB_CORE_VERSION, "source_sha": FASTDB_SOURCE_REV},
            "bundled_fastdb_libs": ["libfastdb.so"],
            "elf_dynamic": {"runpath": "$ORIGIN/../c_two.libs", "needed": ["libfastdb.so"]},
            "standalone_import": "passed",
            "lifecycle": _smoke_body(
                artifacts=[
                    {"name": isolated_wheel_name,
                     "sha256": _sha(b"isolated-wheel"), "distribution": "c-two",
                     "version": self.c_two_version},
                    {**linux_retained, "distribution": "fastdb4py", "version": FASTDB_VERSION},
                    self.conduit_by_name["c4-x86_64-unknown-linux-gnu"],
                ],
                c_two_version=self.c_two_version,
                c4_version=self.c4_version,
            ),
            "checks": ["build from extracted contents", "standalone import"],
            "fastdb": {"mode": "wheel", "filename": linux_retained["name"],
                       "sha256": linux_retained["sha256"]},
        })

    def drop_member(self, name: str) -> None:
        self.members.pop(name, None)
        self.members.pop(f"{name}.sha256", None)
        self.cli[:] = [e for e in self.cli if e["name"] != name]
        self.conduit_by_name.pop(name, None)
        self.wheels[:] = [e for e in self.wheels if e["name"] != name]
        self.sdist[:] = [e for e in self.sdist if e["name"] != name]
        self.fastdb_proof[:] = [e for e in self.fastdb_proof if e["name"] != name]
        self.installers[:] = [e for e in self.installers if e["name"] != name]
        self.receipts.pop(name, None)

    def manifest(self) -> dict[str, Any]:
        receipts = list(self.receipts.values())
        return {
            "schema": promote.MANIFEST_SCHEMA,
            "source_commit_sha": SOURCE_SHA,
            "event": "workflow_dispatch",
            "ref": "refs/heads/main",
            "meta": {
                "c_two_version": self.c_two_version,
                "c3_version": self.c3_version,
                "c4_version": self.c4_version,
                "java_version": JAVA_VERSION,
                "fastdb_version": FASTDB_VERSION,
                "fastdb_core_version": FASTDB_CORE_VERSION,
                "fastdb_java_version": FASTDB_JAVA_VERSION,
                "fastdb_source_rev": FASTDB_SOURCE_REV,
                "fastdb_sdist_sha256": _sha(self.fastdb_sdist_data),
                "pr_head_sha": "",
            },
            "counts": {
                "cli": len(self.cli), "conduit": len(self.conduit_by_name), "wheels": len(self.wheels),
                "sdist": len(self.sdist), "fastdb_proof": len(self.fastdb_proof),
                "java": len(self.java),
                "installers": len(self.installers),
                "receipts_by_prefix": dict(promote.EXPECTED_RECEIPT_PREFIX_COUNTS),
                "receipts": len(receipts),
                "abi_rows": len(promote.EXPECTED_ABI_ROWS),
            },
            "cli": self.cli,
            "conduit": list(self.conduit_by_name.values()),
            "wheels": self.wheels,
            "java": self.java,
            "sdist": self.sdist,
            "fastdb_proof": self.fastdb_proof,
            "installers": self.installers,
            "receipts": receipts,
        }


def seal_candidate(rc, root: Path, builder: CandidateBuilder) -> tuple[int, Path]:
    root.mkdir()
    for name, data in builder.members.items():
        (root / name).write_bytes(data)
    output = root / "rc-manifest.json"
    manifest = builder.manifest()
    args = ["manifest", "--root", str(root), "--output", str(output),
            "--source-sha", SOURCE_SHA, "--event", manifest["event"], "--ref", manifest["ref"]]
    for key, value in manifest["meta"].items():
        args += ["--meta", f"{key}={value}"]
    expected_counts = {"cli": 6, "conduit": 6, "wheels": 35, "sdist": 1,
                       "java": 4, "fastdb-proof": 9, "installers": 4}
    for kind, count in expected_counts.items():
        args += [f"--expect-{kind}", str(count)]
    for prefix, count in promote.EXPECTED_RECEIPT_PREFIX_COUNTS.items():
        args += ["--expect-json-prefix", prefix, "--expect-json-count", f"{prefix}={count}"]
    for version in PYTHONS:
        args += ["--expect-abi-python", version]
    return rc.main(args + ["--expect-wheel-name", "c_two", "--expect-wheel-version", builder.c_two_version]), output
