# deckterm

A multi-session SSH terminal, written in Rust, for running coding agents like
**Claude Code** and **Codex** on remote EC2 servers — with the agent's full TUI
(colours, diff views, prompts) intact.

Native Unicode support, including Vietnamese: precomposed characters and
combining marks render correctly.

## Features

- Full VT emulation via the `vte`-backed `vt100` crate: 256-colour + truecolor,
  bold/dim/italic/underline/inverse, alternate screen, cursor positioning.
- Unicode/Vietnamese safe: combining marks fold into a single cell; strings are
  forwarded verbatim so the host terminal performs visual combination.
- Multiple sessions as tabs (`deckterm prod staging`), plus tiling split panes
  (side-by-side / stacked) with pane zoom and pane cycling.
- Native GUI window by default (`eframe`/`egui`): the saved-sessions sidebar
  sits **beside** the terminal — MobaXterm-style — in a real application
  window, not drawn inside a host terminal. `--tui` runs the in-terminal UI.
- TermFlow-inspired dark workspace design: palette `#0D1117` app / `#131A24`
  sidebar / `#101722` terminal / `#3978DF` accent, semantic
  success/warning/error colors, Inter UI + JetBrains Mono terminal fonts
  (bundled, OFL), 8px radii. Layout: collapsible session sidebar (search,
  `+ New session`, `ENVIRONMENTS` section where saved sessions are grouped by
  their environment label, `WORKSPACE PRESETS` launch sets), workspace header
  with session chips, per-pane header (`01 · session` + lifecycle badge
  Running/Starting/Exited/Error), and a status bar (`Local · shell · Windows`,
  `Sessions: N · Ready`, `UTF-8 · cols×rows`).
- Smart background attention: a per-session state machine distinguishes
  **Needs input** (approval/question/password prompts, OSC notifications,
  session errors), **Finished** (OSC 133 command exit, terminal bell, or a real
  shell prompt on the cursor row after quiet), and **Error** — silence alone
  never raises a badge. The focused terminal is never badged and a command
  that finishes while focused is acknowledged; a command that keeps running in
  the background still badges when it finishes. Badge tooltips show the
  reason + source; clicking badge/tab/pane clears it; the pane-header clock
  button snoozes until next input. Settings → Attention configures
  debounce/quiet/min-duration thresholds, beep/toast/speak cues and custom
  prompt patterns. Agent Claude/Codex JSONL transcript events are also parsed
  in the Agents manager.
- Command palette (`Ctrl+K`): fuzzy search to switch/close sessions, open or
  edit saved sessions, create sessions, toggle the sidebar. `Ctrl+B` toggles
  the sidebar; `Ctrl+Shift+N` new local session; `Ctrl+Shift+W` close session.
- Split panes & workspace layout: `Ctrl+Shift+D` splits the focused pane
  side-by-side, `Ctrl+Shift+E` stacks it, `Alt+Enter` (or the pane `Z` button)
  zooms/unzooms the focused pane, dividers are draggable, and each pane header
  has its own toolbar (`V` split side-by-side, `H` split stacked, `Z` zoom,
  `×` close). Clicking a pane focuses it; tab switching shows a background
  session in the focused pane (tab ≠ session). The layout tree (session names,
  split directions, ratios) is saved to `config.toml` on every change and
  restored on the next start with no CLI arguments, or on demand via
  `Ctrl+Shift+R` (restore workspace).
- Session environments (user-defined grouping): every saved session has a
  free-form **Environment** label (e.g. `SIT`, `UAT`, `PROD` — or any label
  you invent; the editor suggests labels already in use). The sidebar groups
  sessions under collapsible environment headers with coloured chips (PROD
  red, UAT amber, SIT purple, DEV green, staging cyan; custom labels hash to
  the same palette); sessions without a label sit in **No environment**.
  Search also matches environment labels and expands matching groups.
