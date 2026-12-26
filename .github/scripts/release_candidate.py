"""Portable helpers for the build-and-validate-only release candidate workflow.

Subcommands:

``checksum``
    Write ``<file>.sha256`` sidecars in the ``<digest>  <name>`` form without
    depending on ``shasum`` being present (Windows Git Bash, runners).
``verify``
    Fail unless every listed file has a sidecar whose digest matches the bytes.
``inspect-sdist``
    Validate the actual member tree of the built sdist: required members, the
    rewritten in-archive maturin manifest, and the closure of path edges that
    are actually reachable from it. Maturin rewrites registry dependencies it
    had to patch into in-archive path dependencies, prunes workspace members
    the root crate cannot reach, and omits transitive ``dev-dependencies``
    (matching Cargo's resolver, which checks ``dev-dependencies`` only on the
    root package). The inspector follows those reachable dependency and
    ``workspace = true`` inheritance edges from the maturin ``manifest-path``
    crate instead of requiring every manifest in the archive to be
    self-contained. Path escapes and missing reachable Rust sources are still
    rejected.
``manifest``
    Aggregate the immutable, source-bound candidate manifest: every retained
    artifact with its SHA-256, the exact expected CLI/wheel/sdist matrix,
    receipt counts, and validation of lifecycle, cleanup, architecture and
    dependency proof against the retained bytes. Product packages, FastDB
    dependency-proof inputs, and installer
    assets are classified separately so FastDB archives can never be counted
    as C-Two publishables.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tarfile
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path, PurePosixPath

MANIFEST_SCHEMA = "c-two.release-candidate.v1"
LIFECYCLE_SCHEMA = "c-two.installed-wheel-smoke.v1"
STANDARD_USER_WRAPPER_SCHEMA = "c-two.standard-user-wrapper.v1"
SDIST_PROOF_SCHEMA = "c-two.release-candidate.sdist-proof.v1"
SDIST_REPORT_SCHEMA = "c-two.release-candidate.sdist-inspection.v1"
# Cargo resolves dev-dependencies only for the root package being built;
# transitive path dependencies' dev-dependencies (such as c2-core -> c2-mesh)
# are neither resolved by Cargo nor bundled by maturin sdist.
DEPENDENCY_TABLES = ("dependencies", "build-dependencies")
ROOT_DEPENDENCY_TABLES = ("dependencies", "build-dependencies", "dev-dependencies")
# Host-provided installers are retained once under their canonical release
# names; both the repository names and the canonical names classify as the
# installer asset kind, never as CLI executables or product packages.
INSTALLER_NAMES = ("install-c3.sh", "install-c3.ps1",
                   "c3-installer.sh", "c3-installer.ps1",
                   "install-c4.sh", "install-c4.ps1",
                   "c4-installer.sh", "c4-installer.ps1")
FASTDB_PROOF_NAMES = ("fastdb-LICENSE", "fastdb-THIRD_PARTY_NOTICES.txt")
PASSING_RECEIPT_STATUSES = ("passed", "executed")
MAVEN_GROUP = "io.github.world-in-progress"
JAVA_ARTIFACT = "c-two-sdk"
JAVA_NATIVE_LIBRARIES = {
    "linux-x86_64": "libc2_java.so",
    "macos-arm64": "libc2_java.dylib",
    "windows-x86_64": "c2_java.dll",
}
JAVA_INSPECT_SCHEMA = "c-two.release-candidate.java-inspection.v1"
JAVA_SMOKE_SCHEMA = "c-two.release-candidate.java-smoke.v1"
POM_NAMESPACE = {"m": "http://maven.apache.org/POM/4.0.0"}


class HelperError(RuntimeError):
    """A validation failed; the candidate must not be accepted."""


# Strict ASCII-only SemVer 2.0 subset for c3 and c4 (no leading zeros, no build metadata).
RUST_PRODUCT_VERSION_PATTERN = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-(alpha|beta|rc)\.(0|[1-9][0-9]*))?$",
    re.ASCII,
)
_PRERELEASE_RANK = {"alpha": 0, "beta": 1, "rc": 2}


def _parse_rust_product_version(value: str, product: str) -> tuple[int, int, int, str | None, int | None]:
    if not isinstance(value, str) or not value or not value.isascii():
        raise HelperError(f"{product} version {value!r} must be a non-empty ASCII SemVer string")
    match = RUST_PRODUCT_VERSION_PATTERN.fullmatch(value)
    if match is None:
        raise HelperError(
            f"{product} version {value!r} must match X.Y.Z or X.Y.Z-{{alpha,beta,rc}}.N "
            "(strict ASCII SemVer 2.0 without leading zeros)"
        )
    major, minor, patch = int(match.group(1)), int(match.group(2)), int(match.group(3))
    pre_kind = match.group(4)
    pre_num = int(match.group(5)) if match.group(5) is not None else None
    return major, minor, patch, pre_kind, pre_num


def parse_c3_version(value: str) -> tuple[int, int, int, str | None, int | None]:
    return _parse_rust_product_version(value, "c3")


def parse_c4_version(value: str) -> tuple[int, int, int, str | None, int | None]:
    return _parse_rust_product_version(value, "c4")


def validate_c3_version(value: str) -> bool:
    """Validate c3 version and return True when it is a pre-release."""
    return parse_c3_version(value)[3] is not None


def validate_c4_version(value: str) -> bool:
    """Validate c4 version and return True when it is a pre-release."""
    return parse_c4_version(value)[3] is not None


def _rust_product_version_sort_key(
    parsed: tuple[int, int, int, str | None, int | None],
) -> tuple[int, int, int, int, int, int]:
    major, minor, patch, pre_kind, pre_num = parsed
    if pre_kind is None:
        return (major, minor, patch, 1, 3, 0)
    return (major, minor, patch, 0, _PRERELEASE_RANK[pre_kind], pre_num or 0)


def c3_version_sort_key(value: str) -> tuple[int, int, int, int, int, int]:
    return _rust_product_version_sort_key(parse_c3_version(value))


def c4_version_sort_key(value: str) -> tuple[int, int, int, int, int, int]:
    return _rust_product_version_sort_key(parse_c4_version(value))


def validate_c_two_version(value: str) -> bool:
    """Validate canonical PEP 440 c-two version (stable or a/b/rc) and return is_prerelease."""
    if not isinstance(value, str) or not value or not value.isascii():
        raise HelperError(f"c-two version {value!r} must be a non-empty ASCII PEP 440 string")
    from packaging.version import InvalidVersion, Version

    try:
        parsed = Version(value)
    except InvalidVersion as error:
        raise HelperError(f"c-two version {value!r} is not valid PEP 440: {error}") from error
    if str(parsed) != value:
        raise HelperError(
            f"c-two version {value!r} is not canonical PEP 440 (expected {str(parsed)!r})"
        )
    if (
        parsed.epoch != 0
        or parsed.dev is not None
        or parsed.local is not None
        or parsed.post is not None
        or len(parsed.release) != 3
        or (parsed.pre is not None and parsed.pre[0] not in ("a", "b", "rc"))
    ):
        raise HelperError(
            f"c-two version {value!r} must be X.Y.Z or X.Y.Z{{a,b,rc}}N "
            "(epoch 0, no dev/post/local segments)"
        )
    return bool(parsed.is_prerelease)


def validate_java_version(value: str) -> bool:
    """Validate the Java version and return whether it is a pre-release."""
    if not isinstance(value, str) or not RUST_PRODUCT_VERSION_PATTERN.fullmatch(value):
        raise HelperError(f"Java version {value!r} must match X.Y.Z or X.Y.Z-{{alpha,beta,rc}}.N")
    return "-" in value


def read_pom(path: Path) -> ET.Element:
    try:
        project = ET.parse(path).getroot()
    except (ET.ParseError, OSError) as error:
        raise HelperError(f"cannot read Maven POM {path.name}: {error}") from error
    if project.tag != f"{{{POM_NAMESPACE['m']}}}project":
        raise HelperError(f"{path.name} is missing the Maven project namespace")
    return project


def verify_fastdb_java(project: ET.Element, version: str) -> None:
    dependencies = project.findall("m:dependencies/m:dependency", POM_NAMESPACE)
    fastdb = [dependency for dependency in dependencies
              if dependency.findtext("m:groupId", namespaces=POM_NAMESPACE) == MAVEN_GROUP
              and dependency.findtext("m:artifactId", namespaces=POM_NAMESPACE) == "fastdb-java"]
    if (len(fastdb) != 1
            or fastdb[0].findtext("m:version", namespaces=POM_NAMESPACE) != version
            or fastdb[0].findtext("m:scope", "compile", POM_NAMESPACE) != "compile"
            or (fastdb[0].findtext("m:optional", "false", POM_NAMESPACE) or "false").strip().lower() != "false"):
        raise HelperError(f"POM must declare exactly one non-optional compile dependency on {MAVEN_GROUP}:fastdb-java:{version}")


def read_repo_versions(root: Path) -> tuple[str, str, str, str]:
    """Read and validate the Python, CLI, conduit and Java versions from repository manifests."""
    import tomllib

    pyproject = tomllib.loads((root / "sdk" / "python" / "pyproject.toml").read_text(encoding="utf-8"))
    cargo = tomllib.loads((root / "cli" / "Cargo.toml").read_text(encoding="utf-8"))
    c_two_version = pyproject.get("project", {}).get("version")
    c3_version = cargo.get("package", {}).get("version")
    validate_c_two_version(c_two_version)
    validate_c3_version(c3_version)
    conduit = tomllib.loads((root / "conduit" / "Cargo.toml").read_text(encoding="utf-8"))
    c4_version = conduit.get("package", {}).get("version")
    validate_c4_version(c4_version)
    java_version = read_pom(root / "sdk/java/pom.xml").findtext("m:version", namespaces=POM_NAMESPACE)
    validate_java_version(java_version)
    return c_two_version, c3_version, c4_version, java_version


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sidecar_for(path: Path) -> Path:
    return path.with_name(path.name + ".sha256")


def artifact_entry(path: Path) -> dict:
    return {"name": path.name, "bytes": path.stat().st_size, "sha256": sha256_file(path)}


def parse_sidecar(sidecar: Path) -> str:
    text = sidecar.read_text(encoding="utf-8").strip()
    digest = text.split(None, 1)[0] if text else ""
    if len(digest) != 64 or any(character not in "0123456789abcdef" for character in digest.lower()):
        raise HelperError(f"Malformed sidecar: {sidecar}")
    return digest.lower()


def command_checksum(options: argparse.Namespace) -> int:
    for name in options.files:
        path = Path(name)
        sidecar = sidecar_for(path)
        sidecar.write_text(f"{sha256_file(path)}  {path.name}\n", encoding="utf-8")
        print(f"checksum {sidecar}")
    return 0


def command_verify(options: argparse.Namespace) -> int:
    failures: list[str] = []
    for name in options.files:
        path = Path(name)
        sidecar = sidecar_for(path)
        if not sidecar.is_file():
            failures.append(f"missing sidecar for {path.name}")
            continue
        try:
            expected = parse_sidecar(sidecar)
        except HelperError as error:
            failures.append(str(error))
            continue
        actual = sha256_file(path)
        if actual != expected:
            failures.append(f"digest mismatch for {path.name}: sidecar {expected}, actual {actual}")
    if failures:
        for failure in failures:
            print(f"error: {failure}", file=sys.stderr)
        return 1
    print(f"verified {len(options.files)} artifact(s) against sidecars")
    return 0


def _dependency_specs(
    document: dict,
    tables: tuple[str, ...] = DEPENDENCY_TABLES,
) -> list[tuple[str, dict]]:
    """Yield ``(dependency name, spec)`` from the requested dependency tables.

    Covers plain and ``[target.<cfg>.…]`` tables so target-gated path
    dependencies (for example Windows-only crates) are followed too.
    """
    specs: list[tuple[str, dict]] = []
    documents = [document]
    documents.extend(target for target in document.get("target", {}).values()
                     if isinstance(target, dict))
    for source in documents:
        for table in tables:
            for name, value in source.get(table, {}).items():
                if isinstance(value, dict):
                    specs.append((name, value))
    return specs


def _find_workspace_root(manifest: str, members: dict, read) -> tuple[str, dict] | None:
    """Nearest enclosing ``Cargo.toml`` with a ``[workspace]`` table.

    Mirrors cargo's ancestor walk for dependency inheritance. A manifest can
    be its own workspace root when it declares ``[workspace]`` alongside
    ``[package]``.
    """
    import tomllib

    parts = PurePosixPath(manifest).parts
    for depth in range(len(parts) - 1, 0, -1):
        candidate = str(PurePosixPath(*parts[:depth], "Cargo.toml"))
        if candidate in members:
            document = tomllib.loads(read(candidate).decode("utf-8"))
            if "workspace" in document:
                return candidate, document
    return None


def _resolve_dependency_directory(base: PurePosixPath, relative: str) -> PurePosixPath | None:
    """Join ``relative`` onto ``base`` and normalize ``..`` segments.

    Returns ``None`` when the normalized path escapes the archive root.
    """
    stack: list[str] = []
    for part in (*base.parts, *PurePosixPath(relative).parts):
        if part in (".", "/"):
            continue
        if part == "..":
            if not stack or stack[-1] == "..":
                stack.append("..")
            else:
                stack.pop()
        else:
            stack.append(part)
    if stack and stack[0] == "..":
        return None
    return PurePosixPath(*stack)


def inspect_sdist(archive: Path) -> dict:
    import tomllib

    report: dict = {
        "schema": SDIST_REPORT_SCHEMA,
        "archive": archive.name,
        "missing": [],
        "errors": [],
        "path_dependencies": [],
    }
    with tarfile.open(archive, "r:gz") as tar:
        members = {member.name: member for member in tar.getmembers() if member.isfile()}

        def read(name: str) -> bytes:
            handle = tar.extractfile(members[name])
            if handle is None:
                raise HelperError(f"Cannot read archive member: {name}")
            return handle.read()

        tops = {PurePosixPath(name).parts[0] for name in members}
        stray = [name for name in members if len(PurePosixPath(name).parts) < 2]
        if len(tops) != 1 or stray:
            raise HelperError(f"sdist must have exactly one root directory: {sorted(tops)}")
        root = tops.pop()
        report["root"] = root

        for required in ("PKG-INFO", "pyproject.toml"):
            if f"{root}/{required}" not in members:
                report["missing"].append(required)
        if report["missing"]:
            report["status"] = "failed"
            return report

        pyproject = tomllib.loads(read(f"{root}/pyproject.toml").decode("utf-8"))
        project = pyproject.get("project", {})
        name, version = project.get("name"), project.get("version")
        if not name or not version:
            report["errors"].append("pyproject.toml is missing project.name or project.version")
            report["status"] = "failed"
            return report
        report["project"] = {"name": name, "version": version}

        pkg_info: dict[str, str] = {}
        for line in read(f"{root}/PKG-INFO").decode("utf-8").splitlines():
            if not line.strip():
                break
            if ": " in line:
                key, value = line.split(": ", 1)
                pkg_info[key] = value
        normalized = pkg_info.get("Name", "").replace("_", "-").lower()
        if normalized != name.replace("_", "-").lower() or pkg_info.get("Version") != version:
            report["errors"].append(
                f"PKG-INFO identity {pkg_info.get('Name')} {pkg_info.get('Version')} "
                f"differs from pyproject {name} {version}")

        # Maturin rewrites this path inside the sdist to the embedded crate
        # tree (for example "c-two/sdk/python/native/Cargo.toml"), so it must
        # be read from the archive's own pyproject, never from the repository.
        manifest_path = pyproject.get("tool", {}).get("maturin", {}).get("manifest-path", "Cargo.toml")
        report["manifest_path"] = manifest_path
        manifest_member = str(PurePosixPath(root, *PurePosixPath(manifest_path).parts))
        if manifest_member not in members:
            report["missing"].append(manifest_path)
            report["status"] = "failed"
            return report

        pending = [manifest_member]
        visited: set[str] = set()
        workspace_roots: dict[str, tuple[str, dict] | None] = {}
        while pending:
            cargo = pending.pop()
            if cargo in visited:
                continue
            visited.add(cargo)
            document = tomllib.loads(read(cargo).decode("utf-8"))
            base = PurePosixPath(cargo).parent
            if str(base) not in workspace_roots:
                workspace_roots[str(base)] = _find_workspace_root(cargo, members, read)
            workspace = workspace_roots[str(base)]
            workspace_manifest = workspace[0] if workspace else None
            workspace_document = workspace[1] if workspace else None

            tables = ROOT_DEPENDENCY_TABLES if cargo == manifest_member else DEPENDENCY_TABLES
            specs = _dependency_specs(document, tables)
            edges: list[tuple[str, str, PurePosixPath]] = [
                (dependency, spec["path"], base)
                for dependency, spec in specs
                if "path" in spec
            ]
            if workspace_document is not None:
                workspace_directory = PurePosixPath(workspace_manifest).parent
                workspace_dependencies = workspace_document.get("workspace", {}).get("dependencies", {})
                for dependency, spec in specs:
                    inherited = workspace_dependencies.get(dependency)
                    if spec.get("workspace") is True and isinstance(inherited, dict) and "path" in inherited:
                        edges.append((dependency, inherited["path"], workspace_directory))

            for dependency, relative, base_dir in sorted(edges):
                target = _resolve_dependency_directory(base_dir, relative)
                if target is None:
                    report["errors"].append(
                        f"{cargo} dependency {dependency} path {relative} escapes the archive root")
                    continue
                directory = str(target)
                cargo_name = f"{directory}/Cargo.toml"
                sources = [member for member in members
                           if member.startswith(f"{directory}/src/") and member.endswith(".rs")]
                report["path_dependencies"].append({
                    "from": cargo,
                    "name": dependency,
                    "directory": directory,
                    "cargo_manifest": cargo_name in members,
                    "rust_sources": len(sources),
                })
                if cargo_name not in members:
                    report["missing"].append(f"{relative} ({cargo_name})")
                elif not sources:
                    report["errors"].append(
                        f"embedded crate {directory} (from {cargo}) has no .rs files under src/")
                else:
                    pending.append(cargo_name)
        report["cargo_manifests"] = len(visited)
        report["workspace_roots"] = sorted(
            {manifest for manifest, _ in (value for value in workspace_roots.values() if value)})
    report["status"] = "passed" if not report["missing"] and not report["errors"] else "failed"
    return report


def command_inspect_sdist(options: argparse.Namespace) -> int:
    report = inspect_sdist(Path(options.archive))
    if options.source_sha:
        report["source_commit_sha"] = options.source_sha
    if options.output:
        Path(options.output).write_text(json.dumps(report, indent=2, sort_keys=True) + "\n",
                                        encoding="utf-8")
    print(json.dumps({key: report[key] for key in ("status", "missing", "errors")}, indent=2))
    return 0 if report["status"] == "passed" else 1


def java_filenames(version: str) -> tuple[str, str, str, str]:
    validate_java_version(version)
    prefix = f"{JAVA_ARTIFACT}-{version}"
    return tuple(f"{prefix}{suffix}" for suffix in (".jar", "-sources.jar", "-javadoc.jar", ".pom"))


def pe_machine(stream, size: int) -> int | None:
    header = stream.read(64)
    if len(header) != 64 or header[:2] != b"MZ":
        return None
    offset = int.from_bytes(header[60:64], "little")
    if not 64 <= offset <= size - 24:
        return None
    stream.seek(offset)
    signature = stream.read(6)
    if signature[:4] == b"PE\0\0" and len(signature) == 6:
        return int.from_bytes(signature[4:6], "little")
    return None


def command_verify_pe(options: argparse.Namespace) -> int:
    expected = {"x86_64-pc-windows-msvc": 0x8664, "aarch64-pc-windows-msvc": 0xAA64}
    path = Path(options.file)
    with path.open("rb") as stream:
        machine = pe_machine(stream, path.stat().st_size)
    if machine != expected[options.target]:
        raise HelperError(f"{path} has an invalid PE machine for {options.target}")
    return 0


def verify_java_native_header(archive: zipfile.ZipFile, platform: str, member: str) -> None:
    with archive.open(member) as stream:
        header = stream.read(64)
        if platform == "linux-x86_64":
            matches = (len(header) == 64 and header[:6] == b"\x7fELF\x02\x01"
                       and int.from_bytes(header[18:20], "little") == 62)
        elif platform == "macos-arm64":
            matches = (len(header) >= 32 and header[:4] == b"\xcf\xfa\xed\xfe"
                       and int.from_bytes(header[4:8], "little") == 0x0100000c)
        else:
            stream.seek(0)
            matches = pe_machine(stream, archive.getinfo(member).file_size) == 0x8664
    if not matches:
        raise HelperError(f"{member} has an invalid {platform} binary header")


def inspect_java(root: Path, version: str, fastdb_version: str, source_sha: str) -> dict:
    main, sources, javadoc, pom = (root / name for name in java_filenames(version))
    if not re.fullmatch(r"[0-9a-f]{40}", source_sha):
        raise HelperError("Java inspection requires an exact source commit SHA")
    library_members = {platform: f"META-INF/native/{platform}/{library}"
                       for platform, library in JAVA_NATIVE_LIBRARIES.items()}
    try:
        for path, required in (
            (main, {"io/ctwo/Runtime.class", "META-INF/LICENSE", *library_members.values()}),
            (sources, {"io/ctwo/Runtime.java", "META-INF/LICENSE"}),
            (javadoc, {"index.html"}),
        ):
            with zipfile.ZipFile(path) as archive:
                names = archive.namelist()
                if len(names) != len(set(names)):
                    raise HelperError(f"{path.name} has duplicate members")
                missing = required - set(names)
                if missing:
                    raise HelperError(f"{path.name} is missing {sorted(missing)}")
                if path == sources and any(name.startswith("META-INF/native/") for name in names):
                    raise HelperError("sources JAR contains META-INF/native/ entries")
                if path == main:
                    for platform, member in library_members.items():
                        verify_java_native_header(archive, platform, member)
    except (OSError, zipfile.BadZipFile) as error:
        raise HelperError(f"cannot inspect Java packages: {error}") from error

    project = read_pom(pom)
    for field, expected in (("groupId", MAVEN_GROUP), ("artifactId", JAVA_ARTIFACT), ("version", version)):
        if project.findtext(f"m:{field}", namespaces=POM_NAMESPACE) != expected:
            raise HelperError(f"POM {field} must be {expected!r}")
    verify_fastdb_java(project, fastdb_version)
    return {
        "schema": JAVA_INSPECT_SCHEMA,
        "source_commit_sha": source_sha,
        "version": version,
        "fastdb_version": fastdb_version,
        "files": {path.name: sha256_file(path) for path in (main, sources, javadoc, pom)},
        "status": "passed",
    }


def command_inspect_java(options: argparse.Namespace) -> int:
    report = inspect_java(Path(options.root), options.version, options.expect_fastdb_version, options.source_sha)
    Path(options.output).write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"inspected Java packages for {options.version}")
    return 0


def verify_java_receipts(java: list[dict], receipts: dict, meta: dict, source_sha: str) -> None:
    version = meta.get("java_version")
    filenames = java_filenames(version)
    hashes = {entry["name"]: entry["sha256"] for entry in java}
    if len(java) != len(hashes) or set(hashes) != set(filenames):
        raise HelperError(f"Java inventory must contain exactly {list(filenames)}")
    expected_receipts = {"java-inspect.json", *(f"java-smoke-{platform}.json" for platform in JAVA_NATIVE_LIBRARIES)}
    if {name for name in receipts if name.startswith(("java-inspect", "java-smoke-"))} != expected_receipts:
        raise HelperError(f"Java evidence must contain exactly {sorted(expected_receipts)}")

    def require_receipt(name: str, schema: str) -> dict:
        receipt = receipts.get(name)
        if (not isinstance(receipt, dict) or receipt.get("schema") != schema
                or receipt.get("status") != "passed"
                or receipt.get("source_commit_sha") != source_sha
                or receipt.get("version") != version
                or receipt.get("fastdb_version") != meta.get("fastdb_java_version")):
            raise HelperError(f"{name} does not bind the passing Java and FastDB versions to {source_sha}")
        return receipt

    if require_receipt("java-inspect.json", JAVA_INSPECT_SCHEMA).get("files") != hashes:
        raise HelperError("java-inspect.json SHA-256 inventory differs from the retained Java files")
    for platform in JAVA_NATIVE_LIBRARIES:
        name = f"java-smoke-{platform}.json"
        receipt = require_receipt(name, JAVA_SMOKE_SCHEMA)
        if receipt.get("platform") != platform or receipt.get("jar_sha256") != hashes[filenames[0]]:
            raise HelperError(f"{name} does not bind the retained main JAR SHA-256 and platform")


def _python_abi_pair(python: str) -> tuple[str, str]:
    """Map an advertised CPython row like ``3.12``/``3.14t`` to its exact tag pair."""
    value = str(python).strip().lower()
    if not re.fullmatch(r"3\.\d{2}t?", value):
        raise HelperError(f"unsupported advertised Python row: {python!r}")
    interpreter = "cp" + value.removesuffix("t").replace(".", "")
    abi = interpreter + ("t" if value.endswith("t") else "")
    return interpreter, abi


def wheel_platform_matches_target(platform: str, target: str, *, allow_universal: bool = False) -> bool:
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
    prefix_ok = (platform.startswith(("linux_", "manylinux"))
                 if system == "linux" else platform.startswith("macosx_"))
    return prefix_ok and (platform.endswith("_" + architecture)
                          or (allow_universal and system == "macos" and platform.endswith("_universal2")))


def target_supports_python(target: str, python: str) -> bool:
    # Windows ARM64 CPython distributions start at 3.11.
    return (target, python) != ("aarch64-pc-windows-msvc", "3.10")


def _require_receipt(condition: object, name: str, message: str) -> None:
    if not condition:
        raise HelperError(f"receipt {name} {message}")


def _receipt_object(value: object) -> dict:
    return value if isinstance(value, dict) else {}


def _receipt_identity(entry: dict) -> tuple[str, str]:
    return str(entry.get("name", "")), str(entry.get("sha256", ""))


def _bound_artifact(name: str, artifacts: list, predicate, label: str) -> dict:
    matches = [entry for entry in artifacts if isinstance(entry, dict) and predicate(entry)]
    _require_receipt(len(matches) == 1, name, f"does not bind exactly one {label}")
    return matches[0]


def _validate_lifecycle(name: str, payload: dict, source_sha: str, c_two_version: str,
                        target: str, c4_version: str, conduit: dict) -> tuple[tuple[str, str], tuple[str, str]]:
    def require(condition: object, message: str) -> None:
        _require_receipt(condition, name, message)

    require(payload.get("schema") == LIFECYCLE_SCHEMA, "schema mismatch")
    require(payload.get("status") == "passed", "status is not passed")
    require(payload.get("source_commit_sha") == source_sha, f"does not bind source sha {source_sha}")
    base = _receipt_object(payload.get("base_install"))
    require(base.get("status") == "passed" and base.get("transports") == ["thread", "ipc"]
            and base.get("optional_dependencies_present") is False
            and base.get("optional_modules_loaded") is False,
            "does not prove a dependency-free base installation")
    checks = payload.get("checks")
    require(isinstance(checks, list) and len(checks) == 2,
            "does not record both consumer checks")
    transports = []
    for check in checks:
        check = _receipt_object(check)
        require(check.get("status") == "passed", "has a non-passing consumer check")
        transport = check.get("transport")
        require(transport in ("direct", "relay"), f"has invalid transport {transport!r}")
        transports.append(transport)
        require(check.get("observed_mode") == ("ipc" if transport == "direct" else "http"),
                f"{transport} observed_mode is inconsistent")
        require(check.get("held_view_invalidated") is True, f"{transport} did not invalidate held views")
        installed = _receipt_object(check.get("versions")).get("c-two")
        require(installed == c_two_version,
                f"{transport} installed c-two version {installed!r} does not match {c_two_version!r}")
    require(set(transports) == {"direct", "relay"}, "transports are not direct+relay")
    require(payload.get("borrowed_inputs_invalidated") == 4, "borrowed_inputs_invalidated is not 4")
    cleanup = _receipt_object(payload.get("cleanup"))
    for key in ("host_orderly_shutdown", "processes_exited", "temporary_directory_removed"):
        require(cleanup.get(key) is True, f"cleanup.{key} is not true")
    require(not cleanup.get("errors"), f"cleanup errors {cleanup.get('errors')!r}")

    artifacts = payload.get("artifacts")
    require(isinstance(artifacts, list) and all(isinstance(entry, dict) for entry in artifacts),
            "has no valid artifact inventory")
    ctwo = _bound_artifact(name, artifacts, lambda entry: entry.get("distribution") == "c-two", "c-two wheel")
    fastdb = _bound_artifact(name, artifacts, lambda entry: entry.get("distribution") == "fastdb4py", "FastDB wheel")
    c4 = _bound_artifact(name, artifacts, lambda entry: str(entry.get("name", "")).startswith("c4-"), "c4 executable")
    require(ctwo.get("version") == c_two_version,
            f"c-two wheel version {ctwo.get('version')!r} does not match {c_two_version!r}")
    windows = target.endswith("-pc-windows-msvc")
    conduit_name = f"c4-{target}{'.exe' if windows else ''}"
    require(c4.get("name") == conduit_name, f"conduit artifact does not match {conduit_name}")
    require(conduit.get(conduit_name) == c4.get("sha256") and conduit_name in conduit,
            f"conduit bytes do not match the retained {conduit_name}")
    require(payload.get("conduit_version") == f"c4 {c4_version}",
            f"conduit_version {payload.get('conduit_version')!r} does not match 'c4 {c4_version}'")
    if windows:
        platform, machine = ("win-arm64", 0xAA64) if target.startswith("aarch64") else ("win-amd64", 0x8664)
        facts = _receipt_object(payload.get("native_architecture"))
        require(facts.get("python_platform") == platform, f"did not use native {platform} Python")
        machines = _receipt_object(facts.get("pe_machines"))
        require(machines and all(value == machine for value in machines.values()),
                f"PE machines do not match {platform}")
        for artifact in artifacts:
            artifact_name, _ = _receipt_identity(artifact)
            require(artifact_name and any(member == artifact_name or member.startswith(artifact_name + "/")
                                          for member in machines),
                    f"lacks native PE evidence for {artifact_name}")
    return _receipt_identity(ctwo), _receipt_identity(fastdb)


def _fastdb_decision_wheel(name: str, decision: dict, listing: dict, sdist: dict) -> tuple[str, str]:
    filename, digest = decision.get("filename"), decision.get("sha256")
    _require_receipt(isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest),
                     name, "has no FastDB decision SHA-256")
    if decision.get("mode") == "wheel":
        _require_receipt(isinstance(filename, str) and listing.get(filename) == digest,
                         name, f"fastdb wheel {filename} is not the verified published file from rc-fastdb-public.json")
        return filename, digest
    _require_receipt(decision.get("mode") == "sdist", name, "fastdb decision has no wheel/sdist mode")
    _require_receipt((filename, digest) == _receipt_identity(sdist),
                     name, "fastdb sdist name/SHA-256 does not match the single retained verified sdist")
    built = _receipt_object(decision.get("built_wheel"))
    _require_receipt(built.get("derived_from_sdist_sha256") == digest, name,
                     "built-wheel derivation does not match its own sdist sha256")
    wheel = _receipt_identity(built)
    _require_receipt(wheel[0].endswith(".whl") and re.fullmatch(r"[0-9a-f]{64}", wheel[1]),
                     name, "sdist decision has no valid built_wheel")
    return wheel


def _validate_sdist_receipts(receipts: dict, sdist: list[dict], source_sha: str,
                             meta: dict, conduit: dict, listing: dict, fastdb_sdist: dict) -> None:
    if not sdist and not any(name in receipts for name in ("sdist-inspect.json", "sdist-proof.json")):
        return
    name = "sdist-inspect.json"
    _require_receipt(len(sdist) == 1, name, "requires one retained C-Two sdist")
    c_two_version = meta.get("c_two_version")
    inspect = _receipt_object(receipts.get(name))
    _require_receipt(inspect.get("schema") == SDIST_REPORT_SCHEMA and inspect.get("status") == "passed"
                     and inspect.get("source_commit_sha") == source_sha, name, "schema/status/source mismatch")
    _require_receipt(inspect.get("archive") == sdist[0]["name"], name, "archive mismatch")
    project = _receipt_object(inspect.get("project"))
    _require_receipt(str(project.get("name", "")).replace("_", "-").lower() == "c-two"
                     and project.get("version") == c_two_version,
                     name, f"project metadata does not match c-two {c_two_version!r}")

    name = "sdist-proof.json"
    proof = _receipt_object(receipts.get(name))
    def require(condition: object, message: str) -> None:
        _require_receipt(condition, name, message)

    require(proof.get("schema") == SDIST_PROOF_SCHEMA and proof.get("status") == "executed"
            and proof.get("source_commit_sha") == source_sha, "schema/status/source mismatch")
    require(_receipt_identity(_receipt_object(proof.get("sdist"))) == _receipt_identity(sdist[0]),
            "does not bind the manifest sdist bytes")
    isolated = _receipt_identity(_receipt_object(proof.get("isolated_wheel")))
    distribution, version, _, _ = _parse_candidate_wheel(isolated[0])
    require(isolated[0].startswith(f"c_two-{c_two_version}-") and distribution == "c-two"
            and str(version) == c_two_version and re.fullmatch(r"[0-9a-f]{64}", isolated[1]),
            f"isolated_wheel {isolated[0]!r} does not match c-two {c_two_version}")
    require(proof.get("link_mode") == "system", "link_mode is not the packaged-consumer system mode")
    require(proof.get("standalone_import") == "passed", "standalone import did not pass")
    lifecycle = _receipt_object(proof.get("lifecycle"))
    ctwo, fastdb = _validate_lifecycle(f"{name} lifecycle", lifecycle, source_sha, c_two_version,
                                     "x86_64-unknown-linux-gnu", meta.get("c4_version"), conduit)
    require(ctwo == isolated, "lifecycle did not consume the recorded derived wheel")
    decision = _receipt_object(proof.get("fastdb"))
    require(decision.get("mode") == "wheel"
            and fastdb == _fastdb_decision_wheel(name, decision, listing, fastdb_sdist),
            "lifecycle FastDB bytes differ from its wheel decision")
    sdk = _receipt_object(proof.get("sdk"))
    require(sdk.get("version") == meta.get("fastdb_core_version") and sdk.get("version")
            and sdk.get("source_sha") == meta.get("fastdb_source_rev") and sdk.get("source_sha"),
            "Core SDK source/version mismatch")
    bundled = proof.get("bundled_fastdb_libs")
    elf = _receipt_object(proof.get("elf_dynamic"))
    needed = elf.get("needed")
    require(isinstance(bundled, list) and any(isinstance(entry, str) and "libfastdb" in entry for entry in bundled)
            and isinstance(needed, list) and any(isinstance(entry, str) and "libfastdb" in entry for entry in needed),
            "has no bundled FastDB runtime dependency")
    runpath = elf.get("runpath")
    require(isinstance(runpath, str) and all(part.startswith("$ORIGIN/") for part in runpath.split(":")),
            "runtime search paths are not wheel-relative")


def _parse_candidate_wheel(name: str):
    from packaging.utils import InvalidWheelFilename, parse_wheel_filename

    try:
        return parse_wheel_filename(name)
    except (InvalidWheelFilename, ValueError) as error:
        raise HelperError(f"invalid wheel filename {name!r}: {error}") from error


def _validate_candidate_bindings(options: argparse.Namespace, problems: list[str],
                                 conduit: list[dict], wheels: list[dict], sdist: list[dict],
                                 fastdb_proof: list[dict], receipts: dict, meta: dict) -> int:
    """Bind the installed consumers to their ABI rows and retained artifacts."""
    conduit_by_name = {entry["name"]: entry["sha256"] for entry in conduit}
    targets = {name.removeprefix("c4-").removesuffix(".exe") for name in conduit_by_name}
    expected = {(target, python) for target in targets for python in options.expect_abi_python
                if target_supports_python(target, python)}
    allowed_pairs = {_python_abi_pair(python) for python in options.expect_abi_python}
    c_two_version = meta.get("c_two_version") or options.expect_wheel_version
    wheels_by_identity = {_receipt_identity(entry): entry for entry in wheels}
    if allowed_pairs or options.expect_wheel_name or options.expect_wheel_version:
        for entry in wheels:
            name = entry["name"]
            distribution, version, _, tags = _parse_candidate_wheel(name)
            if options.expect_wheel_name:
                expected_distribution = options.expect_wheel_name.replace("_", "-").lower()
                if distribution != expected_distribution:
                    problems.append(f"wheel {name} distribution is {distribution}, expected {expected_distribution}")
            if options.expect_wheel_version and str(version) != options.expect_wheel_version:
                problems.append(f"wheel {name} version is {version}, expected {options.expect_wheel_version}")
            if allowed_pairs and len({(tag.interpreter, tag.abi) for tag in tags} & allowed_pairs) != 1:
                problems.append(f"wheel {name} does not carry exactly one advertised ABI pair")

    listing_payload = _receipt_object(receipts.get("rc-fastdb-public.json"))
    listing_files = listing_payload.get("files")
    listing = {
        file["filename"]: file["sha256"]
        for file in (listing_files if isinstance(listing_files, list) else [])
        if isinstance(file, dict) and isinstance(file.get("filename"), str)
        and isinstance(file.get("sha256"), str)
    }
    sdists = [entry for entry in fastdb_proof if entry["name"].endswith(".tar.gz")]
    fastdb_sdist = sdists[0] if len(sdists) == 1 else {}
    if fastdb_proof or options.expect_fastdb_proof:
        if not fastdb_sdist:
            problems.append(f"expected exactly one retained FastDB sdist, found {len(sdists)}")
        elif listing.get(fastdb_sdist["name"]) != fastdb_sdist["sha256"]:
            problems.append(f"retained FastDB sdist {fastdb_sdist['name']} does not match the verified published listing")
        if "fastdb_sdist_sha256" in meta and fastdb_sdist.get("sha256") != meta["fastdb_sdist_sha256"]:
            problems.append("retained FastDB sdist does not match meta.fastdb_sdist_sha256")

    rows = {}
    consumed_wheels = set()
    for name, payload in sorted(receipts.items()):
        if not name.startswith("abi-"):
            continue
        payload = _receipt_object(payload)
        row = _receipt_object(payload.get("row"))
        target, python = str(row.get("target", "")), str(row.get("python", ""))
        key = (target, python)
        if key in rows:
            problems.append(f"duplicate ABI row {target}/{python}: {name} and {rows[key][0]}")
            continue
        rows[key] = (name, payload)
    for target, python in sorted(expected - rows.keys()):
        problems.append(f"missing ABI row {target}/{python}")
    for target, python in sorted(rows.keys() - expected):
        problems.append(f"unexpected ABI row {target}/{python}")

    cp312 = {}
    for (target, python), (name, payload) in sorted(rows.items()):
        if (target, python) not in expected:
            continue
        try:
            ctwo, fastdb = _validate_lifecycle(name, payload, options.source_sha, c_two_version,
                                             target, meta.get("c4_version"), conduit_by_name)
            _require_receipt(ctwo in wheels_by_identity, name,
                             f"c-two wheel {ctwo[0]} is not a retained wheel with those bytes")
            consumed_wheels.add(ctwo)
            _, _, _, tags = _parse_candidate_wheel(ctwo[0])
            platforms = {t for t in targets if any(wheel_platform_matches_target(tag.platform, t) for tag in tags)}
            _require_receipt(platforms == {target}, name, f"wheel platform does not match row target {target}")
            pair = _python_abi_pair(python)
            _require_receipt(any((tag.interpreter, tag.abi) == pair for tag in tags), name,
                             f"wheel {ctwo[0]} does not carry the {pair[0]}-{pair[1]} tag of row python {python}")
            recorded = _receipt_object(payload.get("wheel_abi"))
            _require_receipt((recorded.get("interpreter"), recorded.get("abi")) == pair, name,
                             f"wheel_abi {recorded} differs from row python {python}")
            decision = _receipt_object(payload.get("fastdb"))
            _require_receipt(fastdb == _fastdb_decision_wheel(name, decision, listing, fastdb_sdist),
                             name, "consumed FastDB wheel differs from its decision")
            if python == "3.12":
                cp312[target] = (ctwo, fastdb)
        except HelperError as error:
            problems.append(str(error))
    if allowed_pairs:
        for name, _ in sorted(wheels_by_identity.keys() - consumed_wheels):
            problems.append(f"retained wheel {name} is not consumed by any ABI row")

    if fastdb_proof or options.expect_fastdb_proof:
        try:
            _validate_fastdb_proof(receipts, meta.get("fastdb_version"), fastdb_proof,
                                   fastdb_sdist, listing, targets, cp312)
        except HelperError as error:
            problems.append(str(error))
    for target in sorted(t for t in targets if t.endswith("-pc-windows-msvc")):
        try:
            _validate_standard_user(receipts, target, options.source_sha, c_two_version,
                                    meta.get("c4_version"), conduit_by_name, cp312.get(target))
        except HelperError as error:
            problems.append(str(error))
    try:
        _validate_sdist_receipts(receipts, sdist, options.source_sha, meta,
                                 conduit_by_name, listing, fastdb_sdist)
    except HelperError as error:
        problems.append(str(error))
    return len(rows)


def _validate_standard_user(receipts: dict, target: str, source_sha: str, c_two_version: str,
                            c4_version: str, conduit: dict, cp312: tuple | None) -> None:
    standard_name = f"standard-user-{target}.json"
    standard = _receipt_object(receipts.get(standard_name))
    identity = _receipt_object(standard.get("identity"))
    _require_receipt(identity.get("administrator") is False, standard_name,
                     "was not run by a non-administrator identity")
    identities = _validate_lifecycle(standard_name, standard, source_sha, c_two_version, target, c4_version, conduit)
    _require_receipt(identities == cp312, standard_name,
                     "did not consume the same C-Two and FastDB wheels as the cp312 ABI row")
    name = standard_name + ".wrapper.json"
    wrapper = _receipt_object(receipts.get(name))
    _require_receipt(wrapper.get("schema") == STANDARD_USER_WRAPPER_SCHEMA, name, "wrapper schema mismatch")
    _require_receipt(wrapper.get("status") == "passed", name, "wrapper status is not passed")
    _require_receipt(wrapper.get("helper_receipt") == standard_name, name,
                     f"helper_receipt does not match {standard_name}")
    _require_receipt(wrapper.get("source_commit_sha") == source_sha, name,
                     f"does not bind source sha {source_sha}")
    _require_receipt(not wrapper.get("errors"), name, f"wrapper errors {wrapper.get('errors')!r}")
    cleanup = _receipt_object(wrapper.get("cleanup"))
    for key in ("processes_exited", "workspace_removed", "account_removed"):
        _require_receipt(cleanup.get(key) is True, name, f"wrapper cleanup.{key} is not true")


def _validate_fastdb_proof(receipts: dict, version: str, proof: list[dict], sdist: dict,
                          listing: dict, targets: set[str], cp312: dict) -> None:
    wheels = {_receipt_identity(entry) for entry in proof if entry["name"].endswith(".whl")}
    provisioning = {"fastdb-sdist.json", *(f"fastdb-{target}.json" for target in targets)}
    if {name for name in receipts if name.startswith("fastdb-")} != provisioning:
        raise HelperError(f"FastDB provisioning receipts must be exactly {sorted(provisioning)}")
    for name in sorted(provisioning):
        decision = _receipt_object(receipts.get(name))
        _require_receipt(decision.get("schema") == "c-two.fastdb-release.resolution.v1"
                         and decision.get("project") == "fastdb4py" and version
                         and decision.get("version") == version, name, "provisioning identity mismatch")
        if name == "fastdb-sdist.json":
            _require_receipt(decision.get("mode") == "sdist" and sdist
                             and (decision.get("filename"), decision.get("sha256")) == _receipt_identity(sdist),
                             name, "does not bind the retained FastDB sdist")
            continue
        target = name.removeprefix("fastdb-").removesuffix(".json")
        wheel = _fastdb_decision_wheel(name, decision, listing, sdist)
        _require_receipt(wheel in wheels, name, f"FastDB proof wheel {wheel[0]} is not a distinct retained wheel")
        distribution, wheel_version, _, tags = _parse_candidate_wheel(wheel[0])
        _require_receipt(distribution == "fastdb4py" and str(wheel_version) == version,
                         name, f"FastDB proof wheel {wheel[0]} distribution/version mismatch")
        _require_receipt(any((tag.interpreter, tag.abi) == ("cp312", "cp312")
                             and wheel_platform_matches_target(tag.platform, target, allow_universal=True)
                             for tag in tags),
                         name, f"FastDB proof wheel {wheel[0]} does not support the cp312 target {target}")
        _require_receipt(target in cp312 and cp312[target][1] == wheel, name,
                         f"FastDB proof wheel {wheel[0]} differs from the verified cp312 ABI row")
        wheels.remove(wheel)
    if wheels:
        raise HelperError(f"retained FastDB wheels are unbound by cp312 provisioning receipts: {sorted(wheels)}")


def command_manifest(options: argparse.Namespace) -> int:
    root = Path(options.root)
    output = Path(options.output)
    files = sorted(path for path in root.rglob("*")
                   if path.is_file() and path.name != output.name and not path.name.endswith(".sha256"))

    cli: list[dict] = []
    conduit: list[dict] = []
    wheels: list[dict] = []
    java: list[dict] = []
    sdist: list[dict] = []
    fastdb_proof: list[dict] = []
    installers: list[dict] = []
    receipts: list[dict] = []
    problems: list[str] = []
    for path in files:
        name = path.name
        if not sidecar_for(path).is_file():
            problems.append(f"missing sidecar for {path.relative_to(root)}")
        if name in INSTALLER_NAMES:
            # Host-provided installers are their own asset kind; they are
            # never counted as CLI executables or product packages.
            installers.append(artifact_entry(path))
        elif name.startswith("c3-") and not name.endswith((".json", ".whl", ".tar.gz")):
            cli.append(artifact_entry(path))
        elif name.startswith("c4-") and not name.endswith((".json", ".whl", ".tar.gz")):
            conduit.append(artifact_entry(path))
        elif name.startswith("fastdb4py-") and name.endswith((".whl", ".tar.gz")):
            fastdb_proof.append(artifact_entry(path))
        elif name in FASTDB_PROOF_NAMES:
            # Verbatim upstream license evidence for the statically linked
            # FastDB core; dependency proof, not a C-Two publishable.
            fastdb_proof.append(artifact_entry(path))
        elif name.startswith(f"{JAVA_ARTIFACT}-") and name.endswith((".jar", ".pom")):
            if options.java_prefix and not name.startswith(options.java_prefix):
                problems.append(f"unexpected Java name {name}, expected prefix {options.java_prefix}")
            java.append(artifact_entry(path))
        elif name.endswith(".whl"):
            if options.wheel_prefix and not name.startswith(options.wheel_prefix):
                problems.append(f"unexpected wheel name {name}, expected prefix {options.wheel_prefix}")
            else:
                wheels.append(artifact_entry(path))
        elif name.endswith(".tar.gz"):
            if name.startswith(options.sdist_prefix):
                sdist.append(artifact_entry(path))
            else:
                problems.append(f"unexpected archive name {name}, expected prefix {options.sdist_prefix}")
        elif name.endswith(".json"):
            receipts.append(artifact_entry(path))
        else:
            problems.append(f"unclassified candidate file {path.relative_to(root)}")

    expected_counts = {"cli": options.expect_cli, "conduit": options.expect_conduit, "wheels": options.expect_wheels,
                       "sdist": options.expect_sdist, "java": options.expect_java,
                       "fastdb_proof": options.expect_fastdb_proof,
                       "installers": options.expect_installers}
    actual_counts = {"cli": len(cli), "conduit": len(conduit), "wheels": len(wheels), "sdist": len(sdist), "java": len(java),
                     "fastdb_proof": len(fastdb_proof), "installers": len(installers)}
    for kind, expected in expected_counts.items():
        if expected is not None and actual_counts[kind] != expected:
            problems.append(f"expected {expected} {kind} artifacts, found {actual_counts[kind]}")
    for required in options.require_cli_name or []:
        if not any(entry["name"] == required for entry in cli):
            problems.append(f"missing required CLI artifact {required}")

    for required in options.require_conduit_name:
        if not any(entry["name"] == required for entry in conduit):
            problems.append(f"missing required conduit artifact {required}")
    if cli and conduit:
        cli_targets = {entry["name"].removeprefix("c3-").removesuffix(".exe") for entry in cli}
        conduit_targets = {entry["name"].removeprefix("c4-").removesuffix(".exe") for entry in conduit}
        if cli_targets != conduit_targets:
            problems.append("CLI and conduit target sets differ")

    receipts_by_prefix: dict[str, int] = {}
    unmatched: list[str] = []
    for entry in receipts:
        matched = False
        for prefix in options.expect_json_prefix or []:
            if entry["name"].startswith(prefix):
                receipts_by_prefix[prefix] = receipts_by_prefix.get(prefix, 0) + 1
                matched = True
        if not matched:
            unmatched.append(entry["name"])
    if unmatched:
        problems.append(f"receipts without an expected prefix: {sorted(unmatched)}")
    for expected in options.expect_json_count or []:
        prefix, count = expected.rsplit("=", 1)
        if receipts_by_prefix.get(prefix, 0) != int(count):
            problems.append(f"expected {count} receipts with prefix {prefix!r}, "
                            f"found {receipts_by_prefix.get(prefix, 0)}")

    # Every receipt that reports a status must report a passing one; a
    # "skipped" row is retained evidence of a missing gate, not a pass.
    parsed_receipts: dict[str, dict | None] = {}
    for entry in receipts:
        try:
            parsed_receipts[entry["name"]] = json.loads(
                (root / entry["name"]).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            problems.append(f"unreadable receipt {entry['name']}: {error}")
            parsed_receipts[entry["name"]] = None
        status = (parsed_receipts[entry["name"]].get("status")
                  if isinstance(parsed_receipts[entry["name"]], dict) else None)
        if status is not None and status not in PASSING_RECEIPT_STATUSES:
            problems.append(f"receipt {entry['name']} has non-passing status {status!r}")

    # Receipts that claim to bind the candidate source must name exactly the
    # sha this manifest is being sealed for.
    for prefix in options.require_source_sha_prefix or []:
        for name, payload in sorted(parsed_receipts.items()):
            if not name.startswith(prefix):
                continue
            if not isinstance(payload, dict) or payload.get("source_commit_sha") != options.source_sha:
                problems.append(f"receipt {name} does not bind source sha {options.source_sha}")

    meta = dict(entry.split("=", 1) for entry in options.meta)
    if "c_two_version" in meta:
        try:
            validate_c_two_version(meta["c_two_version"])
        except HelperError as error:
            problems.append(str(error))
        if options.expect_wheel_version and options.expect_wheel_version != meta["c_two_version"]:
            problems.append(
                f"meta c_two_version {meta['c_two_version']!r} differs from "
                f"--expect-wheel-version {options.expect_wheel_version!r}"
            )
        expected_sdist_name = f"c_two-{meta['c_two_version']}.tar.gz"
        for entry in sdist:
            if entry["name"] != expected_sdist_name:
                problems.append(
                    f"sdist {entry['name']} does not match expected {expected_sdist_name}"
                )
    if java or options.expect_java_version or "java_version" in meta:
        if options.expect_java_version and meta.get("java_version") != options.expect_java_version:
            problems.append("meta java_version differs from --expect-java-version")
        try:
            verify_java_receipts(java, parsed_receipts, meta, options.source_sha)
        except HelperError as error:
            problems.append(str(error))
    if "c3_version" in meta:
        try:
            validate_c3_version(meta["c3_version"])
        except HelperError as error:
            problems.append(str(error))

    if conduit or options.expect_abi_python or "c4_version" in meta:
        try:
            validate_c4_version(meta.get("c4_version"))
        except HelperError as error:
            problems.append(str(error))

    abi_rows = _validate_candidate_bindings(
        options, problems, conduit, wheels, sdist, fastdb_proof, parsed_receipts, meta)

    if problems:
        for problem in problems:
            print(f"error: {problem}", file=sys.stderr)
        return 1

    manifest = {
        "schema": MANIFEST_SCHEMA,
        "source_commit_sha": options.source_sha,
        "event": options.event,
        "ref": options.ref,
        "meta": meta,
        "counts": {**actual_counts, "abi_rows": abi_rows,
                   "receipts_by_prefix": receipts_by_prefix,
                   "receipts": len(receipts)},
        "cli": cli,
        "conduit": conduit,
        "wheels": wheels,
        "java": java,
        "sdist": sdist,
        "fastdb_proof": fastdb_proof,
        "installers": installers,
        "receipts": receipts,
    }
    output.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    sidecar_for(output).write_text(f"{sha256_file(output)}  {output.name}\n", encoding="utf-8")
    print(f"manifest {output} cli={len(cli)} conduit={len(conduit)} wheels={len(wheels)} sdist={len(sdist)} "
          f"java={len(java)} fastdb_proof={len(fastdb_proof)} installers={len(installers)} receipts={len(receipts)}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)

    checksum = commands.add_parser("checksum", help="Write .sha256 sidecars")
    checksum.add_argument("files", nargs="+")
    checksum.set_defaults(handler=command_checksum)

    verify = commands.add_parser("verify", help="Verify files against .sha256 sidecars")
    verify.add_argument("files", nargs="+")
    verify.set_defaults(handler=command_verify)

    verify_pe = commands.add_parser("verify-pe", help="Verify the PE machine for a Windows target")
    verify_pe.add_argument("file")
    verify_pe.add_argument("--target", required=True,
                           choices=("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"))
    verify_pe.set_defaults(handler=command_verify_pe)

    inspect = commands.add_parser("inspect-sdist", help="Validate the sdist member tree")
    inspect.add_argument("archive")
    inspect.add_argument("--output", default=None)
    inspect.add_argument("--source-sha", default=None,
                         help="Stamp the sealed source sha into the inspection report")
    inspect.set_defaults(handler=command_inspect_sdist)

    inspect_java_parser = commands.add_parser("inspect-java", help="Validate the Java Maven packages")
    inspect_java_parser.add_argument("--root", required=True)
    inspect_java_parser.add_argument("--version", required=True)
    inspect_java_parser.add_argument("--expect-fastdb-version", required=True)
    inspect_java_parser.add_argument("--source-sha", required=True)
    inspect_java_parser.add_argument("--output", required=True)
    inspect_java_parser.set_defaults(handler=command_inspect_java)

    manifest = commands.add_parser("manifest", help="Aggregate the promotion manifest")
    manifest.add_argument("--root", required=True)
    manifest.add_argument("--output", required=True)
    manifest.add_argument("--source-sha", required=True)
    manifest.add_argument("--event", default="")
    manifest.add_argument("--ref", default="")
    manifest.add_argument("--meta", action="append", default=[],
                          help="key=value provenance such as c_two_version=0.6.0")
    manifest.add_argument("--expect-cli", type=int, default=None)
    manifest.add_argument("--expect-conduit", type=int, default=None)
    manifest.add_argument("--expect-wheels", type=int, default=None)
    manifest.add_argument("--expect-java", type=int, default=None)
    manifest.add_argument("--java-prefix", default=None)
    manifest.add_argument("--expect-java-version", default=None)
    manifest.add_argument("--expect-sdist", type=int, default=None)
    manifest.add_argument("--expect-fastdb-proof", type=int, default=None)
    manifest.add_argument("--expect-installers", type=int, default=None)
    manifest.add_argument("--require-cli-name", action="append", default=[])
    manifest.add_argument("--require-conduit-name", action="append", default=[])
    manifest.add_argument("--wheel-prefix", default=None)
    manifest.add_argument("--sdist-prefix", default="c_two-")
    manifest.add_argument("--expect-wheel-name", default=None,
                          help="Distribution name every product wheel must carry")
    manifest.add_argument("--expect-wheel-version", default=None,
                          help="Version every product wheel must carry")
    manifest.add_argument("--expect-abi-python", action="append", default=[],
                          help="Advertised Python row such as 3.12 or 3.14t; activates the "
                               "exact target-x-ABI row-set and hash cross-binding validation")
    manifest.add_argument("--require-source-sha-prefix", action="append", default=[],
                          help="Receipt name prefix whose files must bind --source-sha")
    manifest.add_argument("--expect-json-prefix", action="append", default=[],
                          help="Receipt name prefix that every JSON receipt must match")
    manifest.add_argument("--expect-json-count", action="append", default=[],
                          help="prefix=count exact receipt count, such as abi-=35")
    manifest.set_defaults(handler=command_manifest)

    options = parser.parse_args(argv)
    try:
        return options.handler(options)
    except HelperError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
