# Interactive terminal

Open **Terminal** to use your shell, including `clud ...`. Its initial directory
is the directory you named on the command line: the sketch directory for
`fastled <sketch>`, and the served directory for `fastled --serve-dir <dir>`.
Running `fastled` from inside the sketch therefore changes nothing, and running
it from elsewhere no longer starts the shell somewhere unrelated. A relative
directory argument is resolved against the launch directory, which is what a
relative path means on the command line. The CLI loopback server owns the PTY.
The shipped Tauri
viewer and browsers use the same server and transport. Static output hosted
elsewhere cannot open a shell. In a browser, open the whole
`http://127.0.0.1:PORT/#fastled-terminal=...` link that FastLED prints. The part
after `#` is a random token for this run, and the terminal needs it; without it
the page still shows the sketch. Treat the link like a password: anyone on this
computer who has it can use your shell until FastLED exits. The page moves the
token to the tab's `sessionStorage`, so reloading works and the address bar no
longer shows it. A new tab needs the link again. Hostname aliases are rejected.

**Close** hides the terminal while its session continues. Reopening preserves
the session and bounded 5,000-line scrollback. **Copy** copies selected text or
the buffer. Escape and Ctrl+C belong to shell applications. After shell exit or
disconnection, **Restart** starts a new shell in that same sketch directory.
Reloading or closing the page disconnects its shell. An unconfigured shell is
gone at that point; a configured agent session survives and is rejoined through
its reattach token (see below). The dialog fits desktop/mobile viewports and forwards resizing.

Sketch stdout and console log/warn stay in the existing canvas-click output
popup. They never enter the shell stream: mixing logs with a full-screen agent
application would corrupt its display. Console errors remain native.

## Shell environment

Unix launches `$SHELL -l -i`, falling back to `/bin/sh` when SHELL is unset or
empty. An invalid configured shell fails visibly. It inherits the launch
environment and reads login/interactive startup files. FastLED sets
`TERM=xterm-256color` and supplements PATH with `~/.local/bin` (uv tool's normal
entrypoint directory) and standard system directories. Existing
`~/.nix-profile/bin` and `/run/current-system/sw/bin` are also included: NixOS
does not put its tools in `/usr/bin`, and inherited profile guards can prevent
login files from restoring PATH after a desktop launcher strips it. Windows
uses COMSPEC (or cmd.exe), native ConPTY, and inherited PATH plus `~/.local/bin`.

The server constructs this environment independently of the viewer's desktop
launch. User startup files retain control and can override PATH or change cwd;
FastLED does not rewrite them. Custom PATH configuration should retain
`~/.local/bin`. Missing `clud` remains a normal shell error; no tool is installed
automatically. Production code never embeds the motivating user's home path.

## Agent sessions (#254)

`--terminal-cmd "<command>"` (or `FASTLED_TERMINAL_CMD`) runs that command in
the terminal instead of an interactive shell, which is how an agent is launched:

```sh
fastled <sketch> --terminal-cmd "clud --dangerously-skip-permissions"
```

The string becomes argv directly: quotes group arguments, and nothing else is
interpreted — no shell, no expansion, no operators. The command inherits the
same environment and launch directory the shell would have received. `--serve`,
`--serve-dir` and `--internal-serve-dir-headless` all honour it, because the
configuration is resolved once at startup.

**The page never chooses the command.** `GET /terminal/ws` still accepts no
command, cwd or environment. A client may only present the run token and a
reattach token, and the server minted both.

### Session survival and reattach

A configured session keeps running when its client disappears, so a page reload
does not kill an agent mid-task:

- On every attach the server sends `{"session":"<id>","reattach":"<token>"}`.
  The page keeps the token in `sessionStorage` and reconnects with
  `?reattach=<token>`, which replays the recent scrollback and rejoins the same
  process, with its shell state intact.
- Tokens are 256-bit, single-use, and compared in constant time. A spent,
  unknown or expired token does not attach; the client gets a fresh session
  instead.