- Start folder per session: `start_dir` makes the session open in that
  directory. **Local**: the shell's working directory (Windows and POSIX
  paths, `~` expands to your home; WSL sessions accept a POSIX path and pass
  `wsl --cd`; non-existent folders are ignored). **Remote (SSH)**: POSIX
  paths run `cd '<dir>' && exec "${SHELL:-/bin/sh}" -l` for a plain shell,
  prefix `cd '<dir>' &&` for a custom command, and add `-c '<dir>'` to
  `tmux new-session` / `tmux new` (an existing `-c` is kept). Windows remote
  paths (`C:\…`, `C:/…`) request the login shell and type
  `pushd "<dir>"` — works in both cmd.exe and PowerShell, followed by the
  command when one is configured. `~` / `~/…` stays unquoted so the remote
  shell expands it.
- Voice mode (**experimental, disabled by default** — enable it in
  **Settings → Voice (experimental)**; while off, the Voice button, Voice
  panel, `F9`, `Ctrl+Shift+U`, voice palette entries and speech alerts are
  hidden/inactive, and `F9` is passed through to the terminal): a Voice
  panel beside the terminal with push-to-talk dictation
  (`F9` hold), a transcript box that sends prompts/commands to the active
  terminal, and automatic text-to-speech of agent responses. TTS defaults to
  **Auto · English + Tiếng Việt**: prose is chunked by sentence, routed to an
  English or Vietnamese Microsoft neural voice, Markdown/URLs are stripped, and
  playback runs through Windows MCI. Explicit neural voices (Aria/Guy/Hoài
  My/Nam Minh) and local SAPI voices are selectable; offline failures fall back
  to a matching local Windows voice and show a clear error when none exists.
  Reading modes Off / Summary / Full filter out code blocks, diffs, stack
  traces, prompts and logs (English + Vietnamese status keywords); approval/input
  lines jump the speech queue. Destructive voice commands (`rm -rf`,
  `git push --force`, `terraform destroy`, …) require confirmation before being
  sent. **Suppress background noise (RNNoise)** is enabled by default for
  dictation: 48 kHz microphone audio is resampled, denoised with RNNoise, gated
  by speech probability/VAD and only detected utterances are sent to Windows
  System.Speech; disable it to use the raw recognizer. When no capture device
  exists, dictation shows an actionable "No microphone detected" message.
  `SttSession::start_from_wav` runs the real dictation engine over a WAV file
  (used by the E2E test that synthesizes speech with SAPI TTS and recognizes it
  back).
- Automatic updates (enabled by default): on startup the GUI checks GitHub
  Releases for a newer version, downloads the portable Windows x64 build,
  verifies the release SHA-256 checksum, stages it, and installs + relaunches
  the new version when you exit. Settings → **Updates** shows the current
  version, download progress and status, toggles the startup check, and has
  **Check for updates now**.
- GUI session manager: the left sidebar lists saved sessions (profiles) —
  click a name to open/focus it, **Duplicate** to copy, **Edit** to edit, **×**
  to delete (with confirmation), **+ New session** to create. The editor
  dialog edits name/host/user/port/key/password/command/local and persists to
  `config.toml`.
  For local sessions a **Terminal** dropdown picks the shell: Command Prompt
  (`cmd`), PowerShell 5.1 (`powershell`), PowerShell 7 (`pwsh`), Git Bash
  (`bash`), WSL (`wsl`), or **Custom command…** for any command line (quoted
  paths/arguments supported). `bash` resolves Git Bash even when its `bin`
  folder is not on PATH (well-known install paths are checked).
- Terminal text selection & clipboard: drag with the mouse to select text
  (when a remote app such as tmux with `mouse on` or vim grabs the mouse,
  hold **Shift** while dragging to select locally; OSC 52 clipboard writes
  from tmux copy-mode / neovim reach the OS clipboard)
  (translucent highlight), double-click to select a word or path, triple-click
  to select the visible line; releasing copies automatically and shows a
  status-bar confirmation. `Ctrl+C` / `Ctrl+Shift+C` / `Ctrl+Insert` copies a
  selection and clears its highlight (with no selection `Ctrl+C` still sends
  SIGINT); `Ctrl+V` / `Ctrl+Shift+V` / `Shift+Insert` pastes into the active
  terminal (honours bracketed paste; newlines are normalized);
  `Ctrl+X` copies the selection or sends `^X`. `Shift+Enter` sends CSI-u
  `ESC[13;2u` to the active terminal app; a compatible multiline TUI can insert
  a newline without submitting, while plain `Enter` remains `\r`. External tmux
  may need `set -s extended-keys on` and `set -s extended-keys-format csi-u`.
  Typing, scrolling or clicking elsewhere clears the selection.
