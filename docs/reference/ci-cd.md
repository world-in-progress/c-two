# CI and release qualification

This reference owns source validation, release candidate qualification, and artifact promotion.

Daily validation, release qualification and publication are separate stages. A normal pull request or main-branch push does not build the 35-wheel release matrix and cannot publish anything. Publishing promotes verified bytes; it does not compile them again.

| Stage | Trigger | Required evidence | Can publish? |
| --- | --- | --- | --- |
| Source Validation | PR, merge queue, main push, explicit full run | Workflow policy; full source matrix when required | No |
| Release Candidate | Explicit dispatch on canonical main | All package and installed-consumer receipts for the dispatch commit | No |
| CLI Release | Explicit candidate run ID | Same-tree source validation, candidate inventory and hashes, remote-state checks, environment approval | c3 assets only |
| Conduit Release | Explicit candidate run ID | Same-tree source validation, candidate inventory and hashes, remote-state checks, environment approval | c4 assets only |
| Python Package Release | Explicit candidate run ID | The same source and candidate proof, all 36 Python distributions and hashes, environment approval | PyPI only |
| Java Package Release | Explicit candidate run ID (and optional `deployment_id` resume) | The same source and candidate proof, all 4 Maven files (`.jar`, `-sources.jar`, `-javadoc.jar`, `.pom`), 3-OS zero-config smoke receipts | Maven Central only |

CLI, Conduit and Python publication workflows use one explicit dispatch followed by environment approval. Java publication uses explicit `workflow_dispatch` restricted to `world-in-progress/c-two` `refs/heads/main` with Central Portal and GPG org secrets (and refuses blind `publish` re-runs without an explicit `deployment_id`). A source-test completion cannot start publication, and validation completions cannot create duplicate promotion runs.

## Daily checks

The scope selector reads the complete changed-file list from the PR API, the push before/after commits or the merge-group base/head. Changes under `.github/`, `tests/repo/`, `tools/ci/`, `tools/testing/` and `docs/`, or to the root README files, `AGENTS.md`, `CHANGELOG.md` and `LICENSE`, select workflow policy. Changes to `.github/workflows/ci.yml`, `.github/scripts/prepare_fastdb_sdk.py` or to `fastdb_pin.py`, `source_validation.py`, `source_prerequisites.py`, `windows_wheel_smoke.py`, `windows_standard_user.ps1` or `test_java.py` under `tools/ci/` select the full source matrix. Runtime or build inputs, unclassified paths and an incomplete PR inventory also select the full matrix.

On a main push, the selector first applies the changed-path rules. Policy-only changes, including documentation, remain policy-only without an evidence lookup. When the paths require full source validation, it searches for successful full Source Validation of an associated merged PR head with the same Git tree as the pushed commit. If such evidence exists, it prints the selected run and runs only workflow policy; otherwise it keeps full source validation and prints the lookup result or error. Missing workflow environment variables for the evidence lookup fail scope selection. A push outside `world-in-progress/c-two`, such as a fork's main synchronized with upstream, runs workflow policy only: canonical pull requests and pushes validate that source, and a fork qualifies a branch by explicit dispatch. An explicit full dispatch always runs the source matrix.

Workflow policy always runs the pinned, hash-checked actionlint binary and automatically discovers all `tests/repo/` tests. Python tools come from the locked `ci-policy` dependency group, which installs neither C-Two nor its runtime dependencies. The development group includes that same tool group. Source jobs and workflow policy explicitly check out the PR head SHA, or the workflow commit for other events. Source jobs and workflow policy run in parallel after scope selection. The protected check names remain `test (py3.12)` and `test (py3.14t)`. Their always-running aggregation requires successful scope selection, policy success and either successful source checks or an intentional scope decision to omit them. A failed scope decision cannot produce a green gate.

The 12 source jobs run in parallel after the `changes` job. The source job name includes the runner, Python version and scope.

| Runner | Scopes |
| --- | --- |
| `ubuntu-24.04` | `rust`, `py312`, `py310`, `python` |
| `macos-15` | `rust`, `py312` |
| `windows-2025` | `rust`, `py312`, `wheel` |
| `windows-11-arm` | `rust`, `py312`, `wheel` |

