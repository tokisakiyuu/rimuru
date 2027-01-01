//! Standalone tools and the shell bindings that open them in ordinary panes.

use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};
use rimuru_lens::FileLocation;
use rimuru_protocol::{PaneInfo, Reply, Request, SendMode, call};
use tokio::net::UnixStream;

use crate::{Host, Signals, Tool, view, write_clipboard};

#[derive(Default)]
pub struct ToolOptions {
    pub source: Option<String>,
    pub path: Option<PathBuf>,
    pub line: Option<usize>,
    pub end_line: Option<usize>,
    pub column: Option<usize>,
}

pub(crate) async fn launch(
    tool: Tool,
    source: &str,
    target: &str,
    location: Option<(&Path, FileLocation)>,
) -> Result<()> {
    let exe = env::current_exe()?;
    let tool_name = match tool {
        Tool::Git => "git",
        Tool::Files => "files",
    };
    let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
    let mut command = format!(
        "exec {} run-tool {} --source {}",
        quote(
            exe.to_str()
                .context("Rimuru executable path must be UTF-8")?
        ),
        tool_name,
        quote(source),
    );
    if let Some((path, location)) = location {
        command.push_str(" --path ");
        command.push_str(&quote(path.to_str().context("tool path must be UTF-8")?));
        for (argument, number) in [
            ("--line", location.row),
            ("--end-line", location.end_row),
            ("--column", location.col),
        ] {
            if let Some(number) = number {
                command.push_str(&format!(" {argument} {number}"));
            }
        }
    }
    let target = target.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"exec "$0" pane split "$1" --focus --cmd "$2" --tool "$3""#)
            .arg(exe)
            .arg(target)
            .arg(command)
            .arg(tool_name)
            .env_remove("RIMURU_SPACE")
            .output()
    })
    .await??;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

async fn pane_info(rpc: &mut UnixStream, pane: &str) -> Result<PaneInfo> {
    match call(rpc, &Request::PaneInfo { pane: pane.into() }).await? {
        Reply::PaneDetails { pane, .. } => Ok(pane),
        _ => bail!("unexpected pane details reply"),
    }
}

pub async fn run_tool(socket: &Path, tool: Tool, options: ToolOptions) -> Result<()> {
    let caller = env::var("RIMURU_PANE").ok().filter(|pane| !pane.is_empty());
    let source = options
        .source
        .clone()
        .or_else(|| {
            env::var("RIMURU_REFERRER_PANE")
                .ok()
                .filter(|pane| !pane.is_empty())
        })
        .or_else(|| caller.clone());
    let mut rpc = if source.is_some() || caller.is_some() {
        Some(
            UnixStream::connect(socket)
                .await
                .context("connect to Rimuru daemon")?,
        )
    } else {
        None
    };
    let original = if let Some((rpc, caller)) = rpc.as_mut().zip(caller.as_deref()) {
        Some(pane_info(rpc, caller).await?.presentation)
    } else {
        None
    };
    let cells =
        env::var_os("RIMURU_LENS_IMAGE_CELLS").as_deref() == Some(std::ffi::OsStr::new("1"));
    let result = async {
        if let Some((rpc, caller)) = rpc.as_mut().zip(caller.as_deref()) {
            call(
                rpc,
                &Request::PaneTool {
                    pane: caller.into(),
                    tool: Some(tool),
                },
            )
            .await?;
            if !cells {
                call(
                    rpc,
                    &Request::PaneKittyGraphics {
                        pane: caller.into(),
                        enabled: true,
                    },
                )
                .await?;
            }
        }
        browser(
            tool,
            options,
            rpc.as_mut(),
            source.as_deref(),
            cells,
            caller.as_deref(),
        )
        .await
    }
    .await;
    if let Some(((rpc, caller), original)) = rpc.as_mut().zip(caller).zip(original) {
        let _ = call(
            rpc,
            &Request::PaneTool {
                pane: caller.clone(),
                tool: original.tool,
            },
        )
        .await;
        let _ = call(
            rpc,
            &Request::PaneKittyGraphics {
                pane: caller,
                enabled: original.kitty_graphics,
            },
        )
        .await;
    }
    result
}