- Keyboard shortcuts reference (`F1` or **Shortcuts  F1** in the toolbar;
  command palette *Keyboard shortcuts*): a grouped overlay with every shortcut
  (sessions, panes, terminal/clipboard, plus voice rows only when Voice mode
  is enabled), closable with `Esc`.
- Exit-save / reopen-restore: when the GUI exits it writes the running state to
  `config.toml` (`[ui]`: every open tab including background tabs, focused
  session, zoom, sidebar/voice visibility, plus `[layout]`). Launching with no
  profile arguments restores all sessions, the split layout, focus and panel
  state automatically (re-creating profile sessions, local shells and
  `profile:tmux` tabs via `tmux new-session -A -s ...`); `Ctrl+Shift+R`
  re-applies the saved state at any time. Shell processes themselves restart
  fresh — use the tmux manager for work that must survive disconnects.
- Workspace presets: one-click launch sets in the sidebar (`WORKSPACE PRESETS`
  section, `+ Preset`, **Edit**, **×**). A preset is **not** a folder or
  grouping — it opens every session it lists together as a balanced split
  layout (2 = side-by-side, 3+ = grid) reusing already-open sessions. Grouping
  sessions by where they run is the Environment label above. Stored in
  `config.toml` as `[[workspaces]] { name, sessions = [...] }`; legacy string
  entries still mean saved profiles, while typed entries can target a tmux
  session through an SSH profile. The editor lists selected targets in pane order.
- Inline history autosuggestion (fish-style, English + Vietnamese): while
  typing a command line at a live shell prompt (normal screen, no arrows/paste
  yet), deckterm shows the rest of the newest matching command from your
  history as dim ghost text after the cursor. Matching is a plain UTF-8
  prefix comparison, so Vietnamese commands with diacritics work the same as
  English. Press `Tab` to fill the suggestion (the line then behaves as typed
  text and is recorded on Enter); that Tab stays in the terminal, and the next
  Enter is sent to the same session. With no suggestion shown, `Tab` passes
  through to the shell's own completion. Commands from the current session
  are preferred, then other sessions' history. Full-screen TUIs (alternate
  screen), scrollback view and untrusted lines (arrow recall/Tab completion/
  paste) never show ghost text.
- Command History / Command Center (`Ctrl+Shift+H` or the **History** button):
  typed command lines and voice/transcript prompts are recorded (newest
  first, deduped, capped at 500), persisted to `<config>.history.toml`,
  fuzzy-searched with favorites pinned first (`★` = favorite, kept on Clear),
  click or Enter re-runs in the active pane (destructive commands still ask
  confirmation), `×` deletes an entry. Interactive line editing (Tab
  completion, arrows, other Ctrl shortcuts) marks a line untrusted so
  mis-tracked lines are never recorded.
- Remote tmux session manager (**Remote tmux** button / palette): pick an SSH
  profile, list tmux sessions (`tmux list-sessions -F …`) over a one-shot SSH
  exec channel, **Create** (`tmux new-session -d -s name`), **Attach** (opens
  an SSH tab whose command is `tmux new-session -A -s name`, so Claude/Codex
  keep running on the server after disconnecting), **Kill** (`tmux
  kill-session`, with destructive confirmation), Refresh. Names are validated
  (`[A-Za-z0-9._-]`, max 64). E2E-tested over a real russh SSH connection
  (`tests/tmux_e2e.rs`); a Docker EC2 stand-in (OpenSSH + real tmux) with
  `scripts/e2e-docker.sh` + `tests/tmux_e2e_docker.rs` runs the same flow
  against a container when Docker is available.
