"""Tests for ci/stage_symbols.py (REL-009 debug-symbol sidecars, #296)."""

import importlib.util
import io
import shutil
import sys
import tarfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
SPEC = importlib.util.spec_from_file_location(
    "stage_symbols", ROOT / "ci" / "stage_symbols.py"
)
assert SPEC and SPEC.loader
stage = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = stage
SPEC.loader.exec_module(stage)

VERSION = "2.0.23"

# The real zstd codec, kept for the one test that exercises it.
REAL_COMPRESS = stage.compress
REAL_DECOMPRESS = stage.decompress


@pytest.fixture(autouse=True)
def _no_zstd(monkeypatch: pytest.MonkeyPatch) -> None:
    """Orchestration tests must not need the zstd CLI (./install omits it)."""
    monkeypatch.setattr(stage, "compress", lambda data: data)
    monkeypatch.setattr(stage, "decompress", lambda data: data)


@pytest.mark.skipif(shutil.which("zstd") is None, reason="zstd CLI not installed")
def test_real_zstd_round_trip() -> None:
    payload = b"DWARF" * 1000
    packed = REAL_COMPRESS(payload)
    assert packed != payload
    assert REAL_DECOMPRESS(packed) == payload


class Recorder:
    def __init__(self) -> None:
        self.calls: list[list[str]] = []

    def __call__(self, argv: list[str]) -> None:
        self.calls.append(argv)
        # Emulate the tools' file effects so staging can archive them.
        if argv[0].endswith("objcopy") and argv[1] == "--only-keep-debug":
            Path(argv[3]).write_bytes(b"DWARF")
        if argv[0] == "dsymutil":
            out = Path(argv[argv.index("-o") + 1])
            (out / "Contents" / "Resources" / "DWARF").mkdir(parents=True)
            (out / "Contents" / "Resources" / "DWARF" / "fastled").write_bytes(b"D")


def _members(archive: Path) -> list[str]:
    data = stage.decompress(archive.read_bytes())
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        return sorted(tar.getnames())


def test_sidecar_name() -> None:
    assert (
        stage.sidecar_name(VERSION, "x86_64-unknown-linux-gnu")
        == "fastled-v2.0.23-x86_64-unknown-linux-gnu-symbols.tar.zst"
    )


def test_linux_post_link_split_order(tmp_path: Path) -> None:
    binary = tmp_path / "fastled"
    binary.write_bytes(b"ELF")
    run = Recorder()
    out = stage.stage(
        binary,
        "aarch64-unknown-linux-gnu",
        VERSION,
        tmp_path / "s",
        run,
        host_machine="aarch64",
    )
    debug = str(tmp_path / "s" / "fastled.debug")
    assert run.calls == [
        ["objcopy", "--only-keep-debug", str(binary), debug],
        ["strip", "--strip-debug", str(binary)],
        ["objcopy", f"--add-gnu-debuglink={debug}", str(binary)],
    ]
    assert out.name == stage.sidecar_name(VERSION, "aarch64-unknown-linux-gnu")
    assert _members(out) == ["fastled.debug"]


def test_linux_cross_target_uses_prefixed_binutils(tmp_path: Path) -> None:
    binary = tmp_path / "fastled"
    binary.write_bytes(b"ELF")
    run = Recorder()
    stage.stage(
        binary,
        "aarch64-unknown-linux-gnu",
        VERSION,
        tmp_path / "s",
        run,
        host_machine="x86_64",
    )
    assert [c[0] for c in run.calls] == [
        "aarch64-linux-gnu-objcopy",
        "aarch64-linux-gnu-strip",
        "aarch64-linux-gnu-objcopy",
    ]


def test_macos_dsym_then_strip(tmp_path: Path) -> None:
    binary = tmp_path / "fastled"
    binary.write_bytes(b"MACHO")
    run = Recorder()
    out = stage.stage(binary, "aarch64-apple-darwin", VERSION, tmp_path / "s", run)
    assert run.calls[0][0] == "dsymutil"
    assert run.calls[1] == ["strip", "-x", str(binary)]
    assert "fastled.dSYM/Contents/Resources/DWARF/fastled" in _members(out)


