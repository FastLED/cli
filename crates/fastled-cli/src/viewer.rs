//! Tauri viewer launch utilities.
//!
//! The viewer is hosted by this same `fastled` executable. The normal CLI
//! process self-spawns with a hidden `--internal-viewer` flag so packaging only
//! needs one binary while the Tauri event loop still runs in its own process.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use crate::error_compat::{Context, Result};
use kernal_api::platform::process::{
    spawn_sync, SpawnStdio, SpawnedChild, StdioSource, SyncEnvironment,
};

// ---------------------------------------------------------------------------
// Binary names (platform-aware)
// ---------------------------------------------------------------------------

#[cfg(windows)]
const FASTLED_EXE_NAMES: &[&str] = &["fastled.exe"];
#[cfg(not(windows))]
const FASTLED_EXE_NAMES: &[&str] = &["fastled"];

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Search for the FastLED CLI binary that can host the Tauri viewer.
///
/// Search order:
/// 1. The currently running executable, when it is already `fastled`.
/// 2. Same directory as the currently running executable.
/// 3. `target/debug/` and `target/release/` relative to the workspace root
///    (detected via the executable path heuristic or `CARGO_MANIFEST_DIR`).
/// 4. `target/<arch-triple>/{debug,release}/` for cross-compiled builds.
/// 5. `PATH` lookup via [`Command::new`].
///
/// Returns `None` if the binary cannot be found.
pub fn find_tauri_viewer() -> Option<PathBuf> {
    // 1. The current process is already the CLI binary in normal CLI use.
    if let Ok(exe) = std::env::current_exe() {
        if is_fastled_binary(&exe) {
            return Some(exe);
        }

        // 2. Sibling of the running executable. This covers wheel installs
        // where Python lives next to the bundled native fastled binary.
        if let Some(dir) = exe.parent() {
            for name in FASTLED_EXE_NAMES {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    // 3. Walk up to find a Cargo workspace root, then check `target/debug`
    // and `target/release`.
    if let Some(workspace_root) = find_workspace_root() {
        for profile in &["debug", "release"] {
            for name in FASTLED_EXE_NAMES {
                let candidate = workspace_root.join("target").join(profile).join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        // 4. Scan `target/<arch-triple>/{debug,release}/` for cross-compiled
        // artifacts (e.g. `target/x86_64-pc-windows-msvc/release/`).
        let target_dir = workspace_root.join("target");
        if let Some(candidate) = find_viewer_in_arch_dirs(&target_dir) {
            return Some(candidate);
        }
    }

    // 5. Fall back to PATH lookup.
    for name in FASTLED_EXE_NAMES {
        if is_on_path(name) {
            // Return just the bare name so the OS resolves it through PATH.
            return Some(PathBuf::from(name));
        }
    }

    None
}

/// Scan `<target_dir>/<arch-triple>/{debug,release}/` for the FastLED binary.
/// Skips dotfiles and non-directory entries.
fn find_viewer_in_arch_dirs(target_dir: &std::path::Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(target_dir).ok()?;
    for entry in entries.flatten() {
        let arch_dir = entry.path();
        if !arch_dir.is_dir() {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        for profile in &["debug", "release"] {
            for name in FASTLED_EXE_NAMES {
                let candidate = arch_dir.join(profile).join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Return `true` when a FastLED binary that can host the viewer can be found.
#[inline]
pub fn viewer_available() -> bool {
    find_tauri_viewer().is_some()
}

// ---------------------------------------------------------------------------
// Launch
// ---------------------------------------------------------------------------

/// Options for launching the self-hosted Tauri viewer child process.
#[derive(Clone, Copy, Debug, Default)]
pub struct ViewerLaunchOptions {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub inject_test_runtime: bool,
}

const MAX_STDERR_LINES: usize = 64;

/// Hands the viewer its [`LinkPermit`] token. Not an argument: other users of
/// this computer can read those.
pub const LINK_TOKEN_ENV: &str = "FASTLED_VIEWER_LINK_TOKEN";

static LINK_TOKEN: Mutex<Option<String>> = Mutex::new(None);

/// Lets the holder of one token open links in the user's browser, for as long
/// as this value exists. The running viewer owns it.
pub(crate) struct LinkPermit(());

impl LinkPermit {
    pub(crate) fn grant(token: String) -> Self {
        *LINK_TOKEN.lock().expect("link token mutex poisoned") = Some(token);
        Self(())
    }

    pub(crate) fn allows(token: &str) -> bool {
        LINK_TOKEN
            .lock()
            .expect("link token mutex poisoned")
            .as_deref()
            .is_some_and(|granted| crate::terminal::constant_time_eq(granted, token))
    }
}

impl Drop for LinkPermit {
    fn drop(&mut self) {
        if let Ok(mut token) = LINK_TOKEN.lock() {
            *token = None;
        }
    }
}

/// The kernel owns native containment and process-handle lifetimes.
pub struct ViewerProcess {
    child: SpawnedChild,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    exited: bool,
    stderr_reported: bool,
    link_permit: Option<LinkPermit>,
}

impl ViewerProcess {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Return recent stderr lines captured from the viewer subprocess (#304).
    pub fn captured_stderr(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|buf| buf.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Let the collector read what the viewer wrote last. A WebKit helper that
    /// outlives the viewer keeps the pipe open, so do not wait for its end.
    fn finish_stderr(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        if let Some(handle) = self.stderr_thread.take() {
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    /// Probe liveness without blocking. Observation errors stop the CLI rather
    /// than allowing it to serve indefinitely after the viewer disappears.
    /// Surfaces any captured viewer stderr if the viewer exits with a non-zero
    /// status so crashes and GTK/WebKit faults are never silently discarded.
    pub fn is_alive(&mut self) -> bool {
        if self.exited {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(code)) => {
                self.exited = true;
                self.link_permit = None;
                self.finish_stderr();
                if code != 0 && !self.stderr_reported {
                    self.stderr_reported = true;
                    eprintln!("fastled: viewer exited with code {code}");
                    for line in self.captured_stderr() {
                        eprintln!("[viewer-stderr] {line}");
                    }
                }
                false
            }
            Err(_) => {
                self.exited = true;
                self.link_permit = None;
                false
            }
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub(crate) enum StopSignal {
    /// SIGTERM, which a process may ignore.
    Ask = 15,
    /// SIGKILL, which it cannot.
    Force = 9,
}

/// Stop an unreaped child, or the process group it leads.
#[cfg(unix)]
pub(crate) fn stop_child(pid: u32, whole_group: bool, signal: StopSignal) {
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    if let Ok(pid) = std::ffi::c_int::try_from(pid) {
        if pid > 1 {
            // SAFETY: `kill` takes plain integers and has no memory effects.
            unsafe {
                kill(
                    if whole_group { -pid } else { pid },
                    signal as std::ffi::c_int,
                );
            }
        }
    }
}

impl Drop for ViewerProcess {
    fn drop(&mut self) {
        if self.exited {
            return;
        }
        // Ensure the entire viewer process group (including WebKit2GTK helper
        // processes such as WebKitWebProcess and WebKitNetworkProcess) is
        // terminated cleanly on shutdown (#304). Only signal when unreaped so
        // a recycled PID is never signalled.
        #[cfg(unix)]
        stop_child(self.child.id(), true, StopSignal::Ask);
        let _ = self.child.kill();
    }
}

fn spawn_stderr_collector(
    stderr: std::process::ChildStderr,
    buffer: Arc<Mutex<VecDeque<String>>>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("fastled-viewer-stderr".into())
        .spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(std::result::Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(mut guard) = buffer.lock() {
                    if guard.len() >= MAX_STDERR_LINES {
                        guard.pop_front();
                    }
                    guard.push_back(line);
                }
            }
        })
        .ok()
}

fn viewer_command(binary: &Path, url: &str, options: ViewerLaunchOptions) -> Command {
    let mut command = Command::new(binary);
    command.arg("--internal-viewer").arg(url);
    if let Some(width) = options.width {
        command.arg("--viewer-width").arg(width.to_string());
    }
    if let Some(height) = options.height {
        command.arg("--viewer-height").arg(height.to_string());
    }
    if options.inject_test_runtime {
        command.arg("--viewer-inject-test-runtime");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    // Preserve the former unlabelled process group's discovery policy.
    #[cfg(not(windows))]
    command.env_remove("RUNNING_PROCESS_ORIGINATOR");

    command
}

/// Spawn the Tauri viewer, pointing it at the FastLED HTTP server `url`.
///
/// The viewer is launched without inheriting or creating a terminal window, but
/// it remains contained by this process. Keep the returned [`ViewerProcess`]
/// alive while FastLED is serving; if FastLED exits or is killed, the
/// viewer/WebView2 process tree is torn down too.
///
/// Returns a process handle whose lifetime controls the viewer lifetime.
///
/// Fails loudly when `url` is not an http(s) URL. The viewer must always be
/// pointed at the embedded HTTP server (which serves the loading page and
/// reloads on build completion); pointing it at a directory or `fastled://`
/// path regresses to a dead "Not Found" page (issues #151/#160).
pub fn launch_tauri_viewer(url: &str) -> Result<ViewerProcess> {
    launch_tauri_viewer_with_launch_options(url, ViewerLaunchOptions::default(), None)
}

/// Launch the viewer of a normal session, which may open links in the browser.
pub async fn launch_tauri_viewer_sized(
    url: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<ViewerProcess> {
    let link_token = crate::terminal::mint_token()
        .await
        .context("create viewer link token")?;
    launch_tauri_viewer_with_launch_options(
        url,
        ViewerLaunchOptions {
            width,
            height,
            inject_test_runtime: false,
        },
        Some(link_token),
    )
}

pub(crate) fn launch_tauri_test_viewer(
    url: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<ViewerProcess> {
    launch_tauri_viewer_with_launch_options(
        url,
        ViewerLaunchOptions {
            width,
            height,
            inject_test_runtime: true,
        },
        None,
    )
}

fn launch_tauri_viewer_with_launch_options(
    url: &str,
    options: ViewerLaunchOptions,
    link_token: Option<String>,
) -> Result<ViewerProcess> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        crate::error_compat::bail!(
            "viewer must be launched with an http(s) URL pointing at the FastLED server, got: {url}"
        );
    }

    let binary =
        find_tauri_viewer().context("fastled binary not found; cannot launch Tauri viewer")?;

    let mut command = viewer_command(&binary, url, options);
    command.env(LINK_TOKEN_ENV, link_token.as_deref().unwrap_or_default());
    let link_permit = link_token.map(LinkPermit::grant);
    let stdio = SpawnStdio {
        stdin: StdioSource::Null,
        stdout: StdioSource::Null,
        stderr: StdioSource::Pipe,
        show_console: false,
        ..SpawnStdio::default()
    };
    let mut child = spawn_sync(&mut command, stdio, SyncEnvironment::Inherit)
        .with_context(|| format!("failed to spawn FastLED viewer from '{}'", binary.display()))?;
    let stderr_lines = Arc::new(Mutex::new(VecDeque::new()));
    let stderr_thread = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, Arc::clone(&stderr_lines)));
    Ok(ViewerProcess {
        child,
        stderr_lines,
        stderr_thread,
        exited: false,
        stderr_reported: false,
        link_permit,
    })
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Walk up the filesystem from the current executable or `CARGO_MANIFEST_DIR`
/// until a directory containing a `Cargo.toml` file is found. This is a
/// heuristic to locate the workspace root during development; it gracefully
/// returns `None` in production installs where there is no `Cargo.toml`.
fn find_workspace_root() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            if let Some(root) = find_workspace_root_from(parent) {
                return Some(root);
            }
        }
    }

    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        if let Some(root) = find_workspace_root_from(Path::new(manifest_dir)) {
            return Some(root);
        }
    }

    None
}

fn find_workspace_root_from(start: &Path) -> Option<PathBuf> {
    let mut dir = start.to_path_buf();

    for _ in 0..10 {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir.clone());
        }
        match dir.parent() {
            Some(p) => dir = p.to_path_buf(),
            None => break,
        }
    }
    None
}

/// Check whether `name` resolves on PATH by attempting a no-op invocation.
fn is_on_path(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn is_fastled_binary(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };

    FASTLED_EXE_NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::fs;

    #[test]
    fn test_viewer_available_does_not_panic() {
        // We don't assert a specific value; the binary may or may not be
        // present in CI. We only verify no panic occurs.
        let _ = viewer_available();
    }

    #[test]
    fn test_find_tauri_viewer_returns_option() {
        // Same as above: just confirm the function runs without panicking.
        let result = find_tauri_viewer();
        if let Some(p) = result {
            assert!(p.file_name().is_some(), "expected a non-empty path");
        }
    }

    #[test]
    fn test_find_workspace_root_does_not_panic() {
        let _ = find_workspace_root();
    }

    #[test]
    fn test_find_viewer_in_arch_dirs_finds_binary() {
        // Set up a fake target tree:
        //   <tmp>/target/x86_64-pc-windows-msvc/release/fastled[.exe]
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let target = tmp.path().join("target");
        let arch_dir = target.join("x86_64-pc-windows-msvc").join("release");
        fs::create_dir_all(&arch_dir).expect("mkdir arch_dir");
        let viewer_path = arch_dir.join(FASTLED_EXE_NAMES[0]);
        fs::write(&viewer_path, b"fake binary").expect("write fake viewer");

        let found = find_viewer_in_arch_dirs(&target).expect("expected to find viewer");
        assert_eq!(found, viewer_path);
    }

    #[test]
    fn test_find_viewer_in_arch_dirs_skips_dotfiles() {
        // A hidden `.cache` dir should not be scanned.
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let target = tmp.path().join("target");
        let hidden = target.join(".cache").join("debug");
        fs::create_dir_all(&hidden).expect("mkdir hidden");
        fs::write(hidden.join(FASTLED_EXE_NAMES[0]), b"fake").expect("write fake");

        assert!(find_viewer_in_arch_dirs(&target).is_none());
    }

    #[test]
    fn test_find_viewer_in_arch_dirs_returns_none_for_empty_tree() {
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let target = tmp.path().join("target");
        fs::create_dir_all(&target).expect("mkdir target");
        assert!(find_viewer_in_arch_dirs(&target).is_none());
    }

    #[test]
    fn test_find_viewer_in_arch_dirs_missing_target() {
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let missing = tmp.path().join("does-not-exist");
        assert!(find_viewer_in_arch_dirs(&missing).is_none());
    }

    #[test]
    fn test_viewer_command_uses_internal_viewer_flag() {
        let command = viewer_command(
            Path::new(FASTLED_EXE_NAMES[0]),
            "http://127.0.0.1:8089",
            ViewerLaunchOptions::default(),
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(args, vec!["--internal-viewer", "http://127.0.0.1:8089"]);
    }

    #[test]
    fn test_viewer_command_forwards_dimensions_and_test_runtime() {
        let command = viewer_command(
            Path::new(FASTLED_EXE_NAMES[0]),
            "http://127.0.0.1:8089",
            ViewerLaunchOptions {
                width: Some(1440),
                height: Some(900),
                inject_test_runtime: true,
            },
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            vec![
                "--internal-viewer",
                "http://127.0.0.1:8089",
                "--viewer-width",
                "1440",
                "--viewer-height",
                "900",
                "--viewer-inject-test-runtime"
            ]
        );
    }

    #[test]
    fn test_launch_tauri_viewer_rejects_directory_path() {
        // Regression gate for #151/#160: the viewer must never be pointed at
        // a filesystem path; it must load the FastLED HTTP server URL.
        match launch_tauri_viewer("examples/TwinkleFox/fastled_js") {
            Ok(_) => panic!("directory path must be rejected"),
            Err(err) => assert!(err.to_string().contains("http(s) URL"), "got: {err}"),
        }
    }

    #[test]
    fn test_launch_tauri_viewer_rejects_fastled_protocol() {
        match launch_tauri_viewer("fastled://localhost/index.html") {
            Ok(_) => panic!("fastled:// protocol must be rejected"),
            Err(err) => assert!(err.to_string().contains("http(s) URL"), "got: {err}"),
        }
    }

    #[test]
    fn test_viewer_process_is_alive_alive_to_dead() {
        #[cfg(not(windows))]
        let mut command = Command::new("sleep");
        #[cfg(not(windows))]
        command.arg("30");
        #[cfg(windows)]
        let mut command = Command::new("ping");
        #[cfg(windows)]
        command.args(["-n", "30", "127.0.0.1"]);
        let stdio = SpawnStdio {
            stdin: StdioSource::Null,
            stdout: StdioSource::Null,
            stderr: StdioSource::Null,
            ..SpawnStdio::default()
        };
        let child =
            spawn_sync(&mut command, stdio, SyncEnvironment::Inherit).expect("spawn viewer child");
        let mut viewer = ViewerProcess {
            child,
            stderr_lines: Arc::new(Mutex::new(VecDeque::new())),
            stderr_thread: None,
            exited: false,
            stderr_reported: false,
            link_permit: None,
        };

        assert!(
            viewer.is_alive(),
            "expected freshly spawned process to be alive"
        );

        viewer.child.kill().expect("kill sleep");

        // The kill is asynchronous from the probe's perspective; poll briefly.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while viewer.is_alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "expected killed process to be observed dead within 5s"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// A helper that outlives the viewer keeps its stderr open.
    #[cfg(unix)]
    #[test]
    fn viewer_exit_is_seen_while_a_helper_holds_its_stderr() {
        let mut command = Command::new("sh");
        command.args(["-c", "echo it broke >&2; sleep 8 & exit 3"]);
        let stdio = SpawnStdio {
            stdin: StdioSource::Null,
            stdout: StdioSource::Null,
            stderr: StdioSource::Pipe,
            ..SpawnStdio::default()
        };
        let mut child =
            spawn_sync(&mut command, stdio, SyncEnvironment::Inherit).expect("spawn viewer child");
        let stderr_lines = Arc::new(Mutex::new(VecDeque::new()));
        let stderr = child.stderr.take().expect("piped stderr");
        let stderr_thread = spawn_stderr_collector(stderr, Arc::clone(&stderr_lines));
        let mut viewer = ViewerProcess {
            child,
            stderr_lines,
            stderr_thread,
            exited: false,
            stderr_reported: false,
            link_permit: None,
        };

        let started = std::time::Instant::now();
        while viewer.is_alive() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(viewer.captured_stderr(), ["it broke"]);
    }
}
