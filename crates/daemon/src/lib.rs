mod archive;
mod pane;
mod reaper;
mod recovery;
mod snapshot_layout;
mod state;
mod worktree;

use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use rimuru_protocol::{
    AgentBlocked, DesktopNotification, Reply, Request, Revisions, call, read_frame, write_frame,
};
use state::State;
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    sync::{broadcast, mpsc, oneshot, watch},
};

pub fn paths() -> Result<(PathBuf, PathBuf)> {
    let home = match std::env::var_os("RIMURU_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".rimuru"),
    };
    let socket = std::env::var_os("RIMURU_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("rimuru.sock"));
    Ok((std::path::absolute(home)?, std::path::absolute(socket)?))
}

enum Message {
    Request(u64, Request, oneshot::Sender<Reply>),
    Disconnected(u64),
    PaneStream(
        String,
        oneshot::Sender<Result<broadcast::Receiver<Vec<u8>>>>,
    ),
    Output(String, Vec<u8>),
    OutputDrained(String),
    ArchivedSessionDeleted(String, archive::SessionRef, Result<()>),
    GitRefs(std::collections::BTreeMap<PathBuf, Option<String>>),
    Shutdown,
}

#[derive(Clone)]
enum Notification {
    Desktop(DesktopNotification),
    ClipboardWrite {
        pane: String,
        text: String,
    },
    AgentBlocked(AgentBlocked),
    Select {
        space: String,
        tab: Option<String>,
        pane: Option<String>,
    },
}

pub async fn serve(home: PathBuf, socket: PathBuf) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&home)?;
    // Share the state lock with older releases so two daemons cannot restore the same layout.
    let _state_lock = lock(&home.join("engine.lock"))?;
    if let Some(parent) = socket.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let _socket_lock = lock(&socket.with_extension("sock.lock"))?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let sigint = tokio::signal::ctrl_c();
    tokio::pin!(sigint);

    let (messages, inbox) = mpsc::channel(128);
    let (changed, changes) = watch::channel(Revisions::default());
    let (notifications, _) = broadcast::channel(32);
    let pane_notifications = notifications.clone();
    let (ready, startup) = oneshot::channel();
    let (stop, mut stopping) = watch::channel(false);
    let actor_messages = messages.clone();
    let client_socket = socket.clone();
    let actor = std::thread::Builder::new()
        .name("rimuru-state".into())
        .spawn(move || -> Result<()> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = State::load(home, client_socket, actor_messages, changed);
            let mut state = match result {
                Ok(state) => {
                    let _ = ready.send(Ok(()));
                    state
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return Ok(());
                }
            };
            runtime.block_on(state.run(inbox, pane_notifications));
            Ok(())
        })?;
    startup
        .await
        .context("daemon State worker stopped during startup")??;

    let listener = match bind(&socket).await {
        Ok(listener) => listener,
        Err(error) => {
            shutdown_worker(&messages, actor).await?;
            return Err(error);
        }
    };
    let _cleanup = SocketCleanup(socket);
    let mut health = tokio::time::interval(Duration::from_secs(1));
    let mut connection_id = 0;
    let outcome: Result<()> = loop {
        tokio::select! {
            accepted = listener.accept() => {
                let stream = match accepted { Ok((stream, _)) => stream, Err(error) => break Err(error.into()) };
                let messages = messages.clone();
                let changes = changes.clone();
                let notifications = notifications.clone();
                let stop = stop.clone();
                connection_id += 1;
                let id = connection_id;
                tokio::spawn(async move {
                    let _ = connection(id, stream, &messages, changes, notifications, stop).await;
                    let _ = messages.send(Message::Disconnected(id)).await;
                });
            }
            _ = sigterm.recv() => break Ok(()),
            _ = stopping.changed() => break Ok(()),
            result = &mut sigint => break result.map_err(Into::into),
            _ = health.tick() => {
                if actor.is_finished() { break Err(anyhow::anyhow!("daemon State worker stopped")); }
            }
        }
    };
    shutdown_worker(&messages, actor).await?;
    outcome
}

