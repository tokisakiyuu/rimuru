use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, ensure};
use rimuru_protocol::WorktreeInfo;

pub struct PreparedWorktree {
    pub directory: tempfile::TempDir,
    pub info: WorktreeInfo,
}

pub const GIT_ENV_OVERRIDES: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"];

pub fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    for name in GIT_ENV_OVERRIDES {
        command.env_remove(name);
    }
    command
}

async fn run(cwd: &Path, args: &[&OsStr]) -> Result<Output> {
    tokio::process::Command::from(git(cwd))
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("run git in {}", cwd.display()))
}

pub async fn prepare(cwd: &Path, directory: &Path) -> Result<PreparedWorktree> {
    let source = run(cwd, &["rev-parse".as_ref(), "--show-toplevel".as_ref()]).await?;
    ensure!(source.status.success(), "No Git working tree");
    let source = Path::new(OsStr::from_bytes(
        source.stdout.strip_suffix(b"\n").unwrap_or(&source.stdout),
    ));
    let listing = list(cwd).await?;
    let root = listing
        .split(|byte| *byte == 0)
        .next()
        .and_then(|field| field.strip_prefix(b"worktree "))
        .and_then(|path| std::str::from_utf8(path).ok())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("Git did not report an absolute UTF-8 path for the main worktree")?;
    let name: String = source
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("worktree")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(40)
        .collect();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let directory = tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .tempdir_in(directory.canonicalize()?)
        .context("reserve a worktree directory")?;
    Ok(PreparedWorktree {
        directory,
        info: WorktreeInfo { root },
    })
}

async fn list(cwd: &Path) -> Result<Vec<u8>> {
    let listing = run(
        cwd,
        &[
            "worktree".as_ref(),
            "list".as_ref(),
            "--porcelain".as_ref(),
            "-z".as_ref(),
        ],
    )
    .await?;
    ensure!(
        listing.status.success(),
        "Could not locate the main worktree: {}",
        String::from_utf8_lossy(&listing.stderr).trim()
    );
    Ok(listing.stdout)
}

pub async fn cleanup(cwd: &Path, path: &Path) -> Result<()> {
    let output = run(
        cwd,
        &[
            "worktree".as_ref(),
            "remove".as_ref(),
            "--force".as_ref(),
            "--".as_ref(),
            path.as_os_str(),
        ],
    )
    .await?;
    if output.status.success() {
        return Ok(());
    }

    let registered = list(cwd).await?;
    let mut record = b"worktree ".to_vec();
    record.extend_from_slice(path.as_os_str().as_bytes());
    ensure!(
        !registered
            .split(|byte| *byte == 0)
            .any(|field| field == record),
        "Could not remove worktree: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    match tokio_remove_unregistered(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

async fn tokio_remove_unregistered(path: &Path) -> std::io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || fs::remove_dir_all(path))
        .await
        .map_err(std::io::Error::other)?
}