- Pure-Rust SSH (`russh`) — no OpenSSH or C dependencies; builds with MSVC.
- Key auth (EC2 `.pem`) or password; runs a login shell or a command
  (`command = "claude"` / `"codex"`).
- Local scrollback (10 000 lines), terminal resize forwarded to the remote PTY,
  bracketed-paste aware clipboard paste.
- Configurable local shell: `shell = "pwsh"` (profile) or `--shell pwsh` runs
  PowerShell / WSL / Git Bash instead of cmd.exe for local sessions.
- Incremental scrollback search (case-insensitive, next/prev navigation).
- Built-in file viewer: syntax-highlighted code / Markdown / bash / configs via
  `syntect` (leader `o`).
- Host-key pinning: trust-on-first-use into `~/.ssh/known_hosts`; a changed key
  is refused (possible MITM), not silently replaced.
- Mouse reporting forwarded to remote apps (SGR encoding, for tmux/vim/agent
  TUIs that enable mouse).
- Mux daemon (`--daemon` + `--attach`): sessions live in a local daemon, so
  closing the UI detaches and reattaching resumes the same sessions.
- Correct key encoding: arrow/Home/End/F-keys honour application-cursor mode,
  Ctrl-<letter> control chars, Alt-<key> meta prefix.

- Settings dialog (`Ctrl+,`, Tools menu, palette): Dark/Light theme, default
  terminal font size, monitoring interval/alerts, global environment variables,
  reusable command templates (palette: `Template: …`), AI endpoint/model/key,
  and MCP server list — persisted under `[settings]`. Theme and font size
  preview live, Save writes and confirms in the status bar, Cancel/Esc/X
  restores the saved values without writing, invalid env/MCP entries jump to
  the owning tab, and saving preserves per-pane font overrides.
- Credentials at rest: SSH passwords and stored AI API keys are encrypted with
  Windows DPAPI (`dpapi:<base64>`) on Windows, or AES-256-GCM (`file:<base64>`)
  with a mode-0600 per-user key on Unix; legacy plaintext values still load and
  are protected on the next save. Per-profile `env` variables (editable in the
  session editor) are passed to local PTYs and requested in SSH sessions.
- Per-pane font size (`Ctrl+=` / `Ctrl+-` on the focused pane, persisted in
  `[ui].font_sizes`).
- Remote file explorer over SFTP (Tools → Remote files): browse directories,
  open/edit UTF-8 files in-app, save, upload/download files or whole directories
  recursively, rename, create folders, delete files/folders.
- Port forwarding tunnels (Tools → Port forwarding): local `-L`, dynamic
  SOCKS5 `-D`, and remote `-R` (server port → local target) tunnels over SSH,
  start/stop, saved under `[[tunnels]]`.
- Remote monitoring (Tools → Monitoring): CPU / memory / disk / load average /
  top processes over SSH (`/proc`, `df`, `ps`), auto-refresh interval and
  threshold alerts with configurable limits.
- EC2 inventory & SSM (`Tools → EC2/SSM`): lists instances with a built-in
  SigV4 Query API client (env/shared credentials or cached AWS SSO role
  credentials, falling back to the AWS CLI), opens SSH (public/private IP) or
  SSM Session Manager (`aws ssm start-session`, requires
  `session-manager-plugin`).
- Agent manager (Tools → Agents): starts Claude Code or Codex inside persistent
  remote tmux sessions, optionally creating a git worktree per agent at
  `<repo>-worktrees/<branch>`; lists `agent-*` sessions, captures output,
  flags pending approval prompts, attaches or stops them.
- Approval Center (`Ctrl+Shift+Y`): destructive voice/history commands and
  agent approval prompts wait for explicit Approve / Deny before any command
  is sent.
- AI assistant (`Ctrl+Shift+A`): OpenAI-compatible chat completions, optional
  active-terminal context, "Explain error from terminal", copy/send-to-terminal
  actions, conversation context. Endpoint/model/key configured in Settings.
- MCP tools dialog (Tools → MCP tools): connects to configured `stdio`,
  Streamable `http`, or legacy `sse` MCP servers (initialize handshake,
  `tools/list`, `tools/call`, `resources/list`, `resources/read`) and shows
  rendered results.
