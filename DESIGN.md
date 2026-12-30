# deckterm — architecture

## Goal

A Windows-native terminal that opens SSH sessions to EC2 servers and runs
Claude Code / Codex with their full interactive TUI intact, while managing
several sessions as tabs with local scrollback.

## Crate choices (and why)

| Crate | Role | Rationale |
|---|---|---|
| `vt100` 0.18 | VT emulation | Parser is `vte` (what alacritty uses): full UTF-8. Folds combining marks into one cell, so Vietnamese works. Simple, no event-loop coupling. |
| `russh` 0.66 | SSH | Pure-Rust, async (tokio), no C deps. `ring` crypto backend avoids the `aws-lc-sys` NASM requirement on Windows MSVC. |
| `ratatui` 0.30 + `crossterm` 0.29 | UI + input | Immediate-mode TUI; crossterm handles raw mode, resize, paste, mouse. |
| `tokio` | runtime | One task per SSH session; channels between UI and sessions. |

## Data flow

```text
Windows console (conhost / Windows Terminal)
        │  crossterm events (keys, resize, paste, mouse)
        ▼
┌─────────────────────────── app (tokio task, owns UI) ───────────────────────┐
│  vt100::Parser per session  ◄── output bytes ──  mpsc  ── ssh task(s)        │
│  ratatui draw loop         ─── input bytes ────► mpsc  ──► SSH channel       │
│  scrollback + tab state    ─── resize ─────────► mpsc  ──► window-change     │
└─────────────────────────────────────────────────────────────────────────────┘
```

- **One tokio task per SSH session** owns the `russh` connection and pumps
  bytes: `channel.wait()` → UI, UI input → `channel.data_bytes()`.
- The UI owns the `vt100::Parser` (single-threaded) and renders
  `screen.cell()` into a ratatui buffer; the terminal's own cursor handles
  blink.
- Scrollback is a *view offset* (`Screen::set_scrollback`); new output anchors
  the view when scrolled up.

## Key encoding

`key.rs` translates crossterm `KeyEvent` → xterm byte sequences, honouring
`application_cursor` mode (arrow/Home/End variants), Ctrl-masking
(`c & 0x1f`), Alt ESC-prefix, and CSI function-key sequences with modifiers.
Paste is bracketed (`ESC[200~…ESC[201~`) when the remote app requested it.

## Features beyond the original scope

