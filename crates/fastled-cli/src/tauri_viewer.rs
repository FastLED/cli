use std::process::ExitCode;

use kernal_api::async_engine::RuntimeBuilder;
use kernal_api::webview::{
    ExternalWebviewClient, ExternalWebviewHost, WebviewError, WebviewPageBootstrap,
    WebviewPermissions, WebviewWindowOptions,
};

pub struct ViewerOptions {
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub inject_test_runtime: bool,
}

const TEST_CAPABILITY_SCRIPT: &str = r#"
(() => {
  const params = new URLSearchParams(location.hash.slice(1));
  const token = params.get('fastled-test-token');
  if (token) {
    window.__fastled_test_token = token;
    history.replaceState(null, '', location.pathname + location.search);
  }
})();
"#;

/// Forwards `console.*`, uncaught errors, unhandled rejections, and failed
/// fetches to the FastLED HTTP server, which echoes them to stderr.
///
/// It starts by keeping the run token, which the server asks for.
const LOG_FORWARD_SCRIPT: &str = concat!(
    include_str!("run_token.js"),
    r#"
(() => {
  const pending = window.__fastled_test_pending_logs = new Set();
  const send = (line) => {
    try {
      const token = window.__fastled_test_token || sessionStorage.getItem('fastled.terminal.run');
      const headers = token ? { 'Authorization': 'Bearer ' + token } : {};
      // Outside a test the server accepts 64 KiB; one UTF-16 unit is at most 3 bytes.
      const body = window.__fastled_test_token ? line : line.slice(0, 21000);
      const request = fetch('/viewer-log', { method: 'POST', headers, body }).catch(() => {});
      pending.add(request);
      request.finally(() => pending.delete(request));
    } catch (_) {}
  };
  const fmt = (args) => Array.from(args).map((a) => {
    if (a instanceof Error) return a.stack || String(a);
    if (typeof a === 'object' && a !== null) {
      try { return JSON.stringify(a); } catch (_) { return String(a); }
    }
    return String(a);
  }).join(' ');
  for (const level of ['log', 'info', 'warn', 'error', 'debug']) {
    const original = console[level].bind(console);
    console[level] = (...args) => { original(...args); send(level + ': ' + fmt(args)); };
  }
  window.addEventListener('error', (e) => {
    send('window.onerror: ' + e.message + ' (' + e.filename + ':' + e.lineno + ')');
  });
  window.addEventListener('unhandledrejection', (e) => {
    send('unhandledrejection: ' + fmt([e.reason]));
  });
  const originalFetch = window.fetch.bind(window);
  window.fetch = async (...args) => {
    const url = String(args[0] && args[0].url ? args[0].url : args[0]);
    if (url.endsWith('/viewer-log')) return originalFetch(...args);
    try {
      const resp = await originalFetch(...args);
      if (!resp.ok) send('fetch failed: ' + resp.status + ' ' + url);
      return resp;
    } catch (err) {
      send('fetch error: ' + url + ' ' + String(err));
      throw err;
    }
  };
})();
"#
);