The `rust` scope runs Core, CLI, conduit and Rust SDK tests. All four runners install Node 22 and both locked npm dependency sets with scripts disabled for the Core TypeScript contract tests. Linux also runs the Core all-targets check and an early installed-wheel consumer. Linux and macOS run the real Unix cross-UID endpoint rejection fixture after shared source validation, staging the Core test binary for the root and ordinary-user processes and uploading the log under `unix-cross-user/`. This replaces the deleted `.github/workflows/local-endpoint-validation.yml` workflow. Windows also runs the foreign-owner Named Pipe test and the Windows wheel and PowerShell installer harness tests. The Windows `wheel` scope builds and checks the installed wheels as both the ordinary runner account and a standard user.

The `py312` scope runs the native Python tests, strict full IPC memory matrix and full Python suite, including the Rust and TypeScript interoperability receipts. Linux, macOS and Windows x64 set up Corretto 17 with the Maven cache and run `java-validation` in the same job using its built Python environment and retained c3 and c4 executables. All `py312` runners install Python 3.10 for example syntax checks. Windows ARM64 uses an x64 interpreter for this syntax check and checks native ARM64 Python and Rust in all three scopes, plus native ARM64 Node wherever Node is required. Linux `py310` reuses the job's Python 3.10 interpreter to build the separate `.venv-py310` environment for the ordinary suite. Linux `python` retains the free-threaded Python 3.14t coverage.

The three Python test scopes prepare the FastDB and C-Two Node packages, install Go and `hey` for the relay benchmark, and use two pytest workers. The `rust`, `py312`, `py310` and `python` scopes prepare the official FastDB CoreSDK for their system-linked consumers. Deployable c3 and Python extension builds select source link mode, including in the Windows `wheel` scope, which uses no system CoreSDK. The workflow sets Cargo build parallelism to three on Linux and Windows and two on macOS, while `tools/dev/test_python.py` intentionally keeps nested Cargo jobs capped at two beside its two pytest workers. CMake uses two workers.

A policy-only green run cannot supply release source evidence. To qualify a commit without retained full source evidence:

```bash
gh workflow run ci.yml --ref main -F force_full=true
```

Source evidence binds to a Git tree: the release commit itself and the head SHAs of merged PRs whose merge commit is that release commit are the candidate tested commits. The shared selector accepts runs in `world-in-progress/c-two` using `.github/workflows/ci.yml`, triggered by `push`, `workflow_dispatch` or `pull_request`, completed successfully, and testing the identical Git tree. A PR run in the canonical repository can qualify even when its head repository is a fork. Files, including the workflow, must match exactly through the Git tree hash.

Promotion requires success for the latest attempt of all 12 source jobs and the workflow policy job. Each source job must retain exactly one unexpired `source-<runner>-py<version>-<scope>-<tested-sha>-a<attempt>` artifact for its latest actual execution. During a failed-job rerun, GitHub can clone passing job records with the same execution timestamps. The selector resolves those records to the attempt that executed the job and retains evidence for that attempt. Stale artifacts from earlier attempts can coexist. Promotion records the source artifact and attempt by job name without downloading the source evidence, and explains why it rejected a run when no run qualifies.

Manual source qualification and daily checks use separate concurrency groups. Superseded daily runs on the same ref are cancelled. The shared Cargo cache contains the registry index, crate downloads and Git object databases, keyed by runner OS, all workspace `Cargo.lock` files and the pinned FastDB SHA so all scopes on the same OS share one entry. One designated `rust` job per OS (`ubuntu-24.04`, `macos-15`, `windows-2025`) prefetches all six workspace lockfiles before saving on canonical `main` pushes or explicit dispatches; each entry has a 256 MiB uncompressed budget (at most 768 MiB per matrix generation across all three OSes). Build targets, incremental state and release outputs stay outside this cache, and Release Candidate `Swatinem/rust-cache` entries disable target caching consistently. Source Validation and Release Candidate builds use Cargo without a GitHub-backed compiler cache.

