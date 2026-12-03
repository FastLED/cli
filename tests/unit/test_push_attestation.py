"""Pin the publishing contract: ./push delegates to the prooft runner (GATE-014)."""

import ast
import runpy
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
PUSH = ROOT / "push"
POLICY = ROOT / "ci-attestations.yml"


@pytest.fixture
def delegate(monkeypatch):
    """Run ./push in-process with os.execvp captured instead of replacing pytest."""
    import os
    import platform
    import sys

    calls = []
    monkeypatch.syspath_prepend(str(ROOT))
    monkeypatch.setattr(platform, "system", lambda: "Linux")
    monkeypatch.setattr(platform, "machine", lambda: "x86_64")
    monkeypatch.setattr(platform, "libc_ver", lambda: ("glibc", "2.39"))
    monkeypatch.setattr(os, "execvp", lambda file, argv: calls.append((file, argv)))

    def run(*args: str):
        monkeypatch.setattr(sys, "argv", ["push", *args])
        runpy.run_path(str(PUSH), run_name="__main__")
        return calls

    return run


@pytest.mark.parametrize("args", [(), ("--test",), ("--no-pr", "--remote", "mirror")])
def test_push_execs_the_pinned_prooft_runner(delegate, args):
    from ci.prooft_verify import PROOFT_SOURCE

    assert delegate(*args) == [
        ("uvx", ["uvx", "--from", PROOFT_SOURCE, "prooft", "--push", *args])
    ]


@pytest.mark.parametrize(
    ("system", "machine", "libc"),
    [("Darwin", "x86_64", ""), ("Linux", "aarch64", "glibc"), ("Linux", "x86_64", "")],
)
def test_push_refuses_hosts_the_gates_do_not_name(
    delegate, monkeypatch, system, machine, libc
):
    import platform

    monkeypatch.setattr(platform, "system", lambda: system)
    monkeypatch.setattr(platform, "machine", lambda: machine)
    monkeypatch.setattr(platform, "libc_ver", lambda: (libc, ""))
    with pytest.raises(SystemExit, match="Linux x86_64 with glibc"):
        delegate()


def test_push_is_a_thin_python_delegate():
    source = PUSH.read_text()
    assert source.startswith("#!/usr/bin/env python\n")
    mode = subprocess.check_output(
        ["git", "-C", str(ROOT), "ls-files", "-s", "push"], text=True
    )
    assert mode.startswith("100755 ")
    tree = ast.parse(source)
    strings = {
        node.value
        for node in ast.walk(tree)
        if isinstance(node, ast.Constant) and isinstance(node.value, str)
    }
    # The runner owns lint, tests, the push and the PR; ./push never does them.
    assert not strings & {"git", "gh", "run", "soldr", "apply", "--no-lint"}
    # One pin: the source comes from ci/prooft_verify.py, never a second literal.
    assert "prooft@" not in source
    code = [
        line
        for line in source.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    assert len(code) <= 25


def test_push_exports_remote_build_when_paired(delegate, monkeypatch, tmp_path):
    import os

    monkeypatch.setenv("SOLDR_HOME", str(tmp_path))
    monkeypatch.delenv("SOLDR_REMOTE_BUILD", raising=False)
    delegate()
    assert "SOLDR_REMOTE_BUILD" not in os.environ

    (tmp_path / "forge-ci-registration").write_text("paired\n", encoding="utf-8")
    delegate()
    assert os.environ.get("SOLDR_REMOTE_BUILD") == "1"


def test_policy_attests_lint_only_via_soldr():
    lanes: dict[str, dict[str, str]] = {}
    gates: dict[str, str] = {}
    jobs: dict[str, str] = {}
    section = lane = None
    for line in POLICY.read_text().splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line.startswith(" "):
            section = line.rstrip(":")
        elif section == "lanes" and not line.startswith("    "):
            lane = line.strip().rstrip(":")
            lanes[lane] = {}
        elif section == "lanes" and lane:
            key, _, value = line.strip().partition(":")
            lanes[lane][key] = value.strip()
        elif section == "gates":
            key, _, value = line.strip().partition(":")
            gates[key] = value.strip()
        elif section == "jobs":
            key, _, value = line.strip().partition(": ")
            jobs[key] = value.strip()
    # GATE-019: lint-only attestation via soldr; never stage: test or test gates.
    assert list(lanes) == ["rust"]
    assert lanes["rust"]["stage"] == "lint"
    assert "soldr" in lanes["rust"]["run"]
    assert all(spec.get("stage") != "test" for spec in lanes.values())
    assert gates == {"rust/all/lint": "{lane: rust}"}
    assert jobs == {"linux-x86-lint.yml:call": "[rust/all/lint]"}


def test_verifier_shares_pin_and_uses_base_policy(monkeypatch):
    monkeypatch.syspath_prepend(str(ROOT))
    import ci.prooft_verify as verifier

    calls = []

    def run(argv, **_):
        calls.append(argv)
        return subprocess.CompletedProcess(argv, 0)

    monkeypatch.setattr(verifier, "PROOFT_SOURCE", "test-pin")
    monkeypatch.setattr(verifier.subprocess, "run", run)
    assert verifier.main("base", "head", "--literal title") == 0
    assert calls[0] == ["git", "fetch", "--no-tags", "origin", "head"]
    assert calls[1] == verifier.prooft(
        "plan",
        "--base",
        "base",
        "--head",
        "head",
        "--title=--literal title",
        "--github-output",
    )
    assert calls[1][2] == "test-pin"


@pytest.mark.parametrize(
    ("cpus", "load", "workers"), [(16, 0, 16), (16, 80, 3), (16, 170, 2), (1, 2, 1)]
)
def test_concurrency_tracks_host_load(monkeypatch, cpus, load, workers):
    monkeypatch.syspath_prepend(str(ROOT))
    from ci.attest_test import load_aware_workers

    assert load_aware_workers(cpus, load) == workers
