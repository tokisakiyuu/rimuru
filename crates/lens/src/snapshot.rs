//! ANSI and observed terminal capture with display-cell coordinates and hyperlink state.

#[cfg(test)]
use std::sync::LazyLock;

#[cfg(test)]
use regex::Regex;
#[cfg(test)]
use unicode_segmentation::UnicodeSegmentation;
#[cfg(test)]
use unicode_width::UnicodeWidthStr;

use rimuru_protocol::{PaneFrame, ViewportLink, attr};

#[cfg(test)]
use crate::Result;

#[derive(Clone, Default)]
pub struct Cell {
    pub text: String,
    pub link: Option<usize>,
    pub continuation: bool,
}

pub struct Snapshot {
    width: u16,
    height: u16,
    cells: Vec<Cell>,
    urls: Vec<String>,
}

impl Snapshot {
    pub fn from_frame(frame: &PaneFrame, links: &[ViewportLink]) -> Self {
        let width = frame.size.cols;
        let height = frame.size.rows;
        let mut snapshot = Self {
            width,
            height,
            cells: vec![Cell::default(); usize::from(width) * usize::from(height)],
            urls: Vec::new(),
        };
        for (y, row) in frame.rows.iter().take(usize::from(height)).enumerate() {
            for (x, cell) in row.iter().take(usize::from(width)).enumerate() {
                snapshot.cells[y * usize::from(width) + x] = Cell {
                    text: cell
                        .text
                        .chars()
                        .filter(|c| !c.is_control() && *c != '\u{10eeee}')
                        .collect(),
                    link: None,
                    continuation: cell.attrs & attr::WIDE_TAIL != 0,
                };
            }
        }
        for link in links {
            if link.row >= height || link.start >= link.end || link.end > width {
                continue;
            }
            let index = snapshot.urls.len();
            snapshot.urls.push(link.uri.clone());
            for x in link.start..link.end {
                let offset = usize::from(link.row) * usize::from(width) + usize::from(x);
                snapshot.cells[offset].link = Some(index);
            }
        }
        snapshot
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    pub fn cell(&self, x: u16, y: u16) -> &Cell {
        &self.cells[usize::from(y) * usize::from(self.width) + usize::from(x)]
    }

    pub fn url(&self, x: u16, y: u16) -> Option<&str> {
        self.cell(x, y).link.map(|index| self.urls[index].as_str())
    }
}

#[cfg(test)]
pub(crate) fn parse_frame(width: u16, height: u16, ansi: &str) -> Result<Snapshot> {
    if width == 0 || height == 0 {
        return Err("Frame has an empty viewport".into());
    }
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\x1b\]([^\x07\x1b]*)(?:\x07|\x1b\\)|",
            r"\x1b\[([0-?]*)([ -/]*)([@-~])|",
            r"(?s:\x1b[P_^X].*?\x1b\\)|\x1b[ -/]*[@-~]|\r|\n|[^\x00-\x1f\x7f]+"
        ))
        .expect("valid ANSI token pattern")
    });
    let mut cells = vec![Cell::default(); usize::from(width) * usize::from(height)];
    let mut urls = Vec::new();
    let (mut col, mut row) = (0u16, 0u16);
    let mut link = None;
    for token in TOKENS.captures_iter(ansi) {
        let raw = &token[0];
        if let Some(osc) = token.get(1) {
            if let Some(("8", _, target)) = split_osc(osc.as_str()) {
                link = (!target.is_empty()).then(|| {
                    if let Some(index) = urls.iter().position(|url| url == target) {
                        index
                    } else {
                        urls.push(target.to_owned());
                        urls.len() - 1
                    }
                });
            }
        } else if let (Some(params), Some(intermediate), Some(command)) =
            (token.get(2), token.get(3), token.get(4))
        {
            if !intermediate.is_empty() {
                continue;
            }
            let mut params = params.as_str().split(';');
            let count = params.next().unwrap_or_default();
            if !count.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let count = count.parse::<u16>().unwrap_or(1).max(1);
            match command.as_str() {
                "H" | "f" => {
                    row = (count - 1).min(height - 1);
                    let column = params.next().and_then(|value| value.parse::<u16>().ok());
                    col = column.unwrap_or(1).saturating_sub(1).min(width - 1);
                }
                "C" => col = col.saturating_add(count).min(width),
                "G" => col = (count - 1).min(width - 1),
                "J" if count == 2 => cells.fill(Cell::default()),
                "X" => {
                    let start = usize::from(row) * usize::from(width);
                    let end = col.saturating_add(count).min(width);
                    cells[start + usize::from(col)..start + usize::from(end)].fill(Cell::default());
                }
                _ => {}
            }
        } else {
            match raw {
                "\r" => col = 0,
                "\n" => row = row.saturating_add(1).min(height - 1),
                _ if !raw.starts_with('\x1b') => {
                    for grapheme in raw.graphemes(true) {
                        let size = grapheme.width() as u16;
                        if size == 0 || size > width - col {
                            continue;
                        }
                        let index = usize::from(row) * usize::from(width) + usize::from(col);
                        cells[index] = Cell {
                            text: grapheme.into(),
                            link,
                            continuation: false,
                        };
                        for offset in 1..usize::from(size) {
                            cells[index + offset] = Cell {
                                text: String::new(),
                                link,
                                continuation: true,
                            };
                        }
                        col += size;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(Snapshot {
        width,
        height,
        cells,
        urls,
    })
}

#[cfg(test)]
fn split_osc(value: &str) -> Option<(&str, &str, &str)> {
    let (command, rest) = value.split_once(';')?;
    let (params, target) = rest.split_once(';')?;
    Some((command, params, target))
}
