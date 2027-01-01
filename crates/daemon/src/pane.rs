use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::fd::{AsRawFd, BorrowedFd},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use portable_pty::{CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};
use rimuru_core::{Ghostty, OscEvent, TerminalEmulator};
use rimuru_protocol::{AgentBlocked, FrameUpdate, PaneFrame, PaneInfo, Size, Status};
use tokio::sync::mpsc;

use crate::{
    Message, Notification,
    reaper::{PaneChild, Reaper},
    recovery::PaneRecovery,
};

pub(crate) struct PaneRuntime {
    pub messages: mpsc::Sender<Message>,
    pub reaper: Reaper,
}

struct ProgramStatus {
    id: String,
    status: Status,
    app: Option<String>,
}

pub struct Pane {
    pub info: PaneInfo,
    pub recovery: PaneRecovery,
    pub resuming: bool,
    resume_ready: bool,
    pending_command: Option<String>,
    command_is_explicit: bool,
    sampled_foreground: Option<u32>,
    pub vt: Box<dyn TerminalEmulator>,
    pub size: Size,
    pub rev: u64,
    pub hold: Option<Instant>,
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<PaneChild>,
    reaper: Reaper,
    writer: Option<SyncSender<Vec<u8>>>,
    declared: Option<Status>,
    shell_status: Option<Status>,
    program_status: VecDeque<ProgramStatus>,
    running_command: bool,
    pub(crate) turn: Option<AgentTurn>,
    pub(crate) output_drained: bool,
    pub(crate) retain_on_exit: bool,
    pub(crate) shell_generation: u64,
    exit_status: Status,
    pub(crate) process_exit: Option<ExitStatus>,
    closed: Arc<AtomicBool>,
    last_output: Option<Instant>,
    animation: Option<u64>,
    clock: Instant,
    latest_frame: Option<PaneFrame>,
    previous_frame: Option<PaneFrame>,
}

#[derive(Clone, Copy)]
pub(crate) enum AgentTurn {
    Submitted,
    Working,
    Settled(Status),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ProcessIdentity {
    pid: u32,
    started: u64,
}

impl ProcessIdentity {
    fn capture(pid: u32) -> Option<Self> {
        let (started, exited) = process_lifetime(pid)?;
        (!exited).then_some(Self { pid, started })
    }

    pub fn exited(self) -> bool {
        match process_lifetime(self.pid) {
            Some((started, exited)) => exited || self.started != started,
            None => {
                // A failed metadata lookup alone does not establish process exit.
                (unsafe { libc::kill(self.pid as libc::pid_t, 0) }) == -1
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
        }
    }
}

pub(crate) enum Launch<'a> {
    Shell(Option<&'a str>, Option<&'a str>),
    Agent(&'a [String], &'a str),
    Worktree(&'a Path, Option<&'a str>),
    Resume {
        argv: &'a [String],
        child_agent: bool,
        origin: Option<&'a str>,
    },
    ChildRecoveryShell(Option<&'a str>),
}

pub(crate) struct FrozenCopy {
    pub pane: String,
    pub vt: Ghostty,
    size: Size,
    cwd: String,
}

impl FrozenCopy {
    pub fn frame(&mut self) -> Result<PaneFrame> {
        snapshot_frame(&mut self.vt, &self.pane, self.size, 0, Vec::new())
    }

    pub fn resize(&mut self, size: Size) -> Result<()> {
        if size != self.size {
            self.vt.resize(size)?;
            self.size = size;
        }
        Ok(())
    }

