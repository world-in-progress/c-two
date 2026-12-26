from __future__ import annotations

import importlib.util
from pathlib import Path

import pytest
import yaml

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11
    import tomli as tomllib


def _repo_root() -> Path:
    return next(
        parent
        for parent in Path(__file__).resolve().parents
        if (parent / ".github" / "workflows").is_dir()
    )


def _workflow_text() -> str:
    return (_repo_root() / ".github" / "workflows" / "cli-release.yml").read_text(
        encoding="utf-8"
    )


def test_cli_release_requires_one_explicit_candidate():
    workflow = yaml.load(_workflow_text(), Loader=yaml.BaseLoader)
    assert set(workflow["on"]) == {"workflow_dispatch"}
    inputs = workflow["on"]["workflow_dispatch"]["inputs"]
    assert set(inputs) == {"candidate_run_id"}
    assert inputs["candidate_run_id"]["required"] == "true"
    assert "GITHUB_STEP_SUMMARY" in _workflow_text()
    assert "workflow_run" not in _workflow_text()


def test_conduit_release_requires_an_explicit_candidate_and_protected_publication():
    text = (_repo_root() / ".github/workflows/conduit-release.yml").read_text(encoding="utf-8")
    workflow = yaml.load(text, Loader=yaml.BaseLoader)
    assert workflow["name"] == "Conduit Release"
    assert set(workflow["on"]) == {"workflow_dispatch"}
    inputs = workflow["on"]["workflow_dispatch"]["inputs"]
    assert set(inputs) == {"candidate_run_id"}
    assert inputs["candidate_run_id"]["required"] == "true"
    assert workflow["concurrency"] == {"group": "conduit-release-promotion", "cancel-in-progress": "false"}
    prepare = workflow["jobs"]["prepare"]
    assert prepare["permissions"] == {"actions": "read", "contents": "read"}
    assert "github.repository == 'world-in-progress/c-two'" in prepare["if"]
    assert "github.ref == 'refs/heads/main'" in prepare["if"]
    assert "github.event_name == 'workflow_dispatch'" in prepare["if"]
    assert "--target conduit-github-release" in text
    publish = workflow["jobs"]["publish"]
    assert publish["needs"] == "prepare"
    assert publish["if"].strip() == "needs.prepare.outputs.action == 'upload'"
    assert publish["permissions"] == {"contents": "write"}
    assert publish["environment"] == "github-release"


def test_candidate_conduit_builds_locked_native_artifacts_without_fastdb_setup():
    text = (_repo_root() / ".github/actions/candidate-conduit/action.yml").read_text(encoding="utf-8")
    action = yaml.load(text, Loader=yaml.BaseLoader)
    steps = action["runs"]["steps"]
    builds = [step for step in steps if step.get("name", "").startswith("Build c4")]
    assert {step["if"] for step in builds} == {
        "runner.os == 'Linux'", "runner.os == 'macOS'", "runner.os == 'Windows'",
    }
    assert all("cargo build --locked --manifest-path " in step["run"] for step in builds)
    assert all("conduit/Cargo.toml --release --target " in step["run"] for step in builds)
    assert all(marker not in text for marker in ("FASTDB_", "cmake"))
    upload = next(step for step in steps if step.get("uses") == "actions/upload-artifact@v4")
    assert upload["with"] == {
        "name": "rc-conduit-${{ inputs.target }}",
        "path": "conduit-dist/",
        "if-no-files-found": "error",
        "overwrite": "true",
    }


