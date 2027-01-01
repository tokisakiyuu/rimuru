//! Extraction and resolution of OSC 8 links, URLs, and file locations from visible cells.

use std::{
    env,
    fmt::{self, Display, Formatter},
    ops::Range,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::{Captures, Regex};

use crate::snapshot::Snapshot;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Kind {
    Url,
    Location,
    File,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct FileLocation {
    pub row: Option<usize>,
    pub end_row: Option<usize>,
    pub col: Option<usize>,
}

impl Display for FileLocation {
    fn fmt(&self, format: &mut Formatter<'_>) -> fmt::Result {
        if let Some(row) = self.row {
            write!(format, ":{row}")?;
            if let Some(end_row) = self.end_row.filter(|&end| end > row) {
                write!(format, "-{end_row}")?;
            } else if let Some(col) = self.col {
                write!(format, ":{col}")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Target {
    Url(String),
    File {
        path: PathBuf,
        location: FileLocation,
    },
}

impl Target {
    #[cfg(test)]
    pub fn kind(&self) -> Kind {
        match self {
            Self::Url(_) => Kind::Url,
            Self::File { location, .. } if location.row.is_some() => Kind::Location,
            Self::File { .. } => Kind::File,
        }
    }

    #[cfg(test)]
    pub fn label(&self, base: &Path) -> String {
        if let Self::File { path, location } = self
            && let Ok(relative) = path.strip_prefix(base)
        {
            return format!("{}{location}", relative.display());
        }
        self.to_string()
    }
}

impl Display for Target {
    fn fmt(&self, format: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => format.write_str(url),
            Self::File { path, location } => write!(format, "{}{location}", path.display()),
        }
    }
}

#[derive(Debug)]
pub struct Reference {
    pub y: u16,
    pub columns: Range<u16>,
    pub target: Target,
    pub occurrence: usize,
}

static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(?:https?|file)://[^\s<>"'`“”‘’]+"#).unwrap());

const COLON_LOCATOR: &str =
    r":(?P<row>[0-9]+)(?::(?P<col>[0-9]+))?(?:-L?(?P<end_row>[0-9]+)(?::[0-9]+)?)?";
const HASH_LOCATOR: &str = r"L(?P<hash_row>[0-9]+)(?:-L?(?P<hash_end_row>[0-9]+))?";
const PAREN_LOCATOR: &str = r"\((?P<paren_row>[0-9]+),(?P<paren_col>[0-9]+)\)";

static FILE_URL_COLON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"{COLON_LOCATOR}\z")).unwrap());
static FILE_URL_FRAGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\A{HASH_LOCATOR}\z")).unwrap());

static FILE: LazyLock<Regex> = LazyLock::new(|| {
    let path =
        r#"(?:"(?P<double>[^"\t]+)"|'(?P<single>[^'\t]+)'|(?P<bare>[\p{L}\p{M}\p{N}_~./+@-]+))"#;
    Regex::new(&format!(
        "{path}(?:{COLON_LOCATOR}|{PAREN_LOCATOR}|#{HASH_LOCATOR})?"
    ))
    .unwrap()
});
static QUOTED_LOCATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:{COLON_LOCATOR}|{PAREN_LOCATOR}|#{HASH_LOCATOR})\z"
    ))
    .unwrap()
});

pub fn extract(
    snapshot: &Snapshot,
    wrapped_rows: &[u16],
    wrapped_edges: (&str, &str),
) -> Vec<Reference> {
    let home = env::var_os("HOME").map(PathBuf::from);
    extract_with_home(snapshot, home.as_deref(), wrapped_rows, wrapped_edges)
}