    pub fn inspect(&mut self, frame: PaneFrame) -> Result<rimuru_protocol::PaneInspection> {
        let (links, wrapped_rows) = self.vt.viewport_references()?;
        let (wrapped_prefix, wrapped_suffix) = self.vt.wrapped_viewport_edges(
            wrapped_rows.last().copied() == Some(frame.size.rows.saturating_sub(1)),
        )?;
        Ok(rimuru_protocol::PaneInspection {
            frame,
            links,
            cwd: self.cwd.clone(),
            wrapped_rows,
            wrapped_prefix,
            wrapped_suffix,
        })
    }
}

fn snapshot_frame(
    vt: &mut dyn TerminalEmulator,
    pane: &str,
    size: Size,
    rev: u64,
    mut rows: Vec<Arc<[rimuru_protocol::Cell]>>,
) -> Result<PaneFrame> {
    vt.update_cells(&mut rows)?;
    let cursor = vt.cursor()?;
    Ok(PaneFrame {
        id: pane.into(),
        rev,
        size,
        rows,
        cursor: cursor.as_ref().map(|cursor| cursor.position),
        cursor_style: cursor.map(|cursor| cursor.style),
        viewport_row: vt.viewport_row()?,
        images: vt.kitty_placements()?,
    })
}

impl Pane {
    pub fn freeze(&self) -> Result<FrozenCopy> {
        Ok(FrozenCopy {
            pane: self.info.id.clone(),
            vt: self.vt.freeze()?,
            size: self.size,
            cwd: self
                .foreground_dir()
                .unwrap_or_else(|| self.info.cwd.clone()),
        })
    }

    pub fn spawn(
        id: String,
        space: &str,
        space_dir: &Path,
        cwd: &Path,
        launch: Launch<'_>,
        socket: &Path,
        runtime: &PaneRuntime,
    ) -> Result<Self> {
        let shell = std::env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".into());
        let shell_name = Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("shell");
        let (title, running_command) = match &launch {
            Launch::Shell(command, _) => (command.unwrap_or(shell_name), command.is_some()),
            Launch::Agent(argv, _) | Launch::Resume { argv, .. } => (argv[0].as_str(), true),
            Launch::ChildRecoveryShell(_) => (shell_name, false),
            Launch::Worktree(..) => ("git", true),
        };
        let resuming = matches!(launch, Launch::Resume { .. });
        let child_agent = matches!(
            launch,
            Launch::Agent(..)
                | Launch::Resume {
                    child_agent: true,
                    ..
                }
                | Launch::ChildRecoveryShell(_)
        );
        let track_drain = resuming || matches!(launch, Launch::Agent(..) | Launch::Worktree(..));
        let command = match &launch {
            Launch::Shell(command, _) => command.map(str::to_owned),
            Launch::Agent(argv, _) => Some(shell_words::join(*argv)),
            Launch::Resume { .. } | Launch::ChildRecoveryShell(_) | Launch::Worktree(..) => None,
        };
        let origin = match launch {
            Launch::Shell(_, origin)
            | Launch::Resume { origin, .. }
            | Launch::ChildRecoveryShell(origin)
            | Launch::Worktree(_, origin) => origin,
            Launch::Agent(_, parent) => Some(parent),
        };
        let recovery = PaneRecovery {
            cwd: cwd.into(),
            builtin: None,
            referrer_pane: origin.map(str::to_owned),
            command,
            program: None,
            harness: None,
            session_id: None,
        };
        let mut pane = Self::new_terminal(id.clone(), title, recovery, runtime)?;
        pane.info.foreground_program = (!running_command).then(|| label(shell_name));
        pane.info.foreground_running = running_command;
        if running_command {
            pane.info.status = Status::Working;
        }
        pane.running_command = running_command;
        pane.resuming = resuming;
        pane.retain_on_exit = matches!(launch, Launch::Worktree(..));
        let size = pane.size;
        let pair = native_pty_system().openpty(pty_size(size))?;
        let fd = pair
            .master
            .as_raw_fd()
            .context("PTY has no Unix file descriptor")?;
        // The master remains owned by the pair. Each I/O thread keeps its own
        // descriptor while polling and drops it when the pane is closed.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        let read_fd = borrowed.try_clone_to_owned()?;
        let write_fd = borrowed.try_clone_to_owned()?;
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let mut builder = match launch {
            Launch::Shell(command, _) => {
                let mut builder = CommandBuilder::new(&shell);
                if let Some(command) = command {
                    builder.args(["-c", command]);
                } else {
                    builder.arg("-i");
                }
                builder
            }
            Launch::ChildRecoveryShell(_) => {
                let mut builder = CommandBuilder::new(&shell);
                builder.arg("-i");
                builder
            }
            Launch::Worktree(path, _) => {
                let mut builder = CommandBuilder::new("git");
                builder.args(["worktree", "add", "--detach", "--"]);
                builder.arg(path);
                builder.arg("HEAD");
                for name in crate::worktree::GIT_ENV_OVERRIDES {
                    builder.env_remove(name);
                }
                builder
            }
            Launch::Agent(argv, _) | Launch::Resume { argv, .. } => {
                let mut builder = CommandBuilder::new(&argv[0]);
                builder.args(&argv[1..]);
                builder
            }
        };
        builder.cwd(cwd);
        builder.env("TERM", "xterm-256color");
        builder.env("COLORTERM", "truecolor");
        builder.env("TERM_PROGRAM", "rimuru");
        // Ghostty VT reflows the pane. Default fish to letting the terminal
        // handle reflow and preserve any value already set by the caller.
        if builder.get_env("fish_handle_reflow").is_none() {
            builder.env("fish_handle_reflow", "0");
        }
        builder.env("RIMURU_PANE", &id);
        if let Some(origin) = origin {
            builder.env("RIMURU_REFERRER_PANE", origin);
        } else {
            builder.env_remove("RIMURU_REFERRER_PANE");
        }
        if child_agent {
            builder.env("RIMURU_CHILD_AGENT", "1");
        } else {
            builder.env_remove("RIMURU_CHILD_AGENT");
        }
        builder.env("RIMURU_SPACE", space);
        builder.env("RIMURU_SPACE_DIR", space_dir);
        builder.env("RIMURU_SOCKET", socket);
        let child = pair.slave.spawn_command(builder)?;
        drop(pair.slave);

        let (input, queue) = sync_channel::<Vec<u8>>(64);
        pane.master = Some(pair.master);
        pane.child = Some(child);
        pane.writer = Some(input);
        let closed = pane.closed.clone();
        let write_closed = closed.clone();
        thread::Builder::new()
            .name(format!("{id}-in"))
            .spawn(move || {
                for bytes in queue {
                    let mut pending = bytes.as_slice();
                    while !pending.is_empty() {
                        if !ready(write_fd.as_raw_fd(), libc::POLLOUT, &write_closed) {
                            return;
                        }
                        match writer.write(pending) {
                            Ok(0) => return,
                            Ok(n) => pending = &pending[n..],
                            Err(err) if retry_io(&err) => {}
                            Err(_) => return,
                        }
                    }
                }
            })?;
        let messages = runtime.messages.clone();
        thread::Builder::new()
            .name(format!("{id}-out"))
            .spawn(move || {
                let mut buffer = [0; 16384];
                while ready(read_fd.as_raw_fd(), libc::POLLIN, &closed) {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            if messages
                                .blocking_send(Message::Output(id.clone(), buffer[..n].to_vec()))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) if retry_io(&error) => {}
                        Err(_) => break,
                    }
                }
                if track_drain {
                    let _ = messages.blocking_send(Message::OutputDrained(id));
                }
            })?;
        Ok(pane)
    }