def test_cargo_cache_uses_stable_toolchain_and_dependency_inputs():
    workflow = yaml.load((_repo_root() / ".github/workflows/ci.yml").read_text(), Loader=yaml.BaseLoader)
    job = workflow["jobs"]["source"]
    steps = job["steps"]
    restore = next(step for step in steps if step.get("id") == "cargo_cache")
    save = next(step for step in steps if step.get("uses") == "actions/cache/save@v6"
                and "cargo_cache" in step["with"]["key"])
    assert restore["uses"] == "actions/cache/restore@v6"
    assert restore["with"]["path"] == save["with"]["path"]
    assert set(restore["with"]["path"].splitlines()) == {
        "~/.cargo/registry/index", "~/.cargo/registry/cache", "~/.cargo/git/db",
    }
    key = restore["with"]["key"]
    assert all(token in key for token in ("runner.os", "Cargo.lock", "FASTDB_SOURCE_SHA"))
    assert all(token not in key for token in ("ci.yml", "source_validation.py", "matrix.scope", "runner.arch", "cargo_identity"))
    assert "runner.os" in restore["with"]["restore-keys"]
    assert save["if"] == "steps.cargo_budget.outputs.save == 'true'"
    budget = next(step for step in steps if step.get("id") == "cargo_budget")
    assert "env.SAVE_CARGO_CACHE == 'true'" in budget["if"]
    assert all(manifest in budget["run"] for manifest in (
        "core/Cargo.toml", "sdk/rust/Cargo.toml", "cli/Cargo.toml",
        "conduit/Cargo.toml", "sdk/python/native/Cargo.toml", "sdk/java/native/Cargo.toml",
    ))
    assert all(token in job["env"]["SAVE_CARGO_CACHE"] for token in (
        "world-in-progress/c-two", "refs/heads/main", "push", "workflow_dispatch", "rust", "windows-11-arm",
    ))
    assert "py312" in job["env"]["SAVE_WASM_CACHE"]
    conduit_action = yaml.load(
        (_repo_root() / ".github/actions/candidate-conduit/action.yml").read_text(), Loader=yaml.BaseLoader,
    )
    rust_cache = next(step for step in conduit_action["runs"]["steps"] if step.get("uses") == "Swatinem/rust-cache@v2")
    assert rust_cache["with"]["cache-targets"] == "false"



def test_cli_release_accepts_explicit_manual_candidate_inputs():
    text = _workflow_text()

    assert "workflow_dispatch:" in text
    assert "candidate_run_id:" in text
    assert "required: true" in text
    assert "GITHUB_STEP_SUMMARY" in text


def test_cli_release_fails_closed_outside_the_canonical_repository():
    """Fork runs, off-main dispatches, and pull_request candidate runs never
    gain publish authority."""
    text = _workflow_text()

    assert "github.repository == 'world-in-progress/c-two'" in text
    assert "github.ref == 'refs/heads/main'" in text
    assert "github.event_name == 'workflow_dispatch'" in text


def test_cli_release_never_rebuilds_the_candidate_bytes():
    """No build matrix, no cargo/maturin/docker: only verified bytes are promoted."""
    text = _workflow_text()

    assert "cargo build" not in text
    assert "maturin" not in text
    assert "docker run" not in text
    assert "runs-on: ${{ matrix.os }}" not in text
    assert "python .github/scripts/promote_release_candidate.py prepare" in text
    assert "--target github-release" in text


def test_cli_release_publishes_only_verified_staged_bytes():
    publish = _workflow_text().split("  publish:", 1)[1]

    assert "needs: prepare" in publish
    assert "needs.prepare.outputs.action == 'upload'" in publish
    assert "environment: github-release" in publish
    assert "permissions:" in publish
    assert "contents: write" in publish
    # The staging artifact is downloaded back into ./staging so the plan's
    # staged_path layout is restored exactly.
    assert "name: promotion-staging" in publish
    assert "path: staging" in publish
    assert "dist/c3-*" not in publish
    # The upload list comes from upload-files.txt; gh release upload fails on
    # an asset name that already exists, so nothing is ever clobbered.
    assert 'xargs gh release upload "$TAG" --repo "$REPO" < upload-files.txt' in publish


def test_cli_release_creates_the_release_only_when_the_plan_says_it_is_missing():
    publish = _workflow_text().split("  publish:", 1)[1]

    # Reruns against a partial release must complete it, never recreate it,
    # and every gh command names the canonical repository explicitly because
    # the publish job has no checkout.
    assert "if: needs.prepare.outputs.release_exists == 'false'" in publish
    assert 'gh release create "$TAG" --repo "$REPO"' in publish
    assert 'extra+=(--verify-tag)' in publish
    assert 'extra+=(--target "$SOURCE_SHA")' in publish
    assert "REPO: world-in-progress/c-two" in _workflow_text()


def test_cli_release_prepare_job_reads_actions_with_least_privilege():
    text = _workflow_text().split("  publish:", 1)[0]

    assert "actions: read" in text
    assert "contents: read" in text
    assert "id-token: write" not in text


def test_cli_release_publishes_installer_assets_under_stable_names():
    """The promotion stages installers and FastDB license evidence by name."""
    script = (
        _repo_root() / ".github" / "scripts" / "promote_release_candidate.py"
    ).read_text(encoding="utf-8")

    assert 'EXPECTED_C3_INSTALLER_NAMES = ("c3-installer.sh", "c3-installer.ps1")' in script
    assert '"fastdb-LICENSE"' in script
    assert '"fastdb-THIRD_PARTY_NOTICES.txt"' in script


