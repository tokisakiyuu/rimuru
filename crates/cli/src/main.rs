use std::{
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use clap_complete::{CompleteEnv, env::EnvCompleter};
use rimuru_protocol::{Direction, Reply, Request, SendMode, call};
use serde::Serialize;
use serde_json::json;
use tokio::net::UnixStream;

mod completion;

use completion::{Target, ids};

const COMPLETION_ENV: &str = "RIMURU_COMPLETE";

#[derive(Parser)]
#[command(name = "ru", version, about = "Rimuru terminal workspaces")]
struct Cli {
    /// Print the agent delegation guide.
    #[arg(long)]
    skill: bool,
    /// Target Space for commands and the initial TUI view.
    #[arg(long, global = true, env = "RIMURU_SPACE", add = ids(Target::Space))]
    space: Option<String>,
    /// Use human-readable output. Also enabled by RIMURU_PRETTY_OUTPUT=1.
    #[arg(long, global = true)]
    pretty: bool,
    #[arg(long, global = true, hide = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Mode>,
}

#[derive(Subcommand)]
enum Mode {
    /// Print the agent delegation guide.
    Skill,
    /// Generate shell completions.
    Completions {
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Manage the background daemon.
    Daemon {
        #[command(subcommand)]
        command: Daemon,
    },
    /// Print a pane's context as JSON. Defaults to the calling pane.
    Context {
        /// Select a single field from the terminal context.
        #[arg(value_enum)]
        field: Option<ContextField>,
        /// Look up this pane instead of the calling pane.
        #[arg(long, value_name = "PANE_ID", add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Render a tool in the current terminal.
    RunTool {
        #[arg(value_enum)]
        tool: ToolName,
        #[arg(long, value_name = "PANE_ID", add = ids(Target::Pane))]
        source: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
        #[arg(long)]
        column: Option<usize>,
    },
    /// Manage panes and their layout.
    Pane {
        #[command(subcommand)]
        command: Pane,
    },
    /// Manage delegated agents in background PTYs.
    Agent {
        #[command(subcommand)]
        command: Agent,
    },
    /// Manage tabs in a Space.
    Tab {
        #[command(subcommand)]
        command: Tab,
    },
    /// Manage project Spaces.
    Space {
        #[command(subcommand)]
        command: Space,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CompletionShell {
    Fish,
}

#[derive(Subcommand)]
enum Daemon {
    /// Start the daemon in the background.
    Start,
    /// Stop the daemon and start it again, restoring saved workspaces.
    Restart,
    /// Stop the daemon and all managed PTYs.
    Stop,
    #[command(hide = true)]
    Serve,
}

#[derive(Clone, Copy, ValueEnum)]
enum ToolName {
    Git,
    Files,
}

impl From<ToolName> for rimuru_tui::Tool {
    fn from(tool: ToolName) -> Self {
        match tool {
            ToolName::Git => Self::Git,
            ToolName::Files => Self::Files,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
enum ContextField {
    Pane,
    Tab,
    Space,
    #[value(alias = "session-id")]
    Session,
}

#[derive(Clone, Copy, ValueEnum)]
enum SplitDirection {
    #[value(alias = "horizontal")]
    Right,
    #[value(alias = "vertical")]
    Down,
}

impl From<SplitDirection> for Direction {
    fn from(direction: SplitDirection) -> Self {
        match direction {
            SplitDirection::Right => Self::Horizontal,
            SplitDirection::Down => Self::Vertical,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum InputMode {
    /// Send the text as terminal input.
    Raw,
    /// Paste using the terminal's current paste mode.
    Paste,
    /// Require the target application to accept bracketed paste.
    BracketedPaste,
}

impl From<InputMode> for SendMode {
    fn from(mode: InputMode) -> Self {
        match mode {
            InputMode::Raw => Self::Raw,
            InputMode::Paste => Self::Paste,
            InputMode::BracketedPaste => Self::BracketedPaste,
        }
    }
}

#[derive(Subcommand)]
enum Pane {
    /// Create a shell or run a command in a new tab.
    New {
        #[arg(long, value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        cmd: Option<String>,
    },
    /// Split a pane and print the new Pane ID. Defaults to the calling pane.
    Split {
        #[arg(add = ids(Target::Pane))]
        pane: Option<String>,
        #[arg(long, value_enum, default_value = "right")]
        direction: SplitDirection,
        #[arg(long, value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        cmd: Option<String>,
        /// Set the initial display name for the pane.
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_enum, hide = true)]
        tool: Option<ToolName>,
        /// Focus the new pane in the attached TUI.
        #[arg(long)]
        focus: bool,
    },
    /// Move a pane next to another pane in the same Space.
    Move {
        #[arg(add = ids(Target::Pane))]
        pane: String,
        #[arg(long, value_name = "PANE_ID", add = ids(Target::Pane))]
        to: String,
        #[arg(long, value_enum, default_value = "right")]
        direction: SplitDirection,
    },
    /// Set the pane branch's percentage of its nearest tiled split.
    Resize {
        #[arg(add = ids(Target::Pane))]
        pane: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..100))]
        percent: u16,
        /// Resize the nearest split that runs in this direction.
        #[arg(long, value_enum)]
        axis: Option<SplitDirection>,
    },
    /// Exchange the layout positions of two panes in a Space.
    Swap {
        #[arg(add = ids(Target::Pane))]
        first: String,
        #[arg(add = ids(Target::Pane))]
        second: String,
    },
    /// Focus a pane in the attached TUI.
    Focus {
        #[arg(add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Show pane metadata and the last PTY size as JSON.
    Info {
        #[arg(add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// List panes in a Space or Tab.
    Ls {
        #[arg(long, value_name = "TAB_ID", add = ids(Target::Tab))]
        tab: Option<String>,
        /// Include background child-agent panes.
        #[arg(long)]
        include_agents: bool,
    },
    /// Stream PTY output as JSON lines, or as raw bytes with --pretty.
    Stream {
        #[arg(add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Print a viewport snapshot, with styles and detected hyperlink ranges, as JSON.
    Inspect {
        #[arg(add = ids(Target::Pane))]
        pane: Option<String>,
        #[arg(long)]
        page_up: bool,
    },
    /// Set or clear a pane's display name.
    Title {
        title: Option<String>,
        #[arg(long, add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Enable or disable mouse hit testing for a pane.
    PointerEvents {
        #[arg(value_enum)]
        state: Switch,
        #[arg(long, add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Enable or disable the multiplexer prefix in a pane.
    Prefix {
        #[arg(value_enum)]
        state: Switch,
        #[arg(long, add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Enable forwarding of Kitty images from this pane.
    KittyGraphics {
        #[arg(value_enum)]
        state: Switch,
        #[arg(long, add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Capture the latest lines of terminal text.
    Capture {
        #[arg(add = ids(Target::Pane))]
        pane_id: String,
        #[arg(long, default_value_t = 200)]
        lines: usize,
    },
    /// Send text from an argument or stdin to a pane.
    Send {
        #[arg(add = ids(Target::Pane))]
        pane_id: String,
        #[arg(allow_hyphen_values = true)]
        text: Option<String>,
        /// Read input from stdin, including when stdin is a terminal.
        #[arg(long, conflicts_with = "text")]
        stdin: bool,
        #[arg(long, value_enum, default_value = "raw")]
        mode: InputMode,
        /// Require a detected agent in a main pane.
        #[arg(long)]
        require_agent: bool,
        /// Press Enter after delivering the input.
        #[arg(long)]
        enter: bool,
    },
    /// Close a pane and its PTY.
    #[command(visible_alias = "close")]
    Kill {
        #[arg(add = ids(Target::Pane))]
        pane_id: String,
    },
}

#[derive(Subcommand)]
enum Agent {
    /// Bind a native harness session ID to a pane. Defaults to the calling pane.
    BindSession {
        session_id: String,
        /// Identify the harness explicitly when OSC 7501 does not report its type.
        #[arg(long, add = completion::harnesses())]
        harness: Option<String>,
        #[arg(long, value_name = "PANE_ID", add = ids(Target::Pane))]
        pane: Option<String>,
    },
    /// Start a child agent and print its ID.
    Spawn {
        #[arg(long, env = "RIMURU_PANE", add = ids(Target::Pane))]
        parent: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Submit a prompt to a ready child agent.
    Send {
        #[arg(add = ids(Target::Agent))]
        id: String,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Wait for the submitted turn to settle, or for a new agent to become ready.
    Wait {
        #[arg(add = ids(Target::Agent))]
        id: String,
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Read a child agent's terminal output.
    Read {
        #[arg(add = ids(Target::Agent))]
        id: String,
        #[arg(long, default_value_t = 200)]
        lines: usize,
    },
    /// Close a child agent and its descendants.
    Close {
        #[arg(add = ids(Target::Agent))]
        id: String,
    },
}

#[derive(Subcommand)]
enum Tab {
    /// Create a tab with a shell or command and print the Tab ID.
    New {
        #[arg(long, value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        cmd: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    /// Show a tab and its panes as JSON.
    Info {
        #[arg(add = ids(Target::Tab))]
        id: String,
    },
    /// Rename a tab. Omit the name to restore its automatic number.
    Rename {
        #[arg(add = ids(Target::Tab))]
        id: String,
        name: Option<String>,
    },
    /// Move a tab to a one-based position in its Space.
    Move {
        #[arg(add = ids(Target::Tab))]
        id: String,
        position: usize,
    },
    /// Exchange two tabs in a Space.
    Swap {
        #[arg(add = ids(Target::Tab))]
        first: String,
        #[arg(add = ids(Target::Tab))]
        second: String,
    },
    /// Switch to a tab in the attached TUI.
    Focus {
        #[arg(add = ids(Target::Tab))]
        id: String,
    },
    /// Close a tab and all its panes.
    Close {
        #[arg(add = ids(Target::Tab))]
        id: String,
    },
    /// List all tabs in a Space in layout order.
    Ls {
        /// List tabs in the Space containing this tab.
        #[arg(long, value_name = "TAB_ID", add = ids(Target::Tab))]
        tab: Option<String>,
    },
}

#[derive(Subcommand)]
enum Space {
    /// Open a project directory with a shell.
    New {
        #[arg(default_value = ".", value_hint = clap::ValueHint::DirPath)]
        cwd: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Create a detached Git worktree at HEAD and open it in a new Space.
    Worktree {
        #[arg(default_value = ".", value_hint = clap::ValueHint::DirPath)]
        cwd: PathBuf,
    },
    /// List known Spaces.
    Ls,
    /// Show a Space and its layout as JSON.
    Info {
        #[arg(add = ids(Target::Space))]
        id: Option<String>,
    },
    /// Switch to a Space in the attached TUI.
    Focus {
        #[arg(add = ids(Target::Space))]
        id: Option<String>,
    },
    /// Close a Space's terminals and keep its snapshot for 30 days.
    Archive {
        #[arg(add = ids(Target::Space))]
        id: Option<String>,
    },
    /// List archived Spaces and their cleanup status.
    Archives,
    /// Restore an archived Space before cleanup begins.
    Unarchive {
        #[arg(add = ids(Target::Archive))]
        id: String,
    },
    /// Rename a Space.
    Rename {
        #[arg(add = ids(Target::Space))]
        id: String,
        name: String,
    },
    /// Close a Space and all of its panes.
    Close {
        #[arg(add = ids(Target::Space))]
        id: Option<String>,
    },
}

fn main() {
    CompleteEnv::with_factory(Cli::command)
        .var(COMPLETION_ENV)
        .complete();
    run_cli();
}

#[tokio::main(flavor = "current_thread")]
async fn run_cli() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                error.exit();
            }
            let args: Vec<_> = std::env::args_os()
                .skip(1)
                .take_while(|arg| arg != "--")
                .collect();
            if args.iter().any(|arg| arg == "--pretty")
                || (pretty_env() && !args.iter().any(|arg| arg == "--json"))
            {
                error.exit();
            }
            let _ = write_json(
                io::stderr().lock(),
                json!({ "error": error.to_string() }),
                false,
            );
            std::process::exit(error.exit_code());
        }
    };
    let pretty = cli.pretty || (!cli.json && pretty_env());
    let interactive = !cli.skill
        && matches!(
            cli.command,
            None | Some(Mode::RunTool { .. })
                | Some(Mode::Daemon {
                    command: Daemon::Serve
                })
        );
    if let Err(error) = run(cli, pretty).await
        && !error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
    {
        if pretty || interactive {
            eprintln!("ru: {error:#}");
        } else {
            let _ = write_json(
                io::stderr().lock(),
                json!({ "error": format!("{error:#}") }),
                false,
            );
        }
        std::process::exit(1);
    }
}

fn pretty_env() -> bool {
    std::env::var_os("RIMURU_PRETTY_OUTPUT").as_deref() == Some(std::ffi::OsStr::new("1"))
}

async fn run(cli: Cli, pretty: bool) -> Result<()> {
    if cli.skill || matches!(cli.command, Some(Mode::Skill)) {
        anyhow::ensure!(
            cli.command.is_none() || matches!(cli.command, Some(Mode::Skill)),
            "--skill does not take a subcommand"
        );
        let mut out = io::stdout().lock();
        let skill = include_str!("../../../skills/rimuru/SKILL.md");
        let (_, guide) = skill.split_once("\n---\n").expect("skill frontmatter");
        let guide = guide.trim_start();
        return if pretty {
            out.write_all(guide.as_bytes()).map_err(Into::into)
        } else {
            write_json(out, json!({ "skill": guide }), false)
        };
    }
    if let Some(Mode::Completions {
        shell: CompletionShell::Fish,
    }) = cli.command
    {
        let executable = std::env::current_exe().context("locate the Rimuru executable")?;
        let executable = executable
            .to_str()
            .context("Rimuru executable path must be UTF-8")?;
        let mut script = Vec::new();
        clap_complete::env::Fish.write_registration(
            COMPLETION_ENV,
            "ru",
            "ru",
            executable,
            &mut script,
        )?;
        let mut out = io::stdout().lock();
        return if pretty {
            out.write_all(&script).map_err(Into::into)
        } else {
            write_json(
                out,
                json!({ "completion": String::from_utf8(script)? }),
                false,
            )
        };
    }
    let (home, socket) = rimuru_daemon::paths()?;
    let space = cli.space;
    let command = match cli.command {
        Some(Mode::Daemon { command }) => {
            match command {
                Daemon::Start => connect(&home, &socket).await.map(drop),
                Daemon::Restart => {
                    rimuru_daemon::stop(&home, &socket).await?;
                    connect(&home, &socket).await.map(drop)
                }
                Daemon::Stop => rimuru_daemon::stop(&home, &socket).await,
                Daemon::Serve => return rimuru_daemon::serve(home, socket).await,
            }?;
            return output(io::stdout().lock(), Reply::Ok, pretty, "text");
        }
        Some(Mode::Context { field, pane }) => {
            let pane = target_pane(pane)?;
            let mut rpc = connect(&home, &socket).await?;
            let Reply::Current(context) = call(&mut rpc, &Request::Current { pane }).await? else {
                bail!("unexpected current terminal reply");
            };
            let out = io::stdout().lock();
            let (key, value) = match field {
                Some(ContextField::Pane) => ("pane", context.pane),
                Some(ContextField::Tab) => ("tab", context.tab),
                Some(ContextField::Space) => ("space", context.space),
                Some(ContextField::Session) => (
                    "session_id",
                    context.session_id.with_context(|| {
                        format!("pane {} has no bound session ID", context.pane)
                    })?,
                ),
                None => return write_json(out, context, pretty),
            };
            return write_text(out, key, &value, pretty);
        }
        Some(Mode::RunTool {
            tool,
            source,
            path,
            line,
            end_line,
            column,
        }) => {
            return rimuru_tui::run_tool(
                &socket,
                tool.into(),
                rimuru_tui::ToolOptions {
                    source,
                    path,
                    line,
                    end_line,
                    column,
                },
            )
            .await;
        }
        Some(command) => command,
        None => {
            anyhow::ensure!(
                std::env::var_os("RIMURU_PANE").is_none_or(|pane| pane.is_empty()),
                "cannot attach the Rimuru TUI from inside a Rimuru pane"
            );
            anyhow::ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "attach requires an interactive terminal"
            );
            drop(connect(&home, &socket).await?);
            return rimuru_tui::run(&socket, space.as_deref()).await;
        }
    };
    let mut timeout = None;
    let mut info_id = None;
    let mut focus_new = false;
    let request = match command {
        Mode::Skill
        | Mode::Completions { .. }
        | Mode::Daemon { .. }
        | Mode::Context { .. }
        | Mode::RunTool { .. } => {
            unreachable!()
        }
        Mode::Pane { command } => match command {
            Pane::New { cwd, cmd } => Request::PaneNew {
                space,
                cwd: cwd.map(path_from_caller).transpose()?,
                follow_pane: None,
                referrer_pane: target_pane(None).ok(),
                cmd,
                status_title: None,
                tool: None,
                split: None,
            },
            Pane::Split {
                pane,
                direction,
                cwd,
                cmd,
                title,
                tool,
                focus,
            } => {
                focus_new = focus;
                let pane = target_pane(pane)?;
                Request::PaneNew {
                    space: None,
                    cwd: cwd.map(path_from_caller).transpose()?,
                    follow_pane: Some(pane.clone()),
                    referrer_pane: None,
                    cmd,
                    status_title: title,
                    tool: tool.map(Into::into),
                    split: Some((pane, direction.into())),
                }
            }
            Pane::Move {
                pane,
                to,
                direction,
            } => Request::PaneMove {
                pane,
                target: to,
                direction: direction.into(),
            },
            Pane::Resize {
                pane,
                axis,
                percent,
            } => Request::PaneResize {
                pane,
                axis: axis.map(Into::into),
                percent,
            },
            Pane::Swap { first, second } => Request::PaneSwap {
                space,
                first,
                second,
                expected_rev: None,
            },
            Pane::Focus { pane } => Request::Select {
                space: None,
                tab: None,
                pane: Some(target_pane(pane)?),
            },
            Pane::Info { pane } => Request::PaneInfo {
                pane: target_pane(pane)?,
            },
            Pane::Ls {
                tab,
                include_agents,
            } => Request::PaneList {
                space,
                tab,
                include_agents,
            },
            Pane::Stream { pane } => {
                let pane = target_pane(pane)?;
                let mut rpc = connect(&home, &socket).await?;
                let Reply::Ok = call(&mut rpc, &Request::PaneStream { pane }).await? else {
                    bail!("unexpected pane stream reply");
                };
                let mut out = io::stdout().lock();
                while let Some(reply) = rimuru_protocol::read_frame(&mut rpc).await? {
                    match reply {
                        Reply::PaneOutput(bytes) => {
                            if pretty {
                                out.write_all(&bytes)?;
                            } else {
                                write_json(&mut out, json!({ "bytes": bytes }), false)?;
                            }
                            out.flush()?;
                        }
                        Reply::Error(error) => bail!("{error}"),
                        _ => bail!("unexpected pane stream reply"),
                    }
                }
                return Ok(());
            }
            Pane::Inspect { pane, page_up } => Request::CopyStart {
                pane: target_pane(pane)?,
                page_up,
                inspect: true,
            },
            Pane::Title { title, pane } => Request::PaneTitle {
                pane: target_pane(pane)?,
                title,
            },
            Pane::PointerEvents { state, pane } => Request::PanePointer {
                pane: target_pane(pane)?,
                passthrough: matches!(state, Switch::Off),
            },
            Pane::Prefix { state, pane } => Request::PanePrefix {
                pane: target_pane(pane)?,
                passthrough: matches!(state, Switch::Off),
            },
            Pane::KittyGraphics { state, pane } => Request::PaneKittyGraphics {
                pane: target_pane(pane)?,
                enabled: matches!(state, Switch::On),
            },
            Pane::Capture { pane_id, lines } => Request::Capture {
                pane: pane_id,
                lines,
            },
            Pane::Send {
                pane_id,
                text,
                stdin,
                mode,
                require_agent,
                enter,
            } => {
                let text = match text {
                    Some(text) => text,
                    None => {
                        anyhow::ensure!(
                            stdin || !io::stdin().is_terminal(),
                            "provide text or use --stdin"
                        );
                        let mut text = String::new();
                        io::stdin()
                            .take(1024 * 1024 + 1)
                            .read_to_string(&mut text)?;
                        anyhow::ensure!(text.len() <= 1024 * 1024, "pane input exceeds 1 MiB");
                        text
                    }
                };
                Request::Send {
                    pane: pane_id,
                    text,
                    enter,
                    mode: mode.into(),
                    require_agent,
                }
            }
            Pane::Kill { pane_id } => Request::PaneKill { pane: pane_id },
        },
        Mode::Agent { command } => match command {
            Agent::BindSession {
                session_id,
                pane,
                harness,
            } => Request::AgentBindSession {
                pane: target_pane(pane)?,
                session_id,
                harness,
            },
            Agent::Spawn {
                parent,
                name,
                cwd,
                argv,
            } => Request::AgentSpawn {
                parent,
                name,
                cwd: cwd.map(path_from_caller).transpose()?,
                argv,
            },
            Agent::Send { id, text } => {
                timeout = Some(std::time::Duration::from_secs(30));
                Request::AgentSend { agent: id, text }
            }
            Agent::Wait {
                id,
                timeout: seconds,
            } => {
                timeout = seconds.map(std::time::Duration::from_secs);
                Request::AgentWait { agent: id }
            }
            Agent::Read { id, lines } => Request::AgentRead { agent: id, lines },
            Agent::Close { id } => Request::AgentClose { agent: id },
        },
        Mode::Tab { command } => match command {
            Tab::Ls { tab } => Request::TabList { space, tab },
            Tab::Info { id } => {
                info_id = Some(id.clone());
                Request::TabList {
                    space,
                    tab: Some(id),
                }
            }
            Tab::New { cwd, cmd, name } => Request::TabNew {
                space,
                cwd: cwd.map(path_from_caller).transpose()?,
                referrer: target_pane(None).ok(),
                cmd,
                name,
            },
            Tab::Rename { id, name } => Request::TabRename {
                space,
                tab: id,
                name,
                expected_rev: None,
            },
            Tab::Move { id, position } => Request::TabMove {
                space,
                tab: id,
                position,
            },
            Tab::Swap { first, second } => Request::TabSwap {
                space,
                first,
                second,
                expected_rev: None,
            },
            Tab::Focus { id } => Request::Select {
                space,
                tab: Some(id),
                pane: None,
            },
            Tab::Close { id } => Request::TabClose { space, tab: id },
        },
        Mode::Space { command } => match command {
            Space::New { cwd, name } => Request::SpaceNew {
                cwd: path_from_caller(cwd)?,
                name,
            },
            Space::Worktree { cwd } => Request::SpaceWorktree {
                cwd: Some(path_from_caller(cwd)?),
                pane: None,
            },
            Space::Ls => Request::Spaces,
            Space::Info { id } => {
                info_id = Some(target_space(id, space)?);
                Request::Spaces
            }
            Space::Focus { id } => Request::Select {
                space: id.or(space),
                tab: None,
                pane: None,
            },
            Space::Archive { id } => Request::SpaceArchive {
                space: id.or(space),
            },
            Space::Archives => Request::SpaceArchives,
            Space::Unarchive { id } => Request::SpaceUnarchive { space: id },
            Space::Rename { id, name } => Request::SpaceRename { space: id, name },
            Space::Close { id } => Request::SpaceClose {
                space: target_space(id, space)?,
            },
        },
    };
    let mut rpc = connect(&home, &socket).await?;
    if pretty && matches!(request, Request::SpaceWorktree { .. }) && io::stderr().is_terminal() {
        eprintln!("Creating worktree…");
    }
    let response = call(&mut rpc, &request);
    let reply = match timeout {
        Some(timeout) => tokio::time::timeout(timeout, response)
            .await
            .context("agent request timed out")??,
        None => response.await?,
    };
    if focus_new && let Reply::Id(pane) = &reply {
        call(
            &mut rpc,
            &Request::Select {
                space: None,
                tab: None,
                pane: Some(pane.clone()),
            },
        )
        .await?;
    }
    if let Some(id) = info_id {
        let value = match reply {
            Reply::Spaces(spaces) => spaces
                .into_iter()
                .find(|item| item.id == id)
                .map(serde_json::to_value)
                .transpose()?,
            Reply::Tabs(tabs) => tabs
                .into_iter()
                .find(|item| item.id == id)
                .map(serde_json::to_value)
                .transpose()?,
            _ => bail!("unexpected metadata reply"),
        }
        .with_context(|| format!("unknown ID {id:?}"))?;
        return write_json(io::stdout().lock(), value, pretty);
    }
    let text_key = if matches!(request, Request::AgentWait { .. }) {
        "status"
    } else {
        "text"
    };
    output(io::stdout().lock(), reply, pretty, text_key)
}

fn target_space(id: Option<String>, space: Option<String>) -> Result<String> {
    id.or(space)
        .context("select a Space with its ID or --space")
}

fn target_pane(pane: Option<String>) -> Result<String> {
    pane.or_else(|| {
        std::env::var("RIMURU_PANE")
            .ok()
            .filter(|pane| !pane.is_empty())
    })
    .context("no calling terminal; run this command inside a Rimuru terminal")
}

fn path_from_caller(path: PathBuf) -> Result<String> {
    std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("project paths must be UTF-8"))
}

fn output(mut out: impl Write, reply: Reply, pretty: bool, text_key: &str) -> Result<()> {
    match reply {
        Reply::Ok if pretty => writeln!(out, "ok")?,
        Reply::Ok => return write_json(out, json!({ "ok": true }), false),
        Reply::Id(id) => return write_text(out, "id", &id, pretty),
        Reply::Text(text) => return write_text(out, text_key, &text, pretty),
        Reply::Spaces(spaces) if !pretty => return write_json(out, spaces, false),
        Reply::Spaces(spaces) => {
            for space in spaces {
                writeln!(out, "{}\t{}\t{}", space.id, space.name, space.cwd)?;
            }
        }
        Reply::ArchivedSpaces(spaces) if !pretty => return write_json(out, spaces, false),
        Reply::ArchivedSpaces(spaces) => {
            for space in spaces {
                let status = if let Some(error) = space.cleanup_error.as_deref() {
                    error
                } else if space.purging {
                    "purging"
                } else {
                    "archived"
                };
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    space.id, space.name, space.cwd, space.expires_at, status
                )?;
            }
        }
        Reply::Tabs(tabs) if !pretty => return write_json(out, tabs, false),
        Reply::Tabs(tabs) => {
            for tab in tabs {
                writeln!(out, "{}\t{}\t{}", tab.id, tab.name, tab.panes.join(","))?;
            }
        }
        Reply::PaneInspection(inspection) => return write_json(out, inspection, pretty),
        Reply::PaneDetails { pane, size } => {
            return write_json(out, json!({ "pane": pane, "size": size }), pretty);
        }
        Reply::Panes(panes) if !pretty => return write_json(out, panes, false),
        Reply::Panes(panes) => {
            for pane in panes {
                let status = serde_json::to_value(pane.status)?;
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}",
                    pane.id,
                    status.as_str().unwrap_or_default(),
                    pane.title,
                    pane.cwd
                )?;
            }
        }
        reply => bail!("unexpected daemon reply: {reply:?}"),
    }
    Ok(())
}

fn write_text(mut out: impl Write, key: &str, text: &str, pretty: bool) -> Result<()> {
    if pretty {
        writeln!(out, "{text}")?;
        Ok(())
    } else {
        write_json(out, json!({ (key): text }), false)
    }
}

fn write_json(mut out: impl Write, value: impl Serialize, pretty: bool) -> Result<()> {
    let bytes = if pretty {
        serde_json::to_vec_pretty(&value)?
    } else {
        serde_json::to_vec(&value)?
    };
    out.write_all(&bytes)?;
    writeln!(out)?;
    Ok(())
}

async fn connect(home: &Path, socket: &Path) -> Result<UnixStream> {
    match UnixStream::connect(socket).await {
        Ok(stream) => return Ok(stream),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(error) => {
            return Err(error).with_context(|| format!("connect to {}", socket.display()));
        }
    }
    rimuru_daemon::spawn_detached(home, socket)?;
    rimuru_daemon::wait_for_socket(socket)
        .await
        .with_context(|| {
            format!(
                "daemon did not open {}; see {}",
                socket.display(),
                home.join("daemon.log").display()
            )
        })
}