fn extract_with_home(
    snapshot: &Snapshot,
    home: Option<&Path>,
    wrapped_rows: &[u16],
    (prefix, suffix): (&str, &str),
) -> Vec<Reference> {
    let (width, height) = snapshot.size();
    let mut references: Vec<Reference> = Vec::new();
    let mut text = String::new();
    let mut byte_columns = Vec::new();
    let row_width = u32::from(width);
    let mut first = 0;
    // Only join physical rows marked as soft wraps. Prefix and suffix text
    // can complete a match beyond the viewport, but have no visible cells.
    while first < height {
        let mut last = first;
        while last + 1 < height && wrapped_rows.binary_search(&last).is_ok() {
            last += 1;
        }

        let row_start = references.len();
        text.clear();
        byte_columns.clear();
        if first == 0 {
            text.push_str(prefix);
        }
        let visible_start = text.len();
        for y in first..=last {
            let mut x = 0;
            while x < width {
                let Some(url) = snapshot.url(x, y) else {
                    x += 1;
                    continue;
                };
                let start = x;
                while x < width && snapshot.url(x, y) == Some(url) {
                    x += 1;
                }
                let occurrence = references
                    .last()
                    .filter(|previous| {
                        start == 0
                            && y > first
                            && previous.y == y - 1
                            && previous.columns.end == width
                            && snapshot.url(width - 1, y - 1) == Some(url)
                    })
                    .map_or(references.len(), |previous| previous.occurrence);
                references.push(Reference {
                    y,
                    columns: start..x,
                    target: link_target(url),
                    occurrence,
                });
            }
            for x in 0..width {
                let cell = snapshot.cell(x, y);
                if cell.continuation {
                    continue;
                }
                let symbol = if cell.text.is_empty() {
                    " "
                } else {
                    &cell.text
                };
                text.push_str(symbol);
                let position = u32::from(y) * row_width + u32::from(x);
                byte_columns.extend(std::iter::repeat_n(position, symbol.len()));
            }
        }
        byte_columns.push(u32::from(last + 1) * row_width);
        let visible_end = text.len();
        if last + 1 == height {
            text.push_str(suffix);
        }
        let columns = |range: Range<usize>| {
            let start = range.start.max(visible_start);
            let end = range.end.min(visible_end);
            if start >= end {
                return None;
            }
            // A regex boundary inside a grapheme still highlights the full cell.
            let last = byte_columns[end - 1 - visible_start];
            let end = byte_columns.partition_point(|&column| column <= last);
            Some(byte_columns[start - visible_start]..byte_columns[end])
        };

        // Retain explicit OSC 8 targets and split wrapped plain-text matches into visible spans.
        let mut add = |span: Range<u32>, target: &mut dyn FnMut() -> Option<Target>| {
            if references[row_start..].iter().any(|reference| {
                let row = u32::from(reference.y) * row_width;
                span.start < row + u32::from(reference.columns.end)
                    && row + u32::from(reference.columns.start) < span.end
            }) {
                return;
            }
            let Some(target) = target() else {
                return;
            };
            let occurrence = references.len();
            for row in span.start / row_width..=(span.end - 1) / row_width {
                let start = span.start.saturating_sub(row * row_width) as u16;
                let end = (span.end - row * row_width).min(row_width) as u16;
                references.push(Reference {
                    y: row as u16,
                    columns: start..end,
                    target: target.clone(),
                    occurrence,
                });
            }
        };
        for url in URL.find_iter(&text) {
            let trimmed = trim_url(url.as_str());
            if trimmed
                .split_once("://")
                .is_some_and(|(_, rest)| !rest.is_empty())
                && let Some(span) = columns(url.start()..url.start() + trimmed.len())
            {
                add(span, &mut || Some(link_target(trimmed)));
            }
        }

        for candidate in FILE.captures_iter(&text) {
            let whole = candidate.get(0).unwrap();
            // Keep tokens such as abc123 and src/lib.rs together.
            if text[..whole.start()].ends_with(path_char)
                || text[whole.end()..].starts_with(|c: char| c != '.' && path_char(c))
            {
                continue;
            }
            let path = candidate
                .name("double")
                .or_else(|| candidate.name("single"))
                .unwrap_or_else(|| candidate.name("bare").unwrap());
            let quoted = candidate.name("bare").is_none();
            let mut raw = path.as_str();
            let mut embedded = None;
            if quoted && whole.end() == path.end() + 1 {
                embedded = QUOTED_LOCATOR.captures(raw);
                if let Some(locator) = &embedded {
                    raw = &raw[..locator.get(0).unwrap().start()];
                }
            }
            let Some(location) = parse_location(embedded.as_ref().unwrap_or(&candidate)) else {
                continue;
            };
            let row = location.row;
            if !quoted && row.is_none() {
                raw = raw.trim_end_matches('.');
            }
            if !looks_like_path(raw) {
                continue;
            }
            let end = if row.is_none() && !quoted {
                path.start() + raw.len()
            } else {
                whole.end()
            };
            let Some(span) = columns(whole.start()..end) else {
                continue;
            };
            add(span, &mut || {
                let path = expand_home(raw, home);
                Some(Target::File { path, location })
            });
        }
        references[row_start..].sort_by_key(|reference| (reference.y, reference.columns.start));
        first = last + 1;
    }
    references
}