def test_cli_release_body_links_provenance_and_arm64_coverage():
    script = (
        _repo_root() / ".github" / "scripts" / "promote_release_candidate.py"
    ).read_text(encoding="utf-8")

    assert "Windows 11 ARM64" in script
    assert "Source Validation tested commit" in script


def _check_readmes_for_c3_version(root: Path, version: str) -> None:
    import re
    import sys

    scripts_dir = str(root / ".github" / "scripts")
    if scripts_dir not in sys.path:
        sys.path.insert(0, scripts_dir)
    import release_candidate as rc_helper

    is_prerelease = rc_helper.validate_c3_version(version)
    releases = "https://github.com/world-in-progress/c-two/releases"
    installers = (
        f"{releases}/latest/download/c3-installer.sh",
        f"{releases}/download/c3-v{version}/c3-installer.sh",
    )
    exact_version_flag = re.compile(
        rf"--version {re.escape(version)}(?:[\s`\"']|$)",
        re.ASCII,
    )
    stable_version_flag = re.compile(
        r"--version (0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:[\s`\"']|$)",
        re.ASCII,
    )
    stable_installer_url = re.compile(
        re.escape(releases)
        + r"/download/c3-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)/c3-installer\.sh",
        re.ASCII,
    )

    for path in [
        root / "README.md",
        root / "README.zh-CN.md",
        root / "examples" / "README.md",
        root / "cli" / "README.md",
    ]:
        text = path.read_text(encoding="utf-8")
        if is_prerelease:
            assert any(url in text for url in installers) or stable_installer_url.search(text), path
        else:
            assert any(url in text for url in installers), path
        if path != root / "examples" / "README.md":
            if is_prerelease:
                assert exact_version_flag.search(text) or stable_version_flag.search(text), path
            else:
                assert exact_version_flag.search(text), path