async fn browser(
    tool: Tool,
    options: ToolOptions,
    mut rpc: Option<&mut UnixStream>,
    source: Option<&str>,
    cells: bool,
    caller: Option<&str>,
) -> Result<()> {
    let source_info = if let Some((rpc, source)) = rpc.as_deref_mut().zip(source) {
        Some(pane_info(rpc, source).await?)
    } else {
        None
    };
    let cwd = source_info
        .as_ref()
        .map_or_else(env::current_dir, |pane| Ok(pane.cwd.clone().into()))?;
    let mut lens = rimuru_lens::Lens::new(cwd);
    lens.select_tab(if tool == Tool::Git {
        rimuru_lens::Tab::Git
    } else {
        rimuru_lens::Tab::Files
    });
    lens.set_review_enabled(
        source_info
            .as_ref()
            .is_some_and(|pane| pane.agent_status.is_some()),
    );
    if let Some(path) = &options.path {
        lens.open_reference_path(
            path,
            FileLocation {
                row: options.line,
                end_row: options.end_line,
                col: options.column,
            },
        )?;
    }
    let _host = Host::open(caller.is_none())?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut graphics = rimuru_lens::Graphics::new();
    let mut signals = Signals::new()?;
    let mut events = EventStream::new();
    let mut reported_tool = tool;
    let mut focused = true;
    loop {
        let active_tool = if lens.tab() == rimuru_lens::Tab::Files {
            Tool::Files
        } else {
            Tool::Git
        };
        if active_tool != reported_tool
            && let Some((rpc, pane)) = rpc.as_deref_mut().zip(caller)
        {
            call(
                rpc,
                &Request::PaneTool {
                    pane: pane.into(),
                    tool: Some(active_tool),
                },
            )
            .await?;
            reported_tool = active_tool;
        }
        let mut picture = None;
        terminal.draw(|frame| {
            picture = lens.draw(frame, frame.area(), view::STATUSBAR_BACKGROUND, focused);
            if lens.help_area(frame.area()).is_some() {
                lens.draw_help(frame, view::HELP_STYLE);
                picture = None;
            }
            if cells && let Some(area) = picture {
                lens.draw_image_cells(frame, area);
            }
        })?;
        if !cells {
            graphics.show(&lens, picture)?;
        }
        let event = tokio::select! {
            _ = signals.recv() => break,
            event = events.next() => event.transpose()?,
        };
        let Some(event) = event else { break };
        if matches!(event, Event::Resize(..)) {
            graphics.resize()?;
        }
        match event {
            Event::FocusGained => focused = true,
            Event::FocusLost => focused = false,
            _ => {}
        }
        let yank = match lens.event(event) {
            rimuru_lens::Effect::None => continue,
            rimuru_lens::Effect::Close => break,
            rimuru_lens::Effect::CopyPath(path) => path.into_os_string().into_encoded_bytes(),
            rimuru_lens::Effect::CopyText(text) => text.into_bytes(),
            rimuru_lens::Effect::Draft { text, close } => {
                if let Some((rpc, source)) = rpc.as_deref_mut().zip(source) {
                    match call(
                        rpc,
                        &Request::Send {
                            pane: source.into(),
                            text,
                            mode: SendMode::BracketedPaste,
                            require_agent: true,
                            enter: false,
                        },
                    )
                    .await
                    {
                        Ok(_) if close => break,
                        Ok(_) => lens.set_status("Review inserted into the agent's draft.".into()),
                        Err(error) => lens.set_status(error.to_string()),
                    }
                }
                continue;
            }
        };
        let mut out = io::stdout().lock();
        write_clipboard(&mut out, yank)?;
        out.flush()?;
        break;
    }
    graphics.clear()?;
    Ok(())
}