- Terminal output search (`Ctrl+Shift+F`): retained ANSI-stripped output per
  pane, case-insensitive line matches, copy match line, click/Enter jumps the
  terminal to the matching line with visible-match highlighting.
- Shell integration markers: parses OSC 133 (prompt/command/output + exit
  status) and OSC 7 (cwd) and shows cwd / non-zero exit in the status bar.
- Host certificates: validates `@cert-authority` entries in known_hosts
  (fingerprint, hostname principal, critical options, validity window); plain
  host keys remain TOFU-pinned.
- Mux daemon: reattaching UIs replay retained scrollback (200 KB/session),
  `--daemon --shell <spec>` configures local shells created in the daemon, and
  session ids increment by one per new session.

- AI assistant upgrades: streaming SSE responses, OpenAI-style function/tool
  calling that can invoke configured MCP tools in a multi-round loop, token
  usage display, persisted conversation (`<config>.ai.json`), and offline
  project RAG snippets included in prompts.
- Agent upgrades: captured-output token/cost parsing, git worktree browser and
  remove action, and usage display per session.
- Approval Center now persists pending/decided requests (`approvals.json`),
  keeps a recent-decisions history, and plays a short system beep on new
  approvals/alerts. Port/remote monitor dialog shows a rolling CPU/memory/disk
  sparkline (last 60 samples in memory).
- SSH config support: parses `~/.ssh/config` (`Host`, `HostName`, `User`,
  `Port`, `IdentityFile`, `ProxyJump`), imports hosts from the command palette
  (`Import SSH config hosts…`), and connects through `ProxyJump` bastions.
  Command palette also exports the active session log to Downloads
  (`DECKTERM_EXPORT_DIR` override).
- Tabs can be reordered by dragging, middle-clicked to close, and the focused
  tab is scrolled into view automatically; sidebar search has a clear button
  and Enter opens the first match (`Esc` clears); light theme also switches the
  custom sidebar/terminal surfaces; wide CJK glyphs are scaled to two-cell
  width; DEC keypad mode is tracked.
- Mux authentication: the daemon requires a shared token (`DECKTERM_MUX_TOKEN`
  or generated token file); unauthenticated/wrong-token clients are rejected.
- Tunnels: remote `-R` forwarding verified end-to-end; MCP HTTP and SSE
  transports verified with mock servers; ProxyJump verified through two SSH
  servers.

- X11 forwarding: when `DISPLAY` is set (Xming/VcXsrv etc), SSH sessions send an
  `x11-req` and bridge server-opened X11 channels to the local X server TCP
  port (`:0` → 6000); optional cookie via `DECKTERM_X11_COOKIE`.
- AWS SSO device login (`EC2/SSM → AWS SSO login…`): built-in OAuth device
  authorization against IAM Identity Center OIDC, shows user code/URL, polls
  status and writes the standard AWS SSO token cache; built-in SigV4 inventory
  then exchanges it for role credentials without the AWS CLI.
- Agent token/cost now also reads Claude Code and Codex JSONL transcripts over
  SSH when terminal capture has no usage summary.
- SFTP transfer progress bar + byte counters for uploads/downloads (including
  recursive directories), chmod (octal permissions) and remote symlink creation.
- MCP prompts (`prompts/list`, `prompts/get`), extra HTTP headers for
  `http`/`sse` servers (e.g. Authorization bearer), persisted monitor history
  (`<config>.monitor.json`) and Windows toast notifications for new approvals
  and threshold alerts.
 - **Reliability**: atomic config/state writes (`temp + rename`), automatic
   `.bak` recovery when `config.toml` is corrupt, schema version/migration,
   single log file (`<config>.log`) for session/persistence errors, and
   portable mode keeping every state file beside `deckterm.exe`.
 - **Performance with many sessions**: output bursts are drained at most 16
   events or 4 ms per GUI frame, then continued on an immediate repaint; O(1)
   session-id lookup index; background session output no longer forces
   immediate full repaints; ANSI/CRLF output
   retention is cleaned directly into the search buffer (no per-chunk
   intermediate strings) with batched compaction; search results are cached by
   output version and ASCII search avoids per-line lowercase allocations;
   terminal painting caches the sRGB linearization table, resolves each cell's
   colors once per row, and batches ASCII cells with the same style into single
   egui text runs; voice auto-read only rescans after new output; the mux daemon
   batches replay-buffer compaction and broadcasts under one lock.