def test_readmes_document_the_c3_installer_asset():
    root = _repo_root()
    version = tomllib.loads((root / "cli" / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    _check_readmes_for_c3_version(root, version)


def test_readmes_check_distinguishes_stable_prerelease_and_whole_version_tokens(tmp_path: Path):
    releases = "https://github.com/world-in-progress/c-two/releases"

    def write_readmes(installer_version: str, flag_version: str) -> None:
        body = (
            f"curl -fsSL {releases}/download/c3-v{installer_version}/c3-installer.sh "
            f"| sh -s -- --version {flag_version}\n"
        )
        for rel in ("README.md", "README.zh-CN.md", "examples/README.md", "cli/README.md"):
            target = tmp_path / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(body, encoding="utf-8")

    # Stable README satisfies both its exact stable version and pre-release bumps.
    write_readmes("0.8.0", "0.8.0")
    _check_readmes_for_c3_version(tmp_path, "0.8.0")
    _check_readmes_for_c3_version(tmp_path, "0.9.0-rc.1")
    with pytest.raises(AssertionError):
        _check_readmes_for_c3_version(tmp_path, "0.9.0")

    # A pre-release flag "--version 0.8.0-rc.1" must NOT satisfy stable "0.8.0".
    write_readmes("0.8.0", "0.8.0-rc.1")
    with pytest.raises(AssertionError):
        _check_readmes_for_c3_version(tmp_path, "0.8.0")

    # A README explicitly updated to the matching pre-release also passes.
    write_readmes("0.9.0-rc.2", "0.9.0-rc.2")
    _check_readmes_for_c3_version(tmp_path, "0.9.0-rc.2")


def test_ci_runs_cli_rust_tests():
    from tools.ci.source_validation import gates

    for platform in ("linux", "macos", "windows"):
        commands = {name: command for name, command, _ in gates(
            "python", Path("."), "rust", target_platform=platform)}
        for name, manifest in (("cli-test", "cli/Cargo.toml"),
                               ("core-test", "core/Cargo.toml")):
            assert commands[name][:2] == ["cargo", "test"]
            assert commands[name][commands[name].index("--manifest-path") + 1] == manifest
            assert "--exclude" not in commands[name]
        python = dict((name, command) for name, command, _ in gates(
            "python", Path("."), "py312", target_platform=platform))
        assert python["python-native-test"][1:] == ["tools/dev/test_native.py"]


def test_ci_validates_source_on_pr_merge_group_and_main_push():
    ci_text = (_repo_root() / ".github" / "workflows" / "ci.yml").read_text(
        encoding="utf-8"
    )

    assert ci_text.startswith("name: Source Validation\n")
    for event in ("pull_request:", "merge_group:", "push:"):
        assert event in ci_text
    assert "branches: [main]" in ci_text
    assert "tools/ci/source_validation.py" in ci_text
    # Every lane that release promotion requires must exist in the source matrix.
    spec = importlib.util.spec_from_file_location(
        "source_evidence", _repo_root() / ".github" / "scripts" / "source_evidence.py")
    assert spec is not None and spec.loader is not None
    source_evidence = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(source_evidence)
    workflow = yaml.load(ci_text, Loader=yaml.BaseLoader)
    source = workflow["jobs"]["source"]
    assert source["name"] == "source (${{ matrix.os }}, py${{ matrix.python }}, ${{ matrix.scope }})"
    matrix = source["strategy"]["matrix"]["include"]
    assert len(matrix) == 12
    assert {os: sum(row["os"] == os for row in matrix) for os in {row["os"] for row in matrix}} == {
        "ubuntu-24.04": 4, "macos-15": 2, "windows-2025": 3, "windows-11-arm": 3,
    }
    assert {
        f"source ({row['os']}, py{row['python']}, {row['scope']})":
        f"source-{row['os']}-py{row['python']}-{row['scope']}"
        for row in matrix
    } == source_evidence.SOURCE_JOBS
    steps = source["steps"]
    java = next(step for step in steps if step.get("uses") == "actions/setup-java@v6")
    assert java["if"] == "matrix.scope == 'py312' && matrix.os != 'windows-11-arm'"
    node = next(step for step in steps if step.get("uses", "").startswith("actions/setup-node@"))
    assert node["if"] == "matrix.scope != 'wheel'"
    shared, cross_user, upload = [
        next(i for i, step in enumerate(steps) if step.get("name") == name)
        for name in ("Run shared source validation", "Validate real cross-user endpoint rejection", "Upload source evidence")
    ]
    assert shared < cross_user < upload
    assert steps[cross_user]["if"] == "matrix.scope == 'rust' && runner.os != 'Windows'"
    assert "!c-two/artifacts/source/java-validation/tmp/**" in steps[upload]["with"]["path"]
    wasm = next(step for step in steps if step.get("id") == "wasm_cache")
    emsdk = next(step for step in steps if step.get("id") == "emsdk_cache")
    assert steps.index(wasm) < steps.index(emsdk)
    assert wasm["with"]["key"].startswith("source-fastdb-wasm-v2-")
    assert "steps.wasm_cache.outputs.cache-hit != 'true'" in emsdk["if"]


def test_ci_keeps_workflow_policy_tests_lightweight():
    ci_text = (_repo_root() / ".github" / "workflows" / "ci.yml").read_text(
        encoding="utf-8"
    )

    assert "workflow-policy:" in ci_text
    assert "          tests/repo/\n" in ci_text
    assert "sdk/python/tests/unit/test_cli_release_workflow.py" not in ci_text
    assert "uv run --locked --only-group ci-policy" in ci_text
    assert "--confcutdir=tests/repo" in ci_text
    assert "--confcutdir=sdk/python/tests/unit" not in ci_text
    assert "sdk/python/tests/unit/test_c3_tool.py" not in ci_text
    assert "sdk/python/tests/unit/test_python_package_release_workflow.py" not in ci_text
    # The source runner delegates the complete Python partition and receipts
    # to the prepared test entry point rather than an inline pytest invocation.
    from tools.ci.source_validation import gates

    commands = {name: command for name, command, _ in gates(
        "python", Path("."), "py312", target_platform="linux")}
    assert any(argument.endswith("tools/dev/test_python.py")
               for argument in commands["python-suite"])


def test_conduit_enables_graceful_termination_signal_handling():
    cargo_toml = (_repo_root() / "conduit" / "Cargo.toml").read_text(encoding="utf-8")
    parsed = tomllib.loads(cargo_toml)

    ctrlc_dep = parsed["dependencies"]["ctrlc"]
    assert isinstance(ctrlc_dep, dict)
    assert "termination" in ctrlc_dep["features"]


def test_registry_commands_have_bounded_http_timeout():
    registry_rs = (_repo_root() / "cli" / "src" / "registry.rs").read_text(
        encoding="utf-8"
    )

    assert ".timeout(std::time::Duration::from_secs(5))" in registry_rs