/// Runs before page JavaScript. It forces WebGL drawing-buffer preservation,
/// waits for a real rendered canvas, then follows the host-provided schedule.
const TEST_RUNTIME_SCRIPT: &str = r#"
(() => {
  const originalGetContext = HTMLCanvasElement.prototype.getContext;
  HTMLCanvasElement.prototype.getContext = function(kind, attributes) {
    if (kind === 'webgl' || kind === 'webgl2' || kind === 'experimental-webgl') {
      attributes = Object.assign({}, attributes || {}, { preserveDrawingBuffer: true });
    }
    return originalGetContext.call(this, kind, attributes);
  };

  window.__fastled_test = window.__fastled_test || { version: 1 };
  const testFetch = (url, options = {}) => fetch(url, {
    ...options,
    headers: {
      ...(options.headers || {}),
      'Authorization': 'Bearer ' + window.__fastled_test_token
    }
  });
  const hostSleep = async (ms) => {
    if (ms <= 0) return;
    const response = await testFetch('/test-sleep?ms=' + encodeURIComponent(ms), { method: 'POST' });
    if (!response.ok) throw new Error('test sleep failed: ' + response.status);
  };
  const postDone = async (code) => {
    const pending = window.__fastled_test_pending_logs;
    if (pending) await Promise.allSettled(Array.from(pending));
    let lastError = new Error('test completion request failed');
    for (let attempt = 0; attempt < 2; attempt += 1) {
      try {
        const response = await testFetch('/test-done', { method: 'POST', body: String(code) });
        if (response.ok) return;
        lastError = new Error('test completion request failed: ' + response.status);
      } catch (error) {
        lastError = error instanceof Error ? error : new Error(String(error));
      }
    }
    window.close();
    throw lastError;
  };
  const workerFrameDataUrl = async () => {
    const manager = window.fastLEDWorkerManager;
    if (!manager || !manager.worker) return null;
    if (!manager.isWorkerActive) throw new Error('FastLED render worker is not ready');
    let bitmap = null;
    let resolveFrame;
    let rejectFrame;
    const frame = new Promise((resolve, reject) => {
      resolveFrame = resolve;
      rejectFrame = reject;
    });
    const timeout = setTimeout(() => rejectFrame(new Error('worker screenshot frame timed out')), 3000);
    const onMessage = (event) => {
      if (event.data && event.data.type === 'frame_update' && event.data.payload?.bitmap) {
        resolveFrame(event.data.payload);
      }
    };
    manager.worker.addEventListener('message', onMessage);
    try {
      const response = await manager.sendMessageWithResponse({
        type: 'start_recording',
        payload: { fps: 60, settings: {} }
      });
      if (!response || !response.success) throw new Error('worker screenshot capture did not start');
      const payload = await frame;
      bitmap = payload.bitmap;
      const mirror = document.createElement('canvas');
      mirror.width = payload.width;
      mirror.height = payload.height;
      const context = mirror.getContext('2d');
      if (!context) throw new Error('2D screenshot context unavailable');
      context.drawImage(bitmap, 0, 0);
      return mirror.toDataURL('image/png');
    } finally {
      clearTimeout(timeout);
      manager.worker.removeEventListener('message', onMessage);
      if (bitmap && typeof bitmap.close === 'function') bitmap.close();
      try {
        await manager.sendMessageWithResponse({ type: 'stop_recording', payload: {} });
      } catch (_) {}
    }
  };
  const compositedFrameDataUrl = async (canvas) => {
    if (typeof canvas.captureStream !== 'function') return null;
    const stream = canvas.captureStream(0);
    const track = stream.getVideoTracks()[0];
    if (!track) return null;
    let bitmap = null;
    let video = null;
    try {
      if (typeof ImageCapture !== 'undefined') {
        if (typeof track.requestFrame === 'function') track.requestFrame();
        bitmap = await new ImageCapture(track).grabFrame();
      } else {
        video = document.createElement('video');
        video.muted = true;
        video.playsInline = true;
        video.style.cssText = 'position:fixed;width:1px;height:1px;opacity:0;pointer-events:none';
        video.srcObject = stream;
        document.body.appendChild(video);
        const frameReady = new Promise((resolve, reject) => {
          const timeout = setTimeout(() => reject(new Error('composited screenshot frame timed out')), 3000);
          const done = () => { clearTimeout(timeout); resolve(); };
          if (typeof video.requestVideoFrameCallback === 'function') {
            video.requestVideoFrameCallback(done);
          } else {
            video.addEventListener('loadeddata', done, { once: true });
          }
        });
        await video.play();
        if (typeof track.requestFrame === 'function') track.requestFrame();
        await frameReady;
        bitmap = video;
      }
      const mirror = document.createElement('canvas');
      mirror.width = bitmap.width || bitmap.videoWidth || canvas.width;
      mirror.height = bitmap.height || bitmap.videoHeight || canvas.height;
      const context = mirror.getContext('2d');
      if (!context) throw new Error('2D screenshot context unavailable');
      context.drawImage(bitmap, 0, 0);
      return mirror.toDataURL('image/png');
    } finally {
      if (bitmap && bitmap !== video && typeof bitmap.close === 'function') bitmap.close();
      if (video) video.remove();
      stream.getTracks().forEach((item) => item.stop());
    }
  };
  const webglFrameBlob = async () => {
    const manager = window.fastLEDWorkerManager;
    if (!manager || !manager.worker || !manager.isWorkerActive) return null;
    const id = 'capture-' + Date.now() + '-' + Math.random();
    let resolveCapture;
    let rejectCapture;
    const response = new Promise((resolve, reject) => {
      resolveCapture = resolve;
      rejectCapture = reject;
    });
    const timeout = setTimeout(() => rejectCapture(new Error('WebGL screenshot timed out')), 3000);
    const onMessage = (event) => {
      if (event.data && event.data.type === 'fastled_test_capture_response' && event.data.id === id) {
        resolveCapture(event.data);
      }
    };
    manager.worker.addEventListener('message', onMessage);
    try {
      manager.worker.postMessage({ type: 'fastled_test_capture', id });
      const result = await response;
      if (result.error) throw new Error(result.error);
      console.log('[fastled-test] capture pixels=' + result.stats.width + 'x' + result.stats.height
        + ' nonBlack=' + result.stats.nonBlackPixels + ' varied=' + result.stats.varied);
      return new Blob([result.bytes], { type: 'image/png' });
    } finally {
      clearTimeout(timeout);
      manager.worker.removeEventListener('message', onMessage);
    }
  };
  // Every capture strategy talks to the compositor, the GPU stack or the
  // worker, and any of them can stall instead of failing: on a runner with no
  // GPU, captureStream produces no frames and the worker has no OffscreenCanvas
  // to snapshot. A stalled strategy used to consume the whole
  // --test-timeout-secs with no output (#247), so each one is bounded and
  // announces itself in the viewer log.
  // The page console is the only other channel, and it goes quiet once the
  // harness takes over, so trace progress straight to the server (#247).
  const trace = (message) => {
    try {
      return testFetch('/viewer-log', { method: 'POST', body: '[fastled-test] ' + message });
    } catch (error) {
      return Promise.resolve();
    }
  };
  const CAPTURE_STAGE_TIMEOUT_MS = 15000;
  const captureStage = async (stage, run) => {
    await trace('capture stage ' + stage);
    let timer;
    try {
      const result = await Promise.race([
        run(),
        new Promise((_, reject) => {
          timer = setTimeout(
            () => reject(new Error('capture stage ' + stage + ' timed out')),
            CAPTURE_STAGE_TIMEOUT_MS
          );
        })
      ]);
      await trace('capture stage ' + stage + (result ? ' produced a frame' : ' produced nothing'));
      return result;
    } catch (error) {
      await trace('capture stage ' + stage + ' failed: ' + error);
      return null;
    } finally {
      clearTimeout(timer);
    }
  };
  const capture = async (canvas, name) => {
    // Without WebGL2 on OffscreenCanvas (WebKitGTK) the page canvas draws the
    // frames itself, and preserveDrawingBuffer above keeps them readable.
    const mainThread = !!(window.fastLEDWorkerManager && window.fastLEDWorkerManager.renderOnMainThread);
    await trace('capture ' + name + ' mainThread=' + mainThread);
    let blob = null;
    if (mainThread) {
      const dataUrl = await captureStage('page-canvas', async () => canvas.toDataURL('image/png'));
      if (!dataUrl) throw new Error('the page canvas produced no frame');
      blob = await (await fetch(dataUrl)).blob();
    } else {
      blob = await captureStage('worker-webgl', () => webglFrameBlob());
    }
    if (!blob) {
      const dataUrl = await captureStage('composited', () => compositedFrameDataUrl(canvas))
        || await captureStage('worker-bitmap', () => workerFrameDataUrl())
        || await captureStage('page-canvas', async () => canvas.toDataURL('image/png'));
      if (!dataUrl) throw new Error('every capture strategy failed for ' + name);
      blob = await (await fetch(dataUrl)).blob();
    }
    const response = await testFetch('/viewer-screenshot?name=' + encodeURIComponent(name), {
      method: 'POST',
      headers: { 'Content-Type': 'application/octet-stream' },
      body: blob
    });
    if (!response.ok) throw new Error('screenshot upload failed: ' + response.status);
  };

  let finding = false;
  let frameSeen = false;
  let frameListenerInstalled = false;
  const findCanvas = () => {
    if (finding) return;
    finding = true;
    const tryFind = () => {
      const canvas = document.getElementById('myCanvas') || document.querySelector('canvas');
      const manager = window.fastLEDWorkerManager;
      if (!frameListenerInstalled && window.fastLEDEvents) {
        frameListenerInstalled = true;
        window.fastLEDEvents.on('frame:rendered', () => { frameSeen = true; });
      }
      if (!canvas || !manager || !manager.isWorkerActive || !frameSeen) {
        setTimeout(tryFind, 50);
        return;
      }
      requestAnimationFrame(() => requestAnimationFrame(async () => {
        try {
          const ready = await testFetch('/test-ready', { method: 'POST' });
          if (!ready.ok) throw new Error('ready signal failed: ' + ready.status);
          await trace('ready acknowledged');
          const response = await testFetch('/test-config');
          if (!response.ok) throw new Error('test config failed: ' + response.status);
          const config = await response.json();
          await trace('config screenshots=' + JSON.stringify(config.screenshotNames)
            + ' waitMs=' + config.waitMs + ' intervalMs=' + config.intervalMs);
          const firstCaptureAt = performance.now() + config.waitMs;
          const maxInFlightCaptures = 2;
          const inFlightCaptures = new Set();
          const captureResults = [];
          let firstCaptureFailure = null;
          let signalCaptureFailure;
          const captureFailureSignal = new Promise((resolve) => { signalCaptureFailure = resolve; });
          for (let index = 0; index < config.screenshotNames.length; index += 1) {
            const deadline = firstCaptureAt + index * config.intervalMs;
            const scheduledWait = hostSleep(Math.max(0, deadline - performance.now())).then(
              () => null,
              (error) => error instanceof Error ? error : new Error(String(error))
            );
            await trace('waiting for capture ' + index);
            const waitFailure = await Promise.race([scheduledWait, captureFailureSignal]);
            await trace('wait for capture ' + index + ' finished');
            if (waitFailure && !firstCaptureFailure) firstCaptureFailure = waitFailure;
            if (firstCaptureFailure) break;
            if (inFlightCaptures.size >= maxInFlightCaptures) {
              await Promise.race(inFlightCaptures);
            }
            if (firstCaptureFailure) break;
            const task = capture(canvas, config.screenshotNames[index]).then(
              () => null,
              (error) => {
                const failure = error instanceof Error ? error : new Error(String(error));
                if (!firstCaptureFailure) {
                  firstCaptureFailure = failure;
                  signalCaptureFailure(failure);
                }
                return failure;
              }
            );
            inFlightCaptures.add(task);
            captureResults.push(task);
            void task.finally(() => inFlightCaptures.delete(task));
          }
          const failures = (await Promise.all(captureResults)).filter(Boolean);
          if (firstCaptureFailure) throw firstCaptureFailure;
          if (failures.length > 0) throw failures[0];
          await postDone(0);
        } catch (error) {
          console.error('[fastled-test] ' + (error && error.stack ? error.stack : String(error)));
          try { await postDone(1); } catch (_) {}
        }
      }));
    };
    tryFind();
  };
  document.addEventListener('DOMContentLoaded', findCanvas, { once: true });
  if (document.readyState !== 'loading') findCanvas();
})();
"#;

