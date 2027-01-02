"""macOS and Windows legs start only nightly, on dispatch, or for a release."""

import importlib.util
import json
import re
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
NATIVE = sorted(
    path.name
    for path in WORKFLOWS.glob("*.yml")
    if path.name.startswith(("macos-", "windows-"))
)
DISPATCH_ONLY_LINUX = (
    "linux-x86-dwarf-smoke.yml",
    "linux-x86-render-smoke.yml",
    "linux-x86-terminal-test.yml",
)


def _triggers(name: str) -> set[str]:
    text = (WORKFLOWS / name).read_text(encoding="utf-8")
    block = re.search(r"^on:\n((?:(?:[ #].*)?\n)+)", text, re.MULTILINE)
    assert block, name
    return set(re.findall(r"^  ([a-z_]+):", block.group(1), re.MULTILINE))


@pytest.mark.parametrize("name", [*NATIVE, *DISPATCH_ONLY_LINUX])
def test_native_and_smoke_workflows_start_only_by_dispatch(name: str) -> None:
    assert _triggers(name) == {"workflow_dispatch"}
    assert "labels.*.name" not in (WORKFLOWS / name).read_text(encoding="utf-8")


def test_nightly_dispatches_the_manifest_and_files_an_issue() -> None:
    assert "schedule" in _triggers("full-coverage.yml")
    text = (WORKFLOWS / "full-coverage.yml").read_text(encoding="utf-8")
    assert "ci/full_coverage.json" in text
    assert 'gh workflow run "$workflow"' in text
    assert "--fresh" in text
    assert "uses: ./.github/workflows/vscode-extension.yml" in text
    assert "gh issue create" in text
    assert "needs: [nightly-dispatch, full-coverage, vscode]" in text


def test_vscode_pull_request_matrix_is_linux_only() -> None:
    text = (WORKFLOWS / "vscode-extension.yml").read_text(encoding="utf-8")
    fallback = re.search(r"\|\|\s*'(\[.*?\])'\) }}", text, re.DOTALL)
    assert fallback
    assert "linux-x64" in fallback.group(1)
    assert "win32" not in fallback.group(1)
    assert "darwin" not in fallback.group(1)
    assert "macos" not in fallback.group(1)


def test_release_builds_and_requires_every_native_platform() -> None:
    release = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    assert "verify_full_coverage.py" in release
    for job in ("windows-x86", "windows-arm", "macos-x86", "macos-arm"):
        assert f"  build-{job}:\n" in release
        assert f"needs.build-{job}.result == 'success'" in release
    assert "run-id:" not in release


@pytest.mark.parametrize(
    ("event", "native"), [("pull_request", False), ("workflow_dispatch", True)]
)
def test_checker_requires_native_cells_only_off_pull_requests(
    monkeypatch, tmp_path, event: str, native: bool
) -> None:
    spec = importlib.util.spec_from_file_location(
        "check_full_coverage", ROOT / "ci" / "check_full_coverage.py"
    )
    assert spec and spec.loader
    checker = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(checker)
    seen: list[str] = []

    def collect(repo, sha, event, earliest, workflows):
        seen.extend(workflows)
        return {name: {"result": "failure"} for name in workflows}

    sha = "a" * 40
    own = {"head_sha": sha, "created_at": "2026-12-31T00:00:00Z"}
    monkeypatch.setattr(checker, "collect", collect)
    monkeypatch.setattr(checker, "api", lambda path: own)
    monkeypatch.setenv("GITHUB_REPOSITORY", "o/r")
    report = tmp_path / "report.json"
    argv = ["x", "--sha", sha, "--event", event]
    argv += ["--coverage-run-id", "1", "--report", str(report)]
    monkeypatch.setattr(sys, "argv", argv)
    assert checker.main() == 1
    assert any(name.startswith(("macos-", "windows-")) for name in seen) is native
    assert any(name in DISPATCH_ONLY_LINUX for name in seen) is native
    manifest = json.loads((ROOT / "ci" / "full_coverage.json").read_text())
    assert (seen == manifest["workflows"]) is native