fn path_char(c: char) -> bool {
    c.is_alphanumeric() || "_~/.+@-".contains(c)
}

fn link_target(url: &str) -> Target {
    file_url_target(url).unwrap_or_else(|| Target::Url(url.to_owned()))
}

fn file_url_target(url: &str) -> Option<Target> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let path_start = rest.find('/')?;
    let (host, path) = rest.split_at(path_start);
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let (uri_path, fragment) = path.split_once('#').unwrap_or((path, ""));
    let uri_path = uri_path.split('?').next()?;
    // Split location suffixes before decoding so encoded delimiters remain in filenames.
    let (uri_path, location) = if let Some(fragment) = FILE_URL_FRAGMENT.captures(fragment) {
        (uri_path, parse_location(&fragment)?)
    } else if let Some(suffix) = FILE_URL_COLON.captures(uri_path) {
        (
            &uri_path[..suffix.get(0)?.start()],
            parse_location(&suffix)?,
        )
    } else {
        (uri_path, FileLocation::default())
    };
    let path = PathBuf::from(percent_decode(uri_path)?);
    path.is_absolute()
        .then_some(Target::File { path, location })
}

fn parse_location(captures: &Captures<'_>) -> Option<FileLocation> {
    let value = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| captures.name(name))
            .map(|m| m.as_str())
    };
    let number = |names: &[&str]| match value(names) {
        Some(value) => line_number(value).map(Some),
        None => Some(None),
    };
    let row = number(&["row", "paren_row", "hash_row"])?;
    let col = number(&["col", "paren_col"])?;
    let end_row = value(&["end_row", "hash_end_row"])
        .and_then(line_number)
        .filter(|&end| row.is_some_and(|start| end > start));
    Some(FileLocation { row, end_row, col })
}

fn line_number(value: &str) -> Option<usize> {
    value.parse().ok().filter(|&value| value > 0)
}

fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok()
}

fn trim_url(url: &str) -> &str {
    let mut parens = url
        .matches(')')
        .count()
        .saturating_sub(url.matches('(').count());
    let mut brackets = url
        .matches(']')
        .count()
        .saturating_sub(url.matches('[').count());
    url.trim_end_matches(|c| match c {
        ')' if parens > 0 => {
            parens -= 1;
            true
        }
        ']' if brackets > 0 => {
            brackets -= 1;
            true
        }
        '}' | ',' | '.' | ';' | '!' | '?' | ':' => true,
        _ => false,
    })
}

// Bare words do not carry enough information to distinguish a path from prose.
fn looks_like_path(raw: &str) -> bool {
    raw.contains('/')
        || (raw.contains('.') && raw.chars().any(char::is_alphabetic))
        || matches!(
            raw,
            "~" | "README" | "LICENSE" | "COPYING" | "Makefile" | "Dockerfile" | "Gemfile"
        )
}

fn expand_home(raw: &str, home: Option<&Path>) -> PathBuf {
    match (home, raw.strip_prefix("~/")) {
        (Some(home), Some(relative)) => home.join(relative),
        (Some(home), None) if raw == "~" => home.to_owned(),
        _ => PathBuf::from(raw),
    }
}

#[cfg(test)]
mod tests {
    use crate::snapshot::parse_frame;

    use super::*;

    fn scan(text: &str, home: Option<&Path>) -> Vec<Reference> {
        let snapshot = parse_frame(240, 8, text).unwrap();
        extract_with_home(&snapshot, home, &[], ("", ""))
    }