- Host-key pinning: trust-on-first-use records the key in `~/.ssh/known_hosts`
  (OpenSSH format); a changed key refuses the connection and surfaces a
  "possible MITM" status instead of silently re-trusting. `DECKTERM_KNOWN_HOSTS`
  overrides the file path (tests, or keeping deckterm's pins separate).
- VT query responder (`term.rs`): answers `ESC[6n` cursor-position, `ESC[5n`
  status, and device-attribute queries. This is what makes ConPTY and vim/tmux
  work — ConPTY blocks until its startup `ESC[6n` is answered (the original
  "can't type anything" bug).
- Scrollback search (leader `/`): walks the full scrollback+screen via
  `Screen::set_scrollback` windows, case-insensitive, next/prev navigation.
- File viewer (leader `o`): `syntect` (fancy-regex backend, no C) highlights
  code/Markdown/bash by extension/filename/shebang into ratatui spans.
- Mouse reporting forwarded (SGR `ESC[<b;x;yM/m`) when the remote app enables
  it; otherwise the wheel drives local scrollback.
- Tiling split panes (`layout.rs`): a binary tree over session ids. Leader `s`
  splits side-by-side, `v` stacked, `z` zooms a pane, `Tab` cycles focus;
  `n`/`p`/`1-9` swap/replace the focused pane so a session is never shown twice.
- Mux daemon (`mux.rs`): `--daemon` owns the session tasks over a
  newline-delimited JSON protocol on `127.0.0.1`; `--attach` proxies each
  session (`proxy_run`) into the same UI. Closing the UI detaches; closing a
  tab sends `Close` (a dedicated `close_tx` distinguishes the two).
- Configurable local shell (`pty.rs`): `shell` on a `local` profile or
  `--shell` runs PowerShell/pwsh/WSL/Git Bash instead of cmd.exe. The value is
  a command line — first word is the program (shorthands `pwsh`/`powershell`/
  `cmd` map to their `.exe`), the rest are arguments.
- Native GUI frontend (`gui.rs`, eframe/egui 0.29) is the default entry point:
  a real window with a collapsible saved-sessions sidebar beside the terminal,
  styled after the TermFlow workspace spec — `#0D1117` app / `#131A24`
  sidebar / `#101722` terminal / `#3978DF` accent, Inter + JetBrains Mono
  (bundled under `assets/fonts/`, SIL OFL), 8px radii, status never color-only
  (lifecycle badge text Running/Starting/Exited/Error). Layout: workspace
  header ("Local machine · N active" + session chips + Search Ctrl K), pane
  header ("01 · name" + badge + shell), terminal, status bar (Local · shell ·
  Windows, Sessions: N · Ready, UTF-8 · cols×rows). Ctrl+K opens a fuzzy
  command palette (new session, toggle sidebar, switch/close sessions,
  open/edit saved sessions); Ctrl+B toggles the sidebar; Ctrl+Shift+N/T new
  local session; Ctrl+Shift+W close session; Ctrl+Tab / Ctrl+1..9 switch.
  The session backend (pty/ssh/mux + vt100 + `term::QueryResponder`) is
  shared with the TUI; the vt100 grid is painted per-cell on an egui painter
  (256/truecolor, bold/dim/underline/inverse, cursor, scrollback via wheel,
  resize forwarded to the PTY). `--tui` (and `--attach`) keep the
  in-terminal ratatui frontend (`app.rs`).
- Smart background attention (`src/attention.rs` + `gui.rs`): per-session
  `AttentionDetector` state machine replaces the old quiet timer. Strong
  signals: OSC 133 `D` exit code, OSC 9/777/99 notifications, terminal BEL,
  approval/question patterns (built-in + user custom), session error/closed.
  Medium: a real shell prompt on the cursor row, outside the alternate screen,
  cursor visible at line end, after `quiet_ms`. Silence/weak evidence alone
  never badges. `AttentionKind` distinguishes `Finished`, `Error`,
  `InputNeeded` (severity upgrades are monotonic); the focused session is
  never badged, and a command that finishes while focused is acknowledged so
  switching tabs later does not show a stale badge, while a command that runs
  on in the background can still badge. Clicking the badge/tab/pane clears it;
  the pane-header clock button snoozes until next user input. Badges show
  kind-specific labels/colors and a tooltip with the detection reason. Agent
  JSONL transcripts (Claude Code result/permission events, Codex
  task_complete/approval events) are parsed by `parse_agent_jsonl_attention`
  and surfaced in the Agents manager; tmux captures use the same prompt
  patterns. Settings → Attention configures enable, debounce/quiet/min command
  durations, beep/toast/speak cues, and custom patterns.
- Split panes & workspace persistence (`src/workspace.rs` + `gui.rs`):
  `PaneLayout` is a resizable binary split tree over session ids
  (`SplitDir::Vertical` = side-by-side, `Horizontal` = stacked, ratio clamped
  0.15..0.85); `compute()` turns it into leaf rects + 5px divider rects, which
  are draggable to adjust ratios. The focused pane can be zoomed (Alt+Enter)
  and each pane draws its own header toolbar (V/H/Z/×), lifecycle badge and
  vt100 grid with independent scrollback/resize. Sessions (tabs) and panes are
  separate: focusing a background tab shows it in the focused pane via
  `replace_leaf`, while the previous session stays alive as a background tab.
  The tree is serialized as `SavedLayout` (leaf session names + dir/ratio) in
  `config.toml` (`[layout]`) on every layout/focus change, restored at startup
  when no CLI profiles are given, and re-applied with `Ctrl+Shift+R`; sessions
  referenced by name are reused or re-created (profiles, or local shells named
  `local*`).
- Command History (`src/history.rs` + `gui.rs`): `CommandHistory` stores
  newest-first `HistoryEntry { command, session, at, favorite }` (max 500,
  favorites survive trimming and Clear, duplicates move to top preserving
  favorite state), fuzzy search, TOML persistence next to config
  (`<config>.history.toml`). `LineTracker` captures lines typed into the
  focused terminal from raw key events; Tab/arrows/Ctrl shortcuts/paste mark
  the line untrusted so shell-completed/recalled lines are skipped. Voice and
  history re-runs also record through `send_to_active`. The Command Center
  overlay (Ctrl+Shift+H) lists matching rows with favorite/delete buttons and
  re-runs via `submit_voice_text` (destructive confirmation preserved).
- Inline autosuggestion (`gui.rs` `GuiApp::active_suggestion` +
  `history::LineTracker::trusted_prefix` + `draw_pane` ghost painting):
  fish-style suggestion sourced from `CommandHistory`, exact UTF-8 prefix
  match (Unicode-safe for English/Vietnamese), current-session entries
  preferred then newest from any session; suppressed on alternate screen,
  hidden cursor, scrollback, selection, or when the line is dirty. Ghost text
  is painted at the cursor cell (`text_dim` × 0.8) clipped to the pane; `Tab`
  with a suggestion appends the suffix to the PTY and the tracker (not
  marking dirty) instead of sending `\t`; without one `Tab` falls through to
  the shell and marks the line dirty as before. `Enter` records the completed
  line in history.
- Session environments (`config.rs` `Profile.environment` + `gui.rs`):
  free-form, user-chosen label (no fixed list — SIT/UAT/PROD are only
  examples). `group_profiles_by_environment` buckets kept profiles in
  first-seen order with the ungrouped bucket (`No environment`) last; the
  sidebar paints collapsible headers (`draw_env_header`, state in
  `GuiApp::collapsed_envs` keyed by FNV-1a `env_key`, expanded while
  searching) with colour chips (`env_color`: semantic colours for
  prod/uat/qa/sit/dev/staging, hash fallback). The editor offers a dropdown
  of `known_environments()` next to the free-text field; search matches the
  label too.
- Start directory (`Profile.start_dir`): local PTY sets
  `CommandBuilder::cwd` after `~` expansion (`pty::expand_home`,
  `resolve_local_dir` accepts only existing folders; WSL POSIX paths become
  `wsl --cd <dir>`). Remote: `ssh::remote_launch` returns `RemoteLaunch`
  (`exec` / `initial_input`) — POSIX plain shell `cd <q> && exec
  "${SHELL:-/bin/sh}" -l`, other commands `cd <q> && cmd`, tmux
  `new-session`/`new` gets `-c <q>` injected unless `-c` already present;
  `~`/`~/` stays unquoted; Windows drive paths request the login shell and
  send `pushd "<dir>"\r` (+ `cmd\r`) which works in cmd.exe and PowerShell.
- Workspaces (`config.rs` + `gui.rs` + `workspace::layout_from_ids`): a
  `Workspace { name, sessions: Vec<profile name> }` persisted as
  `[[workspaces]]`; opening one reuses/creates the sessions and builds a
  balanced split tree (root side-by-side, alternating orientation per depth).
  Redesigned as **workspace presets** (one-click launch sets, Play icon,
  "opens N · …") so they are not mistaken for session grouping; the editor
  explains the difference and shows each profile as
  `name · environment · shell`. Sidebar workspace rows have open/Edit/×;
  the editor dialog edits name and per-profile checkboxes.
- Voice UI is labelled **EXPERIMENTAL** (voice panel header chip, subtitle,
  toolbar tooltip, shortcuts entry) since dictation/TTS can be unstable, and
  is **off by default**: `settings.voice_enabled = false` until toggled in
  **Settings → Voice (experimental)**. When disabled, `VoiceUi::new(false)`
  skips the SAPI voice-list probe, `process_voice` is inert (no F9/PTT,
  auto-read, or speech), the top-bar Voice button, panel, palette entries,
  shortcut rows and speech alerts are hidden, and `F9` is forwarded to the
  terminal; saving Settings calls `sync_voice_enabled()` to open/close the
  panel and stop dictation/speech. Enabling restores the panel and honours a
  saved `ui.voice_open`.
- Remote tmux manager (`src/tmux.rs` + `ssh::exec`): `ssh::exec` opens an SSH
  session, authenticates with the same key/password + host-key TOFU pinning
  as terminal sessions, execs a command, collects stdout/stderr and
  `ExitStatus` (kept until channel close), then disconnects. `tmux` builds
  validated commands (`list-sessions -F …`, `new-session -d -s`, `attach` =
  `tmux new-session -A -s`, `kill-session -t`), parses tab-separated lists
  (ignoring malformed lines), and `attach_profile` clones an SSH profile with
  `command = "tmux new-session -A -s name"` so attach reuses the normal SSH
  session path. GUI dialog runs async operations on the tokio runtime and
  polls a channel; Kill asks confirmation. E2E: `tests/tmux_e2e.rs` drives the
  whole flow over a real russh server stand-in (incl. host-key change
  refusal and wrong password), `tests/tmux_e2e_docker.rs` + `docker/ec2-sim/`
  + `scripts/e2e-docker.sh` do it against real OpenSSH+tmux in Docker.
- Terminal selection & clipboard (`gui.rs`): each pane records its last drawn
  text rect/cell metrics in `pane_geoms`; `handle_terminal_mouse` maps pointer
  down/drag/up to inclusive `CellPoint` anchor/head on the pane's session.
  Release over a non-empty range extracts text via
  `vt100::Screen::contents_between` (end column exclusive) and copies it with
  `ctx.copy_text`; selection is highlighted behind/over the grid and cleared
  on typing, wheel scroll, clicking elsewhere, or closing the session. egui's
  winit layer translates Ctrl+C/Ctrl+Shift+C/Ctrl+Insert to `Event::Copy`,
  Ctrl+X to `Event::Cut`, and Ctrl+V/Ctrl+Shift+V/Shift+Insert to
  `Event::Paste` (with clipboard contents) instead of key events. Copy/Cut
  copy the selection when present, otherwise send `0x03` / `0x18` to the
  child (Ctrl+C remains SIGINT with no selection). Paste normalizes CRLF to
  `\n`; with bracketed paste enabled the payload keeps `\n` line endings
  (`ESC[200~`/`ESC[201~` — tmux/TUIs paste it as one block), otherwise
  newlines become `\r` so a plain shell runs each line. `Shift`+drag bypasses
  remote mouse reporting (tmux `mouse on`, vim, full-screen TUIs) and selects
  locally for the clipboard, like xterm/Windows Terminal. OSC 52
  (`term::QueryResponder`): clipboard writes from remote apps (tmux copy-mode
  with `set-clipboard on`, neovim yank) go through a per-app channel to
  `ctx.copy_text`; paste queries (`ESC]52;c;?`) are answered from the OS
  clipboard via `arboard`. `Ctrl/Cmd+C/X/V` and `Ctrl+Shift+C/X/V` are
  translated in `raw_input_hook` so Windows-style shortcuts work on macOS too.
- Keyboard shortcuts overlay (`gui.rs`): `F1` (reserved from the terminal) or
  toolbar **Shortcuts F1** toggles a centered `egui::Window` listing grouped
  shortcuts (sessions, panes, terminal/clipboard, voice); `Esc` or Close
  dismisses; other shortcuts/input are suppressed while it is open.
- Exit-save / reopen-restore (`config.rs` `UiState` + `gui.rs`): `[ui]`
  stores `sidebar_open`, `voice_open`, `tabs` (all open session names incl.
  background tabs), `active` (focused session name) and `zoomed`. Every
  layout/focus/panel change persists it, and `eframe::App::on_exit` persists
  once more on exit. With no CLI sessions, `GuiApp::new` calls
  `restore_state(layout, ui.tabs, ui.active, ui.zoomed)`: resolves each name
  to a profile, a local shell (`local`/`local<N>`, reserving the `next_id`
  range) or a tmux-attached tab (`profile:tmux` → `tmux::attach_profile`),
  rebuilds the split tree (`PaneLayout::from_saved`), applies focus (moving
  it into the layout if needed) and zoom. Ctrl+Shift+R reloads the same state
  from config.
- Shell presets (`gui.rs` editor, `pty.rs`): local profiles pick a preset key
  (`cmd`/`powershell`/`pwsh`/`bash`/`wsl`/`custom`) shown in a combo box;
  custom values use a free-text command line. `pty::command_builder` splits
  the line honouring quotes, maps shorthands (`bash` → `bash.exe`), resolves
  executables via process `PATH`/`PATHEXT` and well-known Git Bash install
  paths (portable-pty's own Windows search uses registry PATH), so Git Bash
  starts even when its `bin` is not on PATH (`tests/local_bash.rs` E2E).
- Voice mode (`src/voice.rs` + `gui.rs`): bilingual STT/TTS. TTS uses a queued
  worker (`TtsService`): default Auto plan splits prose into bounded sentence
  chunks, detects English/Vietnamese (diacritics + common-word heuristic),
  strips Markdown/URLs (`normalize_for_speech`) and synthesizes each chunk with
  a matching Microsoft neural voice (`msedge-tts`: Aria/Hoài My defaults,
  selectable Aria/Guy/Hoài My/Nam Minh) using a fresh connection per chunk with
  retry/backoff, then plays concatenated MP3s through Windows MCI. Synthesis
  runs on a helper thread with cancellation and a 20 s timeout so Stop stays
  responsive. If neural TTS fails it falls back to local SAPI voices matched by
  locale via `synthesize_to_wav`; bilingual fallback requires both locales and
  reports an actionable error when a Windows Vietnamese voice is missing. SAPI
  voices remain selectable, and priority items jump the queue. The response
  processor (`clean_for_speech`, `speakable_new_output`) strips ANSI, skips code
  fences, diffs, stack traces, prompts, paths and logs, supports English +
  Vietnamese status/approval keywords, and offers Off / Summary / Full modes.
  Auto-read speaks new lines of the active session after 700 ms of output
  quiescence; sessions track hashes already considered so stale output is never
  read. STT defaults to RNNoise noise suppression (`cpal` capture): audio is
  resampled to 48 kHz, denoised 10 ms at a time, gated by RNNoise speech
  probability/RMS with 300 ms pre-roll and 450 ms silence end, and each
  utterance is written as WAV and recognized by the existing System.Speech
  process; the panel toggle disables suppression for raw input. Without a
  microphone, `friendly_stt_error` maps the missing-device exception to an
  actionable message. `SttSession::start_from_wav` still runs the real
  recognizer over a WAV file (E2E test synthesizes speech with SAPI TTS and
  asserts words come back); voice events (Ready / Transcript / Error / Ended)
  are polled per frame.

## Additional features (latest iteration)

- **SSH config + ProxyJump** (`src/ssh_config.rs`, `ssh.rs`): parses OpenSSH
  `~/.ssh/config` (`Host`, `HostName`, `User`, `Port`, `IdentityFile`,
  `ProxyJump`, wildcard defaults); palette action imports concrete hosts as
  profiles; outgoing connections open a `direct-tcpip` channel through the
  bastion and run the SSH handshake via `client::connect_stream`. Nested jumps
  are bounded; `TunnelHandle` keeps the bastion alive and aborts the guard on
  drop. E2E: `tests/remote_tools_e2e.rs` connects through a fake bastion to a
  second SSH server.
- **Remote forwarding** (`tunnel.rs`): `TunnelKind::Remote` requests
  `tcpip_forward` and splices server-opened `forwarded-tcpip` channels to a
  local target; `TunnelClient` delivers accepted channels through an mpsc
  sender. Verified E2E.
- **MCP transports** (`mcp.rs`): `stdio`, Streamable HTTP (`http`, JSON or SSE
  responses, `Mcp-Session-Id`), and legacy HTTP+SSE (`sse`, endpoint event +
  persistent event stream); tools and resources; HTTP/SSE E2E against a raw
  TCP mock server.
- **AI** (`ai.rs`, `rag.rs`, `gui.rs`): SSE streaming deltas, multi-round
  OpenAI tool calling where every configured MCP server contributes tools
  (`<server>_<tool>`), accumulated token usage, `<config>.ai.json` history,
  offline project RAG snippets (TF/keyword chunks under the project root).
- **Agents** (`agent.rs`, `gui.rs`): token/cost parser and worktree list/remove
  manager; usage is shown per agent session and worktrees can be removed from
  the dialog.
- **Approvals/Monitoring**: Approval Center persists pending + history in
  `<config>.approvals.json` and beeps on new requests; monitor keeps 60 samples
  for a sparkline and beeps on newly crossed thresholds.
- **SFTP**: recursive directory upload/download and rename UI/commands.
- **Remote file explorer & editor** (`transfer.rs` + `gui.rs` `ExplorerUi`):
  persistent SFTP pool — one authenticated SSH/SFTP connection per
  `user@host:port:key` profile, kept alive by the client keepalive and
  transparently re-dialled (single retry) when an operation hits a dead
  session (`is_disconnect`). Directory listings are cached per connection
  (`list_cached`, cache hit = 0 network round trips) and invalidated by every
  mutation (`write`, `write_atomic`, `create_dir`, `remove_*`, `rename`,
  `chmod`, `symlink`). `write_atomic` writes `<path>.deckterm.tmp` then
  `posix_rename`/`rename` over the target and restores permissions + mtime, so
  an interrupted save never corrupts the file. `rtt_ms` times a pooled `stat`
  for the status line. UI: left `explorer_panel` (tree with expand/collapse,
  client-side filter, profile picker, RTT badge, right-click menu for
  open/rename/delete/download/new file-folder, F5 refresh) and right
  `explorer_editor` (tabbed in-memory editor, dirty dot, `Ctrl+S` atomic save,
  Reload, 10 MB + UTF-8/binary guard). Toggled by `Ctrl+Shift+O`, the pane
  header folder button, the Tools menu and the command palette; modals for
  rename/create/delete/discard-changes; background work runs on the tokio
  runtime and arrives through one `ExplorerMsg` channel polled in
  `poll_explorer`. The older Files tool dialog shares the same pool. Cache
  keys are canonicalised against the connection's absolute home
  (`realpath(".")`) so `"."`/`"src"` and `"/home/u"`/`"/home/u/src"`
  invalidate each other. E2E against a real OpenSSH `internal-sftp` container:
  `scripts/e2e-sftp.sh` (podman or docker, `tests/sftp_explorer_e2e.rs`); the
  script asserts sshd logged exactly one authenticated connection for the whole
  flow. Editor extras: syntect syntax highlighting via a custom egui layouter
  (cached `LayoutJob` keyed by text+matches+theme, files ≤ 256 KB, no
  wrapping; plain monospace fallback), a line-number gutter painted after the
  scroll area so it stays pinned horizontally and follows the vertical scroll
  offset, and a find bar (`Ctrl/Cmd+F`) with case-sensitive toggle,
  prev/next (`Enter`/`Shift+Enter`), match count, background highlights for
  all matches (stronger for the current one) and cursor+scroll jump via
  `TextEditState::set_char_range`. Files above 10 MB open in a read-only paged
  viewer (`transfer::read_range` over the pooled SFTP session, 64 KB pages,
  Prev/Next, byte-range label); binary / non-UTF-8 files open in a read-only
  hex dump viewer (8 KB pages, `offset  16-byte hex  ascii`). Both read-only
  viewers render selectable monospace labels. Explorer root: the FILES panel has
  an editable **Root** path (plus a `~` home button and right-click → "Open as
  root"); the chosen root is stored per profile in `[ui] explorer_roots` and
  wins over the profile's `start_dir`, which wins over the remote home (`"."`).
  `~` / empty / `~/x` are normalized (`~` → home, `~/x` → relative `x`).
  The saved `UiState` (explorer roots, sidebar width, font sizes) is passed to
  the GUI in every launch mode — including explicit CLI profiles — so a
  restart or the next config persist never wipes the saved root.
- **Settings/Editor**: per-profile environment variables, MCP `transport`
  (`stdio`/`http`/`sse`), `url`, and server env list.
- **Mux**: shared-token authentication (`Auth` first message, constant-time
  compare) backed by `DECKTERM_MUX_TOKEN` or generated token file; existing
  replay behavior retained.
- **Terminal/UX**: search jump + visible match highlight; tab drag reorder;
  session log export; light theme for custom-painted surfaces; CJK wide-glyph
  scaling; DEC keypad mode tracked (`ESC =`/`ESC >`).
- **Cross-platform secrets**: Unix AES-256-GCM (`file:` prefix) using a mode
  0600 per-user key file; Windows DPAPI unchanged.

- **X11 forwarding** (`ssh.rs`): when `DISPLAY` is set, interactive SSH
  sessions request `x11-req` (MIT-MAGIC-COOKIE-1, optional
  `DECKTERM_X11_COOKIE`) and `server_channel_open_x11` bridges server-opened
  channels to the local X server TCP port; endpoint parsing is unit tested.
- **AWS SSO device flow** (`aws_sso.rs`, EC2 dialog): register public OIDC
  client, device authorization, poll token, write AWS-CLI-compatible
  `~/.aws/sso/cache/<sha1(startUrl)>.json`; E2E against a mock OIDC server.
- **Agent transcripts** (`agent.rs`): parse Claude Code
  `~/.claude/projects/*/*.jsonl` and Codex rollout JSONL for real token/cost
  usage, fetched over SSH when tmux capture lacks usage.
- **SFTP**: progress callbacks/bar with byte counters, chmod (octal), symlink
  creation; recursive progress E2E.
- **MCP**: prompts list/get and HTTP headers; monitoring histories persisted per
  profile; Windows toast notifications in addition to beeps.

## Known limitations / roadmap

- **Windows-first:** local PTYs use ConPTY and voice uses SAPI/System.Speech;
  Unix secret encryption compiles behind `cfg(not(windows))` but Unix/macOS
  builds and voice backends are not exercised in this environment.
- **Tunnels:** local `-L`, dynamic `-D`, and remote `-R` are implemented; no
  X11 forwarding.
- **AI/agents:** OpenAI-compatible only; agent protocol hooks / token streaming
  from Claude/Codex are not integrated (approval detection and usage parsing
  are output-based); no automatic remote agent-daemon provisioning.
- **EC2/SSM:** built-in SigV4 inventory + cached SSO role credential exchange;
  no interactive SSO device-login UI; SSM terminal sessions still require AWS
  CLI + `session-manager-plugin` (no native SSM WebSocket protocol).
- **SFTP:** no percentage progress bar or chmod/symlink creation; symlink
  download follows regular files.
- **Monitoring/approvals:** monitor history is in-memory; approval cue is a
  beep rather than an OS toast; MCP OAuth/prompts and HTTP server pushes are
  not implemented.
- **Mux daemon:** scrollback is retained across attach/detach in memory, not
  across daemon restart; daemon-owned local shells default unless
  `--daemon --shell` is given; auth token is a shared secret (no TLS).
- **Keypad:** DEC application-keypad mode is tracked, but egui maps numpad and
  top-row digits to the same `Key`, so alternate keypad encodings are not sent.
- **Fonts/CJK:** wide glyphs are scaled to two cells, but exact pixel alignment
  still depends on fallback font metrics.
- **Testing:** unit + integration suites cover the above including ProxyJump,
  remote `-R`, HTTP/SSE MCP, AI tool calling, RAG, agent usage/worktrees,
  recursive SFTP, mux auth, and GUI headless rendering. The Docker EC2 stand-in
  (`tests/tmux_e2e_docker.rs`, `scripts/e2e-docker.sh`) is prepared but Docker
  is unavailable on this machine; a physical microphone and live AWS account
  were not available (WAV dictation and mock AWS endpoints are tested).
