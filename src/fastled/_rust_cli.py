"""Locate the native Rust ``fastled`` binary.

Wheel-installed deployments bundle the Rust binary under ``fastled/bin``.
Editable dev installs usually resolve the binary from ``target/`` after a
local ``soldr cargo build --bin fastled``.

Search order:
    1. Package-local ``fastled/bin/fastled[.exe]`` (wheel install).
    2. Workspace ``target/{release,debug}/fastled[.exe]`` (dev / editable).
    3. ``$CARGO_HOME/bin/fastled[.exe]`` (where ``cargo-binstall`` installs).
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path


def _exe_name() -> str:
    return "fastled.exe" if sys.platform == "win32" else "fastled"


def _find_workspace_root() -> Path | None:
    current = Path(__file__).resolve().parent
    for _ in range(10):
        if (current / "Cargo.toml").is_file():
            return current
        parent = current.parent
        if parent == current:
            break
        current = parent
    return None


def find_rust_fastled_cli() -> Path | None:
    """Return the path to the Rust ``fastled`` binary, or ``None``."""
    exe = _exe_name()

    # 1. Wheel-bundled native binary.
    candidate = Path(__file__).resolve().parent / "bin" / exe
    if candidate.is_file():
        return candidate

    # 2. Workspace target/ tree (dev / editable).
    workspace_root = _find_workspace_root()
    if workspace_root is not None:
        for profile in ("release", "debug"):
            candidate = workspace_root / "target" / profile / exe
            if candidate.is_file():
                return candidate
        target_dir = workspace_root / "target"
        if target_dir.is_dir():
            for arch_dir in target_dir.iterdir():
                if arch_dir.is_dir() and not arch_dir.name.startswith("."):
                    for profile in ("release", "debug"):
                        candidate = arch_dir / profile / exe
                        if candidate.is_file():
                            return candidate

    # 3. cargo-binstall install location.
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        candidate = Path(cargo_home) / "bin" / exe
        if candidate.is_file():
            return candidate
    candidate = Path.home() / ".cargo" / "bin" / exe
    if candidate.is_file():
        return candidate

    return None


def _packaged_frontend_dir() -> Path:
    """Return the absolute frontend directory bundled with this package."""
    return Path(__file__).resolve().parent / "frontend"


def _managed_uv_executable() -> Path | None:
    """Locate uv beside the interpreter installed with the FastLED wheel."""
    # A virtualenv's interpreter is commonly a symlink to its base Python.
    # Keep its lexical scripts directory so wheel-provided sibling tools are
    # located inside that virtualenv, while still returning an absolute path.
    scripts = Path(sys.executable).absolute().parent
    candidate = scripts / ("uv.exe" if sys.platform == "win32" else "uv")
    return candidate if candidate.is_file() else None


def invoke_rust_fastled_cli(argv: list[str] | None = None) -> int:
    """Run the Rust FastLED CLI and return its exit code."""
    args = list(argv or [])
    env = os.environ.copy()
    env.setdefault("FASTLED_PYTHON_EXECUTABLE", sys.executable)
    if uv := _managed_uv_executable():
        env.setdefault("FASTLED_UV_EXECUTABLE", str(uv))
    # A wheel's Rust binary must never depend on the build machine's
    # CARGO_MANIFEST_DIR. Keep this absolute so the binary can be launched
    # from any working directory after installation.
    env.setdefault("FASTLED_FRONTEND_DIR", str(_packaged_frontend_dir()))

    cli = find_rust_fastled_cli()
    if cli is not None:
        if os.name == "posix":
            # Replace the Python shim process so SIGTERM/SIGINT hits the native
            # Rust CLI directly and tears down the viewer + WebKit2GTK tree
            # cleanly with zero orphaned processes (#304).
            os.execve(str(cli), [str(cli), *args], env)
        return subprocess.run([str(cli), *args], check=False, env=env).returncode

    workspace_root = _find_workspace_root()
    if workspace_root is not None:
        soldr = shutil.which("soldr")
        if soldr is None:
            raise RuntimeError(
                "soldr is required to build the Rust fastled CLI binary."
            )
        return subprocess.run(
            [soldr, "cargo", "run", "--quiet", "--bin", "fastled", "--", *args],
            check=False,
            cwd=workspace_root,
            env=env,
        ).returncode

    raise RuntimeError("Could not locate the Rust fastled CLI binary.")