    pub fn builtin(id: String, recovery: PaneRecovery, runtime: &PaneRuntime) -> Result<Self> {
        let title = recovery
            .builtin
            .as_ref()
            .context("missing built-in pane")?
            .view
            .title();
        let mut pane = Self::new_terminal(id, title, recovery, runtime)?;
        pane.info.foreground_program = Some(title.into());
        Ok(pane)
    }

    fn new_terminal(
        id: String,
        title: &str,
        recovery: PaneRecovery,
        runtime: &PaneRuntime,
    ) -> Result<Self> {
        let info = PaneInfo {
            id: id.clone(),
            title: label(title),
            builtin: recovery.builtin.clone(),
            presentation: Default::default(),
            referrer_pane: recovery.referrer_pane.clone(),
            window_title: None,
            foreground_program: None,
            foreground_running: false,
            foreground_failed: false,
            status: Status::Idle,
            agent_status: None,
            agent_app: None,
            session_id: None,
            agent_completion: 0,
            cwd: recovery.cwd.to_string_lossy().into_owned(),
            git_ref: None,
        };
        let size = Size::default();
        let vt = Box::new(Ghostty::new(size)?);
        Ok(Self {
            info,
            resuming: false,
            resume_ready: false,
            pending_command: None,
            command_is_explicit: recovery.command.is_some(),
            recovery,
            sampled_foreground: None,
            vt,
            size,
            rev: 1,
            hold: None,
            master: None,
            child: None,
            reaper: runtime.reaper.clone(),
            writer: None,
            declared: None,
            shell_status: None,
            program_status: VecDeque::new(),
            running_command: false,
            turn: None,
            output_drained: false,
            retain_on_exit: false,
            shell_generation: 0,
            exit_status: Status::Done,
            process_exit: None,
            closed: Arc::new(AtomicBool::new(false)),
            last_output: None,
            animation: None,
            clock: Instant::now(),
            latest_frame: None,
            previous_frame: None,
        })
    }

