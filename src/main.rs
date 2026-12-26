use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use deckterm::{app, config, gui, mux};

#[derive(Parser, Debug)]
#[command(
    name = "deckterm",
    version,
    about = "Multi-session SSH terminal for running Claude/Codex on remote servers"
)]
struct Cli {
    /// Profile names to open as tabs (default: first profile in config).
    #[arg(value_name = "PROFILE")]
    profiles: Vec<String>,

    /// Path to the config file.
    #[arg(long, short = 'c')]
    config: Option<PathBuf>,

    /// List configured profiles and exit.
    #[arg(long)]
    list: bool,

    /// Open a local shell session (Windows ConPTY) in addition to any profiles.
    #[arg(long)]
    local: bool,

    /// Local shell to run for `--local` and new local tabs, e.g. `pwsh`,
    /// `powershell`, `wsl -d Ubuntu`, or a full path. Defaults to cmd.exe.
    #[arg(long, value_name = "SPEC")]
    shell: Option<String>,

    /// Run as a mux daemon: serve sessions over localhost so the UI can
    /// detach/reattach without losing them.
    #[arg(long)]
    daemon: bool,

    /// Attach to a running mux daemon instead of running sessions locally.
    #[arg(long)]
    attach: bool,

    /// Run the in-terminal TUI instead of the native GUI window.
    #[arg(long)]
    tui: bool,

    /// Mux daemon TCP port (default 9777).
    #[arg(long, default_value_t = mux::DEFAULT_PORT)]
    port: u16,
}

/// Hide the console window when a GUI-mode deckterm is double-clicked (when
/// its console belongs only to this process). Launched from an existing
/// terminal the parent shell is also attached, so the console is left alone.
#[cfg(windows)]
fn hide_own_console_for_gui() {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd.is_null() {
            return;
        }
        let mut pids = [0u32; 4];
        let count = GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32);
        if count <= 1 {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
fn hide_own_console_for_gui() {}

fn launched_for_console(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--tui" | "--daemon" | "--attach" | "--list" | "--help" | "-h" | "--version" | "-V"
        )
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if !launched_for_console(&raw_args) {
        hide_own_console_for_gui();
    }
    let cli = Cli::parse();
    let cfg_path = cli.config.unwrap_or_else(config::Config::default_path);
    let config = config::Config::load(&cfg_path)?;
    let saved_profiles = config.profiles.clone();
    let saved_layout = config.layout.clone();
    let saved_workspaces = config.workspaces.clone();
    let saved_ui = config.ui.clone();

    if cli.list {
        if config.profiles.is_empty() {
            println!("(no profiles configured in {})", cfg_path.display());
        }
        for p in &config.profiles {
            let auth = if p.key.is_some() { "key" } else { "password" };
            println!("{}\t{}@{}:{}\t({})", p.name, p.user, p.host, p.port, auth);
        }
        return Ok(());
    }

    if cli.daemon {
        let addr: SocketAddr = format!("127.0.0.1:{}", cli.port).parse()?;
        eprintln!("[deckterm] mux daemon listening on {addr}");
        return mux::run_daemon_with_shell(addr, cli.shell).await;
    }

    // Default: native GUI window (sidebar beside the terminal). The TUI in a
    // host terminal is still available with `--tui` (and for `--attach`).
    if !cli.tui && !cli.attach {
        // With no explicit profiles/local flag, the saved runtime state (open
        // tabs + workspace layout + focus/panel state) is restored by the GUI
        // (it re-creates the saved sessions itself).
        let restore_layout = cli.profiles.is_empty()
            && !cli.local
            && (saved_layout.is_some() || !saved_ui.tabs.is_empty());
        let specs = if restore_layout {
            Vec::new()
        } else {
            direct_specs(
                cli.profiles.clone(),
                cli.local,
                cli.shell.clone(),
                config.clone(),
                cfg_path.clone(),
            )?
        };
        return gui::run(
            specs,
            None,
            cli.shell,
            saved_profiles,
            cfg_path,
            if restore_layout { saved_layout } else { None },
            saved_workspaces,
            if restore_layout {
                saved_ui
            } else {
                config::UiState::default()
            },
        );
    }

    let mut terminal = ratatui::init();
    // ratatui::init only enables raw mode + alternate screen. Without mouse
    // capture crossterm never delivers click/scroll events, so the on-screen
    // buttons (sessions, + new, tabs, panel actions) would not be clickable.
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    // Release mouse capture on panic too (before ratatui's hook restores the
    // terminal), otherwise the shell is left in mouse-reporting mode.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        prev_hook(info);
    }));

    let result = if cli.attach {
        let addr = format!("127.0.0.1:{}", cli.port);
        let sessions = mux::list_sessions(&addr).await?;
        let specs: Vec<app::SessionSpec> = if sessions.is_empty() {
            // Nothing running yet: create sessions from the requested profiles
            // (SSH) or a single local shell.
            let mut specs = Vec::new();
            if cli.profiles.is_empty() {
                let (id, name) = mux::new_session(&addr, None).await?;
                specs.push(app::SessionSpec {
                    id,
                    name,
                    kind: app::SessionKind::Mux,
                });
            } else {
                for name in &cli.profiles {
                    let profile = config
                        .profiles
                        .iter()
                        .find(|p| &p.name == name)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("unknown profile '{name}'"))?;
                    let (id, sname) = mux::new_session(&addr, Some(profile)).await?;
                    specs.push(app::SessionSpec {
                        id,
                        name: sname,
                        kind: app::SessionKind::Mux,
                    });
                }
            }
            specs
        } else {
            sessions
                .into_iter()
                .map(|(id, name)| app::SessionSpec {
                    id,
                    name,
                    kind: app::SessionKind::Mux,
                })
                .collect()
        };
        app::App::run(
            &mut terminal,
            specs,
            Some(addr),
            None,
            saved_profiles.clone(),
            cfg_path.clone(),
        )
        .await
    } else {
        let specs = direct_specs(
            cli.profiles.clone(),
            cli.local,
            cli.shell.clone(),
            config.clone(),
            cfg_path.clone(),
        )?;
        app::App::run(
            &mut terminal,
            specs,
            None,
            cli.shell,
            saved_profiles.clone(),
            cfg_path.clone(),
        )
        .await
    };

    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// Build session specs for locally-owned sessions from the CLI + config.
