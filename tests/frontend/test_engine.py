"""Behaviour of the bundled React engine in a real browser (#305, #306).

Bundles ``app.ts`` and the background worker the way the CLI does and runs them
against a stub sketch module, so these tests cover the CLI entry point, the
worker and the page together.
"""

import functools
import http.server
import importlib
import math
import os
import struct
import subprocess
import threading
from pathlib import Path
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parents[2]
FRONTEND = ROOT / "src/fastled/frontend"

# Longer than the app's own 30 s startup limits, so a busy host does not fail.
STARTUP_TIMEOUT_MS = 60_000

# A sketch with one strip whose layout only becomes available after a frame.
STUB_SKETCH = """
async function fastled(config = {}) {
  const mem = new ArrayBuffer(65536);
  const HEAPU8 = new Uint8Array(mem);
  const HEAP32 = new Int32Array(mem);
  let cursor = 64;
  let frame = 0;
  const alloc = (n) => {
    if (cursor + n > 60000) cursor = 64;
    const ptr = cursor;
    cursor += (n + 7) & ~7;
    return ptr;
  };
  const json = (value) => (sizePtr) => {
    const bytes = new TextEncoder().encode(JSON.stringify(value));
    const ptr = alloc(bytes.length + 1);
    HEAPU8.set(bytes, ptr);
    HEAPU8[ptr + bytes.length] = 0;
    HEAP32[sizePtr >> 2] = bytes.length;
    return ptr;
  };
  const layout = { 0: { strips: { 0: { map: { x: [0, 1, 2, 3], y: [0, 0, 1, 1] }, diameter: 0.5 } } } };
  const exported = {
    extern_setup: () => {
      config.print('sketch stdout');
      config.printErr('sketch stderr');
      globalThis.FastLED_onUiElementsAdded([{ id: 1, name: 'Audio', type: 'audio', group: '' }]);
      return 0;
    },
    extern_loop: () => { frame += 1; return 0; },
    getFrameData: json([{ strip_id: 0, type: 'r8g8b8' }]),
    getScreenMapData: (sizePtr) => (frame > 0 ? json(layout)(sizePtr) : 0),
    getStripPixelData: (_strip, sizePtr) => {
      const ptr = alloc(12);
      HEAPU8.fill(200, ptr, ptr + 12);
      HEAP32[sizePtr >> 2] = 12;
      return ptr;
    },
  };
  return {
    HEAPU8,
    HEAP32,
    _malloc: alloc,
    _free() {},
    getValue: (ptr) => HEAP32[ptr >> 2],
    UTF8ToString: (ptr, len) => new TextDecoder().decode(HEAPU8.subarray(ptr, ptr + len)),
    ccall: () => 1,
    cwrap: (name) => exported[name] ?? (() => 0),
  };
}
"""

# Route everything the page plays through an analyser the test can read.
SPEAKER_PROBE = """
(() => {
  const real = Object.getOwnPropertyDescriptor(BaseAudioContext.prototype, 'destination').get;
  Object.defineProperty(BaseAudioContext.prototype, 'destination', {
    get() {
      if (!this.__probe) {
        this.__probe = this.createAnalyser();
        this.__probe.fftSize = 2048;
        this.__probe.connect(real.call(this));
        window.__speaker = this.__probe;
      }
      return this.__probe;
    },
  });
  window.speakerPeak = () => {
    if (!window.__speaker) return 0;
    const data = new Float32Array(2048);
    window.__speaker.getFloatTimeDomainData(data);
    return Math.max(...data.map(Math.abs));
  };
})();
"""


def _wav(left: float, right: float, tone_seconds: float, total_seconds: float) -> bytes:
    """A stereo 440 Hz tone followed by silence."""
    rate = 44100
    frames = bytearray()
    for i in range(int(rate * total_seconds)):
        tone = (
            math.sin(2 * math.pi * 440 * i / rate) if i < rate * tone_seconds else 0.0
        )
        frames += struct.pack(
            "<hh", int(32767 * left * tone), int(32767 * right * tone)
        )
    header = b"RIFF" + struct.pack("<I", 36 + len(frames)) + b"WAVEfmt "
    header += struct.pack("<IHHIIHH", 16, 1, 2, rate, rate * 4, 4, 16)
    return header + b"data" + struct.pack("<I", len(frames)) + bytes(frames)


def _bundle(esbuild: str, entry: str, outfile: Path, *flags: str) -> None:
    subprocess.run(
        [
            esbuild,
            str(FRONTEND / entry),
            "--bundle",
            "--target=es2021",
            "--log-level=warning",
            f"--outfile={outfile}",
            *flags,
        ],
        cwd=FRONTEND,
        check=True,
    )


