use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result};
use rimuru_protocol::{LayoutNode, Reply, Request, SpaceInfo, call, read_frame, write_frame};
use tokio::net::UnixStream;

struct Session {
    directory: tempfile::TempDir,
    socket: PathBuf,
    daemon: Child,
}

impl Session {
    fn start() -> Result<Self> {
        Self::start_with_reflow(None)
    }

    fn start_with_reflow(reflow: Option<&str>) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("ru-").tempdir_in("/tmp")?;
        let socket = directory.path().join("ru.sock");
        let mut launch = command(directory.path(), &socket);
        if let Some(reflow) = reflow {
            launch.env("fish_handle_reflow", reflow);
        }
        let daemon = launch.args(["daemon", "serve"]).spawn()?;
        Ok(Self {
            directory,
            socket,
            daemon,
        })
    }

    async fn rpc(&self) -> Result<UnixStream> {
        rimuru_daemon::wait_for_socket(&self.socket).await
    }

    fn restart_daemon(&mut self) -> Result<()> {
        self.stop_daemon()?;
        self.daemon = command(self.directory.path(), &self.socket)
            .args(["daemon", "serve"])
            .spawn()?;
        Ok(())
    }

    fn stop_daemon(&mut self) -> Result<()> {
        if self.daemon.try_wait()?.is_none() {
            unsafe { libc::kill(self.daemon.id() as i32, libc::SIGTERM) };
            self.daemon.wait()?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop_daemon();
        let _ = command(self.directory.path(), &self.socket)
            .args(["daemon", "stop"])
            .output();
    }
}

fn command(home: &Path, socket: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ru"));
    command
        .env("RIMURU_HOME", home)
        .env("RIMURU_SOCKET", socket)
        .env("SHELL", "/bin/sh")
        .env_remove("fish_handle_reflow")
        .env_remove("RIMURU_SPACE")
        .env_remove("RIMURU_PRETTY_OUTPUT")
        .env_remove("RIMURU_COMPLETE")
        .env_remove("RIMURU_PANE")
        .stdin(Stdio::null());
    command
}

async fn space(rpc: &mut UnixStream, cwd: &Path, name: &str) -> Result<String> {
    let Reply::Id(id) = call(
        rpc,
        &Request::SpaceNew {
            cwd: cwd.to_string_lossy().into_owned(),
            name: Some(name.into()),
        },
    )
    .await?
    else {
        anyhow::bail!("expected Space ID")
    };
    Ok(id)
}

async fn spaces(rpc: &mut UnixStream) -> Result<Vec<SpaceInfo>> {
    let Reply::Spaces(spaces) = call(rpc, &Request::Spaces).await? else {
        anyhow::bail!("expected Spaces");
    };
    Ok(spaces)
}

async fn recv(rpc: &mut UnixStream) -> Result<Reply> {
    tokio::time::timeout(Duration::from_secs(3), read_frame::<Reply>(rpc))
        .await??
        .context("IPC closed")?
        .checked()
}

#[tokio::test]
async fn cli_defaults_to_compact_json_and_accepts_pretty_at_each_level() -> Result<()> {
    use serde_json::{Value, json};

    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let project = session.directory.path();
    let ru = || command(project, &session.socket);
    let created = ru().args(["space", "new"]).arg(project).output()?;
    assert!(created.status.success(), "{:?}", created.stderr);
    assert_eq!(created.stdout, b"{\"id\":\"s1\"}\n");

    let list = ru().args(["tab", "ls"]).output()?;
    assert!(list.status.success());
    let tabs: Value = serde_json::from_slice(&list.stdout)?;
    assert_eq!(tabs[0]["id"], "t1");
    assert_eq!(list.stdout.iter().filter(|&&byte| byte == b'\n').count(), 1);
    for args in [
        ["--pretty", "tab", "ls"],
        ["tab", "--pretty", "ls"],
        ["tab", "ls", "--pretty"],
    ] {
        let result = ru().args(args).output()?;
        assert!(result.status.success(), "{:?}", result.stderr);
        assert_eq!(result.stdout, b"t1\tTab 1\tp1\n");
    }
    let env_pretty = ru()
        .env("RIMURU_PRETTY_OUTPUT", "1")
        .args(["tab", "ls"])
        .output()?;
    assert_eq!(env_pretty.stdout, b"t1\tTab 1\tp1\n");
    let compact = ru()
        .env("RIMURU_PRETTY_OUTPUT", "true")
        .args(["tab", "ls"])
        .output()?;
    assert_eq!(compact.stdout, list.stdout);

    let start = ru().args(["daemon", "start"]).output()?;
    assert_eq!(start.stdout, b"{\"ok\":true}\n");
    let error = ru().args(["pane", "info", "p999"]).output()?;
    assert!(!error.status.success());
    assert!(serde_json::from_slice::<Value>(&error.stderr)?["error"].is_string());
    let invalid = ru().args(["pane", "unknown"]).output()?;
    assert!(!invalid.status.success());
    assert!(serde_json::from_slice::<Value>(&invalid.stderr)?["error"].is_string());
    assert!(
        serde_json::from_slice::<Value>(&ru().arg("--skill").output()?.stdout)?["skill"]
            .is_string()
    );

    send(&mut rpc, "p1", "printf '%s%s\\n' cli- capture").await?;
    captured(&mut rpc, "p1", "cli-capture").await?;
    let capture = ru().args(["pane", "capture", "p1"]).output()?;
    let text: Value = serde_json::from_slice(&capture.stdout)?;
    assert!(
        text["text"]
            .as_str()
            .unwrap_or_default()
            .contains("cli-capture")
    );
    let context = ru().args(["context", "tab", "--pane", "p1"]).output()?;
    assert_eq!(
        serde_json::from_slice::<Value>(&context.stdout)?,
        json!({ "tab": "t1" })
    );
    Ok(())
}