- **SSH resilience**: 30 s keepalive, automatic reconnect with backoff for
  tmux-command sessions, `Disconnected` status, and a ⟳ Reconnect button on
  every SSH pane header. Tools → **Known hosts** lists pinned keys and lets
  you remove an entry.
- **Security & approvals**: AI assistant MCP tool calls and manual MCP tool
  calls now wait in Approval Center by default (opt-in auto-approve in
  Settings); MCP server commands show a warning; host-key fingerprints are
  shown as SHA256 in Known hosts.
- **Vietnamese / Unicode input**: Windows/macOS IME commits (Telex, VNI,
  Unikey, CJK) are forwarded to the PTY and terminal IME is enabled while no
  dialog is focused.
- **Layout presets**: **Layouts ▾** menu offers single pane, 2 columns, 2 rows,
  main + right sidebar (70/30), IDE main + bottom terminal (65/35), 3-pane
  main-left/two-stacked-right, 3 equal columns and a 2×2 grid; missing panes
  open new local shells.
- **Window polish**: GUI launched by double-click hides its own console
  window; sidebar is drag-resizable and its width persists; scrollback lines
  configurable (1k–100k, new sessions); idle terminals repaint at 20 fps;
  release builds use thin LTO + strip for a smaller portable zip.
- **CI/CD**: GitHub Actions runs `cargo fmt --check`, Clippy, tests and release
  build on Windows; pushing a `v*` tag automatically packages the portable zip
  + SHA256 checksum and publishes a GitHub Release
  (`scripts/package-portable.ps1`).

## Build

```text
cargo build --release
```

Requires the MSVC Rust toolchain (rustup default on Windows). No NASM, no
OpenSSH, no C dependencies: the SSH crypto backend is `ring` and syntax
highlighting uses `syntect`'s pure-Rust `fancy-regex` backend.

### Portable build

Each GitHub release ships `deckterm-v<version>-windows-x64-portable.zip` plus a
SHA256 checksum: extract it anywhere and run `deckterm.exe`. Because
`portable.txt` / `deckterm.toml` sit next to the executable, deckterm keeps its
configuration and state (`deckterm.toml`, `deckterm.history.toml`,
`deckterm.ai.json`, `deckterm.approvals.json`, `deckterm.monitor.json`,
`deckterm.log`) in that folder instead of `%APPDATA%`. `DECKTERM_CONFIG` or
`--config PATH` still override the location.

## Configure

First run writes a starter template to:

```text
Windows: %APPDATA%\deckterm\config.toml
Linux:   ~/.config/deckterm/config.toml
```

```toml
[[profiles]]
name = "prod"
host = "ec2-12-34-56-78.compute.amazonaws.com"
user = "ubuntu"
key  = "C:/Users/you/.ssh/prod.pem"   # EC2 key, or omit for a password prompt
command = "claude"                     # optional; omit for a login shell
local = true                           # optional; local PTY instead of SSH
shell = "pwsh"                         # optional; local shell when `local = true`
environment = "PROD"                   # optional; any label — groups the sidebar
start_dir = "/srv/app"                 # optional; folder the session opens in
```

## Run

```text
deckterm                 # first profile in config
deckterm prod            # one session
deckterm prod staging    # several sessions as tabs
deckterm --list          # show profiles
deckterm --config PATH   # alternative config file
deckterm --local         # local shell (Windows ConPTY), no server needed
deckterm --local --shell pwsh   # PowerShell instead of cmd.exe
deckterm --local --shell bash   # Git Bash instead of cmd.exe
deckterm --tui                  # in-terminal TUI UI (old frontend)

# detach/reattach: run the daemon once, then attach from any deckterm
deckterm --daemon        # keep sessions alive in the background
deckterm --attach        # resume the daemon's sessions (default port 9777)
deckterm --attach prod   # first attach: start an SSH session for `prod` in the daemon
deckterm --attach --port 12345
```