    pub fn recovery_notice(
        id: String,
        record: PaneRecovery,
        runtime: &PaneRuntime,
        reason: &str,
    ) -> Result<Self> {
        let mut pane = Self::new_terminal(id, "Recovery", record, runtime)?;
        pane.info.status = Status::Error;
        pane.exit_status = Status::Error;
        pane.output_drained = true;
        pane.vt
            .feed_bytes(pane.recovery.hint(reason, false).as_bytes());
        Ok(pane)
    }

    pub fn is_recovery_notice(&self) -> bool {
        self.master.is_none()
    }

    fn foreground_group(&self) -> Option<libc::pid_t> {
        self.master.as_ref()?.process_group_leader()
    }

    pub fn record_binding(&mut self, session_id: String, harness: Option<&str>) {
        self.recovery.cwd = self
            .foreground_group()
            .filter(|pid| *pid > 0)
            .and_then(|pid| process_current_dir(pid as u32))
            .or_else(|| self.current_dir())
            .unwrap_or_else(|| PathBuf::from(&self.info.cwd));
        self.recovery.harness = harness
            .or_else(|| {
                self.info
                    .agent_app
                    .as_deref()
                    .and_then(rimuru_harness::find)
                    .map(|h| h.program)
            })
            .map(str::to_owned)
            .or_else(|| {
                // Preserve a known harness when the same session reports again.
                (self.recovery.session_id.as_deref() == Some(&session_id))
                    .then(|| self.recovery.harness.clone())
                    .flatten()
            });
        self.info.session_id = Some(session_id.clone());
        self.recovery.session_id = Some(session_id);
    }

    pub fn resume_failed(&self) -> bool {
        self.resuming
            && self.exited()
            && self.output_drained
            && (!self.resume_ready || self.exit_status != Status::Done)
    }

    pub fn current_dir(&self) -> Option<PathBuf> {
        if self.info.builtin.is_some() {
            return Some(self.recovery.cwd.clone());
        }
        self.child
            .as_ref()
            .and_then(|child| child.process_id())
            .and_then(process_current_dir)
    }

    pub fn foreground_dir(&self) -> Option<String> {
        let pid = self.foreground_group().filter(|pid| *pid > 0)?;
        Some(
            process_current_dir(pid as u32)?
                .to_string_lossy()
                .into_owned(),
        )
    }

    pub fn foreground_agent_process(&self) -> Option<ProcessIdentity> {
        self.info.agent_status?;
        let shell = self.child.as_ref()?.process_id()?;
        let foreground = self.foreground_group().filter(|pid| *pid > 0)? as u32;
        if foreground == shell
            || process_name(foreground)
                .as_deref()
                .is_some_and(|name| name.trim() == "ru")
        {
            return None;
        }
        ProcessIdentity::capture(foreground)
    }

    pub fn refresh_foreground_program(&mut self) -> bool {
        let child_pid = self.child.as_ref().and_then(|child| child.process_id());
        let foreground_pid = self
            .foreground_group()
            .filter(|&pid| pid > 0)
            .map(|pid| pid as u32);
        let running = self.child.is_some()
            && (self.running_command || foreground_pid.is_some_and(|pid| Some(pid) != child_pid));
        let pid = foreground_pid.or(child_pid);
        let name = pid
            .and_then(process_name)
            .map(|name| label(name.trim()))
            .filter(|name| !name.is_empty());
        if running && let Some(program) = &name {
            self.recovery.program = Some(program.clone());
        }
        // Process arguments are a fallback for shells that omit command-line reports.
        // A resumed agent's launch arguments must not replace its saved command.
        if !running {
            self.sampled_foreground = None;
        } else if !self.command_is_explicit
            && !self.resuming
            && let Some(pid) = foreground_pid.filter(|pid| Some(*pid) != child_pid)
            && (self.sampled_foreground != Some(pid) || name != self.info.foreground_program)
        {
            self.recovery.command = process_command(pid);
            self.sampled_foreground = Some(pid);
        }
        if self.info.foreground_program == name && self.info.foreground_running == running {
            return false;
        }
        self.info.foreground_program = name;
        self.info.foreground_running = running;
        true
    }