#[tokio::test]
async fn detached_worktree_creates_a_space_without_blocking_the_daemon() -> Result<()> {
    let mut session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let home = session.directory.path();
    let repo = home.join("repo");
    let subdir = repo.join("nested");
    std::fs::create_dir_all(&subdir)?;
    let git = |cwd: &Path, args: &[&str]| Command::new("git").current_dir(cwd).args(args).output();
    assert!(git(&repo, &["init", "-q"])?.status.success());
    let tracked = subdir.join("tracked.txt");
    std::fs::write(&tracked, "committed\n")?;
    assert!(git(&repo, &["add", "."])?.status.success());
    let commit = git(
        &repo,
        &[
            "-c",
            "user.name=Rimuru Tests",
            "-c",
            "user.email=tests@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Initial checkout",
        ],
    )?;
    assert!(commit.status.success(), "{:?}", commit.stderr);
    let head = git(&repo, &["rev-parse", "HEAD"])?.stdout;
    let short_head = String::from_utf8(git(&repo, &["rev-parse", "--short", "HEAD"])?.stdout)?;
    std::fs::write(&tracked, "uncommitted\n")?;

    let hook = repo.join(".git/hooks/post-checkout");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
printf 'checkout hook is running\n'
if [ -f "$RIMURU_HOME/fail-checkout" ]; then
    printf 'test checkout failed\n' >&2
    exit 37
fi
touch "$RIMURU_HOME/checkout-started"
i=0
while [ ! -f "$RIMURU_HOME/release-checkout" ] && [ "$i" -lt 150 ]; do
    sleep 0.02
    i=$((i + 1))
done
test -f "$RIMURU_HOME/release-checkout"
"#,
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    assert!(
        git(
            &repo,
            &[
                "config",
                "core.hooksPath",
                hook.parent().unwrap().to_str().unwrap()
            ],
        )?
        .status
        .success()
    );
    space(&mut rpc, &repo, "Source").await?;
    let process = command(home, &session.socket)
        .current_dir(&subdir)
        .args(["space", "worktree"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = tokio::task::spawn_blocking(move || process.wait_with_output());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !home.join("checkout-started").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for checkout hook")?;
    let during = tokio::time::timeout(Duration::from_millis(500), spaces(&mut rpc)).await??;
    assert_eq!(during.len(), 2);
    let checkout = &during[1];
    assert!(checkout.creating_worktree);
    assert_eq!(Path::new(&checkout.cwd), subdir.canonicalize()?);
    let checkout_pane = &checkout.panes[0].id;
    captured(&mut rpc, checkout_pane, "checkout hook is running").await?;
    assert!(!result.is_finished());
    std::fs::write(home.join("release-checkout"), "")?;
    let output = tokio::time::timeout(Duration::from_secs(3), result).await???;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let spaces_after = spaces(&mut rpc).await?;
    let created = spaces_after
        .iter()
        .find(|space| value["id"] == space.id)
        .context("missing worktree Space")?;
    let cwd = Path::new(&created.cwd);
    assert_eq!(checkout.id, created.id);
    assert!(!created.creating_worktree);
    assert_ne!(checkout_pane, &created.panes[0].id);
    assert_eq!(created.layout.tabs().count(), 1);
    let main_root = repo.canonicalize()?;
    assert_eq!(created.name, "repo");
    assert!(created.auto_name);
    assert_eq!(
        created.worktree.as_ref().map(|info| &info.root),
        Some(&main_root)
    );
    assert_eq!(
        created.git_ref.as_deref(),
        Some(format!("HEAD {}", short_head.trim()).as_str())
    );
    assert!(cwd.starts_with(home.join("worktrees").canonicalize()?));
    assert_eq!(created.panes[0].cwd, created.cwd);
    assert!(!git(cwd, &["symbolic-ref", "-q", "HEAD"])?.status.success());
    assert_eq!(git(cwd, &["rev-parse", "HEAD"])?.stdout, head);
    assert_eq!(
        std::fs::read_to_string(cwd.join("nested/tracked.txt"))?,
        "committed\n"
    );
    assert_eq!(std::fs::read_to_string(tracked)?, "uncommitted\n");

    let error = command(home, &session.socket)
        .current_dir(home)
        .args(["space", "worktree"])
        .output()?;
    assert!(!error.status.success());
    let stderr = String::from_utf8_lossy(&error.stderr);
    assert!(stderr.contains("No Git working tree"));
    assert!(!stderr.contains(home.to_string_lossy().as_ref()));
    assert_eq!(spaces(&mut rpc).await?.len(), 2);

    let Reply::Id(nested) = call(
        &mut rpc,
        &Request::SpaceWorktree {
            cwd: Some(created.cwd.clone()),
            pane: None,
        },
    )
    .await?
    else {
        anyhow::bail!("expected nested worktree Space");
    };
    let nested_space = spaces(&mut rpc)
        .await?
        .into_iter()
        .find(|space| space.id == nested)
        .context("missing nested worktree Space")?;
    assert_eq!(nested_space.name, "repo");
    assert_eq!(nested_space.worktree, created.worktree);
    call(
        &mut rpc,
        &Request::SpaceArchive {
            space: Some(nested.clone()),
        },
    )
    .await?;

    drop(rpc);
    session.restart_daemon()?;
    let mut rpc = session.rpc().await?;
    let restored = spaces(&mut rpc)
        .await?
        .into_iter()
        .find(|space| space.id == created.id)
        .context("missing restored worktree Space")?;
    assert_eq!(restored.name, "repo");
    assert_eq!(restored.worktree, created.worktree);
    let Reply::ArchivedSpaces(archives) = call(&mut rpc, &Request::SpaceArchives).await? else {
        anyhow::bail!("expected archived Spaces");
    };
    assert!(
        archives
            .iter()
            .any(|archive| archive.id == nested && archive.worktree == created.worktree)
    );

    let home = session.directory.path();
    let registered = git(&repo, &["worktree", "list", "--porcelain"])?.stdout;
    let worktree_count = std::fs::read_dir(home.join("worktrees"))?.count();
    std::fs::write(home.join("fail-checkout"), "")?;
    let failed = command(home, &session.socket)
        .current_dir(&repo)
        .args(["space", "worktree"])
        .output()?;
    assert!(!failed.status.success());
    let pending = spaces(&mut rpc).await?;
    let failed_space = pending.last().context("missing failed checkout Space")?;
    assert!(!failed_space.creating_worktree);
    let pane = &failed_space.panes[0].id;
    captured(&mut rpc, pane, "test checkout failed").await?;
    assert!(matches!(
        call(
            &mut rpc,
            &Request::CopyStart {
                pane: pane.clone(),
                page_up: false,
                inspect: true
            }
        )
        .await?,
        Reply::PaneInspection(_)
    ));
    call(&mut rpc, &Request::CopyEnd { pane: pane.clone() }).await?;
    call(
        &mut rpc,
        &Request::Key {
            pane: pane.clone(),
            key: rimuru_protocol::Key {
                code: "Enter".into(),
                text: None,
                modifiers: 0,
                action: rimuru_protocol::Action::Press,
            },
        },
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while spaces(&mut rpc)
            .await?
            .iter()
            .any(|space| space.id == failed_space.id)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"])?.stdout,
        registered
    );
    assert_eq!(
        std::fs::read_dir(home.join("worktrees"))?.count(),
        worktree_count
    );
    Ok(())
}

#[tokio::test]
async fn git_init_in_a_pane_updates_branch_without_a_commit() -> Result<()> {
    let session = Session::start()?;
    let project = session.directory.path().join("project");
    std::fs::create_dir_all(project.join("nested"))?;
    let mut rpc = session.rpc().await?;
    space(&mut rpc, &project, "Named Space").await?;
    let initial = spaces(&mut rpc).await?.pop().context("missing Space")?;
    let pane = &initial.panes[0].id;
    send(
        &mut rpc,
        pane,
        "cd nested && printf '\\n%s%s\\n' nested ready",
    )
    .await?;
    captured(&mut rpc, pane, "nestedready").await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = spaces(&mut rpc).await?.pop().context("missing Space")?;
            if snapshot.panes[0].cwd.ends_with("/nested") {
                assert_eq!(snapshot.panes[0].git_ref, None);
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;

    let initialized = Command::new("git")
        .current_dir(project.join("nested"))
        .args(["init", "--quiet", "--initial-branch=first-branch"])
        .status()?;
    assert!(initialized.success());
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let snapshot = spaces(&mut rpc).await?.pop().context("missing Space")?;
            if snapshot.panes[0].git_ref.as_deref() == Some("first-branch") {
                assert_eq!(snapshot.git_ref, None);
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("waiting for the new branch to appear")??;
    Ok(())
}

async fn send(rpc: &mut UnixStream, pane: &str, text: &str) -> Result<()> {
    call(
        rpc,
        &Request::Send {
            pane: pane.into(),
            text: text.into(),
            enter: true,
            mode: rimuru_protocol::SendMode::Raw,
            require_agent: false,
        },
    )
    .await?;
    Ok(())
}

async fn captured(rpc: &mut UnixStream, pane: &str, expected_line: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let Reply::Text(text) = call(
                rpc,
                &Request::Capture {
                    pane: pane.into(),
                    lines: 16,
                },
            )
            .await?
            else {
                anyhow::bail!("expected captured output")
            };
            if text.lines().any(|line| line == expected_line) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for PTY output")?
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn recovery_records_foreground_arguments_without_shell_integration() -> Result<()> {
    let mut session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Foreground arguments").await?;
    let pane = spaces(&mut rpc).await?.remove(0).panes.remove(0).id;
    let command = "/bin/sh -c 'sleep 60; :' 'two words' ''";
    send(&mut rpc, &pane, command).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let space = spaces(&mut rpc).await?.remove(0);
            if space.panes[0].foreground_running {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;

    session.restart_daemon()?;
    let snapshot: serde_json::Value = serde_json::from_slice(&std::fs::read(
        session.directory.path().join("workspace.json"),
    )?)?;
    assert_eq!(
        snapshot["spaces"][id]["recovery"][&pane]["command"].as_str(),
        Some(command)
    );
    let mut rpc = session.rpc().await?;
    captured(
        &mut rpc,
        &pane,
        &format!("Last recorded command: {command}"),
    )
    .await?;
    let restored = spaces(&mut rpc).await?.remove(0);
    assert!(!restored.panes[0].foreground_running);
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn pane_reports_the_current_foreground_program() -> Result<()> {
    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Foreground program").await?;
    let request = Request::PaneList {
        space: Some(id),
        tab: None,
        include_agents: false,
    };
    let Reply::Panes(panes) = call(&mut rpc, &request).await? else {
        anyhow::bail!("expected panes");
    };
    let pane = &panes[0].id;
    async fn wait_for_program(
        rpc: &mut UnixStream,
        request: &Request,
        predicate: impl Fn(&str) -> bool,
    ) -> Result<(String, bool)> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let Reply::Panes(panes) = call(rpc, request).await? else {
                    anyhow::bail!("expected panes");
                };
                if let Some(name) = &panes[0].foreground_program
                    && predicate(name)
                {
                    return Ok((name.clone(), panes[0].foreground_running));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("waiting for foreground program")?
    }
    send(&mut rpc, pane, "sleep 2; printf '\\n%s%s\\n' back to-shell").await?;
    let (_, running) = wait_for_program(&mut rpc, &request, |name| name == "sleep").await?;
    assert!(running);
    captured(&mut rpc, pane, "backto-shell").await?;
    let (shell, running) = wait_for_program(&mut rpc, &request, |name| name != "sleep").await?;
    assert!(matches!(shell.as_str(), "sh" | "bash" | "dash"), "{shell}");
    assert!(!running);
    for (code, failed) in [(1, true), (0, false)] {
        let marker = format!("exit-code-{code}");
        send(
            &mut rpc,
            pane,
            &format!("printf '\\033]133;D;{code}\\007\\033]133;A\\007\\n%s\\n' {marker}"),
        )
        .await?;
        captured(&mut rpc, pane, &marker).await?;
        let Reply::Panes(panes) = call(&mut rpc, &request).await? else {
            anyhow::bail!("expected panes");
        };
        assert_eq!(panes[0].foreground_failed, failed);
    }
    Ok(())
}

#[tokio::test]
async fn osc_window_titles_update_and_clear_pane_metadata() -> Result<()> {
    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Window title").await?;
    let request = Request::PaneList {
        space: Some(id),
        tab: None,
        include_agents: false,
    };
    let Reply::Panes(panes) = call(&mut rpc, &request).await? else {
        anyhow::bail!("expected panes");
    };
    let pane = &panes[0].id;
    for (sequence, marker, expected) in [
        ("0;fish prompt", "shell-title", Some("fish prompt")),
        ("2;Build; logs", "title-set", Some("Build; logs")),
        ("0;fish command", "shell-overwrite", Some("fish command")),
        ("2;", "title-cleared", None),
    ] {
        let command = format!("printf '\\033]{sequence}\\007\\n%s\\n' {marker}");
        send(&mut rpc, pane, &command).await?;
        captured(&mut rpc, pane, marker).await?;
        let Reply::Panes(panes) = call(&mut rpc, &request).await? else {
            anyhow::bail!("expected panes");
        };
        assert_eq!(panes[0].window_title.as_deref(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn panes_preserve_inherited_fish_reflow() -> Result<()> {
    let session = Session::start_with_reflow(Some("1"))?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Tests").await?;
    let Reply::Panes(panes) = call(
        &mut rpc,
        &Request::PaneList {
            space: Some(id),
            tab: None,
            include_agents: false,
        },
    )
    .await?
    else {
        anyhow::bail!("expected panes")
    };
    send(
        &mut rpc,
        &panes[0].id,
        "printf '\\nreflow=%s\\n' \"$fish_handle_reflow\"",
    )
    .await?;
    captured(&mut rpc, &panes[0].id, "reflow=1").await
}

#[tokio::test]
async fn pty_survives_reconnect_and_daemon_restart_restores_layout() -> Result<()> {
    let mut session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Tests").await?;
    assert_eq!(id, "s1");
    let Reply::Panes(panes) = call(
        &mut rpc,
        &Request::PaneList {
            space: Some(id.clone()),
            tab: None,
            include_agents: false,
        },
    )
    .await?
    else {
        anyhow::bail!("expected panes")
    };
    assert!(!session.directory.path().join("engine.sock").exists());
    let first = panes[0].id.clone();
    assert_eq!(first, "p1");
    send(&mut rpc, &first, r#"printf '\nparent=%s\n' "$PPID""#).await?;
    captured(&mut rpc, &first, &format!("parent={}", session.daemon.id())).await?;

    send(
        &mut rpc,
        &first,
        "saved=attached; printf '\\n%s\\n' \"$RIMURU_SPACE\"",
    )
    .await?;
    captured(&mut rpc, &first, &id).await?;
    send(
        &mut rpc,
        &first,
        "printf '\\nreflow=%s\\n' \"$fish_handle_reflow\"",
    )
    .await?;
    captured(&mut rpc, &first, "reflow=0").await?;
    let Reply::Id(second) = call(
        &mut rpc,
        &Request::PaneNew {
            space: Some(id.clone()),
            cwd: None,
            follow_pane: None,
            referrer_pane: None,
            cmd: None,
            status_title: Some("Files".into()),
            tool: Some(rimuru_protocol::BuiltinView::Files),
            split: Some((first.clone(), rimuru_protocol::Direction::Horizontal)),
        },
    )
    .await?
    else {
        anyhow::bail!("expected new pane ID")
    };

    assert_eq!(second, "p2");
    let snapshot = spaces(&mut rpc).await?;
    let new_pane = snapshot[0]
        .panes
        .iter()
        .find(|pane| pane.id == second)
        .unwrap();
    assert_eq!(new_pane.presentation.status_title.as_deref(), Some("Files"));
    assert_eq!(
        new_pane.presentation.tool,
        Some(rimuru_protocol::BuiltinView::Files)
    );
    let binary = env!("CARGO_BIN_EXE_ru");
    send(
        &mut rpc,
        &first,
        &format!(r#"'{binary}'; printf '\nnested status=%s\n' "$?""#),
    )
    .await?;
    captured(
        &mut rpc,
        &first,
        "ru: cannot attach the Rimuru TUI from inside a Rimuru pane",
    )
    .await?;
    captured(&mut rpc, &first, "nested status=1").await?;
    send(&mut rpc, &second, &format!("'{binary}' context")).await?;
    captured(
        &mut rpc,
        &second,
        r#"{"pane":"p2","tab":"t1","space":"s1"}"#,
    )
    .await?;

    send(
        &mut rpc,
        &second,
        &format!("'{binary}' agent bind-session ses_parent && '{binary}' context"),
    )
    .await?;
    captured(
        &mut rpc,
        &second,
        r#"{"pane":"p2","tab":"t1","space":"s1","session_id":"ses_parent"}"#,
    )
    .await?;

    let mut subscriber = session.rpc().await?;
    write_frame(&mut subscriber, &Request::Subscribe).await?;
    assert!(matches!(recv(&mut subscriber).await?, Reply::Changed(_)));
    let old = spaces(&mut rpc).await?.pop().context("missing Space")?;
    let LayoutNode::Tabs { tabs } = &old.layout.root else {
        anyhow::bail!("expected root tabs");
    };
    let tab = tabs[0].id.clone();
    assert_eq!(tab, "t1");
    assert!(
        matches!(&tabs[0].content, LayoutNode::Split { children, .. }
        if matches!(&children[0], LayoutNode::Pty(node) if node.pane_id == "p1")
        && matches!(&children[1], LayoutNode::Pty(node) if node.pane_id == "p2"))
    );
    let rename = |name: &str| Request::TabRename {
        space: Some(id.clone()),
        tab: tab.clone(),
        name: Some(name.into()),
        expected_rev: Some(old.layout_rev),
    };
    call(&mut rpc, &rename("Edited")).await?;
    assert!(matches!(recv(&mut subscriber).await?, Reply::Changed(_)));
    assert!(call(&mut rpc, &rename("Stale")).await.is_err());

    let swap = |other: &str, expected_rev| Request::PaneSwap {
        space: Some(id.clone()),
        first: first.clone(),
        second: other.into(),
        expected_rev: Some(expected_rev),
    };
    let renamed = spaces(&mut rpc).await?.pop().context("missing Space")?;
    assert!(
        call(&mut rpc, &swap("outside", renamed.layout_rev))
            .await
            .is_err()
    );
    call(&mut rpc, &swap(&second, renamed.layout_rev)).await?;

    let swapped = spaces(&mut rpc).await?.pop().context("missing Space")?;
    let resize = |percentages| Request::SplitResize {
        space: id.clone(),
        tab: tab.clone(),
        path: vec![],
        percentages,
        expected_rev: swapped.layout_rev,
    };
    assert!(call(&mut rpc, &resize(vec![65, 50])).await.is_err());
    call(&mut rpc, &resize(vec![65, 35])).await?;

    let updated = spaces(&mut rpc)
        .await?
        .pop()
        .context("missing Space")?
        .layout;
    let LayoutNode::Tabs { tabs } = &updated.root else {
        anyhow::bail!("expected root tabs");
    };
    assert_eq!(tabs[0].title.as_deref(), Some("Edited"));
    let LayoutNode::Split {
        constraints,
        children,
        ..
    } = &tabs[0].content
    else {
        anyhow::bail!("expected split");
    };
    assert_eq!(constraints, &["65%", "35%"]);
    assert!(matches!(&children[0], LayoutNode::Pty(node) if node.pane_id == second));
    assert!(matches!(&children[1], LayoutNode::Pty(node) if node.pane_id == first));
    let snapshot_file = session.directory.path().join("workspace.json");
    assert!(
        !snapshot_file.exists(),
        "layout edits must wait for a checkpoint"
    );

    let nested = session.directory.path().join("nested");
    std::fs::create_dir(&nested)?;
    send(
        &mut rpc,
        &first,
        "cd nested && printf '\\n%s%s\\n' entered nested",
    )
    .await?;
    captured(&mut rpc, &first, "enterednested").await?;
    let Reply::Id(new_tab_pane) = call(
        &mut rpc,
        &Request::PaneNew {
            space: Some(id.clone()),
            cwd: None,
            follow_pane: Some(first.clone()),
            referrer_pane: None,
            cmd: None,
            status_title: None,
            tool: None,
            split: None,
        },
    )
    .await?
    else {
        anyhow::bail!("expected a new tab pane");
    };
    let snapshot = spaces(&mut rpc).await?.pop().context("missing Space")?;
    let new_pane = snapshot
        .panes
        .iter()
        .find(|pane| pane.id == new_tab_pane)
        .context("missing pane")?;
    assert_eq!(
        std::fs::canonicalize(&new_pane.cwd)?,
        std::fs::canonicalize(nested)?
    );
    let LayoutNode::Tabs { tabs } = &snapshot.layout.root else {
        anyhow::bail!("expected root tabs");
    };
    let new_tab = tabs[1].id.clone();
    assert_eq!(new_tab, "t2");
    call(
        &mut rpc,
        &Request::SpaceRename {
            space: id.clone(),
            name: String::new(),
        },
    )
    .await?;
    let before_move = spaces(&mut rpc)
        .await?
        .pop()
        .context("missing unnamed Space")?;
    assert!(before_move.auto_name);
    assert_ne!(before_move.name, "nested");
    call(
        &mut rpc,
        &Request::TabSwap {
            space: Some(id.clone()),
            first: new_tab.clone(),
            second: tab.clone(),
            expected_rev: Some(snapshot.layout_rev),
        },
    )
    .await?;
    let reordered = spaces(&mut rpc)
        .await?
        .pop()
        .context("missing reordered Space")?;
    assert_eq!(reordered.name, "nested");
    let updated = reordered.layout;
    assert!(
        matches!(&updated.root, LayoutNode::Tabs { tabs } if tabs[0].id == new_tab && tabs[1].id == tab)
    );

    drop(rpc);
    let mut rpc = session.rpc().await?;
    send(&mut rpc, &first, "printf '\\n%s\\n' \"$saved\"").await?;
    captured(&mut rpc, &first, "attached").await?;
    send(&mut rpc, &second, "printf '\\n%s%s\\n' re connect").await?;
    captured(&mut rpc, &second, "reconnect").await?;

    let new_pane = Request::PaneNew {
        space: Some(id.clone()),
        cwd: None,
        follow_pane: None,
        referrer_pane: None,
        cmd: None,
        status_title: None,
        tool: None,
        split: None,
    };
    let Reply::Id(closed_pane) = call(&mut rpc, &new_pane).await? else {
        anyhow::bail!("expected a temporary pane");
    };
    assert_eq!(closed_pane, "p4");
    call(&mut rpc, &Request::PaneKill { pane: closed_pane }).await?;

    session.restart_daemon()?;

    let mut rpc = session.rpc().await?;
    let restored = spaces(&mut rpc)
        .await?
        .pop()
        .context("missing restored Space")?;
    assert_eq!(restored.layout, updated);
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&snapshot_file)?)?;
    assert!(disk["spaces"][&id]["layout"]["root"].is_object());
    assert_eq!(disk["ids"]["space"], 1);
    assert_eq!(disk["ids"]["tab"], 3);
    assert_eq!(disk["ids"]["pane"], 4);
    assert!(disk.get("id_sequence").is_none());
    send(&mut rpc, &first, "printf '\\n%s%s\\n' fresh shell").await?;
    captured(&mut rpc, &first, "freshshell").await?;
    assert!(matches!(call(&mut rpc, &new_pane).await?, Reply::Id(pane) if pane == "p5"));
    let current = spaces(&mut rpc).await?.pop().context("missing Space")?;
    assert!(
        matches!(&current.layout.root, LayoutNode::Tabs { tabs } if tabs.last().is_some_and(|tab| tab.id == "t4"))
    );
    Ok(())
}

#[tokio::test]
async fn exited_pane_closes_its_split_or_tab_and_updates_layout() -> Result<()> {
    use rimuru_protocol::{Direction, LayoutNode};

    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Exit lifecycle").await?;
    let panes = Request::PaneList {
        space: Some(id.clone()),
        tab: None,
        include_agents: false,
    };
    let Reply::Panes(initial) = call(&mut rpc, &panes).await? else {
        anyhow::bail!("expected initial shell");
    };
    let first = initial[0].id.clone();
    let Reply::Id(split) = call(
        &mut rpc,
        &Request::PaneNew {
            space: Some(id.clone()),
            cwd: None,
            follow_pane: None,
            referrer_pane: None,
            cmd: Some("read line; exit 0".into()),
            status_title: None,
            tool: None,
            split: Some((first.clone(), Direction::Horizontal)),
        },
    )
    .await?
    else {
        anyhow::bail!("expected split pane ID");
    };
    let mut watcher = session.rpc().await?;
    write_frame(&mut watcher, &Request::SubscribeUpdates).await?;
    assert!(matches!(recv(&mut watcher).await?, Reply::Updated(_)));

    send(&mut rpc, &split, "finish").await?;
    let layout = loop {
        let space = spaces(&mut rpc)
            .await?
            .pop()
            .context("missing Space after split exit")?;
        if !space.layout.root_contains(&split) {
            break space.layout;
        }
        assert!(matches!(recv(&mut watcher).await?, Reply::Updated(_)));
    };
    assert!(matches!(&layout.root, LayoutNode::Tabs { tabs }
        if tabs.len() == 1 && matches!(&tabs[0].content, LayoutNode::Pty(node) if node.pane_id == first)));
    assert!(
        call(
            &mut rpc,
            &Request::Capture {
                pane: split,
                lines: 1
            }
        )
        .await
        .is_err()
    );

    // A foreground command returning to an interactive shell leaves that shell alive.
    send(&mut rpc, &first, "false; printf '\\n%s%s\\n' shell alive").await?;
    captured(&mut rpc, &first, "shellalive").await?;
    send(&mut rpc, &first, "exit 1").await?;
    while !spaces(&mut rpc).await?.is_empty() {
        assert!(matches!(recv(&mut watcher).await?, Reply::Updated(_)));
    }
    assert!(call(&mut rpc, &panes).await.is_err());
    Ok(())
}

#[tokio::test]
async fn screen_updates_do_not_invalidate_space_metadata() -> Result<()> {
    use rimuru_protocol::Revisions;

    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Screen updates").await?;
    let Reply::Panes(panes) = call(
        &mut rpc,
        &Request::PaneList {
            space: Some(id.clone()),
            tab: None,
            include_agents: false,
        },
    )
    .await?
    else {
        anyhow::bail!("expected initial pane");
    };
    let pane = &panes[0].id;
    send(
        &mut rpc,
        pane,
        "printf '\\033]777;rimuru;working\\007\\n%s%s\\n' screen ready",
    )
    .await?;
    captured(&mut rpc, pane, "screenready").await?;

    let mut subscription = session.rpc().await?;
    write_frame(&mut subscription, &Request::SubscribeUpdates).await?;
    let Reply::Updated(before) = recv(&mut subscription).await? else {
        anyhow::bail!("missing initial revisions");
    };
    send(
        &mut rpc,
        pane,
        "printf '\\033[38;2;0;255;17m%s%s\\033[0m\\n' highlight ready",
    )
    .await?;
    let Reply::Updated(screen) = recv(&mut subscription).await? else {
        anyhow::bail!("missing screen revision");
    };
    assert!(screen.screen > before.screen);
    assert_eq!(screen.metadata, before.metadata);
    captured(&mut rpc, pane, "highlightready").await?;
    let Reply::Frame(frame) = call(
        &mut rpc,
        &Request::Frame {
            pane: pane.clone(),
            size: None,
            known: 0,
        },
    )
    .await?
    else {
        anyhow::bail!("missing pane frame");
    };
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| row.iter())
            .any(|cell| cell.fg == Some([0, 255, 17]))
    );

    call(
        &mut rpc,
        &Request::SpaceRename {
            space: id,
            name: "Renamed".into(),
        },
    )
    .await?;
    loop {
        let Reply::Updated(Revisions { metadata, .. }) = recv(&mut subscription).await? else {
            anyhow::bail!("missing metadata revision");
        };
        if metadata > before.metadata {
            break;
        }
    }
    Ok(())
}

#[tokio::test]
async fn visible_frame_batch_sends_changed_rows_and_recovers_from_old_revisions() -> Result<()> {
    use rimuru_protocol::{CursorStyle, FrameQuery, FrameUpdate};

    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Frame patches").await?;
    let Reply::Panes(panes) = call(
        &mut rpc,
        &Request::PaneList {
            space: Some(id),
            tab: None,
            include_agents: false,
        },
    )
    .await?
    else {
        anyhow::bail!("expected initial pane");
    };
    let pane = &panes[0].id;
    let query = |known| Request::Frames {
        panes: vec![FrameQuery {
            pane: pane.clone(),
            size: None,
            known,
        }],
    };
    // Leave a foreground reader in the pane to isolate its output from the shell prompt.
    send(&mut rpc, pane, "stty -echo; printf '\\033[2 q\\033[2J\\033[H%s%s' patch ready; read line; printf '\\033[6 q\\033[2;1H\\033[38;2;0;255;17m%s%s\\033[0m' colored row; read line").await?;
    captured(&mut rpc, pane, "patchready").await?;
    let Reply::Frames(mut frames) = call(&mut rpc, &query(0)).await? else {
        anyhow::bail!("expected frame batch");
    };
    let Some(FrameUpdate::Full(mut base)) = frames.pop() else {
        anyhow::bail!("expected full frame");
    };
    let old_revision = base.rev;
    assert_eq!(base.cursor_style, Some(CursorStyle::SteadyBlock));
    send(&mut rpc, pane, "go").await?;
    captured(&mut rpc, pane, "coloredrow").await?;
    let Reply::Frames(mut frames) = call(&mut rpc, &query(base.rev)).await? else {
        anyhow::bail!("expected frame batch");
    };
    let Some(FrameUpdate::Patch(patch)) = frames.pop() else {
        anyhow::bail!("expected a patch for the retained revision");
    };
    assert_eq!(patch.rows.len(), 1);
    assert_eq!(patch.rows[0].0, 1);
    base.apply_patch(patch)?;
    assert_eq!(base.rows[1][0].fg, Some([0, 255, 17]));
    assert_eq!(base.cursor_style, Some(CursorStyle::SteadyBar));
    assert!(
        matches!(call(&mut rpc, &query(base.rev)).await?, Reply::Frames(frames) if frames.is_empty())
    );

    // A resize invalidates the base geometry and forces a full frame.
    let mut size = base.size;
    size.rows += 1;
    let Reply::Frames(mut frames) = call(
        &mut rpc,
        &Request::Frames {
            panes: vec![FrameQuery {
                pane: pane.clone(),
                size: Some(size),
                known: old_revision,
            }],
        },
    )
    .await?
    else {
        anyhow::bail!("expected resized frame batch");
    };
    assert!(matches!(frames.pop(), Some(FrameUpdate::Full(frame)) if frame.size == size));
    Ok(())
}

#[tokio::test]
async fn built_in_pane_keeps_its_layout_and_referrer_after_restart() -> Result<()> {
    use rimuru_protocol::BuiltinView;

    let mut session = Session::start()?;
    let mut rpc = session.rpc().await?;
    space(&mut rpc, session.directory.path(), "Built-in pane fixture").await?;
    let source = spaces(&mut rpc).await?.remove(0).panes.remove(0).id;
    let Reply::Id(tool) = call(
        &mut rpc,
        &Request::BuiltinOpen {
            source: source.clone(),
            view: BuiltinView::Files,
        },
    )
    .await?
    else {
        anyhow::bail!("expected a built-in Pane ID");
    };
    let before = spaces(&mut rpc).await?.remove(0);
    drop(rpc);
    session.restart_daemon()?;
    let mut rpc = session.rpc().await?;
    let after = spaces(&mut rpc).await?.remove(0);
    assert_eq!(after.layout, before.layout);
    let pane = after
        .panes
        .iter()
        .find(|pane| pane.id == tool)
        .context("missing built-in pane")?;
    assert_eq!(pane.referrer_pane.as_deref(), Some(source.as_str()));
    let pane = pane.builtin.as_ref().context("missing built-in content")?;
    assert_eq!(pane.view, BuiltinView::Files);
    assert_eq!(pane.anchor, source);
    Ok(())
}

#[tokio::test]
async fn lens_inspects_the_frozen_viewport_with_hyperlinks() -> Result<()> {
    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    space(&mut rpc, session.directory.path(), "Lens fixture").await?;
    let pane = spaces(&mut rpc).await?.remove(0).panes.remove(0).id;
    send(
        &mut rpc,
        &pane,
        "printf '\\n\\033]8;;https://example.invalid/fixture\\033\\\\%s%s\\033]8;;\\033\\\\\\n' linked text",
    )
    .await?;
    captured(&mut rpc, &pane, "linkedtext").await?;
    send(
        &mut rpc,
        &pane,
        "i=0; while [ \"$i\" -lt 100 ]; do printf 'history row %s\\n' \"$i\"; i=$((i+1)); done",
    )
    .await?;
    captured(&mut rpc, &pane, "history row 99").await?;
    let Reply::PaneInspection(initial) = call(
        &mut rpc,
        &Request::CopyStart {
            pane: pane.clone(),
            page_up: false,
            inspect: true,
        },
    )
    .await?
    else {
        anyhow::bail!("expected initial copy-mode inspection");
    };
    assert!(initial.frame.viewport_row > 0);
    assert!(initial.links.is_empty());
    let Reply::Id(second) = call(
        &mut rpc,
        &Request::PaneNew {
            space: None,
            cwd: None,
            follow_pane: Some(pane.clone()),
            referrer_pane: None,
            cmd: None,
            status_title: None,
            tool: None,
            split: Some((pane.clone(), rimuru_protocol::Direction::Horizontal)),
        },
    )
    .await?
    else {
        anyhow::bail!("expected a second pane");
    };
    call(
        &mut rpc,
        &Request::CopyStart {
            pane: second.clone(),
            page_up: false,
            inspect: true,
        },
    )
    .await?;
    send(&mut rpc, &pane, "printf '\\n%s%s\\n' live update").await?;
    captured(&mut rpc, &pane, "liveupdate").await?;
    let Reply::PaneInspection(inspection) = call(
        &mut rpc,
        &Request::InspectPane {
            pane: pane.clone(),
            scroll: -i32::MAX,
            size: None,
        },
    )
    .await?
    else {
        anyhow::bail!("expected frozen inspection");
    };
    assert_eq!(inspection.frame.id, pane);
    assert_eq!(inspection.frame.viewport_row, 0);
    assert_eq!(inspection.links.len(), 1);
    let link = &inspection.links[0];
    let label: String = inspection.frame.rows[usize::from(link.row)]
        [usize::from(link.start)..usize::from(link.end)]
        .iter()
        .map(|cell| cell.text.as_str())
        .collect();
    assert_eq!(label, "linkedtext");
    assert_eq!(link.uri, "https://example.invalid/fixture");
    call(&mut rpc, &Request::CopyEnd { pane: pane.clone() }).await?;
    let Reply::PaneInspection(other) = call(
        &mut rpc,
        &Request::InspectPane {
            pane: second.clone(),
            scroll: 0,
            size: None,
        },
    )
    .await?
    else {
        anyhow::bail!("expected the second frozen viewport after closing the first");
    };
    assert_eq!(other.frame.id, second);
    assert!(
        call(
            &mut rpc,
            &Request::Send {
                pane,
                text: "draft".into(),
                mode: rimuru_protocol::SendMode::BracketedPaste,
                require_agent: true,
                enter: false,
            }
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn pane_clipboard_writes_are_reported_to_the_tui() -> Result<()> {
    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    space(&mut rpc, session.directory.path(), "Clipboard fixture").await?;
    let pane = spaces(&mut rpc).await?.remove(0).panes.remove(0).id;
    let mut notifications = session.rpc().await?;
    write_frame(&mut notifications, &Request::SubscribeNotifications).await?;
    assert!(matches!(recv(&mut notifications).await?, Reply::Ok));

    for (command, expected) in [
        ("printf '\\033]52;c;5qih5ouf\\007'", "模拟"),
        (
            "printf '\\033]52;c;?\\007\\033]52;;Y29weQ==\\033\\\\'",
            "copy",
        ),
    ] {
        send(&mut rpc, &pane, command).await?;
        assert!(matches!(
            recv(&mut notifications).await?,
            Reply::ClipboardWrite { pane: source, text } if source == pane && text == expected
        ));
    }
    Ok(())
}

#[tokio::test]
async fn osc_7501_reports_agent_status_without_screen_detection() -> Result<()> {
    use rimuru_protocol::Status;

    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Program status").await?;
    let list = Request::PaneList {
        space: Some(id),
        tab: None,
        include_agents: false,
    };
    let Reply::Panes(panes) = call(&mut rpc, &list).await? else {
        anyhow::bail!("expected initial pane");
    };
    let pane = &panes[0].id;
    let mut notifications = session.rpc().await?;
    write_frame(&mut notifications, &Request::SubscribeNotifications).await?;
    assert!(matches!(recv(&mut notifications).await?, Reply::Ok));
    let steps = [
        (
            "\\033]2;OC | test\\007 esc interrupt shift+tab agents",
            None,
        ),
        (
            "\\033]7501;state=working:app=example\\007",
            Some(Status::Working),
        ),
        (
            "\\033]7501;state=blocked:id=worker/review:app=other:kind=permission\\033\\\\",
            Some(Status::Blocked),
        ),
        (
            "\\033]7501;state=clear:id=worker\\007",
            Some(Status::Working),
        ),
        ("\\033]133;A\\007", None),
        (
            "\\033]7501;state=done\\007\\033]133;A\\007",
            Some(Status::Done),
        ),
        ("\\033]7501;state=error\\007", Some(Status::Error)),
        ("\\033]7501;state=clear\\007", None),
        ("\\033]7501;state=idle\\007", Some(Status::Idle)),
        (
            "\\033]7501;state=working\\007\\033]7501;state=idle\\007",
            Some(Status::Idle),
        ),
        ("\\033c", None),
        (
            "\\033]7501;state=blocked:kind=question:msg=SW5wdXQgbmVlZHMgcmVzcG9uc2U=\\007\\033]7501;state=blocked:id=session:kind=question:msg=QXBwbHk/\\007",
            Some(Status::Blocked),
        ),
        (
            "\\033]7501;state=blocked:id=session:kind=question:msg=QXBwbHk/\\007",
            Some(Status::Blocked),
        ),
        (
            "\\033]7501;state=blocked:id=session:kind=question:msg=Tm93Pw==\\007",
            Some(Status::Blocked),
        ),
        (
            "\\033]7501;state=clear:id=session\\007\\033]7501;state=idle\\007",
            Some(Status::Idle),
        ),
    ];
    for (index, (sequence, expected)) in steps.into_iter().enumerate() {
        send(
            &mut rpc,
            pane,
            &format!("printf '{sequence}\\n%s%s\\n' checked {index}"),
        )
        .await?;
        captured(&mut rpc, pane, &format!("checked{index}")).await?;
        let questions: &[Option<&str>] = match index {
            2 => &[None],
            11 => &[Some("Input needs response"), Some("Apply?")],
            12 => &[Some("Apply?")],
            13 => &[Some("Now?")],
            _ => &[],
        };
        for question in questions {
            let Reply::AgentBlocked(report) = recv(&mut notifications).await? else {
                anyhow::bail!("expected a blocked report for {sequence}");
            };
            assert_eq!(&report.pane, pane);
            assert_eq!(report.question.as_deref(), *question);
        }
        let Reply::Panes(panes) = call(&mut rpc, &list).await? else {
            anyhow::bail!("expected pane metadata");
        };
        assert_eq!(panes[0].agent_status, expected, "{sequence}");
        let app = matches!(index, 1..=3).then_some("example");
        assert_eq!(panes[0].agent_app.as_deref(), app, "{sequence}");
        let completions = u64::from(index >= 5) + u64::from(index >= 9) + u64::from(index >= 14);
        assert_eq!(panes[0].agent_completion, completions, "{sequence}");
    }
    Ok(())
}

#[tokio::test]
async fn delegated_agents_wait_for_their_turn_and_stay_out_of_the_layout() -> Result<()> {
    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let space_id = space(&mut rpc, session.directory.path(), "Delegation").await?;
    let root = spaces(&mut rpc).await?[0].panes[0].id.clone();
    send(
        &mut rpc,
        &root,
        r#"test -z "$RIMURU_CHILD_AGENT" && printf '\n%s%s\n' main-role -unset"#,
    )
    .await?;
    captured(&mut rpc, &root, "main-role-unset").await?;
    let spawn = |parent: &str, name| {
        command(session.directory.path(), &session.socket)
            .env("RIMURU_PANE", parent)
            .args([
                "agent",
                "spawn",
                "--name",
                name,
                "--",
                "/bin/sh",
                "-c",
                r#"[ "$RIMURU_CHILD_AGENT" = 1 ] || exit 9
stty -echo
printf '\033]7501;state=idle:app=test\007'
while IFS= read -r prompt; do
    printf '\033]7501;state=working\007'
    while [ ! -e release-turn ]; do sleep 0.01; done
    printf 'Result: %s\n\033]7501;state=idle\007' "$prompt"
done"#,
            ])
            .output()
    };
    let coder = spawn(&root, "coder")?;
    assert!(
        coder.status.success(),
        "{}",
        String::from_utf8_lossy(&coder.stderr)
    );
    let coder: serde_json::Value = serde_json::from_slice(&coder.stdout)?;
    let coder = coder["id"].as_str().context("missing coder ID")?.to_owned();
    let tester = spawn(&coder, "tester")?;
    assert!(
        tester.status.success(),
        "{}",
        String::from_utf8_lossy(&tester.stderr)
    );
    let tester: serde_json::Value = serde_json::from_slice(&tester.stdout)?;
    let tester = tester["id"]
        .as_str()
        .context("missing tester ID")?
        .to_owned();
    assert_eq!(coder, "p2");
    assert_eq!(tester, "p3");
    let snapshot = spaces(&mut rpc).await?.remove(0);
    assert_eq!(snapshot.panes.len(), 1);
    assert_eq!(snapshot.agents.len(), 2);
    assert!(
        snapshot
            .agents
            .iter()
            .any(|agent| agent.id == tester && agent.parent == coder)
    );

    let new_pane = Request::PaneNew {
        space: Some(space_id.clone()),
        cwd: None,
        follow_pane: None,
        referrer_pane: None,
        cmd: None,
        status_title: None,
        tool: None,
        split: None,
    };
    assert!(matches!(call(&mut rpc, &new_pane).await?, Reply::Id(pane) if pane == "p4"));

    for (field, expected) in [
        ("pane", tester.as_str()),
        ("tab", "t1"),
        ("space", &space_id),
    ] {
        let result = command(session.directory.path(), &session.socket)
            .env("RIMURU_PANE", &tester)
            .args(["context", field])
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&result.stdout)?;
        assert_eq!(value[field], expected);
    }
    let outside = command(session.directory.path(), &session.socket)
        .arg("context")
        .output()?;
    assert!(!outside.status.success());
    assert!(String::from_utf8(outside.stderr)?.contains("no calling terminal"));

    let cli = |args: &[&str]| -> Result<String> {
        let result = command(session.directory.path(), &session.socket)
            .args(args)
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(String::from_utf8(result.stdout)?)
    };
    cli(&["agent", "bind-session", "ses_child", "--pane", &tester])?;
    cli(&["agent", "bind-session", "ses_resumed", "--pane", &tester])?;
    let binding: serde_json::Value =
        serde_json::from_str(&cli(&["context", "session", "--pane", &tester])?)?;
    assert_eq!(binding["session_id"], "ses_resumed");
    let unbound = command(session.directory.path(), &session.socket)
        .args(["context", "session", "--pane", &coder])
        .output()?;
    assert!(!unbound.status.success());
    assert!(String::from_utf8(unbound.stderr)?.contains("has no bound session ID"));

    let tabs: Vec<rimuru_protocol::TabInfo> =
        serde_json::from_str(&cli(&["tab", "ls", "--tab", "t1"])?)?;
    assert_eq!(
        tabs.iter().map(|tab| tab.id.as_str()).collect::<Vec<_>>(),
        ["t1", "t2"]
    );
    assert_eq!(tabs[0].space, space_id);
    assert_eq!(tabs[0].panes.as_slice(), std::slice::from_ref(&root));
    let panes: Vec<rimuru_protocol::PaneInfo> =
        serde_json::from_str(&cli(&["pane", "ls", "--tab", "t1"])?)?;
    assert_eq!(
        panes
            .iter()
            .map(|pane| pane.id.as_str())
            .collect::<Vec<_>>(),
        [root.as_str()]
    );
    let panes: Vec<rimuru_protocol::PaneInfo> =
        serde_json::from_str(&cli(&["pane", "ls", "--tab", "t1", "--include-agents"])?)?;
    assert_eq!(
        panes
            .iter()
            .map(|pane| pane.id.as_str())
            .collect::<Vec<_>>(),
        [root.as_str(), coder.as_str(), tester.as_str()]
    );
    assert_eq!(panes[2].session_id.as_deref(), Some("ses_resumed"));
    let invalid = call(
        &mut rpc,
        &Request::AgentBindSession {
            pane: tester.clone(),
            session_id: "invalid id".into(),
            harness: None,
        },
    )
    .await;
    assert!(invalid.is_err());
    let snapshot = spaces(&mut rpc).await?.remove(0);
    assert!(
        snapshot
            .agents
            .iter()
            .any(|agent| agent.id == tester && agent.session_id.as_deref() == Some("ses_resumed"))
    );
    assert!(
        snapshot
            .agents
            .iter()
            .any(|agent| agent.id == coder && agent.session_id.is_none())
    );

    let submit = Request::AgentSend {
        agent: tester.clone(),
        text: "Check the result".into(),
    };
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), call(&mut rpc, &submit)).await??,
        Reply::Ok
    ));
    let wait = Request::AgentWait {
        agent: tester.clone(),
    };
    let mut early = session.rpc().await?;
    let reply = tokio::time::timeout(Duration::from_millis(40), call(&mut early, &wait)).await;
    assert!(
        reply.is_err(),
        "wait returned before the submitted turn settled"
    );
    drop(early);
    std::fs::write(session.directory.path().join("release-turn"), "")?;
    assert!(
        matches!(tokio::time::timeout(Duration::from_secs(3), call(&mut rpc, &wait)).await??, Reply::Text(status) if status == "done")
    );
    assert!(matches!(call(&mut rpc, &wait).await?, Reply::Text(status) if status == "done"));

    drop(rpc);
    let mut rpc = session.rpc().await?;
    let read = Request::AgentRead {
        agent: tester.clone(),
        lines: 20,
    };
    assert!(
        matches!(call(&mut rpc, &read).await?, Reply::Text(text) if text.contains("Result: Check the result"))
    );
    let agents = spaces(&mut rpc).await?.remove(0).agents;
    assert!(
        agents
            .iter()
            .any(|agent| agent.id == tester && agent.status == Some(rimuru_protocol::Status::Idle))
    );

    assert!(matches!(
        call(&mut rpc, &Request::AgentClose { agent: coder }).await?,
        Reply::Ok
    ));
    assert!(spaces(&mut rpc).await?[0].agents.is_empty());
    assert_eq!(spaces(&mut rpc).await?[0].id, space_id);
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn exiting_foreground_agent_reaps_children_without_a_shell_prompt_report() -> Result<()> {
    let session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let workspace = space(&mut rpc, session.directory.path(), "Foreground parent").await?;
    let root = spaces(&mut rpc).await?[0].panes[0].id.clone();
    let fixture = session.directory.path().join("parent-agent");
    std::fs::write(
        &fixture,
        r#"printf '\033]7501;state=working:app=example\007\nparent-ready\n'
while [ ! -f parent-exit ]; do sleep 0.02; done
exit 17
"#,
    )?;
    send(&mut rpc, &root, "/bin/sh ./parent-agent").await?;
    captured(&mut rpc, &root, "parent-ready").await?;

    let Reply::Id(child) = call(
        &mut rpc,
        &Request::AgentSpawn {
            parent: root.clone(),
            name: Some("child".into()),
            cwd: None,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'worker\\n'; exec sleep 60".into(),
            ],
        },
    )
    .await?
    else {
        anyhow::bail!("expected child ID");
    };
    let Reply::Id(_) = call(
        &mut rpc,
        &Request::AgentSpawn {
            parent: child.clone(),
            name: Some("grandchild".into()),
            cwd: None,
            argv: vec!["/bin/sleep".into(), "60".into()],
        },
    )
    .await?
    else {
        anyhow::bail!("expected grandchild ID");
    };
    assert!(
        matches!(call(&mut rpc, &Request::Frames { panes: vec![rimuru_protocol::FrameQuery {
        pane: child, size: None, known: 0,
    }] }).await?, Reply::Frames(updates) if matches!(updates.as_slice(), [rimuru_protocol::FrameUpdate::Full(_)]))
    );

    std::fs::write(session.directory.path().join("parent-exit"), "")?;
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let snapshot = spaces(&mut rpc).await?.remove(0);
            assert_eq!(snapshot.id, workspace);
            assert!(snapshot.panes.iter().any(|pane| pane.id == root));
            if snapshot.agents.is_empty() {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn agent_commands_report_an_unexpected_child_exit() -> Result<()> {
    let session = Session::start()?;
    let project = session.directory.path();
    let mut rpc = session.rpc().await?;
    space(&mut rpc, project, "Child exit").await?;
    let root = spaces(&mut rpc).await?[0].panes[0].id.clone();
    let Reply::Id(child) = call(
        &mut rpc,
        &Request::AgentSpawn {
            parent: root,
            name: Some("worker".into()),
            cwd: None,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"printf '\033]7501;state=working:app=test\007worker-ready\n'
while [ ! -f release-crash ]; do /bin/sleep 0.01; done
printf 'last worker output\n'
exit 37"#
                    .into(),
            ],
        },
    )
    .await?
    else {
        anyhow::bail!("expected child pane");
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if spaces(&mut rpc).await?[0].agents[0].status == Some(rimuru_protocol::Status::Working)
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let wait = command(project, &session.socket)
        .args(["agent", "wait", &child, "--timeout", "2"])
        .stderr(Stdio::piped())
        .spawn()?;
    std::fs::write(project.join("release-crash"), "")?;
    let output = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || wait.wait_with_output()),
    )
    .await???;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    assert!(
        error.contains(&format!("Agent {child} exited unexpectedly")),
        "{error}"
    );
    assert!(error.contains("Exited with code 37"), "{error}");

    for request in [
        Request::AgentSend {
            agent: child.clone(),
            text: "prompt".into(),
        },
        Request::AgentBindSession {
            pane: child.clone(),
            session_id: "test-session".into(),
            harness: None,
        },
        Request::AgentSpawn {
            parent: child.clone(),
            name: None,
            cwd: None,
            argv: vec!["/bin/true".into()],
        },
    ] {
        let error = call(&mut rpc, &request).await.unwrap_err();
        assert!(error.to_string().contains("Exited with code 37"), "{error}");
    }
    let output = command(project, &session.socket)
        .args(["agent", "read", &child])
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("last worker output"));
    call(&mut rpc, &Request::AgentClose { agent: child }).await?;
    assert!(spaces(&mut rpc).await?[0].agents.is_empty());
    Ok(())
}

#[tokio::test]
async fn cold_restore_recovers_children_when_the_main_agent_has_no_binding() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let session = Session::start()?;
    let project = session.directory.path();
    let bin = project.join("harness-bin");
    std::fs::create_dir(&bin)?;
    let codex = bin.join("codex");
    let unavailable_id = "0f6f107f-c720-4c9a-8e12-7d4b1f9a2c01";
    let nested_id = "0f6f107f-c720-4c9a-8e12-7d4b1f9a2c02";
    let sibling_id = "0f6f107f-c720-4c9a-8e12-7d4b1f9a2c03";
    std::fs::write(
        &codex,
        format!(
            "#!/bin/sh\n[ \"$1\" = resume ] && [ \"$RIMURU_CHILD_AGENT\" = 1 ] || exit 9\n[ \"$5\" != {unavailable_id} ] || exit 1\nprintf '\\033]7501;state=idle:app=codex\\007resumed %s\\n' \"$5\"\nexec /bin/cat\n"
        ),
    )?;
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700))?;

    let mut rpc = session.rpc().await?;
    space(&mut rpc, project, "Child recovery").await?;
    let root = spaces(&mut rpc).await?[0].panes[0].id.clone();
    send(
        &mut rpc,
        &root,
        r#"printf '\033]633;E;main-agent\007\033]633;C\007\033]7501;state=idle:app=agy\007\n%s%s\n' main ready"#,
    )
    .await?;
    captured(&mut rpc, &root, "mainready").await?;

    let mut children: Vec<String> = Vec::new();
    for (name, native_id) in [
        ("coder", Some(unavailable_id)),
        ("unbound", None),
        ("tester", Some(nested_id)),
        ("reviewer", Some(sibling_id)),
    ] {
        let parent = match name {
            "unbound" => &children[0],
            "tester" => &children[1],
            _ => &root,
        };
        let Reply::Id(child) = call(
            &mut rpc,
            &Request::AgentSpawn {
                parent: parent.clone(),
                name: Some(name.into()),
                cwd: None,
                argv: vec!["/bin/sleep".into(), "60".into()],
            },
        )
        .await?
        else {
            anyhow::bail!("expected a delegated pane");
        };
        if let Some(native_id) = native_id {
            call(
                &mut rpc,
                &Request::AgentBindSession {
                    pane: child.clone(),
                    session_id: native_id.into(),
                    harness: Some("codex".into()),
                },
            )
            .await?;
        }
        children.push(child);
    }
    let before = spaces(&mut rpc).await?.remove(0);
    assert!(before.panes[0].session_id.is_none());
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    let restart = command(project, &session.socket)
        .env("PATH", &path)
        .args(["daemon", "restart"])
        .output()?;
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );

    let mut rpc = session.rpc().await?;
    captured(&mut rpc, &root, "Rimuru: No agent session ID was reported.").await?;
    for (child, expected) in [
        (
            &children[0],
            "Rimuru: The resumed agent exited unexpectedly.".into(),
        ),
        (&children[1], "Last recorded command: /bin/sleep 60".into()),
        (&children[2], format!("resumed {nested_id}")),
        (&children[3], format!("resumed {sibling_id}")),
    ] {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let Reply::Text(text) = call(
                    &mut rpc,
                    &Request::AgentRead {
                        agent: child.clone(),
                        lines: 16,
                    },
                )
                .await?
                else {
                    anyhow::bail!("expected child pane output");
                };
                if text.lines().any(|line| line == expected) {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| format!("waiting for {expected:?} in child {child}"))??;
    }
    send(
        &mut rpc,
        &root,
        r#"printf '\033]633;C\007\033]633;D;0\007\033]633;A\007\n%s%s\n' shell still-running"#,
    )
    .await?;
    captured(&mut rpc, &root, "shellstill-running").await?;
    let after = spaces(&mut rpc).await?.remove(0);
    assert_eq!(after.layout, before.layout);
    assert_eq!(after.agents.len(), 4);
    for (child, parent, name) in [
        (&children[0], &root, "coder"),
        (&children[1], &children[0], "unbound"),
        (&children[2], &children[1], "tester"),
        (&children[3], &root, "reviewer"),
    ] {
        assert!(
            after
                .agents
                .iter()
                .any(|agent| &agent.id == child && &agent.parent == parent && agent.name == name)
        );
    }
    let error = call(
        &mut rpc,
        &Request::AgentWait {
            agent: children[0].clone(),
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Exited with code 1"), "{error}");

    // Even without a runnable fallback shell, each saved node must remain visible and readable.
    let restart = command(project, &session.socket)
        .env("PATH", path)
        .env("SHELL", project.join("missing-shell"))
        .args(["daemon", "restart"])
        .output()?;
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );
    let mut rpc = session.rpc().await?;
    let restored = spaces(&mut rpc).await?.remove(0);
    assert_eq!(restored.layout, before.layout);
    assert_eq!(
        restored
            .agents
            .iter()
            .map(|agent| (&agent.id, &agent.parent, &agent.name))
            .collect::<Vec<_>>(),
        after
            .agents
            .iter()
            .map(|agent| (&agent.id, &agent.parent, &agent.name))
            .collect::<Vec<_>>()
    );
    let read = command(project, &session.socket)
        .args(["agent", "read", &children[1], "--lines", "16"])
        .output()?;
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    let recovery = String::from_utf8(read.stdout)?;
    assert!(recovery.contains("No shell could be started."));
    assert!(recovery.contains("Last recorded command: /bin/sleep 60"));
    let ready = command(project, &session.socket)
        .args(["agent", "wait", &children[2], "--timeout", "4"])
        .output()?;
    assert!(
        ready.status.success(),
        "{}",
        String::from_utf8_lossy(&ready.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ready.stdout)?,
        serde_json::json!({ "status": "idle" })
    );
    call(
        &mut rpc,
        &Request::AgentClose {
            agent: children[0].clone(),
        },
    )
    .await?;
    let remaining = spaces(&mut rpc).await?.remove(0).agents;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, children[3]);
    Ok(())
}

#[tokio::test]
async fn cold_restore_resumes_known_sessions_and_preserves_unavailable_panes() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let session = Session::start()?;
    let project = session.directory.path().to_path_buf();
    let bin = project.join("harness-bin");
    std::fs::create_dir(&bin)?;
    for (program, script) in [
        (
            "codex",
            "#!/bin/sh\n[ \"$1\" = resume ] || exit 9\nprintf '\\033]7501;state=idle:app=codex\\007resumed %s\\n' \"$5\"\nexec /bin/cat\n",
        ),
        ("agy", "#!/bin/sh\nexit 1\n"),
        (
            "opencode",
            "#!/bin/sh\n[ \"$1 $2\" = 'session list' ] && { printf '[]\\n'; exit 0; }; touch wrong-session-started\n",
        ),
    ] {
        let path = bin.join(program);
        std::fs::write(&path, script)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut rpc = session.rpc().await?;
    let space_id = space(&mut rpc, &project, "Recovery").await?;
    let root = spaces(&mut rpc).await?[0].panes[0].id.clone();
    let mut additional = Vec::new();
    for _ in 0..3 {
        let Reply::Id(pane) = call(
            &mut rpc,
            &Request::PaneNew {
                space: Some(space_id.clone()),
                cwd: None,
                follow_pane: None,
                referrer_pane: None,
                cmd: None,
                status_title: None,
                tool: None,
                split: None,
            },
        )
        .await?
        else {
            anyhow::bail!("expected another pane");
        };
        additional.push(pane);
    }
    let uuid = "0f6f107f-c720-4c9a-8e12-7d4b1f9a2c08";
    let work = project.join("work");
    std::fs::create_dir(&work)?;
    send(&mut rpc, &root, "cd work && printf '\\n%s%s\\n' cwd ready").await?;
    captured(&mut rpc, &root, "cwdready").await?;
    for (pane, harness, id) in [
        (&root, "codex", uuid),
        (&additional[1], "agy", uuid),
        (&additional[2], "opencode", "ses_missing"),
    ] {
        call(
            &mut rpc,
            &Request::AgentBindSession {
                pane: pane.clone(),
                session_id: id.into(),
                harness: Some(harness.into()),
            },
        )
        .await?;
    }
    send(&mut rpc, &additional[0], "printf '\\033]633;E;echo\\x20never-replay\\007\\033]633;C\\007\\033]7501;state=idle:app=agy\\007\\n%s%s\\n' capture ready").await?;
    captured(&mut rpc, &additional[0], "captureready").await?;
    let before = spaces(&mut rpc).await?.remove(0).layout;

    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    let restart = command(&project, &session.socket)
        .env("PATH", path)
        .args(["daemon", "restart"])
        .output()?;
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );
    let mut rpc = session.rpc().await?;
    captured(&mut rpc, &root, &format!("resumed {uuid}")).await?;
    captured(
        &mut rpc,
        &additional[0],
        "Last recorded command: echo never-replay",
    )
    .await?;
    captured(
        &mut rpc,
        &additional[1],
        "Rimuru: The resumed agent exited unexpectedly.",
    )
    .await?;
    captured(
        &mut rpc,
        &additional[2],
        "Rimuru: The saved opencode session could not be verified.",
    )
    .await?;
    assert!(!project.join("wrong-session-started").exists());
    let after = spaces(&mut rpc).await?.remove(0);
    assert_eq!(after.layout, before);
    let restored = after.panes.iter().find(|pane| pane.id == root).unwrap();
    assert_eq!(restored.session_id.as_deref(), Some(uuid));
    assert_eq!(
        std::fs::canonicalize(&restored.cwd)?,
        std::fs::canonicalize(work)?
    );
    send(&mut rpc, &additional[0], "printf '\\n%s%s\\n' shell ready").await?;
    captured(&mut rpc, &additional[0], "shellready").await?;
    let started = command(&project, &session.socket)
        .args(["daemon", "start"])
        .output()?;
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    captured(&mut rpc, &root, &format!("resumed {uuid}")).await?;
    for _ in 0..2 {
        let stopped = command(&project, &session.socket)
            .args(["daemon", "stop"])
            .output()?;
        assert!(
            stopped.status.success(),
            "{}",
            String::from_utf8_lossy(&stopped.stderr)
        );
        assert!(!project.join("engine.sock").exists());
        assert!(!session.socket.exists());
    }
    Ok(())
}

#[tokio::test]
async fn active_space_survives_restart_and_clears_when_archived() -> Result<()> {
    let mut session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let cwd = session.directory.path();
    let first = space(&mut rpc, cwd, "First Space").await?;
    let second = space(&mut rpc, cwd, "Second Space").await?;
    assert_ne!(first, second);
    assert!(matches!(
        call(&mut rpc, &Request::ActiveSpace).await?,
        Reply::ActiveSpace(None)
    ));
    call(
        &mut rpc,
        &Request::RememberSpace {
            space: second.clone(),
        },
    )
    .await?;
    session.restart_daemon()?;
    let mut rpc = session.rpc().await?;
    assert!(
        matches!(call(&mut rpc, &Request::ActiveSpace).await?, Reply::ActiveSpace(Some(id)) if id == second)
    );
    call(
        &mut rpc,
        &Request::SpaceArchive {
            space: Some(second),
        },
    )
    .await?;
    assert!(matches!(
        call(&mut rpc, &Request::ActiveSpace).await?,
        Reply::ActiveSpace(None)
    ));
    Ok(())
}

#[tokio::test]
async fn tab_history_survives_restart_and_archive_restore() -> Result<()> {
    use rimuru_protocol::TabHistory;

    let mut session = Session::start()?;
    let mut rpc = session.rpc().await?;
    let id = space(&mut rpc, session.directory.path(), "Tab history fixture").await?;
    let first = spaces(&mut rpc).await?.remove(0).panes.remove(0).id;
    call(
        &mut rpc,
        &Request::PaneNew {
            space: Some(id.clone()),
            cwd: None,
            follow_pane: None,
            referrer_pane: None,
            cmd: None,
            status_title: None,
            tool: None,
            split: None,
        },
    )
    .await?;
    let info = spaces(&mut rpc).await?.remove(0);
    let tabs: Vec<_> = info.layout.tabs().map(|(id, _, _)| id.to_owned()).collect();
    let mut history = TabHistory {
        active: tabs[1].clone(),
        previous: Some(tabs[0].clone()),
        focused_panes: [
            (tabs[0].clone(), first.clone()),
            (tabs[1].clone(), info.panes[1].id.clone()),
        ]
        .into(),
        ..TabHistory::default()
    };
    call(
        &mut rpc,
        &Request::RememberTabs {
            space: id.clone(),
            history: history.clone(),
        },
    )
    .await?;
    assert!(history.prune(&info.layout));
    session.restart_daemon()?;
    let mut rpc = session.rpc().await?;
    assert_eq!(
        spaces(&mut rpc).await?[0].tab_history.as_ref(),
        Some(&history)
    );

    call(
        &mut rpc,
        &Request::SpaceArchive {
            space: Some(id.clone()),
        },
    )
    .await?;
    session.restart_daemon()?;
    let mut rpc = session.rpc().await?;
    call(&mut rpc, &Request::SpaceUnarchive { space: id }).await?;
    assert_eq!(
        spaces(&mut rpc).await?[0].tab_history.as_ref(),
        Some(&history)
    );

    call(&mut rpc, &Request::PaneKill { pane: first }).await?;
    let info = spaces(&mut rpc).await?.remove(0);
    assert_eq!(info.tab_history.as_ref().unwrap().previous, None);
    assert!(history.prune(&info.layout));
    assert_eq!(info.tab_history, Some(history));
    Ok(())
}

#[tokio::test]
async fn archived_space_restores_before_expiry_and_cleans_up_bound_sessions_afterwards()
-> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut session = Session::start()?;
    let home = session.directory.path().to_owned();
    let bin = home.join("bin");
    std::fs::create_dir(&bin)?;
    let opencode = bin.join("opencode");
    std::fs::write(
        &opencode,
        r#"#!/bin/sh
case "$1 $2" in
    'session list') printf '[{"id":"ses_main"}]\n' ;;
    'session delete')
        [ "$3" != ses_failure ] || exit 1
        printf '%s\n' "$3" >> deleted-sessions ;;
    '--session ses_main') printf 'resumed-main\n'; exec /bin/sleep 60 ;;
    *) exit 2 ;;