def test_macos_reuses_packed_dsym(tmp_path: Path) -> None:
    binary = tmp_path / "fastled"
    binary.write_bytes(b"MACHO")
    packed = tmp_path / "fastled.dSYM" / "Contents"
    packed.mkdir(parents=True)
    (packed / "Info.plist").write_bytes(b"p")
    run = Recorder()
    out = stage.stage(binary, "x86_64-apple-darwin", VERSION, tmp_path / "s", run)
    assert run.calls == [["strip", "-x", str(binary)]]
    assert "fastled.dSYM/Contents/Info.plist" in _members(out)


def test_windows_ships_pdb(tmp_path: Path) -> None:
    binary = tmp_path / "fastled.exe"
    binary.write_bytes(b"MZ")
    (tmp_path / "fastled.pdb").write_bytes(b"PDB")
    run = Recorder()
    out = stage.stage(binary, "x86_64-pc-windows-msvc", VERSION, tmp_path / "s", run)
    assert run.calls == []
    assert _members(out) == ["fastled.pdb"]


def test_windows_missing_pdb_fails(tmp_path: Path) -> None:
    binary = tmp_path / "fastled.exe"
    binary.write_bytes(b"MZ")
    with pytest.raises(stage.SidecarError, match="pdb"):
        stage.stage(
            binary, "aarch64-pc-windows-msvc", VERSION, tmp_path / "s", Recorder()
        )


def test_linux_missing_debug_fails(tmp_path: Path) -> None:
    binary = tmp_path / "fastled"
    binary.write_bytes(b"ELF")
    with pytest.raises(stage.SidecarError):
        stage.stage(
            binary, "x86_64-unknown-linux-gnu", VERSION, tmp_path / "s", lambda a: None
        )


def test_check_requires_every_target(tmp_path: Path) -> None:
    for triple in stage.TARGETS:
        (tmp_path / f"symbols-x-{triple}").mkdir()
        (
            tmp_path / f"symbols-x-{triple}" / stage.sidecar_name(VERSION, triple)
        ).write_bytes(b"z")
    assert len(stage.check(tmp_path, VERSION)) == len(stage.TARGETS)
    (
        tmp_path
        / "symbols-x-aarch64-apple-darwin"
        / stage.sidecar_name(VERSION, "aarch64-apple-darwin")
    ).unlink()
    with pytest.raises(stage.SidecarError, match="aarch64-apple-darwin"):
        stage.check(tmp_path, VERSION)


def test_sha256sums_lists_sidecars(tmp_path: Path) -> None:
    (tmp_path / "fastled-linux-x86_64.zip").write_bytes(b"a")
    sidecar = stage.sidecar_name(VERSION, "x86_64-unknown-linux-gnu")
    (tmp_path / sidecar).write_bytes(b"b")
    text = stage.write_sha256sums(tmp_path).read_text()
    assert f"  {sidecar}\n" in text
    assert "  fastled-linux-x86_64.zip\n" in text


def test_release_profile_keeps_line_tables() -> None:
    cargo = (ROOT / "Cargo.toml").read_text()
    section = cargo.split("[profile.release]", 1)[1].split("\n[", 1)[0]
    assert 'debug = "line-tables-only"' in section
    assert 'split-debuginfo = "off"' in section
    assert 'strip = "none"' in section


def test_workflows_stage_upload_and_gate_sidecars() -> None:
    build = (WORKFLOWS / "_build.yml").read_text()
    release = (WORKFLOWS / "auto-release.yml").read_text()
    assert "ci/stage_symbols.py stage" in build
    assert "name: symbols-${{ inputs.runs-on }}" in build
    assert build.index("ci/stage_symbols.py stage") < build.index(
        "- name: Authenticode-sign"
    )
    assert "ci/stage_symbols.py check" in release
    assert "ci/stage_symbols.py sums" in release
    assert "release/SHA256SUMS" in release
    assert "release/*-symbols.tar.zst" in release
