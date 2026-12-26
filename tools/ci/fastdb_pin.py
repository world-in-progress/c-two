"""Read the exact FastDB dependency pins used by C-Two release and test tooling."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import os
from pathlib import Path
import re
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
VERSION = r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
OUTPUT_FIELDS = {
    "fastdb_version": "python_version",
    "fastdb_core_version": "core_version",
    "fastdb_java_version": "java_version",
    "fastdb_source_sha": "source_rev",
}


@dataclass(frozen=True)
class FastDBPin:
    python_version: str
    core_version: str
    java_version: str
    source_rev: str


def _toml_pin(path: Path, table: str, key: str, pattern: str) -> str:
    # Python 3.10 has no stdlib TOML parser. These declarations must be
    # unambiguous single-line exact pins in their owning tables.
    tables = re.split(r"(?m)^\s*\[([^\n]+)\][ \t]*(?:#[^\n]*)?$",
                      path.read_text(encoding="utf-8"))
    values = []
    for name, body in zip(tables[1::2], tables[2::2]):
        if name.strip() == table:
            values.extend(re.findall(rf"(?m)^[ \t]*{re.escape(key)}[ \t]*=[ \t]*(.+)$", body))
    match = re.fullmatch(pattern + r"\s*(?:#.*)?", values[0]) if len(values) == 1 else None
    if match is None:
        raise ValueError(f"{path}: [{table}].{key} must declare one exact FastDB pin")
    return match["pin"]


def load_fastdb_pin(root: Path = ROOT) -> FastDBPin:
    python_version = _toml_pin(
        root / "sdk/python/pyproject.toml", "project.optional-dependencies", "fastdb",
        rf'\[\s*"fastdb4py==(?P<pin>{VERSION})"\s*,?\s*\]',
    )
    codegen = root / "core/foundation/c2-codegen/Cargo.toml"
    rust_sdk = root / "sdk/rust/Cargo.toml"
    core_pattern = rf'"=(?P<pin>{VERSION})"'
    core_version = _toml_pin(codegen, "dependencies", "fastdb", core_pattern)
    if _toml_pin(rust_sdk, "dependencies", "fastdb", core_pattern) != core_version:
        raise ValueError(f"{rust_sdk}: FastDB Core version differs from {codegen}")

    pom = root / "sdk/java/pom.xml"
    ns = {"m": "http://maven.apache.org/POM/4.0.0"}
    dependencies = ET.parse(pom).getroot().findall("m:dependencies/m:dependency", ns)
    versions = [dep.findtext("m:version", default="", namespaces=ns).strip()
                for dep in dependencies
                if dep.findtext("m:groupId", namespaces=ns) == "io.github.world-in-progress"
                and dep.findtext("m:artifactId", namespaces=ns) == "fastdb-java"]
    if len(versions) != 1 or re.fullmatch(VERSION, versions[0]) is None:
        raise ValueError(f"{pom}: expected one exact io.github.world-in-progress:fastdb-java pin")

    cli = root / "cli/Cargo.toml"
    native = root / "sdk/python/native/Cargo.toml"
    revision_pattern = (r'\{\s*git\s*=\s*"https://github\.com/world-in-progress/fastdb"'
                        r'\s*,\s*rev\s*=\s*"(?P<pin>[0-9a-f]{40})"\s*,?\s*\}')
    source_rev = _toml_pin(cli, "patch.crates-io", "fastdb-sys", revision_pattern)
    if _toml_pin(native, "patch.crates-io", "fastdb-sys", revision_pattern) != source_rev:
        raise ValueError(f"{native}: FastDB source revision differs from {cli}")
    return FastDBPin(python_version, core_version, versions[0], source_rev)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--field", choices=OUTPUT_FIELDS.values())
    mode.add_argument("--emit-github", action="store_true")
    args = parser.parse_args()
    try:
        pin = load_fastdb_pin()
        if args.emit_github:
            with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
                for name, field in OUTPUT_FIELDS.items():
                    print(f"{name}={getattr(pin, field)}", file=output)
        else:
            print(getattr(pin, args.field))
    except (OSError, ValueError, ET.ParseError, KeyError) as error:
        parser.exit(1, f"error: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