Python interoperability scopes restore the pinned FastDB WASM loader and binary first. On a miss they try the separate Emscripten SDK cache and activate the pinned SDK. A complete WASM cache works without Emscripten. Successful `py312` jobs on canonical `main` pushes or dispatches act as the single saver per OS and architecture for the shared WASM and Emscripten caches; PR jobs restore them without writing. Tests run independently of cache hits.

The validation commands in each source job share a 70-minute (4200 s) aggregate budget. Each child command is bounded by the lesser of its phase limit and the remaining budget. A timeout first interrupts the driver and allows up to 40 seconds for its existing child cleanup before forcing the owned process group to stop. The validation step has a 75-minute limit; the job has a 90-minute limit to include native prerequisites, cleanup and evidence upload. A failure retains its real exit code and full log. Cargo panics and Python assertions are shown in the console and step summary even when later successful commands would otherwise push them out of the log tail.

Source Validation builds and tests the CLI and conduit separately. It retains the tested executables under `cli/` and `conduit/` in the evidence directory and uses those bytes for smoke tests and SDK consumers. Python and Java use c3 for contract tooling and c4 for relay processes. Wheel consumers use c4. The conduit gates require no FastDB build.

## Paired IPC benchmark

`.github/workflows/ipc-memory-paired.yml` runs only on manual dispatch and never in daily checks. GitHub dispatches a workflow only when its file exists on the repository's default branch, so a branch that adds this workflow cannot run it before the workflow lands there. On Linux, macOS, Windows x64 and Windows ARM64 it builds the baseline (default `main`) and the candidate in separate checkouts and environments, in the source mode used by the source-validation Python gates (Windows Python does not search `PATH` for an extension's DLL dependencies), then runs `tools/benchmarks/ipc_paired.py`: the nine `ipc_memory.py` matrix rows and the eleven anomaly scenarios, each with the normal client alone and beside the abnormal client, in alternating baseline/candidate order for at least five pairs. Per-call samples, summaries, source commits and native hashes are uploaded for 30 days. Every failure names its side and its category: tool failure, scenario not established, or correctness failure. The run fails on any candidate failure and on a tool failure on either side; baseline failures are recorded with their samples, because the baseline is the earlier implementation. The report includes p50, p95, p99 and throughput ratios. The p50, p99 and throughput thresholds are report-only. On Linux, convergence after release counts `MAP_SHARED` mappings and keeps the total mapping count as data. Loans in flight, release backlog and release settlement time are not measured, because this batch adds no internal probes.

```bash
gh workflow run ipc-memory-paired.yml --ref <branch> -f baseline_ref=<commit>
```

After the pairing, the same job runs `tools/benchmarks/ipc_stream.py` on the candidate alone, because the baseline may have no server streams. It delivers the same content as one unary call, as a batch of unary calls and as one server stream, over 23 rows: the existing workload classes, forced file backing, the SHM threshold, the fragment length and an item four times its size, the role-domain memory budget, empty items and FastDB arrays and mixed fields. It records first-item, per-item p50/p95/p99 and terminal latency, throughput, CPU and RSS on both sides and the budget snapshots, plus the tail latency of short unary calls on the same connection beside a large transfer. Copies are recorded as `null`, since no counter exists and the benchmark adds no product probe. Wrong content, item counts, terminal states or capacity outcomes fail the run; timing differences are only reported. Its evidence is uploaded as `ipc-stream-<os>-<sha>`.

## Build one release candidate

Dispatch immediately after merging the release commit; packaging does not wait for Source Validation:

```bash
gh workflow run release-candidate.yml --ref main
```

Every build and receipt uses the dispatch commit. `rc-context.json` uses `c-two.release-candidate.context.v2` and records source identity and versions. The `context` job validates the four package versions before any packaging job starts. Promotion later selects the same-tree Source Validation run.

- `c-two` (`sdk/python/pyproject.toml`): canonical ASCII PEP 440 `X.Y.Z` or pre-release `X.Y.Z{a,b,rc}N` (epoch 0, no `.dev`, `.post`, or `+local` segments; unnormalized forms such as `0.13.0-rc.1` fail closed so filenames match `rc-context.json`).
- `c3` (`cli/Cargo.toml`): strict ASCII SemVer 2.0 `X.Y.Z` or pre-release `X.Y.Z-{alpha,beta,rc}.N` (no leading zeros, no build metadata).
- `c4` (`conduit/Cargo.toml`): the same strict ASCII SemVer rules as c3. The release tag is `c4-v<version>`.
- `c-two-sdk` (`sdk/java/pom.xml`): `X.Y.Z` or pre-release `X.Y.Z-{alpha,beta,rc}.N`.