fn direct_specs(
    profiles: Vec<String>,
    local: bool,
    shell: Option<String>,
    config: config::Config,
    cfg_path: PathBuf,
) -> Result<Vec<app::SessionSpec>> {
    let mut chosen: Vec<config::Profile> = if profiles.is_empty() {
        if local {
            // `deckterm --local` alone opens just a local shell, not the first
            // (possibly unreachable) SSH profile.
            Vec::new()
        } else {
            match config.profiles.first() {
                Some(p) => vec![p.clone()],
                None => bail!(
                    "no profiles configured; edit {} and add [[profiles]] entries, \
                     or pass profile names: deckterm <name>",
                    cfg_path.display()
                ),
            }
        }
    } else {
        let mut out = Vec::with_capacity(profiles.len());
        for name in &profiles {
            match config.profiles.iter().find(|p| &p.name == name) {
                Some(p) => out.push(p.clone()),
                None => {
                    let known: Vec<&str> =
                        config.profiles.iter().map(|p| p.name.as_str()).collect();
                    bail!(
                        "unknown profile '{name}' (configured: {})",
                        known.join(", ")
                    );
                }
            }
        }
        out
    };

    if local {
        chosen.push(config::Profile {
            name: "local".into(),
            host: "local".into(),
            user: std::env::var("USERNAME").unwrap_or_else(|_| "local".into()),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell,
            local: true,
            env: Default::default(),
        });
    }

    // Prompt for any profile that has neither key nor password (before raw mode).
    for p in &mut chosen {
        if !p.local && p.key.is_none() && p.password.is_none() {
            print!("password for {}@{}: ", p.user, p.host);
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            p.password = Some(line.trim_end_matches(['\r', '\n']).to_string());
        }
    }

    Ok(chosen
        .into_iter()
        .enumerate()
        .map(|(i, p)| app::SessionSpec {
            id: i,
            name: p.name.clone(),
            kind: app::SessionKind::Direct(p),
        })
        .collect())
}
