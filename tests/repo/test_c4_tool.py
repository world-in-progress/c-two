from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import tempfile

import pytest


def _load_c4_tool():
    root = next(
        parent
        for parent in Path(__file__).resolve().parents
        if (parent / "tools" / "dev" / "generate_banner.py").is_file()
    )
    path = root / "tools" / "dev" / "c4_tool.py"
    spec = importlib.util.spec_from_file_location("c4_tool", path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_build_uses_conduit_manifest_without_linking(monkeypatch, tmp_path):
    tool = _load_c4_tool()
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    calls: list[list[str]] = []
    repo = tmp_path / "repo"
    manifest = repo / "conduit" / "Cargo.toml"
    manifest.parent.mkdir(parents=True)
    manifest.write_text("[package]\nname = \"c2-conduit\"\n", encoding="utf-8")

    def fake_run(command: list[str], check: bool):
        calls.append(command)

    monkeypatch.setattr(tool.subprocess, "run", fake_run)

    binary = tool.build_c4(repo, release=False)

    assert binary == repo / "conduit" / "target" / "debug" / tool.binary_name()
    assert calls == [["cargo", "build", "--locked", "--manifest-path", str(manifest)]]


def test_repo_root_reports_clear_error_outside_source_checkout(monkeypatch):
    tool = _load_c4_tool()
    # pytest's basetemp may itself live in a source checkout. Use the system
    # temporary directory and verify the precondition of this negative test.
    with tempfile.TemporaryDirectory(prefix="c4-outside-source-") as directory:
        copied_script = Path(directory) / "c4_tool.py"
        copied_script.write_text("", encoding="utf-8")
        assert not any((parent / "conduit").is_dir() for parent in copied_script.resolve().parents)
        monkeypatch.setattr(tool, "__file__", str(copied_script))

        with pytest.raises(SystemExit, match="C-Two source checkout"):
            tool.repo_root()


def test_link_creates_bin_entry_without_rebuilding(monkeypatch, tmp_path):
    tool = _load_c4_tool()
    binary = tmp_path / "conduit" / "target" / "debug" / tool.binary_name()
    binary.parent.mkdir(parents=True)
    binary.write_text("binary", encoding="utf-8")
    bin_dir = tmp_path / "dev-bin"

    monkeypatch.setattr(tool.subprocess, "run", lambda *_args, **_kwargs: pytest.fail("unexpected build"))

    link = tool.link_c4(binary, bin_dir, force=False, copy=False)

    assert link == bin_dir / tool.binary_name()
    assert link.exists()
    if os.name != "nt":
        assert link.is_symlink()
        assert link.resolve() == binary


def test_link_refuses_to_replace_unrelated_existing_entry(tmp_path):
    tool = _load_c4_tool()
    binary = tmp_path / "target" / tool.binary_name()
    binary.parent.mkdir(parents=True)
    binary.write_text("binary", encoding="utf-8")
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    existing = bin_dir / tool.binary_name()
    existing.write_text("other", encoding="utf-8")

    with pytest.raises(SystemExit):
        tool.link_c4(binary, bin_dir, force=False, copy=False)


def test_default_link_dir_prefers_existing_path_directory(monkeypatch, tmp_path):
    tool = _load_c4_tool()
    repo = tmp_path / "repo"
    repo_bin = repo / ".bin"
    cargo_bin = tmp_path / ".cargo" / "bin"
    repo.mkdir()
    cargo_bin.mkdir(parents=True)
    monkeypatch.setenv("PATH", str(cargo_bin))

    assert tool.default_link_dir(repo) == cargo_bin
    repo_bin.mkdir()
    monkeypatch.setenv("PATH", str(repo_bin))
    assert tool.default_link_dir(repo) == repo_bin


def test_binary_uses_shared_target_directory(monkeypatch, tmp_path):
    tool = _load_c4_tool()
    target = tmp_path / "core" / "target"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(target))
    assert tool.conduit_binary(tmp_path, release=True) == target / "release" / tool.binary_name()


def test_link_preserves_binary_when_bin_dir_is_build_dir(tmp_path):
    tool = _load_c4_tool()
    binary = tmp_path / "target" / tool.binary_name()
    binary.parent.mkdir(parents=True)
    binary.write_text("binary", encoding="utf-8")

    result = tool.link_c4(binary, binary.parent, force=True, copy=True)

    assert result == binary
    assert binary.read_text(encoding="utf-8") == "binary"
