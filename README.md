# Rimuru · `ru`

Rimuru is a terminal workspace for project-based work. Use Spaces to keep each project’s shells and coding agents together in tabs and split panes.

## Highlights

- **Nested child agents.** Agents can delegate to other harnesses, and those children can delegate in turn. Browse the full tree and inspect any child’s terminal in read-only mode.
- **Workspace recovery.** Pick up where you left off with your Spaces, tabs, pane layouts, focus history, and child-agent tree. Rimuru can also resume bound agent sessions.
- **Git worktree Spaces.** Open a new Space in a detached worktree with one shortcut and watch checkout hooks run in its first tab.
- **Built-in Git, Files, and Copy mode.** Inspect diffs, preview files, and follow links in terminal output without leaving Rimuru.

## Quick start

Install the prebuilt binary on macOS 15 or newer, on either Apple Silicon or Intel.

```sh
brew install tokisakiyuu/tap/rimuru
```

To build from source on a Unix system, use Rust 1.96 or newer and run `cargo install --path crates/cli --locked` from the repository.

```sh
cd /path/to/project
ru
```

Press `Ctrl+B` followed by `?` for the full shortcut list.

| After `Ctrl+B` | Action |
| --- | --- |
| `s` / `t` | Browse Spaces / switch tabs |
| `Ctrl+C` / `c` | Create a Space / tab |
| `_` / `-` | Split right / down |
| `h` `j` `k` `l` | Move between panes |
| `Tab` | Switch to the previous tab |
| `Enter` / `g` / `f` | Open Copy mode / Git / Files |
| `Shift+G` | Create a Git worktree in a new Space |
| `d` | Detach and leave your terminals running |

Run `ru` again to reattach. Closing the focused pane, tab, or Space returns focus to the most recently used item that is still open at that level.

## Agents and recovery

Start OpenCode, Codex, or Antigravity CLI in a pane as usual. Compatible agents show their status in the TUI and can send desktop notifications through a supported terminal.

For delegation, ask your agent to read `ru --pretty skill`. Inspect child agents from the tab switcher. Their panes open read-only until you unlock input with `Ctrl+B u`.

Install the Rimuru skill into your agent's project with

```sh
npx skills add tokisakiyuu/rimuru --skill rimuru
```

## Archives

Press `Ctrl+B Shift+A` to archive a Space and `Ctrl+B a` to browse archives. An archive can be restored for 30 days. **Delete now** starts permanent cleanup of the archive and its bound agent sessions after confirmation. Project files remain in place.

## Everyday commands

- `ru` opens or reattaches to your workspace.
- `ru daemon stop` stops Rimuru and its running terminals.
- `ru daemon restart` restarts Rimuru and restores the saved workspace.

## Credits

The interface draws on [Herdr TUI](https://herdr.dev/tui/docs/keyboard/), and the shortcuts follow the Oh my tmux! workflow. The built-in tools draw on [Herdr Lens](licenses/herdr-lens.txt), and the agent spinner comes from [cli-kit](licenses/cli-kit.txt).
