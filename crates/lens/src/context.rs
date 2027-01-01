//! Source pane metadata and filesystem-based Git repository discovery.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug, Default)]
pub struct SessionContext {
    pub cwd: Option<PathBuf>,
    pub foreground_cwd: Option<PathBuf>,
    pub git_root: Option<PathBuf>,
}

impl SessionContext {
    pub fn with_git(mut self) -> Self {
        self.git_root = self.working_dir().and_then(git_repository);
        self
    }

    pub fn working_dir(&self) -> Option<&Path> {
        self.foreground_cwd
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
            .or(self
                .cwd
                .as_deref()
                .filter(|path| !path.as_os_str().is_empty()))
    }

    pub fn resolve_reference(&self, path: &Path) -> io::Result<(PathBuf, fs::Metadata)> {
        let primary = self
            .working_dir()
            .map_or_else(|| path.to_owned(), |cwd| cwd.join(path));
        match primary.metadata() {
            Ok(metadata) => Ok((primary, metadata)),
            Err(error) if error.kind() == io::ErrorKind::NotFound && path.is_relative() => {
                if let Some(root) = &self.git_root {
                    let fallback = root.join(path);
                    if fallback != primary {
                        return fallback.metadata().map(|metadata| (fallback, metadata));
                    }
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

fn git_repository(cwd: &Path) -> Option<PathBuf> {
    for directory in cwd.ancestors() {
        let marker = directory.join(".git");
        let Ok(metadata) = fs::metadata(&marker) else {
            continue;
        };
        let git_dir = if metadata.is_dir() {
            marker
        } else if metadata.is_file() {
            let Ok(pointer) = fs::read_to_string(&marker) else {
                continue;
            };
            let Some(path) = pointer
                .trim_end()
                .strip_prefix("gitdir: ")
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            directory.join(path)
        } else {
            continue;
        };
        let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else {
            continue;
        };
        let head = head.trim_end();
        let branch = head
            .strip_prefix("ref: refs/heads/")
            .filter(|branch| !branch.is_empty());
        if branch.is_some()
            || head.starts_with("ref: refs/")
            || (matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Some(directory.to_owned());
        }
    }
    None
}
