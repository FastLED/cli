# Fractional CI and release gate

Main updates and pull requests run one lint job, on Linux x86: plain
`soldr lint`, which runs Clippy for every target in
`[workspace.metadata.soldr].targets`. The native Linux ARM lint workflow runs only
under `ci-full` or an exact-SHA dispatch; the native macOS and Windows ones
only by dispatch. Ordinary pull
requests can reuse fresh local proof for the Linux gate. The literal `ci-test` PR label requests
Linux x86 unit and integration tests. A fresh unit-test proof can satisfy the
unit-test job.

The `ci-full` label runs every Linux platform workflow except the three smoke
tests below, and includes the `ci-test` cells. Adding or removing a label retriggers the workflows.

macOS and Windows workflows, the macOS and Windows VS Code legs, and the Linux
x86 DWARF, render and terminal tests (which build the product) never start for
a pull request, whatever its labels, or for a push. Each night
`full-coverage.yml` dispatches every platform workflow on `main`, builds the
seven VSIX packages, requires them all to pass, and files or updates the issue
"Nightly platform coverage failed" when they do not. To diagnose one platform
from a branch, dispatch its workflow with `candidate_sha`.

## Publish an attested PR

Run `./push` from a clean Linux x86-64 feature branch. It is a thin
delegate to the prooft runner (`prooft --push`, ci.yml GATE-014), pinned in
[`ci/prooft_verify.py`](../ci/prooft_verify.py). The runner runs the
lint-stage lanes of [`ci-attestations.yml`](../ci-attestations.yml) first
(`./lint`), stamps HEAD, pushes the branch with a lease, and opens or reuses
the PR. `./push --test` also attests the unit-test lane (`./test`) after lint
passes. `--no-pr` pushes without opening a PR, `--remote` selects a Git
remote, and `--dry-run` prints the steps. Run bare `prooft` (no `--push`) to
stamp HEAD without publishing. Add the `ci-test` label to the PR to request
Linux integration coverage.

Prooft reuses a lane's proof for up to 24 hours while its tracked inputs
stay unchanged. Attestation skips apply to the Linux x86 PR lint and
unit-test jobs. Forks, changes to workflows or the attestation policy,
`ci-full` PR runs, and exact-SHA release runs execute the applicable gates
on GitHub.

## Verify release coverage

The versioned platform manifest is [`ci/full_coverage.json`](../ci/full_coverage.json).
[`full-coverage.yml`](../.github/workflows/full-coverage.yml) polls the real
GitHub runs for all 29 workflows on one SHA and publishes a JSON report. Each
of the six release platforms must also show successful execution of the
declared unit and integration test steps. macOS ARM additionally requires its
cross-built Rust test step. A build-only success cannot satisfy release
coverage. A missing, failed, cancelled, or skipped required job or test step
fails the report. This is the
aggregate proof for the CLI platform matrix; local YAML or unit tests do not
replace it.

For a release candidate, dispatch each platform workflow at a branch whose
head is the candidate SHA, supplying its required `candidate_sha` input. The
jobs refuse a different SHA. Then dispatch `full-coverage.yml` with that SHA
and wait for its report to pass. `auto-release.yml` is manual-only and checks
the successful GitHub full-coverage report before any build or tag. To exercise
its six release builds and artifact preflight without tagging or publishing,
run `gh workflow run auto-release.yml --ref <candidate-branch> -f
candidate_sha=<40-hex-sha> -f dry_run=true`. The branch tip must be that SHA.
The preflight rejects missing/corrupt wheels, missing binaries, and wheels at
or above 100 MB; it cannot reserve a PyPI upload or verify the project's
remaining storage quota. A conflicting tag is rejected before the six builds.
The VS Code extension release is also manual-only. Dispatch
`vscode-extension-release.yml` at the candidate branch with the same
`candidate_sha`; `dry_run=true` exercises its seven-platform VSIX build and
artifact preflight without creating `vscode-v<version>` or publishing. A real
attempt checks the exact-SHA full-coverage report, builds and validates all
seven version-matched VSIX files, and only then creates the VS Code tag and
publishes. Pushing a `vscode-v*` tag does not start a release workflow.

The normalized issue-driven release front door and automated dispatch of the
29 full workflows are still pending. A candidate must currently be the tip of
the dispatched branch; the workflows reject a different SHA rather than
substituting the branch head. Do not create a release tag from a version bump
or invoke a direct publisher without the full-coverage report. Live PR-label
and release-candidate runs, their URLs, and runner-minute measurements are
required before claiming rollout completion.

Windows ARM previously had only a cross-build on `windows-2025`. Full CI now
includes native unit and integration jobs on `windows-11-arm`, which is already
used by the VS Code extension matrix. These new jobs have not yet passed a
real GitHub run. Until both execute and pass on the candidate SHA, the
coverage report fails and release tagging is blocked. The same real-run
requirement applies to every platform test step.

The Python wheel is tagged `py3-none-<platform>` by `setup.py`; it bundles a
native CLI executable but has no CPython extension ABI. Platform/architecture
execution is therefore the release ABI boundary here. The current test entry
points install Python 3.11.9 and do not prove the full `requires-python >=3.10`
interpreter range; that compatibility check remains a separate release gap.