async fn shutdown_worker(
    messages: &mpsc::Sender<Message>,
    actor: std::thread::JoinHandle<Result<()>>,
) -> Result<()> {
    let _ = messages.send(Message::Shutdown).await;
    actor
        .join()
        .map_err(|_| anyhow::anyhow!("daemon State worker panicked"))?
}

pub fn spawn_detached(home: &Path, socket: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(home.join("daemon.log"))?;
    let mut child = Command::new(std::env::current_exe()?);
    child
        .args(["daemon", "serve"])
        .env("RIMURU_HOME", home)
        .env("RIMURU_SOCKET", socket)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // A dedicated session keeps a launcher or its terminal from sending
    // a hangup to the daemon.
    unsafe {
        child.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = child.spawn().context("start ru daemon")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Stop the daemon and wait for its state and socket locks to be released.
pub async fn stop(home: &Path, socket: &Path) -> Result<()> {
    let legacy_engine = home.join("engine.sock");
    let state_lock = home.join("engine.lock");
    let socket_lock = socket.with_extension("sock.lock");
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut requested = false;
        loop {
            if !requested {
                // In an older release the public socket may have closed while the engine
                // is still running. Stop that engine before starting the new daemon.
                if legacy_engine != socket && lock_held(&state_lock)? {
                    requested = request_shutdown(&legacy_engine).await?;
                }
                if !requested {
                    requested = request_shutdown(socket).await?;
                }
            }
            if !lock_held(&socket_lock)? && !lock_held(&state_lock)? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("waiting for the daemon to stop")?
}

async fn request_shutdown(socket: &Path) -> Result<bool> {
    match UnixStream::connect(socket).await {
        Ok(mut stream) => {
            call(&mut stream, &Request::Shutdown).await?;
            Ok(true)
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).with_context(|| format!("connect to {}", socket.display())),
    }
}

fn lock_held(path: &Path) -> Result<bool> {
    let lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    match FileExt::try_lock_exclusive(&lock) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error).with_context(|| format!("check {}", path.display())),
    }
}

pub async fn wait_for_socket(socket: &Path) -> Result<UnixStream> {
    let mut last = None;
    for _ in 0..150 {
        match UnixStream::connect(socket).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Err(last.expect("connection was attempted"))
        .with_context(|| format!("connect to {}", socket.display()))
}

async fn bind(socket: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match fs::symlink_metadata(socket) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_socket(),
                "IPC path is not a Unix socket: {}",
                socket.display()
            );
            ensure!(
                UnixStream::connect(socket).await.is_err(),
                "daemon already running"
            );
            fs::remove_file(socket)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("bind {}", socket.display()))?;
    if let Err(error) = fs::set_permissions(socket, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(socket);
        return Err(error.into());
    }
    Ok(listener)
}

fn lock(path: &Path) -> Result<fs::File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    FileExt::try_lock_exclusive(&lock).context("daemon already running or starting")?;
    Ok(lock)
}

