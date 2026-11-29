"""Stage REL-009 debug-symbol sidecars for the released fastled binary (#296).

The release profile builds with ``debug = "line-tables-only"`` and no
build-time strip, so the linked binary carries its line tables. This script
then moves them into a per-target sidecar,
``fastled-v<version>-<triple>-symbols.tar.zst``, and slims the shipped binary:

* Linux: post-link carve-out -- ``objcopy --only-keep-debug`` ->
  ``strip --strip-debug`` -> ``objcopy --add-gnu-debuglink``. rustc's own
  ``split-debuginfo = "packed"`` misses std and cc-built objects and
  duplicates DWARF instead (forge-ci/soldr docs/DEBUG_SIDECARS.md).
* macOS: the ``fastled.dSYM`` bundle (cargo's packed output when present,
  otherwise ``dsymutil``), then ``strip -x``.
* Windows MSVC: the linker's ``fastled.pdb``; the PE is left untouched.

A missing sidecar is an error, never a skip.

Usage:
  stage_symbols.py stage --binary <path> --triple <t> [--version V] --out <dir>
  stage_symbols.py check --symbols <dir> [--version V]
  stage_symbols.py sums --dir <release dir>
"""

from __future__ import annotations

import argparse
import hashlib
import io
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NAME = "fastled"
TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
)

Runner = Callable[[list[str]], None]


class SidecarError(RuntimeError):
    """A sidecar could not be produced or is missing."""


def run_tool(argv: list[str]) -> None:
    print("+ " + " ".join(argv), flush=True)
    subprocess.run(argv, check=True)


def workspace_version(root: Path = ROOT) -> str:
    data = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    return str(data["workspace"]["package"]["version"])


def sidecar_name(version: str, triple: str) -> str:
    return f"{NAME}-v{version}-{triple}-symbols.tar.zst"


def compress(data: bytes) -> bytes:
    return _zstd(["-q", "-19", "-c"], data)


def decompress(data: bytes) -> bytes:
    return _zstd(["-q", "-d", "-c"], data)


def _zstd(args: list[str], data: bytes) -> bytes:
    exe = shutil.which("zstd")
    if exe is None:
        raise SidecarError("zstd CLI not found; it is required to pack sidecars")
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "in"
        dst = Path(tmp) / "out"
        src.write_bytes(data)
        with dst.open("wb") as out:
            subprocess.run([exe, *args, str(src)], check=True, stdout=out)
        return dst.read_bytes()


def _binutil(tool: str, triple: str, host_machine: str) -> str:
    arch = triple.split("-", 1)[0]
    host = {"amd64": "x86_64", "arm64": "aarch64"}.get(
        host_machine.lower(), host_machine.lower()
    )
    return tool if arch == host else f"{arch}-linux-gnu-{tool}"


def _split_linux(
    binary: Path, triple: str, work: Path, run: Runner, host_machine: str
) -> Path:
    debug = work / f"{NAME}.debug"
    objcopy = _binutil("objcopy", triple, host_machine)
    run([objcopy, "--only-keep-debug", str(binary), str(debug)])
    run([_binutil("strip", triple, host_machine), "--strip-debug", str(binary)])
    run([objcopy, f"--add-gnu-debuglink={debug}", str(binary)])
    return debug


def _split_macos(binary: Path, work: Path, run: Runner) -> Path:
    packed = binary.with_name(f"{binary.name}.dSYM")
    dsym = work / f"{NAME}.dSYM"
    if packed.is_dir():
        shutil.copytree(packed, dsym)
    else:
        run(["dsymutil", str(binary), "-o", str(dsym)])
    run(["strip", "-x", str(binary)])
    return dsym


def _windows_pdb(binary: Path, work: Path) -> Path:
    pdb = binary.with_suffix(".pdb")
    if not pdb.is_file():
        raise SidecarError(f"expected the linker's pdb next to {binary}: {pdb}")
    staged = work / f"{NAME}.pdb"
    shutil.copy2(pdb, staged)
    return staged


def stage(
    binary: Path,
    triple: str,
    version: str,
    out: Path,
    run: Runner = run_tool,
    host_machine: str | None = None,
) -> Path:
    """Split ``binary`` in place and write its sidecar archive into ``out``."""
    if not binary.is_file():
        raise SidecarError(f"release binary not found: {binary}")
    out.mkdir(parents=True, exist_ok=True)
    if "linux" in triple:
        symbols = _split_linux(
            binary, triple, out, run, host_machine or platform.machine()
        )
    elif "apple-darwin" in triple:
        symbols = _split_macos(binary, out, run)
    elif "windows-msvc" in triple:
        symbols = _windows_pdb(binary, out)
    else:
        raise SidecarError(f"no sidecar policy for target {triple}")
    if not symbols.exists() or (symbols.is_file() and symbols.stat().st_size == 0):
        raise SidecarError(f"sidecar was not produced for {triple}: {symbols}")
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w") as tar:
        tar.add(symbols, arcname=symbols.name)
    archive = out / sidecar_name(version, triple)
    archive.write_bytes(compress(buffer.getvalue()))
    print(
        f"{triple}: binary {binary.stat().st_size} bytes, "
        f"sidecar {archive.name} {archive.stat().st_size} bytes"
    )
    return archive


def check(symbols_root: Path, version: str) -> list[Path]:
    """Return one sidecar per release target, or fail naming the missing ones."""
    found = {path.name: path for path in symbols_root.rglob("*-symbols.tar.zst")}
    missing = [t for t in TARGETS if sidecar_name(version, t) not in found]
    if missing:
        raise SidecarError(f"missing debug-symbol sidecars for: {', '.join(missing)}")
    sidecars = [found[sidecar_name(version, t)] for t in TARGETS]
    empty = [p for p in sidecars if p.stat().st_size == 0]
    if empty:
        raise SidecarError(f"empty debug-symbol sidecars: {empty}")
    return sidecars


def write_sha256sums(release_dir: Path) -> Path:
    lines = []
    for path in sorted(release_dir.iterdir()):
        if path.is_file() and path.name != "SHA256SUMS":
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            lines.append(f"{digest}  {path.name}\n")
    sums = release_dir / "SHA256SUMS"
    sums.write_text("".join(lines), encoding="utf-8")
    return sums


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    p_stage = sub.add_parser("stage")
    p_stage.add_argument("--binary", type=Path, required=True)
    p_stage.add_argument("--triple", required=True)
    p_stage.add_argument("--version")
    p_stage.add_argument("--out", type=Path, required=True)
    p_check = sub.add_parser("check")
    p_check.add_argument("--symbols", type=Path, required=True)
    p_check.add_argument("--version")
    p_sums = sub.add_parser("sums")
    p_sums.add_argument("--dir", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "stage":
            stage(
                args.binary, args.triple, args.version or workspace_version(), args.out
            )
        elif args.command == "check":
            for path in check(args.symbols, args.version or workspace_version()):
                print(f"{path.name} {path.stat().st_size} bytes")
        else:
            print(write_sha256sums(args.dir).read_text(encoding="utf-8"), end="")
    except SidecarError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