/// Intercepts `target="_blank"` external HTTPS links (e.g. Mapper -> ledmapper.com)
/// and forwards them to the FastLED server's `/open-external` endpoint so they
/// open in the user's default OS browser instead of triggering WebKit's popup
/// rejection (#305).
const EXTERNAL_LINK_SCRIPT: &str = r#"
(() => {
  window.__fastled_cli_host = true;
  document.addEventListener('click', (event) => {
    const target = event.target && event.target.closest ? event.target.closest('a[href]') : null;
    if (!target) return;
    const href = target.getAttribute('href') || '';
    if (!href.startsWith('https://')) return;
    event.preventDefault();
    fetch('/open-external', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        'Authorization': 'Bearer ' + sessionStorage.getItem('fastled.terminal.run')
      },
      body: JSON.stringify({ url: href })
    }).catch(() => {});
  }, true);
})();
"#;

// Product policy, not a kernel default. WebKitGTK/WKWebView must not receive
// this Windows-specific compensation. Native scale is not browser zoom/DPR.
const WINDOWS_ZOOM_SCRIPT: &str = r#"
(() => {
  const scale = kernalWindow.initialScaleFactor;
  if (scale > 1) {
    document.addEventListener('DOMContentLoaded', () => {
      document.body.style.zoom = String(0.92 / scale);
    }, { once: true });
  }
})();
"#;