    #[test]
    fn wrapped_url_keeps_the_same_target_on_both_rows() {
        let prefix = "URL https://example.";
        assert_eq!(prefix.len(), 20);
        let snapshot =
            parse_frame(20, 3, "URL https://example.\r\norg/docs?view=full\r\ntext").unwrap();
        let refs = extract_with_home(&snapshot, None, &[0], ("", ""));
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].columns, 4..20);
        assert_eq!(refs[1].columns, 0..18);
        assert_eq!(refs[0].occurrence, refs[1].occurrence);
        for reference in refs {
            assert_eq!(
                reference.target.to_string(),
                "https://example.org/docs?view=full"
            );
        }
    }

    #[test]
    fn wrapped_osc8_segments_share_an_occurrence_across_soft_wraps_only() {
        let snapshot = parse_frame(
            4,
            3,
            "\x1b]8;;https://example.test\x07abcd\r\nefgh\r\nijkl\x1b]8;;\x07",
        )
        .unwrap();
        let refs = extract_with_home(&snapshot, None, &[0], ("", ""));
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0].occurrence, refs[1].occurrence);
        assert_ne!(refs[1].occurrence, refs[2].occurrence);
    }

    #[test]
    fn wrapped_url_uses_text_past_the_viewport_edges() {
        let snapshot = parse_frame(8, 1, "mple.org").unwrap();
        let refs = extract_with_home(&snapshot, None, &[0], ("https://exa", "/docs?view=full"));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].columns, 0..8);
        assert_eq!(
            refs[0].target.to_string(),
            "https://example.org/docs?view=full"
        );
    }

    #[test]
    fn osc8_has_priority_and_preserves_target_and_wide_span() {
        let refs = scan(
            "\x1b]8;id=link;https://example.org/item;a\x1b\\界https://label.test\x1b]8;;\x07!\r\n\x1b]8;;mailto:hello@example.org\x07Mail\x1b]8;;\x07",
            None,
        );
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].target.to_string(), "https://example.org/item;a");
        assert_eq!(refs[0].columns, 0..20);
        assert_eq!(refs[1].target.to_string(), "mailto:hello@example.org");
        assert_eq!(refs[1].y, 1);
        assert_eq!(refs[1].columns, 0..4);
    }

    #[test]
    fn bare_urls_trim_punctuation_keep_balanced_pairs_and_use_display_columns() {
        let refs = scan(
            "界 [https://example.org/a(1)], “http://[::1]”; 'https://a.test/q?x=1;y=2'. https://example.org/a.rs:42:10]",
            None,
        );
        let targets: Vec<_> = refs.iter().map(|item| item.target.to_string()).collect();
        assert_eq!(
            targets,
            [
                "https://example.org/a(1)",
                "http://[::1]",
                "https://a.test/q?x=1;y=2",
                "https://example.org/a.rs:42:10"
            ]
        );
        assert_eq!(refs[0].columns, 4..28);
        assert!(
            refs.iter()
                .all(|reference| reference.target.kind() == Kind::Url)
        );
    }

    #[test]
    fn decodes_local_file_urls_and_extracts_their_display_spans() {
        let refs = scan(
            concat!(
                "界 (file:///Users/foo/bar.rs), file://localhost/Users/foo/bar.rs\r\n",
                "file:///path/to/my%20file.rs#L10 file:///path/to/file.rs#L10-L20\r\n",
                "file:///path/to/file.rs:10:5 FILE://LOCALHOST/%E4%B8%AD%E6%96%87.rs:12\r\n",
                "file:///a%23L8%3A9+%25.rs",
            ),
            None,
        );
        let targets: Vec<_> = refs
            .iter()
            .map(|reference| reference.target.to_string())
            .collect();
        assert_eq!(
            targets,
            [
                "/Users/foo/bar.rs",
                "/Users/foo/bar.rs",
                "/path/to/my file.rs:10",
                "/path/to/file.rs:10-20",
                "/path/to/file.rs:10:5",
                "/中文.rs:12",
                "/a#L8:9+%.rs",
            ]
        );
        assert_eq!(refs[0].columns, 4..28);
        assert_eq!(refs[0].target.kind(), Kind::File);
        assert_eq!(refs[2].target.kind(), Kind::Location);
        assert_eq!(
            refs[4].target,
            Target::File {
                path: "/path/to/file.rs".into(),
                location: FileLocation {
                    row: Some(10),
                    col: Some(5),
                    ..FileLocation::default()
                },
            }
        );
    }

    #[test]
    fn classifies_osc8_file_targets_and_keeps_remote_or_invalid_uris_as_urls() {
        let refs = scan(
            "\x1b]8;;file://localhost/tmp/my%20file.rs#L10-L20\x07界 open\x1b]8;;\x07 file://remote/tmp/file.rs:10 file:///a%00.rs file:///a%XX.rs",
            None,
        );
        assert_eq!(refs.len(), 4);
        assert_eq!(refs[0].columns, 0..7);
        assert_eq!(
            refs[0].target,
            Target::File {
                path: "/tmp/my file.rs".into(),
                location: FileLocation {
                    row: Some(10),
                    end_row: Some(20),
                    col: None
                },
            }
        );
        assert!(
            refs[1..]
                .iter()
                .all(|reference| reference.target.kind() == Kind::Url)
        );
    }

    #[test]
    fn extracts_and_formats_ranges_from_paths_and_file_links() {
        let forms = [
            "path/to/file.rs:37-40",
            "path/to/file.rs:37-L40",
            "path/to/file.rs#L37-L40",
            "path/to/file.rs#L37-40",
            "path/to/file.rs:37:5-40:10",
            "file:///abs/path/to/file.rs#L37-L40",
            "file:///abs/path/to/file.rs#L37-40",
            "file:///abs/path/to/file.rs:37-40",
            "file:///abs/path/to/file.rs:37-L40",
        ];
        for (index, form) in forms.into_iter().enumerate() {
            let references = scan(form, None);
            assert_eq!(references.len(), 1, "{form}");
            let reference = &references[0];
            assert_eq!(reference.columns, 0..form.len() as u16);
            let path = if form.starts_with("file:") {
                "/abs/path/to/file.rs"
            } else {
                "path/to/file.rs"
            };
            assert_eq!(
                reference.target,
                Target::File {
                    path: path.into(),
                    location: FileLocation {
                        row: Some(37),
                        end_row: Some(40),
                        col: (index == 4).then_some(5)
                    },
                }
            );
            assert_eq!(reference.target.to_string(), format!("{path}:37-40"));
        }

        let refs = scan(
            "\x1b]8;;file:///abs/path/to/my%20file.rs#L37-L40\x07open\x1b]8;;\x07",
            None,
        );
        assert_eq!(
            refs[0].target.label(Path::new("/abs")),
            "path/to/my file.rs:37-40"
        );
    }

    #[test]
    fn normalizes_reversed_equal_and_zero_ranges_to_a_single_line() {
        for (form, expected) in [
            ("file.rs:37-37", "file.rs:37"),
            ("file.rs#L37-L20", "file.rs:37"),
            ("file.rs:37:5-20:10", "file.rs:37:5"),
            ("file:///abs/file.rs:37-0", "/abs/file.rs:37"),
        ] {
            let refs = scan(form, None);
            assert_eq!(refs.len(), 1, "{form}");
            assert!(matches!(
                refs[0].target,
                Target::File {
                    location: FileLocation { end_row: None, .. },
                    ..
                }
            ));
            assert_eq!(refs[0].target.to_string(), expected);
            assert_eq!(refs[0].columns, 0..form.len() as u16);
        }
    }

    #[test]
    fn recognizes_supported_locators_even_when_the_file_is_missing() {
        let refs = scan(
            "(path/to/file.rs:42:10), path/to/file.rs:42; path/to/file.rs(42,10), path/to/file.rs#L42 './foo.ts:12' ~/foo.md:3 /abs/path.py:8:2\r\n\"./with space.rs\":5:6",
            Some(Path::new("/home/test")),
        );
        let targets: Vec<_> = refs.iter().map(|item| item.target.to_string()).collect();
        assert_eq!(
            targets,
            [
                "path/to/file.rs:42:10",
                "path/to/file.rs:42",
                "path/to/file.rs:42:10",
                "path/to/file.rs:42",
                "./foo.ts:12",
                "/home/test/foo.md:3",
                "/abs/path.py:8:2",
                "./with space.rs:5:6",
            ]
        );
        assert_eq!(refs[0].columns, 1..22);
        assert!(
            refs.iter()
                .all(|reference| reference.target.kind() == Kind::Location)
        );
    }

    #[test]
    fn detects_paths_without_checking_the_filesystem() {
        let refs = scan(
            r#"[./foo.ts], README. ~/missing.md "./with spaces.rs" /abs/dir a/b missing.md ordinary sub/ ../ / .hidden 127.0.0.1"#,
            Some(Path::new("/home/test")),
        );
        let targets: Vec<_> = refs.iter().map(|item| item.target.to_string()).collect();
        assert_eq!(
            targets,
            [
                "./foo.ts",
                "README",
                "/home/test/missing.md",
                "./with spaces.rs",
                "/abs/dir",
                "a/b",
                "missing.md",
                "sub/",
                "../",
                "/",
                ".hidden",
            ]
        );
        assert_eq!(refs[0].columns, 1..9);
    }

    #[test]
    fn rejects_zero_and_overflowing_locations() {
        let refs = scan(
            "file.rs:0 file.rs:2:0 file.rs(0,2) file.rs#L0 file.rs:999999999999999999999999",
            None,
        );
        assert!(refs.is_empty());
    }
}