struct SocketCleanup(PathBuf);
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn connection(
    id: u64,
    mut stream: UnixStream,
    messages: &mpsc::Sender<Message>,
    mut changes: watch::Receiver<Revisions>,
    notifications: broadcast::Sender<Notification>,
    stop: watch::Sender<bool>,
) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "unexpected IPC peer"
    );
    while let Some(request) = read_frame::<Request>(&mut stream).await? {
        match request {
            Request::Subscribe => return subscribe(stream, changes, false).await,
            Request::SubscribeUpdates => return subscribe(stream, changes, true).await,
            Request::SubscribeNotifications => {
                return subscribe_notifications(stream, notifications.subscribe()).await;
            }
            Request::PaneStream { pane } => {
                let (send, receive) = oneshot::channel();
                messages
                    .send(Message::PaneStream(pane, send))
                    .await
                    .map_err(|_| anyhow::anyhow!("daemon stopped"))?;
                match receive.await? {
                    Ok(output) => return stream_pane_output(stream, output).await,
                    Err(error) => {
                        write_frame(&mut stream, &Reply::Error(error.to_string())).await?;
                        return Ok(());
                    }
                }
            }
            Request::Shutdown => {
                write_frame(&mut stream, &Reply::Ok).await?;
                stop.send_replace(true);
                return Ok(());
            }
            _ => {}
        }
        let repeat = match &request {
            Request::AgentWait { agent } => Some((agent, None)),
            Request::AgentSend { agent, text } => Some((agent, Some(text))),
            _ => None,
        };
        let reply = if let Some((agent, text)) = repeat {
            let mut closed = [0];
            loop {
                let revision = changes.borrow_and_update().metadata;
                let request = match text {
                    Some(text) => Request::AgentSend {
                        agent: agent.clone(),
                        text: text.clone(),
                    },
                    None => Request::AgentWait {
                        agent: agent.clone(),
                    },
                };
                let reply = dispatch(messages, id, request).await?;
                if !matches!(reply, Reply::AgentPending) {
                    break reply;
                }
                tokio::select! {
                    result = changes.wait_for(|updated| updated.metadata != revision) => { result?; }
                    result = stream.read(&mut closed) => {
                        result?;
                        return Ok(());
                    }
                }
            }
        } else {
            dispatch(messages, id, request).await?
        };
        write_frame(&mut stream, &reply).await?;
    }
    Ok(())
}

async fn dispatch(messages: &mpsc::Sender<Message>, id: u64, request: Request) -> Result<Reply> {
    let (send, receive) = oneshot::channel();
    messages
        .send(Message::Request(id, request, send))
        .await
        .context("daemon State worker stopped")?;
    Ok(receive.await?)
}

async fn stream_pane_output(
    mut stream: UnixStream,
    mut output: broadcast::Receiver<Vec<u8>>,
) -> Result<()> {
    write_frame(&mut stream, &Reply::Ok).await?;
    let mut closed = [0];
    loop {
        tokio::select! {
            bytes = output.recv() => match bytes {
                Ok(bytes) => write_frame(&mut stream, &Reply::PaneOutput(bytes)).await?,
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    write_frame(&mut stream, &Reply::Error("pane output reader fell behind".into())).await?;
                    return Ok(());
                }
            },
            read = stream.read(&mut closed) => {
                read?;
                return Ok(());
            }
        }
    }
}

async fn subscribe_notifications(
    mut stream: UnixStream,
    mut notifications: broadcast::Receiver<Notification>,
) -> Result<()> {
    use broadcast::error::RecvError;

    write_frame(&mut stream, &Reply::Ok).await?;
    let mut closed = [0];
    loop {
        tokio::select! {
            result = notifications.recv() => match result {
                Ok(notification) => {
                    let reply = match notification {
                        Notification::Desktop(notification) => Reply::Notification(notification),
                        Notification::ClipboardWrite { pane, text } => Reply::ClipboardWrite { pane, text },
                        Notification::AgentBlocked(blocked) => Reply::AgentBlocked(blocked),
                        Notification::Select { space, tab, pane } => Reply::Select { space, tab, pane },
                    };
                    write_frame(&mut stream, &reply).await?;
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return Ok(()),
            },
            result = stream.read(&mut closed) => {
                result?;
                return Ok(());
            }
        }
    }
}

async fn subscribe(
    mut stream: UnixStream,
    mut changes: watch::Receiver<Revisions>,
    detailed: bool,
) -> Result<()> {
    let mut closed = [0];
    loop {
        let revision = *changes.borrow_and_update();
        let reply = if detailed {
            Reply::Updated(revision)
        } else {
            Reply::Changed(revision.screen.wrapping_add(revision.metadata))
        };
        write_frame(&mut stream, &reply).await?;
        tokio::select! {
            result = changes.changed() => result?,
            result = stream.read(&mut closed) => {
                result?;
                return Ok(());
            }
        }
    }
}