fn bootstrap_source(test_runtime: bool, windows: bool) -> String {
    let mut source = String::new();
    if test_runtime {
        source.push_str(TEST_CAPABILITY_SCRIPT);
    }
    source.push_str(LOG_FORWARD_SCRIPT);
    source.push_str(EXTERNAL_LINK_SCRIPT);
    if test_runtime {
        source.push_str(TEST_RUNTIME_SCRIPT);
    }
    if windows {
        source.push_str(WINDOWS_ZOOM_SCRIPT);
    }
    source
}

struct ViewerExitRequest(ExternalWebviewClient);

impl Drop for ViewerExitRequest {
    fn drop(&mut self) {
        if let Err(error) = self.0.request_exit() {
            eprintln!("fastled: viewer shutdown request failed: {error}");
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_window {
    use std::ffi::{c_char, c_int, c_uchar, c_uint, c_void, CStr};

    const FASTLED_ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct GdkRectangle {
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
    }

    #[repr(C)]
    struct GList {
        data: *mut c_void,
        next: *mut GList,
        _prev: *mut GList,
    }

    #[repr(C)]
    struct GTypeInstance {
        g_class: *const GTypeClass,
    }

    #[repr(C)]
    struct GTypeClass {
        g_type: usize,
    }

    extern "C" {
        fn g_set_prgname(prgname: *const c_char);
        fn gdk_display_get_default() -> *mut c_void;
        fn gdk_display_get_primary_monitor(display: *mut c_void) -> *mut c_void;
        fn gdk_display_get_monitor(display: *mut c_void, monitor_num: c_int) -> *mut c_void;
        fn gdk_monitor_get_workarea(monitor: *mut c_void, workarea: *mut GdkRectangle);
        fn gdk_monitor_get_scale_factor(monitor: *mut c_void) -> c_int;
        fn gtk_settings_get_default() -> *mut c_void;
        fn g_object_get(object: *mut c_void, first_property_name: *const c_char, ...);
        fn g_object_set(object: *mut c_void, first_property_name: *const c_char, ...);
        fn g_type_name(g_type: usize) -> *const c_char;
        fn gdk_pixbuf_loader_new() -> *mut c_void;
        fn gdk_pixbuf_loader_write(
            loader: *mut c_void,
            buf: *const c_uchar,
            count: usize,
            err: *mut *mut c_void,
        ) -> c_int;
        fn gdk_pixbuf_loader_close(loader: *mut c_void, err: *mut *mut c_void) -> c_int;
        fn gdk_pixbuf_loader_get_pixbuf(loader: *mut c_void) -> *mut c_void;
        fn gtk_window_set_default_icon(icon: *mut c_void);
        fn g_object_unref(object: *mut c_void);
        fn g_error_free(error: *mut c_void);
        fn gtk_window_list_toplevels() -> *mut GList;
        fn gtk_window_present(window: *mut c_void);
        fn g_list_free(list: *mut GList);
        fn g_timeout_add(
            interval_ms: c_uint,
            function: unsafe extern "C" fn(*mut c_void) -> c_int,
            data: *mut c_void,
        ) -> c_uint;
    }

    /// Set a consistent GTK/Wayland app_id (`io.fastled.viewer`) before GTK
    /// initializes so compositors match window rules, taskbar grouping, and
    /// WM_CLASS reliably (#303).
    pub(super) fn set_program_app_id() {
        unsafe {
            g_set_prgname(c"io.fastled.viewer".as_ptr());
        }
    }

    /// Install the embedded FastLED icon in-memory as the GTK default window
    /// icon (no temporary file needed) and prefer dark GTK theme (#303).
    pub(super) fn install_default_icon() {
        unsafe {
            let settings = gtk_settings_get_default();
            if !settings.is_null() {
                g_object_set(
                    settings,
                    c"gtk-application-prefer-dark-theme".as_ptr(),
                    1 as c_int,
                    std::ptr::null::<c_void>(),
                );
            }
            let loader = gdk_pixbuf_loader_new();
            if loader.is_null() {
                return;
            }
            let mut err: *mut c_void = std::ptr::null_mut();
            let wrote = gdk_pixbuf_loader_write(
                loader,
                FASTLED_ICON_PNG.as_ptr(),
                FASTLED_ICON_PNG.len(),
                &mut err,
            );
            if !err.is_null() {
                g_error_free(err);
                err = std::ptr::null_mut();
            }
            let closed = gdk_pixbuf_loader_close(loader, &mut err);
            if !err.is_null() {
                g_error_free(err);
            }
            if wrote != 0 && closed != 0 {
                let pixbuf = gdk_pixbuf_loader_get_pixbuf(loader);
                if !pixbuf.is_null() {
                    gtk_window_set_default_icon(pixbuf);
                }
            }
            g_object_unref(loader);
        }
    }

    /// Compute the GTK default window dimensions in GTK's coordinate space:
    /// - Under XWayland (`GdkX11Display` + `scale_factor == 1` + fractional
    ///   `gtk-xft-dpi > 96*1024`), KWin scales X11 windows down by
    ///   `xft_dpi / 96`, shrinking 800x600 to 410x336 (#303). Scale requested
    ///   logical dimensions by `xft_scale` so the window lands at the intended
    ///   logical desktop size.
    /// - Clamp both Wayland and X11 windows to 92% of the primary monitor work
    ///   area so they never overflow smaller displays.
    pub(super) fn resolve_window_dimensions(requested_w: u32, requested_h: u32) -> (u32, u32) {
        unsafe {
            let display = gdk_display_get_default();
            if display.is_null() {
                return (requested_w, requested_h);
            }
            let display_type = {
                let inst = display as *const GTypeInstance;
                let g_class = (*inst).g_class;
                if g_class.is_null() {
                    ""
                } else {
                    let name_ptr = g_type_name((*g_class).g_type);
                    if name_ptr.is_null() {
                        ""
                    } else {
                        CStr::from_ptr(name_ptr).to_str().unwrap_or("")
                    }
                }
            };
            let mut monitor = gdk_display_get_primary_monitor(display);
            if monitor.is_null() {
                monitor = gdk_display_get_monitor(display, 0);
            }
            let mut work = GdkRectangle::default();
            let scale_factor = if !monitor.is_null() {
                gdk_monitor_get_workarea(monitor, &mut work);
                gdk_monitor_get_scale_factor(monitor).max(1)
            } else {
                1
            };

            let mut target_w = f64::from(requested_w);
            let mut target_h = f64::from(requested_h);

            if display_type == "GdkX11Display" && scale_factor == 1 {
                let settings = gtk_settings_get_default();
                if !settings.is_null() {
                    let mut xft_dpi: c_int = -1;
                    g_object_get(
                        settings,
                        c"gtk-xft-dpi".as_ptr(),
                        &mut xft_dpi as *mut c_int,
                        std::ptr::null::<c_void>(),
                    );
                    if xft_dpi > 96 * 1024 {
                        let xft_scale = (f64::from(xft_dpi) / (96.0 * 1024.0)).clamp(1.0, 3.0);
                        target_w *= xft_scale;
                        target_h *= xft_scale;
                    }
                }
            }

            if work.width > 0 && work.height > 0 {
                (
                    fit_dimension(target_w, 320.0, f64::from(work.width)),
                    fit_dimension(target_h, 240.0, f64::from(work.height)),
                )
            } else {
                (
                    fit_dimension(target_w, 320.0, f64::INFINITY),
                    fit_dimension(target_h, 240.0, f64::INFINITY),
                )
            }
        }
    }

    /// Cap a window dimension at 92% of the work area. The public minimum
    /// applies only where the work area has room for it.
    pub(super) fn fit_dimension(target: f64, minimum: f64, work_area: f64) -> u32 {
        target
            .min(work_area * 0.92)
            .max(minimum.min(work_area))
            .clamp(1.0, 16384.0)
            .round() as u32
    }

    unsafe extern "C" fn present_toplevel_windows(_data: *mut c_void) -> c_int {
        let list = gtk_window_list_toplevels();
        let mut cursor = list;
        while !cursor.is_null() {
            let win = (*cursor).data;
            if !win.is_null() {
                gtk_window_present(win);
            }
            cursor = (*cursor).next;
        }
        if !list.is_null() {
            g_list_free(list);
        }
        0 // G_SOURCE_REMOVE
    }

    /// Ask the compositor to activate and raise the viewer window after map (#303).
    pub(super) fn schedule_present() {
        unsafe {
            g_timeout_add(120, present_toplevel_windows, std::ptr::null_mut());
        }
    }
}

fn run_viewer(mut options: ViewerOptions) -> Result<(), String> {
    if let Ok(fragment) = std::env::var(fastled_cli::viewer::URL_FRAGMENT_ENV) {
        if !fragment.is_empty() {
            options.url = format!("{}#{fragment}", options.url);
        }
    }
    let bootstrap = WebviewPageBootstrap::new(&bootstrap_source(
        options.inject_test_runtime,
        cfg!(target_os = "windows"),
    ))
    .map_err(|error| error.to_string())?;
    // No runtime worker threads exist while the kernel prepares Linux graphics
    // environment and creates the main-thread host. Drive this one runtime on
    // the lifecycle thread only after host initialization has completed.
    let runtime = RuntimeBuilder::current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    #[cfg(target_os = "linux")]
    linux_window::set_program_app_id();

    let host = ExternalWebviewHost::new(runtime.handle()).map_err(|error| error.to_string())?;

    #[cfg(target_os = "linux")]
    let (resolved_w, resolved_h) = {
        linux_window::install_default_icon();
        linux_window::schedule_present();
        linux_window::resolve_window_dimensions(options.width, options.height)
    };
    #[cfg(not(target_os = "linux"))]
    let (resolved_w, resolved_h) = (options.width, options.height);

    let window = WebviewWindowOptions::new(&options.title, resolved_w, resolved_h)
        .map_err(|error| error.to_string())?;

    let client = host.client();
    let worker = std::thread::Builder::new()
        .name("fastled-viewer-lifecycle".into())
        .spawn(move || {
            let _exit = ViewerExitRequest(client.clone());
            runtime.run(async move {
                let permissions = WebviewPermissions::deny_all().allow_user_media();
                let webview = client
                    .open_webview_with_bootstrap(&options.url, window, permissions, bootstrap)
                    .await?;
                // Interactive windows have no arbitrary lifetime expiry. Do not
                // wait for exact load-URL equality: the test script strips its
                // capability fragment before the load callback can arrive.
                match webview.wait_for_terminal().await {
                    Err(WebviewError::WindowClosed) | Ok(()) => Ok(()),
                    Err(error) => Err(error),
                }
            })
        })
        .map_err(|error| error.to_string())?;
    let host_code = host.run();
    let outcome = worker
        .join()
        .map_err(|_| "viewer lifecycle thread panicked".to_owned())?;
    outcome.map_err(|error| error.to_string())?;
    if host_code != 0 {
        return Err(format!("viewer event loop exited with {host_code}"));
    }
    Ok(())
}

pub fn run(options: ViewerOptions) -> ExitCode {
    match run_viewer(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("fastled: viewer failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_preserves_product_order_and_platform_policy() {
        let test = bootstrap_source(true, false);
        assert!(test.starts_with(TEST_CAPABILITY_SCRIPT));
        assert_eq!(
            test,
            format!("{TEST_CAPABILITY_SCRIPT}{LOG_FORWARD_SCRIPT}{EXTERNAL_LINK_SCRIPT}{TEST_RUNTIME_SCRIPT}")
        );
        assert_eq!(
            bootstrap_source(false, false),
            format!("{LOG_FORWARD_SCRIPT}{EXTERNAL_LINK_SCRIPT}")
        );
        let windows = bootstrap_source(true, true);
        assert_eq!(windows, format!("{test}{WINDOWS_ZOOM_SCRIPT}"));
        assert!(WINDOWS_ZOOM_SCRIPT.contains("kernalWindow.initialScaleFactor"));
        assert!(WINDOWS_ZOOM_SCRIPT.contains("0.92 / scale"));
        assert!(!WINDOWS_ZOOM_SCRIPT.contains("devicePixelRatio"));
        assert!(EXTERNAL_LINK_SCRIPT.contains("/open-external"));
        assert!(EXTERNAL_LINK_SCRIPT.contains("sessionStorage.getItem('fastled.terminal.run')"));
        assert!(WebviewPageBootstrap::new(&windows).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn window_dimensions_stay_inside_the_work_area() {
        use linux_window::fit_dimension;
        // Roomy work area: the request wins.
        assert_eq!(fit_dimension(1280.0, 320.0, 1920.0), 1280);
        // Smaller work area: 92% of it.
        assert_eq!(fit_dimension(1280.0, 320.0, 600.0), 552);
        assert_eq!(fit_dimension(860.0, 240.0, 400.0), 368);
        // The minimum yields to a work area that is smaller still.
        assert_eq!(fit_dimension(1280.0, 320.0, 330.0), 320);
        assert_eq!(fit_dimension(1280.0, 320.0, 300.0), 300);
        // Unknown work area: only the public limits apply.
        assert_eq!(fit_dimension(100.0, 320.0, f64::INFINITY), 320);
        assert_eq!(fit_dimension(99999.0, 320.0, f64::INFINITY), 16384);
    }

    #[test]
    fn log_forward_script_targets_server_endpoint() {
        assert!(LOG_FORWARD_SCRIPT.contains("/viewer-log"));
        assert!(LOG_FORWARD_SCRIPT.contains("window.__fastled_test_token ||"));
        assert!(LOG_FORWARD_SCRIPT.contains("sessionStorage.getItem('fastled.terminal.run')"));
        // A test needs every line for `--test-exit-on-error`.
        assert!(LOG_FORWARD_SCRIPT
            .contains("window.__fastled_test_token ? line : line.slice(0, 21000)"));
        assert!(LOG_FORWARD_SCRIPT.contains("unhandledrejection"));
        assert!(LOG_FORWARD_SCRIPT.contains("window.addEventListener('error'"));
    }

    #[test]
    fn test_runtime_patches_webgl_before_capturing() {
        assert!(TEST_RUNTIME_SCRIPT.contains("preserveDrawingBuffer: true"));
        assert!(TEST_RUNTIME_SCRIPT.contains("fastLEDWorkerManager.renderOnMainThread"));
        assert!(TEST_RUNTIME_SCRIPT.contains("canvas.toDataURL('image/png')"));
        assert!(TEST_RUNTIME_SCRIPT.contains("trace('capture stage ' + stage)"));
        assert!(TEST_RUNTIME_SCRIPT.contains("CAPTURE_STAGE_TIMEOUT_MS = 15000"));
        assert!(TEST_RUNTIME_SCRIPT.contains("the page canvas produced no frame"));
        assert!(TEST_RUNTIME_SCRIPT.contains("trace('ready acknowledged')"));
        assert!(TEST_RUNTIME_SCRIPT.contains("testFetch('/viewer-log'"));
        assert!(TEST_RUNTIME_SCRIPT.contains("type: 'start_recording'"));
        assert!(TEST_RUNTIME_SCRIPT.contains("canvas.captureStream(0)"));
        assert!(TEST_RUNTIME_SCRIPT.contains("new ImageCapture(track).grabFrame()"));
        assert!(TEST_RUNTIME_SCRIPT.contains("type === 'frame_update'"));
        assert!(TEST_RUNTIME_SCRIPT.contains("document.getElementById('myCanvas')"));
        assert!(TEST_RUNTIME_SCRIPT.contains("manager.isWorkerActive"));
        assert!(TEST_RUNTIME_SCRIPT.contains("frame:rendered"));
        assert!(TEST_RUNTIME_SCRIPT.contains("requestAnimationFrame(() => requestAnimationFrame"));
        assert!(TEST_RUNTIME_SCRIPT.contains("/test-ready"));
        assert!(TEST_RUNTIME_SCRIPT.contains("/viewer-screenshot?name="));
        assert!(TEST_RUNTIME_SCRIPT.contains("firstCaptureAt + index * config.intervalMs"));
        assert!(TEST_CAPABILITY_SCRIPT.contains("fastled-test-token"));
        assert!(TEST_CAPABILITY_SCRIPT.contains("history.replaceState"));
        assert!(TEST_RUNTIME_SCRIPT.contains("testFetch('/test-sleep?ms='"));
        assert!(TEST_RUNTIME_SCRIPT.contains("'Authorization': 'Bearer '"));
        assert!(TEST_RUNTIME_SCRIPT.contains("maxInFlightCaptures = 2"));
        assert!(TEST_RUNTIME_SCRIPT.contains("Promise.race([scheduledWait, captureFailureSignal])"));
        assert!(TEST_RUNTIME_SCRIPT.contains("await Promise.all(captureResults)"));
        assert!(TEST_RUNTIME_SCRIPT.contains("/test-done"));
    }
}
