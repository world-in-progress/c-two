"""Validate that CI reads the FastDB pins from the package declarations."""

from dataclasses import asdict
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from tools.ci.fastdb_pin import FastDBPin, load_fastdb_pin  # noqa: E402

PIN_FILES = (
    "sdk/python/pyproject.toml",
    "core/foundation/c2-codegen/Cargo.toml",
    "sdk/rust/Cargo.toml",
    "sdk/java/pom.xml",
    "cli/Cargo.toml",
    "sdk/python/native/Cargo.toml",
)


@pytest.fixture
def repo(tmp_path):
    for name in PIN_FILES:
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / name, path)
    return tmp_path


def test_reads_all_exact_declarations(repo):
    current = load_fastdb_pin()
    assert load_fastdb_pin(repo) == current
    for index, field, new in (
        (0, "python_version", "8.9.10"),
        (1, "core_version", "7.8.9"),
        (2, "core_version", "7.8.9"),
        (3, "java_version", "9.10.11"),
        (4, "source_rev", "b" * 40),
        (5, "source_rev", "b" * 40),
    ):
        path = repo / PIN_FILES[index]
        path.write_text(path.read_text().replace(getattr(current, field), new))
    assert load_fastdb_pin(repo) == FastDBPin("8.9.10", "7.8.9", "9.10.11", "b" * 40)


@pytest.mark.parametrize(("index", "field", "new", "message"), [
    (0, "python_version", "*", "one exact FastDB pin"),
    (2, "core_version", "99.98.97", "Core version differs"),
    (3, "java_version", "${fastdb.version}", "expected one exact"),
    (4, "source_rev", "b" * 40, "source revision differs"),
    (5, "source_rev", "abcd", "one exact FastDB pin"),
])
def test_pin_drift_or_non_exact_declarations_fail_closed(repo, index, field, new, message):
    pin = load_fastdb_pin(repo)
    path = repo / PIN_FILES[index]
    path.write_text(path.read_text().replace(getattr(pin, field), new))
    with pytest.raises(ValueError, match=message):
        load_fastdb_pin(repo)


def test_cli_emits_the_pins_to_github_output(tmp_path):
    output = tmp_path / "output"
    output.write_text("existing=value\n")
    script = ROOT / "tools/ci/fastdb_pin.py"
    # -S ensures the CLI requires no third-party packages.
    subprocess.run([sys.executable, "-S", str(script), "--emit-github"],
                   env={**os.environ, "GITHUB_OUTPUT": str(output)}, cwd=tmp_path, check=True)
    pin = load_fastdb_pin()
    assert dict(line.split("=", 1) for line in output.read_text().splitlines()) == {
        "existing": "value",
        "fastdb_version": pin.python_version,
        "fastdb_core_version": pin.core_version,
        "fastdb_java_version": pin.java_version,
        "fastdb_source_sha": pin.source_rev,
    }
    for field, expected in asdict(pin).items():
        result = subprocess.run([sys.executable, "-S", str(script), "--field", field],
                                cwd=tmp_path, check=True, text=True, capture_output=True)
        assert result.stdout.strip() == expected