esac
"#,
    )?;
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o700))?;
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    session.stop_daemon()?;
    session.daemon = command(&home, &session.socket)
        .env("PATH", &path)
        .args(["daemon", "serve"])
        .spawn()?;
    let mut rpc = session.rpc().await?;

    let main = space(&mut rpc, &home, "Archive fixture").await?;
    let before = spaces(&mut rpc).await?.remove(0);
    let pane = &before.panes[0].id;
    let Reply::Id(child) = call(
        &mut rpc,
        &Request::AgentSpawn {
            parent: pane.clone(),
            name: Some("coder".into()),
            cwd: None,
            argv: vec!["/bin/sleep".into(), "60".into()],
        },
    )
    .await?
    else {
        anyhow::bail!("expected child pane ID");
    };
    for (pane, session_id) in [(pane.as_str(), "ses_main"), (child.as_str(), "ses_child")] {
        call(
            &mut rpc,
            &Request::AgentBindSession {
                pane: pane.into(),
                session_id: session_id.into(),
                harness: Some("opencode".into()),
            },
        )
        .await?;
    }
    call(&mut rpc, &Request::AgentClose { agent: child }).await?;

    let archive = Request::SpaceArchive {
        space: Some(main.clone()),
    };
    let restore = Request::SpaceUnarchive {
        space: main.clone(),
    };
    call(&mut rpc, &archive).await?;
    assert!(spaces(&mut rpc).await?.is_empty());
    assert!(
        call(
            &mut rpc,
            &Request::Capture {
                pane: pane.clone(),
                lines: 1
            }
        )
        .await
        .is_err()
    );
    let Reply::ArchivedSpaces(list) = call(&mut rpc, &Request::SpaceArchives).await? else {
        anyhow::bail!("expected archive list");
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, main);
    assert_eq!(list[0].pending_sessions, 2);
    assert_eq!(list[0].expires_at - list[0].archived_at, 30 * 86400);
    assert!(!home.join("deleted-sessions").exists());

    call(&mut rpc, &restore).await?;
    captured(&mut rpc, pane, "resumed-main").await?;
    let restored = spaces(&mut rpc).await?.remove(0);
    assert_eq!(restored.id, main);
    assert_eq!(restored.layout, before.layout);
    call(&mut rpc, &archive).await?;

    let failure = space(&mut rpc, &home, "Failed cleanup fixture").await?;
    let pane = spaces(&mut rpc).await?.remove(0).panes.remove(0).id;
    call(
        &mut rpc,
        &Request::AgentBindSession {
            pane,
            session_id: "ses_failure".into(),
            harness: Some("opencode".into()),
        },
    )
    .await?;
    call(
        &mut rpc,
        &Request::SpaceArchive {
            space: Some(failure.clone()),
        },
    )
    .await?;

    let active = space(&mut rpc, &home, "Active fixture").await?;
    session.stop_daemon()?;
    let snapshot = home.join("workspace.json");
    let mut disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&snapshot)?)?;
    assert!(disk["spaces"].get(&active).is_some());
    for id in [&main, &failure] {
        assert!(disk["archives"][id]["layout"].is_object());
        disk["archives"][id]["archive"]["expires_at"] = 0.into();
    }
    std::fs::write(&snapshot, serde_json::to_vec(&disk)?)?;
    session.daemon = command(&home, &session.socket)
        .env("PATH", &path)
        .args(["daemon", "serve"])
        .spawn()?;
    let mut rpc = session.rpc().await?;
    assert!(call(&mut rpc, &restore).await.is_err());
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let Reply::ArchivedSpaces(list) = call(&mut rpc, &Request::SpaceArchives).await? else {
                anyhow::bail!("expected archive list");
            };
            if list.len() == 1 && list[0].id == failure && list[0].cleanup_error.is_some() {
                assert_eq!(list[0].pending_sessions, 1);
                let deleted = std::fs::read_to_string(home.join("deleted-sessions"))?;
                let mut ids = deleted.lines().collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids, ["ses_child", "ses_main"]);
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("waiting for expiration cleanup")??;
    session.stop_daemon()?;
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(snapshot)?)?;
    assert!(disk["spaces"].get(&active).is_some());
    assert!(disk["archives"].get(&main).is_none());
    assert!(disk["archives"][&failure]["layout"].is_object());

    Ok(())
}