## GUI shortcuts

| Keys                        | Action                              |
|-----------------------------|-------------------------------------|
| `Ctrl+K`                    | command palette (actions + sessions) |
| `Ctrl+B`                    | toggle sidebar                      |
| `Ctrl+Shift+U`              | toggle Voice panel (when Voice mode is enabled) |
| `F9` (hold)                 | push-to-talk dictation → transcript → send (when Voice mode is enabled) |
| `F1`                        | keyboard shortcuts overlay          |
| drag / double-click / triple-click | select text / word or path / line (auto-copies on release) |
| `Enter` in sidebar search   | open the first matching saved session |
| `Ctrl+C` / `Ctrl+Shift+C` / `Ctrl+Insert` | copy selection; else SIGINT |
| `Ctrl+V` / `Ctrl+Shift+V` / `Shift+Insert` | paste clipboard |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | next / previous session          |
| `Ctrl+1` … `Ctrl+9`         | jump to session                     |
| `Ctrl+Shift+N` / `Ctrl+Shift+T` | new local shell session        |
| `Ctrl+Shift+W` / middle-click tab | close active session / close that tab |
| `Ctrl+Shift+D`              | split focused pane side-by-side      |
| `Ctrl+Shift+E`              | split focused pane stacked           |
| `Alt+Enter`                 | toggle zoom of the focused pane      |
| `Ctrl+Shift+R`              | restore saved workspace layout       |
| `Ctrl+Shift+H`              | command history overlay (Command Center) |
| `Ctrl+,`                    | Settings (tabs: Appearance, Terminal, Monitoring, Templates, AI, MCP) |
| `Ctrl+Shift+F`              | search terminal output               |
| `Ctrl+Shift+A`              | AI assistant                         |
| `Ctrl+Shift+Y`              | Approval Center                      |
| `Ctrl+=` / `Ctrl+-`         | per-pane terminal font size          |
| mouse wheel over terminal   | scroll back through history         |

## Keys (TUI, `--tui`)

| Keys                        | Action                              |
|-----------------------------|-------------------------------------|
| `Ctrl-\` then `n` / `p`     | next / previous tab                 |
| `Ctrl-\` then `1`–`9`       | jump to tab                         |
| `Ctrl-\` then `d`           | close tab                           |
| `Ctrl-\` then `c`           | open a new local shell tab          |
| `Ctrl-\` then `s` / `v`     | split pane side-by-side / stacked   |
| `Ctrl-\` then `z`           | zoom focused pane (again to unzoom) |
| `Ctrl-\` then `Tab`         | focus next pane                     |
| `Ctrl-\` then `m`           | toggle the saved-sessions sidebar (or click `[sidebar]`) |
| `Ctrl-\` then `q`           | quit                                |
| `Ctrl-\` then `/`           | search scrollback (type, Enter/↓ next, ↑ prev, Esc exit) |
| `Ctrl-\` then `o`           | open a file, syntax highlighted (j/k scroll, PgUp/PgDn page, g/G top/bottom, Esc/q close) |
| `Ctrl-\` then `?`           | help overlay                        |
| `Ctrl-\` then `Esc`         | cancel leader                       |
| `Ctrl-Shift-Q`              | quit immediately                    |
| `Shift-PageUp` / `Shift-PageDown` | scroll back / forward         |
| `Shift-Up` / `Shift-Down`   | scroll one line                     |
| mouse wheel                 | scroll back / forward (or forwarded to a mouse-enabled remote app) |
| mouse click                 | sidebar row opens that saved session; `e` edits, `×` deletes; `[+ New]`/`[+ new]` opens the dialog; editor fields and `Save/Open/Delete/Cancel` are clickable; tabs and panes focus |

Any key you type (other than the bindings above) is forwarded to the remote
program. Typing while scrolled up returns to the live view.

See `DESIGN.md` for architecture and roadmap.