The Linux, native and Java candidate jobs produce and verify 35 wheels, 6 c3 binaries, 6 c4 binaries, 1 sdist, 4 Java Maven files (`c-two-sdk-<version>.jar`, `-sources.jar`, `-javadoc.jar`, `.pom`), 4 installers (`c3-installer.sh`, `c3-installer.ps1`, `c4-installer.sh`, `c4-installer.ps1`) and 54 receipts (including 35 ABI receipts, `java-inspect.json` and 3 zero-config `java-smoke-<platform>.json` receipts). Each c4 binary is built without FastDB and exercised with version, help, relay and bridge dry runs. Installed consumers bind their c4 executable name, SHA-256 and `conduit_version` to the retained artifact. They validate native architecture, cross-language calls and cleanup, including standard-user checks on both Windows architectures. Windows ARM64 covers Python 3.11–3.14 and 3.14t. The other five targets also cover 3.10.

The CI reduction and release tooling batches are complete. Both Linux and Native Release Candidate jobs build c3, c4 and wheels in parallel, then run installed-wheel lifecycle checks against the downloaded, checksum-verified c4 and wheels. The native macOS Intel build retains two groups of three ABIs to share each group's Cargo target directory and fit the five available macOS slots. The target matrices use `ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-15`, `macos-15-intel`, `windows-2025` and `windows-11-arm`. The Python 3.12 ABI receipt replaces the former `smoke-<target>.json` receipt for that target. Its job also retains the FastDB proof wheel and decision, and both Windows targets retain the standard-user lifecycle and wrapper receipts.

The manifest job checks the lifecycle, cleanup, Windows PE architecture, standard-user and sdist proof receipts and binds their identities to the retained wheels, c4 binaries, and FastDB proof. Promotion checks the sealed manifest inventory, sidecars and receipt bytes before selecting same-tree Source Validation evidence. It verifies ZIP inventory hashes with a single streaming pass per member.

`tools/ci/fastdb_pin.py` reads the exact FastDB Python, Core and Java versions from their package manifests and verifies that the Rust Core pins and the two source patches agree. Source Validation, the paired IPC benchmark and Release Candidate use those values from their source checkout. `.github/scripts/prepare_fastdb_sdk.py` still verifies the official CoreSDK release manifest against its pinned SHA-256.

Only a successful candidate is eligible for promotion. Keep its run ID and use it for all publication destinations. Explicit candidate builds do not cancel each other. A failed Release Candidate job can be retried with `gh run rerun RUN_ID --failed`. Each job uploads its artifacts with `overwrite: true` only after its own checks have passed, so a retry replaces any prior or partial uploads for that job. Publication requires retained, unexpired artifacts. An expired candidate needs a new candidate build.

## Pre-release (RC) qualification and promotion

Pre-releases reuse the exact same immutable `Source Validation` → `Release Candidate` → approved promotion chain without weakening `main`-only or Trusted Publisher protections:

1. Bump versions and refresh lockfiles together on `main` (`sdk/python/pyproject.toml`, `uv.lock`, `cli/Cargo.toml`, `cli/Cargo.lock`, `conduit/Cargo.toml`, `conduit/Cargo.lock`, `sdk/java/pom.xml`, `sdk/java/native/Cargo.toml`, `sdk/java/native/Cargo.lock`). While `cli/Cargo.toml` carries a pre-release version, root and CLI READMEs may keep referencing the latest stable `--version X.Y.Z`.
2. Explicitly dispatch `release-candidate.yml` on `main`.
3. Promote the verified candidate run ID to GitHub Releases, PyPI and Maven Central. Release channels are derived strictly from the validated versions—never from a manual checkbox:
   - Pre-release `c3` versions (`X.Y.Z-{alpha,beta,rc}.N`) publish with `gh release create ... --prerelease --latest=false`, leaving `latest` and default installer users untouched.
   - Stable `c3` versions compare against the current stable GitHub `latest` release both at `prepare` and live inside `publish` right before `gh release create`, passing `--latest` only when monotonic (`>=` current latest, or when no stable release exists yet); backfilling or re-running an older stable candidate passes `--latest=false`.
   - Conduit Release always creates `c4-v<version>` with `--latest=false` and adds `--prerelease` for alpha, beta or RC versions. GitHub's repository Latest marker is reserved for c3. The c4 installers select the highest stable `c4-vX.Y.Z` from the releases list. A version specified with `--version` or `-Version` selects its tag directly.
   - Retries against an existing GitHub release require `draft == false` and an exact `prerelease` channel match before classifying assets; before creating a new release, `publish` also queries the full releases list with `contents: write` authority so any draft release carrying the target tag fails closed.
   - Pre-release `c-two` versions (`X.Y.Z{a,b,rc}N`) upload to PyPI as standard PEP 440 pre-releases (installable explicitly via `uv add "c-two==0.13.0rc1"` or `pip install --pre "c-two==0.13.0rc1"`; `c3` via `c3-installer.sh --version 0.9.0-rc.1`).
   - Java `c-two-sdk` versions (`X.Y.Z` or `X.Y.Z-{alpha,beta,rc}.N`) publish the exact 4 signed Maven files to Maven Central via Sonatype Central Portal v1; interrupted polling can be resumed explicitly via `-f deployment_id=<UUID>` without re-uploading.
4. Graduating from an RC to a stable release requires a new stable version bump commit, a new `release-candidate.yml` dispatch, and promotion of the new candidate artifacts.

## Promote the retained bytes

Trigger each destination once using the same successful candidate ID:

```bash
gh workflow run cli-release.yml --ref main -f candidate_run_id=RUN_ID
gh workflow run conduit-release.yml --ref main -f candidate_run_id=RUN_ID
gh workflow run python-package-release.yml --ref main -f candidate_run_id=RUN_ID
gh workflow run java-package-release.yml --ref main -f candidate_run_id=RUN_ID
# Resume polling/verification after an interrupted Java Central Portal upload:
gh workflow run java-package-release.yml --ref main -f candidate_run_id=RUN_ID -f deployment_id=UUID
```

The prepare job verifies the canonical-main dispatch candidate, API artifact digests, manifest, receipt inventory and SHA-256 bindings, then selects same-tree source evidence for its source commit. Candidate publication bytes still come exclusively from the selected canonical-main Release Candidate run. PR source runs supply validation evidence only. Remote-state checks ensure same-byte retries can finish an interrupted publication and different bytes or source identities cannot overwrite an existing version, tag or asset.

Prepare writes the plan to its step summary before approval: candidate URL, release source and versions, selected Source Validation run URL and event, tested commit and tree, required job attempt numbers, publication action, and each file's disposition and SHA-256. The retained JSON plan includes the selected source run ID and all this source provenance. A publish job runs only when the plan requires uploads, waits for its environment approval, and rechecks the staged bytes immediately before upload. Already-published identical bytes require no publishing job.

CLI Release and Conduit Release grant `contents: write` to their publish jobs in the `github-release` environment. CLI Release publishes its six binaries and sidecars, its two installers, the FastDB license files and the candidate manifest. Conduit Release publishes its six binaries and sidecars, its two installers and the candidate manifest. PyPI keeps the `python-package-release.yml` Trusted Publisher identity and grants `id-token: write` to its publish job in the `pypi` environment. Repository settings restrict both environments to `main` and require reviewer approval. Preparation has read-only permissions.

The flow follows GitHub's [explicit dispatch](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#workflow_dispatch), [reusable workflow](https://docs.github.com/en/actions/concepts/workflows-and-actions/reusing-workflow-configurations) and [concurrency](https://docs.github.com/en/actions/concepts/workflows-and-actions/concurrency) mechanisms, and PyPI's [Trusted Publisher](https://docs.pypi.org/trusted-publishers/using-a-publisher/) permission boundary. No external release service or additional orchestration framework is required.