@pytest.fixture(scope="module")
def app_url(tmp_path_factory: Any) -> Any:
    esbuild = os.environ.get("FASTLED_ESBUILD")
    if not esbuild:
        if os.environ.get("CI"):
            pytest.fail("CI requires FASTLED_ESBUILD")
        pytest.skip("set FASTLED_ESBUILD")
    root = tmp_path_factory.mktemp("engine-306")
    script_flags = (
        "--format=esm",
        "--platform=browser",
        "--jsx=automatic",
        '--define:process.env.NODE_ENV="production"',
        "--alias:react=./vendor/react/react.js",
        "--alias:react/jsx-runtime=./vendor/react/jsx-runtime.js",
        "--alias:react-dom/client=./vendor/react/react-dom-client.js",
        "--alias:@fastled/gfx/core=./vendor/gfx/core.mjs",
    )
    _bundle(esbuild, "app.ts", root / "index.js", *script_flags)
    _bundle(esbuild, "src/engine/graphicsGfx.ts", root / "gfx.js", *script_flags)
    (root / "gfx.html").write_text("<!doctype html>", encoding="utf-8")
    _bundle(
        esbuild,
        "modules/core/fastled_background_worker.ts",
        root / "fastled_background_worker.js",
        *script_flags,
    )
    _bundle(esbuild, "index.css", root / "index.css", "--external:./assets/*")
    html = (FRONTEND / "index.html").read_text(encoding="utf-8")
    (root / "index.html").write_text(
        html.replace("./app.ts", "./index.js"), encoding="utf-8"
    )
    worklet = FRONTEND / "modules/audio/audio_worklet_processor.js"
    (root / worklet.name).write_bytes(worklet.read_bytes())
    (root / "fastled.js").write_text(STUB_SKETCH, encoding="utf-8")
    (root / "right_only.wav").write_bytes(_wav(0.0, 0.8, 20, 20))
    (root / "both.wav").write_bytes(_wav(0.4, 0.4, 20, 20))
    (root / "tone_then_silence.wav").write_bytes(_wav(0.8, 0.8, 2, 30))

    handler = functools.partial(
        http.server.SimpleHTTPRequestHandler, directory=str(root)
    )
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}/index.html"
    finally:
        server.shutdown()


@pytest.fixture(scope="module")
def browser() -> Any:
    if os.environ.get("CI"):
        api = importlib.import_module("playwright.sync_api")
    else:
        api = pytest.importorskip("playwright.sync_api")
    with api.sync_playwright() as manager:
        instance = manager.chromium.launch(
            args=["--autoplay-policy=no-user-gesture-required"]
        )
        try:
            yield instance
        finally:
            instance.close()


@pytest.fixture()
def running(browser: Any, app_url: str) -> Any:
    """The app with its sketch running, and everything the page console printed."""
    page = browser.new_page()
    page.add_init_script(SPEAKER_PROBE)
    # The native log forwarder wraps the page's console, so collect only what is
    # printed there: Playwright also reports messages printed by workers.
    page.add_init_script("""
        window.pageConsole = [];
        for (const level of ['log', 'warn', 'error']) {
          const original = console[level].bind(console);
          console[level] = (...args) => { window.pageConsole.push(level + ': ' + args.join(' ')); original(...args); };
        }
        """)
    page.goto(app_url)
    page.wait_for_function(
        "globalThis.fastLEDFrameCount > 5", timeout=STARTUP_TIMEOUT_MS
    )
    try:
        yield page
    finally:
        page.close()


def _wait_for_console(page: Any, text: str) -> None:
    page.wait_for_function(
        "(text) => window.pageConsole.some((line) => line.includes(text))",
        arg=text,
        timeout=STARTUP_TIMEOUT_MS,
    )


def test_video_dialog_wraps_focus_and_returns_to_opener(running: Any) -> None:
    opener = running.get_by_role("button", name="Video", exact=True)
    opener.press("Enter")
    close = running.get_by_role("button", name="Close video settings")
    apply = running.locator("#video-settings-apply")
    close.press("Shift+Tab")
    assert apply.evaluate("button => button === document.activeElement")
    apply.press("Tab")
    assert close.evaluate("button => button === document.activeElement")
    running.keyboard.press("Escape")
    running.locator("#video-settings-popup").wait_for(state="hidden")
    assert opener.evaluate("button => button === document.activeElement")