- A detached session lives for `--terminal-keep-alive-secs`
  (`FASTLED_TERMINAL_KEEP_ALIVE_SECS`), 120 s by default. After that a sweeper
  ends it, so an abandoned agent cannot linger indefinitely.
- **Restart** is the deliberate "new session" control: it discards the token.
- A detached session keeps its terminal slot, because it is still running. Four
  simultaneous sessions remains the limit.

**Survival is opt-in.** Without a configured command the terminal keeps the
#240 lifecycle exactly: a disconnect ends the session and returns its slot at
once, which is the property #256's regression test measures. `--terminal-keep-alive-secs 0`
turns survival off for a configured command too.

### Renderer throughput (#254 phase 3)

Measured before proposing any renderer change, with the shipped DOM renderer and
`FASTLED_TERMINAL_MEASURE=1 pytest tests/frontend/test_terminal.py -k measurement`:
404,000 bytes of line-oriented output rendered in 0.31 s (about 1.26 MiB/s) on
Chromium and 0.31 s (about 1.28 MiB/s) on WebKit, with a worst frame interval of
29 ms and 59 ms respectively. That is comfortably above agent output rates, so
the renderer stays DOM-only and phase 3 closes with no code change. WebGL is not
added: it mangles box-drawing glyphs on WebKit, which would be a Safari
regression.

## Who can read what

Every route refuses requests that a browser sends for another website, and
requests whose Host is not `127.0.0.1` or `localhost`. The server sends no CORS
headers. The terminal, `/viewer-log`, `/dwarfsource`, `/debug/source-roots` and
`/open-external` also need the run token.

The page, the build output (`/build-stream`) and the files in
the sketch, FastLED and Emscripten source folders do not need the token: browsers and their developer
tools fetch those themselves. **Another user or program on the same computer can
therefore read them while FastLED runs.** Do not preview a private sketch on a
computer you share with people who must not see it.

## Transport and lifecycle

`GET /terminal/ws?token=...` requires this run's 256-bit token, compared in
constant time, before it looks at a session or starts a shell. The server never
puts the token in a response. The viewer process receives it through its
environment, because other users can read command lines. For the same reason, do
not pass the link to a command such as `xdg-open` on a shared computer.

It also requires Origin and Host to match the exact bound loopback HTTP address. Missing/null/foreign origins and hostname aliases are rejected. Each connection owns a PTY;
four simultaneous sessions are allowed. No command, cwd or environment is
accepted in the handshake.

Server text frames are `{"session":...,"reattach":...}` (a configured session's
reattach token), `{"exit":0}` or `{"error":"..."}`.

Client JSON messages:

- `{"type":"input","data":"pwd\r"}`: UTF-8 stdin.
- `{"type":"binary","data":[255]}`: xterm legacy binary input.
- `{"type":"resize","cols":100,"rows":30}`: resize, columns 2–500, rows 1–300.
- `{"type":"ack"}`: acknowledge an output chunk after xterm renders it.

Server binary frames preserve raw bytes, including split UTF-8. Text frames
report `{"exit":0}` or `{"error":"..."}`. Maximum message size is 64 KiB;
pastes are split at Unicode codepoint boundaries and paced through a bounded
client queue. Backend queues hold at most 32 items each, and at most 16 chunks
await rendering acknowledgements. Protocol errors or full input queues disconnect
instead of dropping keystrokes. PTY reads and writes use dedicated threads.