    pub fn refresh_current_dir(&mut self) -> bool {
        let Some(cwd) = self.current_dir() else {
            return false;
        };
        if self.recovery.session_id.is_none() {
            self.recovery.cwd.clone_from(&cwd);
        }
        let cwd = cwd.to_string_lossy();
        if self.info.cwd == cwd {
            return false;
        }
        self.info.cwd = cwd.into_owned();
        true
    }

    pub fn send(&self, bytes: Vec<u8>) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        // A bracketed paste can append a carriage return after both markers.
        ensure!(bytes.len() <= 1024 * 1024 + 13, "pane input exceeds 1 MiB");
        self.writer
            .as_ref()
            .context("pane process has exited")?
            .try_send(bytes)
            .context("pane is not accepting input")
    }

    pub fn output(
        &mut self,
        bytes: &[u8],
        notifications: Option<&tokio::sync::broadcast::Sender<Notification>>,
    ) -> (bool, bool) {
        let mut metadata = false;
        self.vt.feed_bytes(bytes);
        self.last_output = Some(Instant::now());
        for event in self.vt.osc_events() {
            match event {
                OscEvent::Reply(bytes) => {
                    let _ = self.send(bytes);
                }
                OscEvent::Title(title) => {
                    let next_title = label(&title);
                    let next_title = (!next_title.is_empty()).then_some(next_title);
                    metadata |= self.info.window_title != next_title;
                    if let Some(title) = &next_title {
                        self.info.title.clone_from(title);
                    }
                    self.info.window_title = next_title;
                }
                OscEvent::Notification(notification) => {
                    if let Some(notifications) = notifications {
                        let _ = notifications.send(Notification::Desktop(notification));
                    }
                }
                OscEvent::ClipboardWrite(text) => {
                    if let Some(notifications) = notifications {
                        let _ = notifications.send(Notification::ClipboardWrite {
                            pane: self.info.id.clone(),
                            text,
                        });
                    }
                }
                OscEvent::ProgramStatus {
                    id,
                    status,
                    app,
                    question,
                } => {
                    let blocked = (status == Some(Status::Blocked)).then(|| AgentBlocked {
                        pane: self.info.id.clone(),
                        app: app.clone().or_else(|| self.info.agent_app.clone()),
                        question,
                    });
                    if let Some(status) = status {
                        self.resume_ready |= status != Status::Error;
                        self.program_status.retain(|record| record.id != id);
                        if self.program_status.len() == 256 {
                            self.program_status.pop_front();
                        }
                        self.program_status
                            .push_back(ProgramStatus { id, status, app });
                    } else {
                        self.program_status.retain(|record| {
                            !id.is_empty()
                                && record.id != id
                                && !record
                                    .id
                                    .strip_prefix(&id)
                                    .is_some_and(|suffix| suffix.starts_with('/'))
                        });
                    }
                    metadata |= self.refresh_agent_status();
                    if status.is_some()
                        && let Some(app) = &self.info.agent_app
                    {
                        let detected = rimuru_harness::find(app).map(|h| h.program);
                        if let Some(detected) = detected {
                            if self
                                .recovery
                                .harness
                                .as_deref()
                                .is_some_and(|saved| saved != detected)
                            {
                                self.recovery.session_id = None;
                                metadata |= self.info.session_id.take().is_some();
                            }
                            self.recovery.harness = Some(detected.into());
                        }
                        self.recovery.program = Some(label(app));
                    }
                    if let Some(turn) = &mut self.turn {
                        let next = match (*turn, self.info.agent_status) {
                            (AgentTurn::Submitted, Some(Status::Working)) => {
                                Some(AgentTurn::Working)
                            }
                            (
                                AgentTurn::Submitted | AgentTurn::Working,
                                Some(status @ (Status::Done | Status::Blocked | Status::Error)),
                            ) => Some(AgentTurn::Settled(status)),
                            (AgentTurn::Working, Some(Status::Idle)) => {
                                // Some harnesses return directly to Idle. Require
                                // observed work so an initial Idle cannot finish a turn.
                                Some(AgentTurn::Settled(Status::Done))
                            }
                            _ => None,
                        };
                        if let Some(next) = next {
                            *turn = next;
                            metadata = true;
                        }
                    }
                    if let (Some(notifications), Some(blocked)) = (notifications, blocked) {
                        let _ = notifications.send(Notification::AgentBlocked(blocked));
                    }
                }
                OscEvent::Status(status) => self.declared = status,
                OscEvent::ShellCommandLine(command) => self.pending_command = Some(command),
                OscEvent::ShellStatus(status) => {
                    if status == Status::Idle
                        && (matches!(self.shell_status, Some(Status::Working | Status::Done))
                            || self.info.agent_status.is_some())
                    {
                        self.shell_generation += 1;
                    }
                    let started =
                        status == Status::Working && self.shell_status != Some(Status::Working);
                    self.shell_status = Some(status);
                    if status == Status::Working {
                        if started || self.pending_command.is_some() {
                            self.recovery.command = self.pending_command.take();
                            self.command_is_explicit = self.recovery.command.is_some();
                            self.sampled_foreground = None;
                            self.recovery.program = None;
                        }
                        metadata |= self.info.foreground_failed;
                        self.info.foreground_failed = false;
                    }
                    if status == Status::Idle {
                        self.pending_command = None;
                        self.command_is_explicit = false;
                        self.sampled_foreground = None;
                        if self.info.agent_status.is_some() && !self.resuming {
                            self.recovery.session_id = None;
                            metadata |= self.info.session_id.take().is_some();
                        }
                        self.program_status
                            .retain(|record| matches!(record.status, Status::Done | Status::Error));
                        metadata |= self.refresh_agent_status();
                        self.declared = None;
                    }
                }
                OscEvent::ShellCommandFinished(code) => {
                    self.shell_status = Some(Status::Done);
                    let failed = code.is_some_and(|code| code != 0);
                    metadata |= self.info.foreground_failed != failed;
                    self.info.foreground_failed = failed;
                }
                OscEvent::Sync(true) => {
                    self.hold.get_or_insert_with(Instant::now);
                }
                OscEvent::Sync(false) => self.hold = None,
            }
        }
        self.animation = self
            .vt
            .animate(self.clock.elapsed().as_millis() as u64)
            .ok()
            .flatten();
        metadata |= self.update_status();
        self.rev += 1;
        (self.hold.is_none(), metadata)
    }

    pub fn exited(&self) -> bool {
        self.child.is_none()
    }

    pub fn poll_exit(&mut self) -> bool {
        if let Some(child) = &mut self.child
            && let Ok(Some(exit)) = child.try_wait()
        {
            self.exit_status = if exit.success() {
                Status::Done
            } else {
                Status::Blocked
            };
            self.process_exit = Some(exit);
            self.child = None;
            self.writer = None;
            return true;
        }
        false
    }

    pub fn tick(&mut self) -> (bool, bool) {
        let exited = self.poll_exit();
        let metadata = self.update_status() || exited;
        let mut screen = false;
        let now = self.clock.elapsed().as_millis() as u64;
        if self.animation.is_some_and(|next| next <= now) {
            self.animation = self.vt.animate(now).ok().flatten();
            self.rev += 1;
            screen = true;
        }
        // Bound synchronized-output holds in case the application never sends
        // the closing escape sequence.
        if self
            .hold
            .is_some_and(|since| since.elapsed() >= Duration::from_millis(150))
        {
            self.hold = None;
            screen = true;
        }
        (screen && self.hold.is_none(), metadata)
    }

    fn refresh_agent_status(&mut self) -> bool {
        let previous = self.info.agent_status;
        let current = self
            .program_status
            .iter()
            .map(|record| record.status)
            .max_by_key(|status| status.priority());
        if (current == Some(Status::Done) && previous != current)
            || (current == Some(Status::Idle)
                && matches!(previous, Some(Status::Working | Status::Blocked)))
        {
            self.info.agent_completion += 1;
        }
        self.info.agent_status = current;
        let app = self
            .program_status
            .iter()
            .find(|record| record.id.is_empty())
            .and_then(|record| record.app.as_deref())
            .or_else(|| {
                let mut names = self
                    .program_status
                    .iter()
                    .filter_map(|record| record.app.as_deref());
                let first = names.next()?;
                names.all(|name| name == first).then_some(first)
            });
        let app_changed = self.info.agent_app.as_deref() != app;
        if app_changed {
            self.info.agent_app = app.map(str::to_owned);
        }
        previous != current || app_changed
    }

    fn update_status(&mut self) -> bool {
        let before = self.info.status;
        self.info.status = if let Some(child) = &self.child {
            if let Some(status) = self
                .info
                .agent_status
                .or(self.declared)
                .or(self.shell_status)
            {
                status
            } else if self.running_command
                || self
                    .foreground_group()
                    .map(|pid| pid as u32)
                    .is_some_and(|foreground| Some(foreground) != child.process_id())
                || self
                    .last_output
                    .is_some_and(|time| time.elapsed() < Duration::from_millis(500))
            {
                Status::Working
            } else {
                Status::Idle
            }
        } else {
            self.exit_status
        };
        before != self.info.status
    }

    pub fn frame(&mut self, size: Size, known: u64, patches: bool) -> Result<Option<FrameUpdate>> {
        ensure!(
            (1..=1000).contains(&size.cols)
                && (1..=500).contains(&size.rows)
                && u32::from(size.rows) * u32::from(size.cols) <= 150_000
                && (1..=1024).contains(&size.cell_width)
                && (1..=1024).contains(&size.cell_height),
            "unsupported pane size"
        );
        if size != self.size {
            if let Some(master) = self.master.as_ref().filter(|_| self.child.is_some()) {
                master.resize(pty_size(size))?;
            }
            self.vt.resize(size)?;
            self.size = size;
            self.rev += 1;
        } else if known == self.rev || (known != 0 && self.hold.is_some()) {
            return Ok(None);
        }
        if self
            .latest_frame
            .as_ref()
            .is_none_or(|frame| frame.rev != self.rev)
        {
            let rows = self
                .latest_frame
                .as_ref()
                .map_or_else(Vec::new, |frame| frame.rows.clone());
            let frame = snapshot_frame(self.vt.as_mut(), &self.info.id, self.size, self.rev, rows)?;
            self.previous_frame = self.latest_frame.replace(frame);
        }
        let latest = self.latest_frame.as_ref().expect("frame was cached");
        // Only one historical revision is retained. A slow or newly attached
        // client can recover by accepting a full frame.
        if patches
            && let Some(base) = &self.previous_frame
            && base.rev == known
            && let Some(patch) = latest.patch_from(base)
        {
            return Ok(Some(FrameUpdate::Patch(patch)));
        }
        Ok(Some(FrameUpdate::Full(latest.clone())))
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        self.writer.take();
        if let Some(child) = self.child.take() {
            if let Some(id) = child.process_id() {
                // The spawned child owns its own PTY session and process group.
                // Signal a foreground job as well as the session leader.
                if let Some(group) = self.foreground_group()
                    && group != id as i32
                {
                    unsafe { libc::kill(-group, libc::SIGHUP) };
                }
                unsafe { libc::kill(-(id as i32), libc::SIGHUP) };
                unsafe { libc::kill(id as i32, libc::SIGKILL) };
            }
            // A killed child can remain in kernel exit for an unbounded time.
            // Reap it independently so closing a Pane cannot block the daemon.
            self.reaper.reap(child);
        }
    }
}

