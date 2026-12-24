"""Refs #268, #302, #305, #5729: the unified React frontend must fit every viewer size.

Verifies that the bundled React + strict TypeScript frontend fits cleanly across
viewer, desktop, and wide viewports with zero horizontal overflow and a compact
toolbar title.
"""

import functools
import http.server
import os
import subprocess
import threading
from pathlib import Path
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parents[2]
FRONTEND = ROOT / "src/fastled/frontend"


@pytest.fixture(scope="module")
def static_page(tmp_path_factory: Any) -> Any:
    esbuild = os.environ.get("FASTLED_ESBUILD")
    if not esbuild:
        if os.environ.get("CI"):
            pytest.fail("CI requires FASTLED_ESBUILD")
        pytest.skip("set FASTLED_ESBUILD")
    root = tmp_path_factory.mktemp("layout-268")
    subprocess.run(
        [
            esbuild,
            str(FRONTEND / "app.ts"),
            "--bundle",
            "--format=esm",
            "--platform=browser",
            "--target=es2021",
            "--jsx=automatic",
            "--minify",
            '--define:process.env.NODE_ENV="production"',
            "--alias:react=./vendor/react/react.js",
            "--alias:react/jsx-runtime=./vendor/react/jsx-runtime.js",
            "--alias:react-dom/client=./vendor/react/react-dom-client.js",
            "--alias:@fastled/gfx/core=./vendor/gfx/core.mjs",
            f"--outfile={root}/index.js",
        ],
        cwd=FRONTEND,
        check=True,
    )
    subprocess.run(
        [
            esbuild,
            str(FRONTEND / "index.css"),
            "--bundle",
            "--target=es2021",
            "--external:./assets/*",
            f"--outfile={root}/index.css",
        ],
        cwd=FRONTEND,
        check=True,
    )
    html = (
        (FRONTEND / "index.html")
        .read_text(encoding="utf-8")
        .replace("./app.ts", "./index.js")
    )
    (root / "index.html").write_text(html, encoding="utf-8")
    handler = functools.partial(
        http.server.SimpleHTTPRequestHandler, directory=str(root)
    )
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}/index.html"
    finally:
        server.shutdown()


def _require(module: str) -> Any:
    import importlib

    if os.environ.get("CI"):
        return importlib.import_module(module)
    return pytest.importorskip(module)


def _launch(manager: Any, browser_name: str) -> Any:
    endpoint = os.environ.get("FASTLED_PLAYWRIGHT_WEBKIT_ENDPOINT")
    if browser_name == "webkit" and endpoint:
        return manager.webkit.connect(endpoint)
    return getattr(manager, browser_name).launch()


MEASURE = """() => {
    const shell = document.querySelector('.fl-app')?.getBoundingClientRect();
    const title = document.querySelector('.fl-sketch-title');
    return {
        innerWidth: innerWidth,
        scrollWidth: document.documentElement.scrollWidth,
        containerRight: shell ? shell.right : 0,
        titlePx: title ? parseFloat(getComputedStyle(title).fontSize) : 0,
    };
}"""


@pytest.mark.parametrize("browser_name", ["chromium", "webkit"])
def test_layout_268_page_fits_a_viewer_sized_window(
    static_page: str, browser_name: str
) -> None:
    """The React app shell fits viewer, standard, and wide viewports without overflow."""
    playwright = _require("playwright.sync_api")
    with playwright.sync_playwright() as manager:
        browser = _launch(manager, browser_name)
        page = browser.new_page(viewport={"width": 989, "height": 700})
        page.goto(static_page)
        page.wait_for_selector(".fl-app", timeout=10000)
        narrow = page.evaluate(MEASURE)
        page.set_viewport_size({"width": 2200, "height": 1000})
        wide = page.evaluate(MEASURE)
        browser.close()

    assert (
        narrow["scrollWidth"] <= narrow["innerWidth"]
    ), f"page overflows by {narrow['scrollWidth'] - narrow['innerWidth']}px"
    assert narrow["containerRight"] <= narrow["innerWidth"] + 1, narrow
    assert (
        wide["scrollWidth"] <= wide["innerWidth"]
    ), f"wide page overflows by {wide['scrollWidth'] - wide['innerWidth']}px"
    # Compact toolbar title stays readable without eating vertical viewport space.
    assert 12 <= narrow["titlePx"] <= 24, f"unexpected title size {narrow['titlePx']}px"