Client input reaches the PTY through bounded writes: each attempt waits at most
50 ms for room in the terminal's input queue, and the worker checks for a
disconnected client between attempts. A foreground program that stops reading
stdin therefore holds its session only while its client is connected; on
disconnect the worker stops, the shell and its foreground job are killed and
reaped, and the terminal slot is released promptly; the regression tests
require all four slots back within 5 s while the blocked program still runs. This
matters because a plain blocking write on a full queue cannot be released by
anything on the server side — not by cancelling the thread, and not by killing
the process tree, which leaves the writer parked (#256). Unix cleanup also
hangs up the shell so it can notify its background jobs. Deliberately daemonized
or disowned programs are outside the terminal lifecycle, as in a normal shell.

### Input design decisions (#259)

- **No per-message input cap beyond the 64 KiB WebSocket limit.** A message
  larger than the free space in the terminal's input queue is written in the
  pieces the queue accepts, with the disconnect check between them, so a single
  message can wait on a program that is not reading but can never pin a slot
  past its client. A smaller cap would only split pastes that the client
  already paces.
- **Only the bounded write is non-blocking.** On Unix, `kernal-api` sets
  `O_NONBLOCK` on the PTY master for the duration of `write_available` and
  restores it before returning. The reader keeps blocking reads on its own
  thread, which already ends when the session is dropped; a non-blocking reader
  would need its own wait loop and gain nothing.
- **No bounded write on Windows.** `kernal-api` has no ConPTY implementation of
  `write_available`, so it falls back to a blocking write there. That write does
  not park: conhost keeps reading the input pipe into its console input buffer
  whether or not the foreground program reads. Measured on `windows-latest`
  (#259): for 15 s of continuous 64 KiB writes to a ConPTY whose child never
  read, every call returned within 1.2 s, and the slot-release regression passes
  without a Windows-specific change. `windows-x86-terminal-test.yml` keeps that
  true on every pull request; a Windows bounded write should be added only
  alongside a test that fails without it.

## Verification

CI runs the browser suite on every pull request:

- `linux-x86-terminal-test.yml`: `tests/frontend/test_terminal.py` in Chromium
  and WebKit, all tests, none skipped.
- `windows-x86-terminal-test.yml`: the slot-release regression against ConPTY.
- `macos-arm-live-test.yml`: `ci/safari_terminal_smoke.py` in real Safari
  through safaridriver — the slot-release regression from Safari's own
  WebSocket, then a typed command rendered in xterm, with a screenshot artifact.

Under `CI`, the suite fails instead of skipping when its binary, esbuild,
Playwright or psutil is missing. No WASM compilation is involved.

Local run:

```sh
soldr cargo build --bin fastled
FASTLED_TERMINAL_BINARY="$PWD/target/debug/fastled" \
FASTLED_ESBUILD=/absolute/path/to/esbuild \
uv run --with playwright==1.62.0 --with psutil pytest tests/frontend/test_terminal.py -v
```

Install the browsers with
`uv run --with playwright==1.62.0 playwright install chromium webkit`. esbuild
0.28.0 is the version `fastled` installs under
`~/.fastled/toolchains/esbuild/`. Set `FASTLED_TEST_REAL_CLUD=1` to additionally
verify the host's `~/.local/bin/clud` resolution and `clud --help` under a
stripped parent PATH; this invokes help only, not an agent task.

Hosts that cannot install Playwright's WebKit (NixOS fails its host dependency
check) can run WebKit in the Playwright container and attach to it. Client and
server Playwright versions must match:

```sh
docker run -d --rm --name playwright-webkit --network host --init \
  mcr.microsoft.com/playwright:v1.62.0-noble \
  /bin/sh -c "cd /tmp && npx -y playwright@1.62.0 run-server --port 39123 --host 127.0.0.1"
FASTLED_PLAYWRIGHT_WEBKIT_ENDPOINT=ws://127.0.0.1:39123/ \
FASTLED_TERMINAL_BINARY=... FASTLED_ESBUILD=... \
uv run --with playwright==1.62.0 --with psutil pytest tests/frontend/test_terminal.py -v
docker stop playwright-webkit
```

Host networking keeps the page on the server's exact loopback origin, which the
terminal's Origin/Host check requires. On NixOS, Chromium may also need
`libgbm` on `LD_LIBRARY_PATH`.

The fixture bundles the real vendored terminal and CSS with esbuild, then starts
the real server and PTY from a temporary directory different from its served
path.

xterm 5.5.0 and fit-addon 0.10.0 are downloaded directly from published tarballs
into `src/fastled/frontend/vendor/xterm/`. Upstream MIT licenses, source maps,
URLs and SHA-256 checksums are included. Relative imports and esbuild bundle
these assets; no npm, node_modules, CDN or runtime package resolution is used.
This feature changes no Emscripten/linker defaults or JSPI flags.