fn retry_io(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn ready(fd: libc::c_int, interests: libc::c_short, closed: &AtomicBool) -> bool {
    let mut polling = libc::pollfd {
        fd,
        events: interests,
        revents: 0,
    };
    while !closed.load(Ordering::Relaxed) {
        let result = unsafe { libc::poll(&mut polling, 1, 200) };
        if result > 0 {
            // POLLHUP and POLLERR also wake a pending read/write, which then
            // observes EOF or the corresponding I/O error.
            return polling.revents & libc::POLLNVAL == 0 && !closed.load(Ordering::Relaxed);
        }
        if result < 0 && !retry_io(&io::Error::last_os_error()) {
            return false;
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn process_lifetime(pid: u32) -> Option<(u64, bool)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let length = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // libproc fills the complete structure on success.
    if unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            length,
        )
    } != length
    {
        return None;
    }
    let info = unsafe { info.assume_init() };
    // Darwin's SZOMB value from sys/proc.h.
    Some((
        info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        info.pbi_status == 5,
    ))
}

#[cfg(target_os = "linux")]
fn process_lifetime(pid: u32) -> Option<(u64, bool)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    // The parenthesized command may itself contain spaces and parentheses.
    let end = stat.iter().rposition(|byte| *byte == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    let state = fields.next()?;
    let started = fields.nth(18)?.parse().ok()?;
    Some((started, matches!(state, "Z" | "X")))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_lifetime(_: u32) -> Option<(u64, bool)> {
    None
}

#[cfg(target_os = "macos")]
fn process_current_dir(pid: u32) -> Option<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
    };

    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let length = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // libproc fills the complete structure on success.
    if unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            length,
        )
    } != length
    {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let path = info.pvi_cdir.vip_path.as_flattened();
    // c_char and u8 have the same size and alignment.
    let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len()) };
    let path = CStr::from_bytes_until_nul(bytes).ok()?;
    (!path.to_bytes().is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

#[cfg(target_os = "linux")]
fn process_current_dir(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_current_dir(_: u32) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "macos")]
fn process_name(pid: u32) -> Option<String> {
    let mut name = [0_u8; 256];
    // proc_name writes at most the supplied buffer length.
    let length = unsafe {
        libc::proc_name(
            pid as libc::c_int,
            name.as_mut_ptr().cast(),
            name.len() as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&name).ok()?;
    Some(name.to_string_lossy().into_owned())
}

#[cfg(target_os = "linux")]
fn process_name(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_name(_: u32) -> Option<String> {
    None
}

fn process_command(pid: u32) -> Option<String> {
    let argv = process_argv(pid)?;
    Some(shell_words::join(
        argv.iter().map(|arg| String::from_utf8_lossy(arg)),
    ))
}

#[cfg(target_os = "linux")]
fn process_argv(pid: u32) -> Option<Vec<Vec<u8>>> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(format!("/proc/{pid}/cmdline"))
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let bytes = bytes.strip_suffix(&[0])?;
    (!bytes.is_empty()).then(|| bytes.split(|&byte| byte == 0).map(<[u8]>::to_vec).collect())
}

#[cfg(target_os = "macos")]
fn process_argv(pid: u32) -> Option<Vec<Vec<u8>>> {
    let limit = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    if limit <= 0 {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut bytes = vec![0_u8; limit as usize];
    let mut size = bytes.len();
    // The kernel writes argc, the executable path, argv, and then environment data.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut args = bytes.get(..size)?;
    let (header, rest) = args.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*header)).ok()?;
    let path_end = rest.iter().position(|&byte| byte == 0)?;
    let padded = &rest[path_end + 1..];
    let argv_start = padded.iter().position(|&byte| byte != 0)?;
    args = &padded[argv_start..];
    if count == 0 || count > args.len() {
        return None;
    }
    let mut argv = Vec::new();
    // Stop at argc so environment values are never recorded as arguments.
    for _ in 0..count {
        let end = args.iter().position(|&byte| byte == 0)?;
        argv.push(args[..end].to_vec());
        args = &args[end + 1..];
    }
    Some(argv)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_argv(_: u32) -> Option<Vec<Vec<u8>>> {
    None
}

fn pty_size(size: Size) -> PtySize {
    PtySize {
        cols: size.cols,
        rows: size.rows,
        pixel_width: size.cols.saturating_mul(size.cell_width),
        pixel_height: size.rows.saturating_mul(size.cell_height),
    }
}

pub fn label(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect()
}