def test_cli_host_offers_the_terminal(running: Any) -> None:
    assert running.get_by_role("button", name="Terminal").count() > 0


@pytest.mark.parametrize(
    "text",
    [
        "log: sketch stdout",
        "warn: sketch stderr",
        "[fastled] late screenmap recovered",
        "Sketch setup() completed",
    ],
)
def test_worker_output_reaches_the_native_log_path(running: Any, text: str) -> None:
    _wait_for_console(running, text)


def test_crashing_sketch_is_reported_once(browser: Any, app_url: str) -> None:
    """Every frame fails the same way; the native log must not repeat it."""
    page = browser.new_page()
    crash = STUB_SKETCH.replace(
        "frame += 1; return 0;", "throw new Error('loop trap');"
    )
    page.route(
        "**/fastled.js",
        lambda route: route.fulfill(body=crash, content_type="text/javascript"),
    )
    errors: list[str] = []
    page.on(
        "console",
        lambda message: (
            errors.append(message.text) if message.type == "error" else None
        ),
    )
    try:
        page.goto(app_url)
        page.wait_for_event(
            "console",
            lambda message: "loop trap" in message.text,
            timeout=STARTUP_TIMEOUT_MS,
        )
        page.wait_for_timeout(500)
    finally:
        page.close()
    assert [text for text in errors if "loop trap" in text] == [
        "Worker error: loop trap"
    ]


def test_concurrent_png_captures_each_get_a_picture(running: Any) -> None:
    sizes = running.evaluate("""async () => {
          const capture = () => window.fastLEDRuntime.sendMessageWithResponse(
            { type: 'fastled_test_capture', payload: {} }, [], 20000);
          const results = await Promise.all([capture(), capture(), capture()]);
          return results.map((r) => r.bytes.byteLength);
        }""")
    assert len(sizes) == 3
    assert min(sizes) > 0


def test_right_channel_of_a_stereo_file_is_audible(running: Any) -> None:
    running.evaluate("() => window.fastLEDRuntime.audio.loadUrl('./right_only.wav')")
    running.wait_for_function("window.speakerPeak() > 0.2", timeout=STARTUP_TIMEOUT_MS)


def test_analysis_path_does_not_add_to_the_volume(running: Any) -> None:
    running.evaluate("() => window.fastLEDRuntime.audio.loadUrl('./both.wav')")
    running.wait_for_function("window.speakerPeak() > 0.3", timeout=STARTUP_TIMEOUT_MS)
    running.wait_for_timeout(500)
    assert running.evaluate("window.speakerPeak()") < 0.5


def test_level_meter_falls_to_zero_during_silence(running: Any) -> None:
    running.evaluate(
        "() => window.fastLEDRuntime.audio.loadUrl('./tone_then_silence.wav')"
    )
    running.wait_for_function(
        "parseFloat(document.querySelector('.fl-audio-meter-fill')?.style.width) > 50",
        timeout=STARTUP_TIMEOUT_MS,
    )
    running.wait_for_function(
        "document.querySelector('audio').currentTime > 3", timeout=STARTUP_TIMEOUT_MS
    )
    assert running.evaluate("!document.querySelector('audio').paused")
    running.wait_for_function(
        "document.querySelector('.fl-audio-meter-fill').style.width === '0%'",
        timeout=5_000,
    )


def test_gfx_sizes_leds_to_closest_pair_across_strips(
    browser: Any, app_url: str
) -> None:
    page = browser.new_page()
    try:
        page.goto(app_url.replace("index.html", "gfx.html"))
        sizes = page.evaluate("""
            async () => {
              const { GraphicsManagerGfx } = await import('./gfx.js');
              const canvas = document.createElement('canvas');
              const gfx = new GraphicsManagerGfx({ canvas, paneSize: 800 });
              try {
                const strip = { x: [0, 100], y: [0, 0] };
                gfx.updateScreenMap({ 0: strip, 1: { x: [1], y: [0] } });
                gfx.updateCanvas([
                  { strip_id: 0, pixel_data: new Uint8Array(6).fill(255) },
                  { strip_id: 1, pixel_data: new Uint8Array(3).fill(255) },
                ]);
                const first = gfx.core.getDiameter();
                gfx.updateScreenMap({ 0: { ...strip, diameter: 0.5 } });
                return [first, gfx.core.getDiameter()];
              } finally {
                gfx.dispose();
              }
            }
        """)
        # The fitted width is 95% of 800 px across 100 layout units.
        assert sizes == pytest.approx([7.6, 3.8])
    finally:
        page.close()
