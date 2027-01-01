use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ghostty_vt::{
    Terminal, TerminalOptions, fmt, key,
    kitty::graphics::{Compression, ImageFormat, RustPngDecoder, set_png_decoder},
    mouse, paste,
    render::{CellIterator, CursorVisualStyle, Dirty, ImageIterator, RenderState, RowIterator},
    screen::CellWide,
    selection::Selection,
    snapshot,
    style::{RgbColor, Underline},
    terminal::{
        ClipboardWrite, Event, Mode, Point, PointCoordinate, ProgressState, ScrollViewport,
    },
};
use rimuru_protocol::{
    Action, Cell, CursorStyle, DesktopNotification, Image, Key, Mouse, MouseAction, Placement,
    Size, Status, ViewportLink, attr, mods,
};

pub enum OscEvent {
    Title(String),
    Status(Option<Status>),
    ProgramStatus {
        id: String,
        status: Option<Status>,
        app: Option<String>,
        question: Option<String>,
    },
    ShellStatus(Status),
    ShellCommandLine(String),
    ShellCommandFinished(Option<u32>),
    Notification(DesktopNotification),
    ClipboardWrite(String),
    Reply(Vec<u8>),
    Sync(bool),
}

pub struct Cursor {
    pub position: (u16, u16),
    pub style: CursorStyle,
}

pub trait TerminalEmulator {
    fn feed_bytes(&mut self, bytes: &[u8]);
    fn resize(&mut self, size: Size) -> Result<()>;
    fn update_cells(&mut self, rows: &mut Vec<Arc<[Cell]>>) -> Result<()>;
    fn cursor(&mut self) -> Result<Option<Cursor>>;
    fn kitty_placements(&mut self) -> Result<Vec<Placement>>;
    fn image(&self, id: u32, generation: u64) -> Result<Image>;
    fn capture_text(&self, lines: usize) -> Result<String>;
    fn osc_events(&mut self) -> Vec<OscEvent>;
    fn key(&mut self, key: Key) -> Result<Vec<u8>>;
    fn mouse(&mut self, mouse: Mouse) -> Result<Vec<u8>>;
    fn viewport_row(&self) -> Result<u32>;
    fn freeze(&self) -> Result<Ghostty>;
    fn copy_selection(
        &self,
        start: (u16, u32),
        end: (u16, u32),
        rectangular: bool,
    ) -> Result<String>;
    fn paste(&self, text: String) -> Result<Vec<u8>>;
    fn bracketed_paste(&self) -> Result<bool>;
    fn focus(&self, focused: bool) -> Result<&'static [u8]>;
    fn scroll(&mut self, lines: i32);
    fn follow_output(&mut self) -> Result<bool>;
    fn animate(&mut self, now_ms: u64) -> Result<Option<u64>>;
}

pub struct Ghostty {
    terminal: Terminal,
    render: RenderState,
    rows: RowIterator,
    cells: CellIterator,
    images: ImageIterator,
    keys: key::Encoder,
    mouse: mouse::Encoder,
    size: Size,
    metadata: vte::Parser,
    events: Vec<OscEvent>,
}

impl Ghostty {
    pub fn viewport_references(&self) -> Result<(Vec<ViewportLink>, Vec<u16>)> {
        let mut links: Vec<ViewportLink> = Vec::new();
        let mut wrapped = Vec::new();
        let mut uri = [0; 4096];
        for row in 0..self.size.rows {
            let metadata = self
                .terminal
                .grid_ref(Point::Viewport(PointCoordinate {
                    x: 0,
                    y: row.into(),
                }))?
                .row()?;
            if metadata.is_wrapped()? {
                wrapped.push(row);
            }
            if !metadata.has_hyperlink()? {
                continue;
            }
            for col in 0..self.size.cols {
                let grid = self.terminal.grid_ref(Point::Viewport(PointCoordinate {
                    x: col,
                    y: row.into(),
                }))?;
                if !grid.cell()?.has_hyperlink()? {
                    continue;
                }
                let Ok(length) = grid.hyperlink_uri(&mut uri) else {
                    continue;
                };
                let Ok(uri) = std::str::from_utf8(&uri[..length]) else {
                    continue;
                };
                if uri.is_empty() || uri.chars().any(char::is_control) {
                    continue;
                }
                if let Some(link) = links.last_mut()
                    && link.row == row
                    && link.end == col
                    && link.uri == uri
                {
                    link.end += 1;
                } else if links.len() < 1024 {
                    links.push(ViewportLink {
                        row,
                        start: col,
                        end: col + 1,
                        uri: uri.into(),
                    });
                }
            }
        }
        Ok((links, wrapped))
    }

    pub fn wrapped_viewport_edges(&self, last_row_wrapped: bool) -> Result<(String, String)> {
        let first = self.viewport_row()?;
        let last = first + u32::from(self.size.rows.saturating_sub(1));
        let final_row = self.terminal.total_rows()?.saturating_sub(1) as u32;
        let grid = |x, y| {
            self.terminal
                .grid_ref(Point::Screen(PointCoordinate { x, y }))
        };
        let format = |start, end| -> Result<String> {
            let selection = Selection::new(
                grid(0, start)?,
                grid(self.size.cols.saturating_sub(1), end)?,
                false,
            );
            let options = fmt::FormatterOptions::new()
                .with_unwrap(true)
                .with_trim(false)
                .with_selection(&selection);
            let text = fmt::Formatter::new(&self.terminal, options)?.format_alloc()?;
            Ok(String::from_utf8_lossy(&text)
                .trim_end_matches(['\r', '\n'])
                .to_owned())
        };

        // Bound inspection work when a single logical line spans much of the scrollback.
        const MAX_EDGE_ROWS: u32 = 32;
        let mut start = first;
        while start > first.saturating_sub(MAX_EDGE_ROWS)
            && grid(0, start)?.row()?.is_wrap_continuation()?
        {
            start -= 1;
        }
        let prefix = if start < first {
            format(start, first - 1)?
        } else {
            String::new()
        };
        let mut end = last;
        if last_row_wrapped && last < final_row {
            end += 1;
            while end < final_row.min(last.saturating_add(MAX_EDGE_ROWS))
                && grid(0, end)?.row()?.is_wrapped()?
            {
                end += 1;
            }
        }
        let suffix = if end > last {
            format(last + 1, end)?
        } else {
            String::new()
        };
        Ok((prefix, suffix))
    }

    pub fn new(size: Size) -> Result<Self> {
        set_png_decoder(Some(Box::new(RustPngDecoder::new())))?;
        let mut terminal = Terminal::new(TerminalOptions {
            cols: size.cols,
            rows: size.rows,
            max_scrollback: 10_000_000,
        })?;
        terminal.set_scrollback_max_lines(Some(10_000))?;
        terminal.set_kitty_image_storage_limit(32 * 1024 * 1024)?;
        terminal.set_kitty_image_from_file_allowed(false)?;
        terminal.set_kitty_image_from_shared_mem_allowed(false)?;
        terminal.set_apc_max_bytes_kitty(Some(16 * 1024 * 1024))?;
        terminal.set_continuation_max_bytes(16 * 1024 * 1024)?;
        terminal.set_size_reports(true);
        terminal.set_xtversion(Some("Rimuru (Ghostty VT)".into()));
        let mut emulator = Self::from_terminal(terminal, size)?;
        emulator.resize(size)?;
        Ok(emulator)
    }

    fn from_terminal(terminal: Terminal, size: Size) -> Result<Self> {
        Ok(Self {
            terminal,
            render: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            images: ImageIterator::new()?,
            keys: key::Encoder::new()?,
            mouse: mouse::Encoder::new()?,
            size,
            metadata: vte::Parser::new(),
            events: Vec::new(),
        })
    }
}

impl TerminalEmulator for Ghostty {
    fn feed_bytes(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
        // Parse shell and agent metadata alongside Ghostty's terminal state.
        // Queue metadata replies first so an OSC 7501 probe can complete before
        // an application uses a device-attributes reply to end feature discovery.
        for &byte in bytes {
            self.metadata
                .advance(&mut ShellMetadata(&mut self.events), byte);
        }
        self.events
            .extend(self.terminal.events().filter_map(|event| {
                Some(match event {
                    Event::PtyWrite(bytes) => OscEvent::Reply(bytes),
                    Event::TitleChanged(title) => OscEvent::Title(title),
                    Event::DesktopNotification { title, body } => {
                        OscEvent::Notification(DesktopNotification { title, body })
                    }
                    Event::ClipboardWrite(write) => {
                        OscEvent::ClipboardWrite(clipboard_text(write)?)
                    }
                    Event::ProgressReport { state, progress } => OscEvent::Status(match state {
                        ProgressState::Remove => None,
                        ProgressState::Set if progress == Some(100) => Some(Status::Done),
                        ProgressState::Set | ProgressState::Indeterminate => Some(Status::Working),
                        ProgressState::Error | ProgressState::Pause => Some(Status::Blocked),
                    }),
                    Event::RenderHold(hold) => OscEvent::Sync(hold),
                    _ => return None,
                })
            }));
    }

    fn resize(&mut self, size: Size) -> Result<()> {
        // A width-only reflow should not pull history above the active screen.
        // Preserve the terminal's normal scrollback behavior on height changes.
        let horizontal = size.cols != self.size.cols && size.rows == self.size.rows;
        self.terminal.set_resize_pull_scrollback(!horizontal)?;
        self.terminal.resize(
            size.cols,
            size.rows,
            size.cell_width.into(),
            size.cell_height.into(),
        )?;
        self.size = size;
        Ok(())
    }

    fn update_cells(&mut self, cached: &mut Vec<Arc<[Cell]>>) -> Result<()> {
        let state = self.render.update(&self.terminal)?;
        // A new consumer or a resize needs all rows even when the render
        // state already has an up-to-date viewport.
        if cached.len() != usize::from(state.rows()?)
            || cached
                .first()
                .is_none_or(|row| row.len() != usize::from(self.size.cols))
        {
            cached.resize_with(usize::from(state.rows()?), || Arc::from([]));
            state.set_dirty(Dirty::Full)?;
        }
        let mut rows = self.rows.update(&state)?;
        while let Some((y, row)) = rows.next_dirty() {
            let mut cells = self.cells.update(row)?;
            let mut line = Vec::new();
            while let Some(cell) = cells.next() {
                let style = cell.style()?;
                let mut attrs = 0;
                for (enabled, flag) in [
                    (style.bold, attr::BOLD),
                    (style.italic, attr::ITALIC),
                    (style.faint, attr::DIM),
                    (style.underline != Underline::None, attr::UNDERLINE),
                    (style.inverse, attr::REVERSE),
                    (style.invisible, attr::HIDDEN),
                    (style.strikethrough, attr::STRIKE),
                    (style.blink, attr::BLINK),
                    (
                        cell.raw_cell()?.wide()? == CellWide::SpacerTail,
                        attr::WIDE_TAIL,
                    ),
                ] {
                    if enabled {
                        attrs |= flag;
                    }
                }
                let mut text = String::new();
                cell.graphemes_utf8(&mut text)?;
                line.push(Cell {
                    text,
                    fg: cell.fg_color()?.map(rgb),
                    bg: cell.bg_color()?.map(rgb),
                    attrs,
                });
            }
            cached[usize::from(y)] = line.into();
        }
        state.clean()?;
        Ok(())
    }

    fn cursor(&mut self) -> Result<Option<Cursor>> {
        let cursor = self.render.update(&self.terminal)?.cursor()?;
        let style = match (cursor.visual_style, cursor.blinking) {
            (CursorVisualStyle::Bar, true) => CursorStyle::BlinkingBar,
            (CursorVisualStyle::Bar, false) => CursorStyle::SteadyBar,
            (CursorVisualStyle::Underline, true) => CursorStyle::BlinkingUnderline,
            (CursorVisualStyle::Underline, false) => CursorStyle::SteadyUnderline,
            (_, true) => CursorStyle::BlinkingBlock,
            (_, false) => CursorStyle::SteadyBlock,
        };
        Ok(cursor
            .viewport
            .filter(|_| cursor.visible)
            .map(|pos| Cursor {
                position: (pos.x, pos.y),
                style,
            }))
    }

    fn kitty_placements(&mut self) -> Result<Vec<Placement>> {
        let state = self.render.update(&self.terminal)?;
        let mut images = self.images.update(&state)?;
        let mut result = Vec::new();
        while let Some(image) = images.next() {
            let image = image?;
            result.push(Placement {
                image_id: image.image_id,
                generation: image.image_generation,
                col: image.viewport_col,
                row: image.viewport_row,
                pixel_width: image.pixel_width,
                pixel_height: image.pixel_height,
                offset_x: image.cell_offset_x,
                offset_y: image.cell_offset_y,
                source: [
                    image.source_x,
                    image.source_y,
                    image.source_width,
                    image.source_height,
                ],
                z: image.z,
            });
        }
        Ok(result)
    }

    fn image(&self, id: u32, generation: u64) -> Result<Image> {
        let graphics = self.terminal.kitty_graphics()?;
        let image = graphics.image(id).context("Kitty image no longer exists")?;
        ensure!(image.generation()? == generation, "Kitty image changed");
        let width = image.width()?;
        let height = image.height()?;
        let data = image.data()?;
        ensure!(
            image.compression()? == Compression::None,
            "unexpected compressed Kitty data"
        );
        let (format, data) = match image.format()? {
            ImageFormat::Rgb => (24, STANDARD.encode(data)),
            ImageFormat::Rgba => (32, STANDARD.encode(data)),
            ImageFormat::Png => (100, STANDARD.encode(data)),
            ImageFormat::Gray | ImageFormat::GrayAlpha => {
                let stride = if image.format()? == ImageFormat::Gray {
                    1
                } else {
                    2
                };
                let rgba: Vec<_> = data
                    .chunks_exact(stride)
                    .flat_map(|p| [p[0], p[0], p[0], p.get(1).copied().unwrap_or(255)])
                    .collect();
                ensure!(
                    rgba.len() <= 32 * 1024 * 1024,
                    "Kitty image exceeds the IPC image limit"
                );
                (32, STANDARD.encode(rgba))
            }
            _ => anyhow::bail!("unsupported Kitty pixel format"),
        };
        Ok(Image {
            width,
            height,
            format,
            data,
        })
    }

    fn capture_text(&self, lines: usize) -> Result<String> {
        let mut last = self.terminal.total_rows()?.saturating_sub(1) as u32;
        let point = |x, y| Point::Screen(PointCoordinate { x, y });
        // Unused rows below a shell's last output should not consume the
        // capture limit. Keep blank lines between rows with content.
        while last > 0 {
            let mut has_text = false;
            for x in 0..self.size.cols {
                if self.terminal.grid_ref(point(x, last))?.cell()?.has_text()? {
                    has_text = true;
                    break;
                }
            }
            if has_text {
                break;
            }
            last -= 1;
        }
        let start = (last as usize + 1).saturating_sub(lines) as u32;
        if start > last {
            return Ok(String::new());
        }
        let selection = Selection::new(
            self.terminal.grid_ref(point(0, start))?,
            self.terminal
                .grid_ref(point(self.size.cols.saturating_sub(1), last))?,
            false,
        );
        let options = fmt::FormatterOptions::new()
            .with_trim(true)
            .with_selection(&selection);
        let text = fmt::Formatter::new(&self.terminal, options)?.format_alloc()?;
        Ok(String::from_utf8_lossy(&text)
            .trim_end_matches('\n')
            .to_owned())
    }

    fn osc_events(&mut self) -> Vec<OscEvent> {
        std::mem::take(&mut self.events)
    }

    fn key(&mut self, input: Key) -> Result<Vec<u8>> {
        let mut event = key::Event::new()?;
        let mut modifiers = key_mods(input.modifiers);
        if input.code == "BackTab" {
            modifiers |= key::Mods::SHIFT;
        }
        let physical = if let Some(c) = input.text {
            physical_key(c)
        } else {
            named_key(&input.code)
        };
        event
            .set_key(physical)
            .set_mods(modifiers)
            .set_action(match input.action {
                Action::Press => key::Action::Press,
                Action::Repeat => key::Action::Repeat,
                Action::Release => key::Action::Release,
            });
        if let Some(c) = input.text {
            event.set_unshifted_codepoint(c.to_ascii_lowercase());
            if !c.is_control() {
                event.set_utf8(Some(c.to_string()));
            }
        }
        let mut bytes = Vec::new();
        self.keys
            .set_options_from_terminal(&self.terminal)
            // Host events already distinguish Alt from text composed with Option.
            .set_macos_option_as_alt(key::OptionAsAlt::True)
            .encode_to_vec(&event, &mut bytes)?;
        Ok(bytes)
    }

    fn mouse(&mut self, input: Mouse) -> Result<Vec<u8>> {
        if !self.terminal.is_mouse_tracking()? {
            match input.action {
                MouseAction::ScrollUp => self.scroll(-3),
                MouseAction::ScrollDown => self.scroll(3),
                _ => {}
            }
            return Ok(Vec::new());
        }
        let (action, button) = match input.action {
            MouseAction::Press => (mouse::Action::Press, input.button),
            MouseAction::Release => (mouse::Action::Release, input.button),
            MouseAction::Motion => (mouse::Action::Motion, input.button),
            MouseAction::ScrollUp => (mouse::Action::Press, Some(3)),
            MouseAction::ScrollDown => (mouse::Action::Press, Some(4)),
        };
        let mut event = mouse::Event::new()?;
        let buttons = [
            mouse::Button::Left,
            mouse::Button::Middle,
            mouse::Button::Right,
            mouse::Button::Four,
            mouse::Button::Five,
        ];
        let w = u32::from(self.size.cell_width);
        let h = u32::from(self.size.cell_height);
        event
            .set_action(action)
            .set_button(button.and_then(|b| buttons.get(b as usize).copied()))
            .set_mods(key_mods(input.modifiers))
            .set_position(mouse::Position {
                x: (u32::from(input.col) * w + w / 2) as f32,
                y: (u32::from(input.row) * h + h / 2) as f32,
            });
        self.mouse
            .set_options_from_terminal(&self.terminal)
            .set_any_button_pressed(button.is_some())
            .set_size(mouse::EncoderSize {
                screen_width: w * u32::from(self.size.cols),
                screen_height: h * u32::from(self.size.rows),
                cell_width: w,
                cell_height: h,
                padding_top: 0,
                padding_bottom: 0,
                padding_right: 0,
                padding_left: 0,
            });
        let mut bytes = Vec::new();
        self.mouse.encode_to_vec(&event, &mut bytes)?;
        Ok(bytes)
    }

    fn paste(&self, text: String) -> Result<Vec<u8>> {
        let mut data = text.into_bytes();
        let mut out = vec![0; data.len() + 12];
        let n = paste::encode(
            &mut data,
            self.terminal.mode(Mode::BRACKETED_PASTE)?,
            &mut out,
        )?;
        out.truncate(n);
        Ok(out)
    }

    fn bracketed_paste(&self) -> Result<bool> {
        Ok(self.terminal.mode(Mode::BRACKETED_PASTE)?)
    }

    fn viewport_row(&self) -> Result<u32> {
        Ok(self.terminal.scrollbar()?.offset as u32)
    }

    fn freeze(&self) -> Result<Ghostty> {
        let bytes = snapshot::encode(&self.terminal)?;
        let mut terminal =
            snapshot::Decoder::new(std::io::Cursor::new(bytes.as_ref()))?.decode()?;
        terminal.scroll_viewport(ScrollViewport::Row(self.viewport_row()? as usize));
        Self::from_terminal(terminal, self.size)
    }

    fn copy_selection(
        &self,
        start: (u16, u32),
        end: (u16, u32),
        rectangular: bool,
    ) -> Result<String> {
        let cols = self.size.cols.saturating_sub(1);
        let last_row = self.terminal.total_rows()?.saturating_sub(1) as u32;
        let point = |(x, y): (u16, u32)| {
            Point::Screen(PointCoordinate {
                x: x.min(cols),
                y: y.min(last_row),
            })
        };
        let (start, end) = if (start.1, start.0) <= (end.1, end.0) {
            (start, end)
        } else {
            (end, start)
        };
        let selection = Selection::new(
            self.terminal.grid_ref(point(start))?,
            self.terminal.grid_ref(point(end))?,
            rectangular,
        );
        let options = fmt::FormatterOptions::new()
            .with_trim(!rectangular)
            .with_selection(&selection);
        let text = fmt::Formatter::new(&self.terminal, options)?.format_alloc()?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    fn focus(&self, focused: bool) -> Result<&'static [u8]> {
        Ok(if !self.terminal.mode(Mode::FOCUS_EVENT)? {
            b""
        } else if focused {
            b"\x1b[I"
        } else {
            b"\x1b[O"
        })
    }

    fn scroll(&mut self, lines: i32) {
        self.terminal
            .scroll_viewport(ScrollViewport::Delta(lines as isize));
    }

    fn follow_output(&mut self) -> Result<bool> {
        if self.terminal.is_viewport_active()? {
            return Ok(false);
        }
        self.terminal.scroll_viewport(ScrollViewport::Bottom);
        Ok(true)
    }

    fn animate(&mut self, now_ms: u64) -> Result<Option<u64>> {
        Ok(self.terminal.tick_kitty_animations(now_ms)?)
    }
}

fn rgb(value: RgbColor) -> [u8; 3] {
    [value.r, value.g, value.b]
}

fn clipboard_text(write: ClipboardWrite) -> Option<String> {
    const MAX_BYTES: usize = 1024 * 1024;

    if write.contents.is_empty() {
        return Some(String::new());
    }
    write.contents.into_iter().find_map(|content| {
        let mime = content.mime.split(';').next()?;
        if mime.eq_ignore_ascii_case("text/plain") && content.data.len() <= MAX_BYTES {
            String::from_utf8(content.data).ok()
        } else {
            None
        }
    })
}

struct ShellMetadata<'a>(&'a mut Vec<OscEvent>);

impl vte::Perform for ShellMetadata<'_> {
    fn osc_dispatch(&mut self, parameters: &[&[u8]], _: bool) {
        let event = match parameters {
            [b"7501", b"?"] => OscEvent::Reply(
                b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\"
                    .to_vec(),
            ),
            [b"7501", report] => {
                let Some(event) = program_status(report) else {
                    return;
                };
                event
            }
            [b"633", b"E", line, ..] => {
                let Some(command) = shell_command_line(line) else { return; };
                OscEvent::ShellCommandLine(command)
            }
            [b"633" | b"133", b"A", ..] => OscEvent::ShellStatus(Status::Idle),
            [b"633" | b"133", b"C", ..] => OscEvent::ShellStatus(Status::Working),
            [b"633" | b"133", b"D", code, ..] => OscEvent::ShellCommandFinished(
                std::str::from_utf8(code).ok().and_then(|code| code.parse().ok()),
            ),
            [b"633" | b"133", b"D"] => OscEvent::ShellCommandFinished(None),
            [b"777", b"rimuru", b"idle", ..] => OscEvent::Status(Some(Status::Idle)),
            [b"777", b"rimuru", b"working", ..] => OscEvent::Status(Some(Status::Working)),
            [b"777", b"rimuru", b"blocked", ..] => OscEvent::Status(Some(Status::Blocked)),
            [b"777", b"rimuru", b"done", ..] => OscEvent::Status(Some(Status::Done)),
            _ => return,
        };
        self.0.push(event);
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediates.is_empty() && byte == b'c' {
            self.0.push(OscEvent::ProgramStatus {
                id: String::new(),
                status: None,
                app: None,
                question: None,
            });
        }
    }
}

fn shell_command_line(line: &[u8]) -> Option<String> {
    if line.len() >= 1020 {
        return None;
    }
    let mut decoded = Vec::new();
    let mut remaining = line;
    while let Some((&first, tail)) = remaining.split_first() {
        match remaining {
            [b'\\', b'\\', rest @ ..] => {
                decoded.push(b'\\');
                remaining = rest;
            }
            [b'\\', b'x', a, b, rest @ ..] => {
                let hex = std::str::from_utf8(&[*a, *b])
                    .ok()
                    .and_then(|text| u8::from_str_radix(text, 16).ok())?;
                decoded.push(hex);
                remaining = rest;
            }
            _ => {
                decoded.push(first);
                remaining = tail;
            }
        }
    }
    let text = String::from_utf8(decoded).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

fn program_status(report: &[u8]) -> Option<OscEvent> {
    // vte 0.11's default parser caps OSC storage at 1024 bytes, excluding
    // the separator. Reject a report that could have been truncated.
    if report.len() >= 1024 - b"7501".len() {
        return None;
    }
    let mut id = None;
    let mut state = None;
    let mut app = None;
    let mut kind = None;
    let mut message = None;
    for pair in std::str::from_utf8(report).ok()?.split(':') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.len() > 16 {
            return None;
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b))
        {
            continue;
        }
        match key {
            "id" => id = Some(value),
            "state" => state = Some(value),
            "app" => app = Some(value),
            "kind" => kind = Some(value),
            "msg" | "title" => {
                let max_bytes = if key == "msg" { 2048 } else { 192 };
                let decoded = STANDARD
                    .decode(value)
                    .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(value))
                    .ok()?;
                let decoded = String::from_utf8(decoded).ok()?;
                if decoded.len() > max_bytes || decoded.chars().any(char::is_control) {
                    return None;
                }
                if key == "msg" {
                    message = Some(decoded).filter(|text| !text.trim().is_empty());
                }
            }
            _ => {}
        }
    }
    if let Some(id) = id
        && (id.len() > 128
            || id.split('/').count() > 8
            || !id.split('/').all(|segment| {
                (1..=32).contains(&segment.len())
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
            }))
    {
        return None;
    }
    let status = match state? {
        "idle" => Some(Status::Idle),
        "working" => Some(Status::Working),
        "blocked" => Some(Status::Blocked),
        "done" => Some(Status::Done),
        "error" => Some(Status::Error),
        "clear" => None,
        _ => return None,
    };
    Some(OscEvent::ProgramStatus {
        id: id.unwrap_or_default().to_owned(),
        status,
        app: app
            .filter(|name| {
                (1..=32).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
            })
            .map(str::to_owned),
        question: if status == Some(Status::Blocked) && kind == Some("question") {
            message
        } else {
            None
        },
    })
}

fn key_mods(modifiers: u8) -> key::Mods {
    let mut result = key::Mods::empty();
    for (bit, flag) in [
        (mods::CTRL, key::Mods::CTRL),
        (mods::ALT, key::Mods::ALT),
        (mods::SHIFT, key::Mods::SHIFT),
        (mods::SUPER, key::Mods::SUPER),
    ] {
        if modifiers & bit != 0 {
            result |= flag;
        }
    }
    result
}

fn physical_key(c: char) -> key::Key {
    use key::Key::*;
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => {
            key::Key::try_from(A as i32 + c as i32 - 'a' as i32).unwrap_or(Unidentified)
        }
        c @ '0'..='9' => {
            key::Key::try_from(Digit0 as i32 + c as i32 - '0' as i32).unwrap_or(Unidentified)
        }
        ' ' => Space,
        '`' | '~' => Backquote,
        '\\' | '|' => Backslash,
        '[' | '{' => BracketLeft,
        ']' | '}' => BracketRight,
        ',' | '<' => Comma,
        '.' | '>' => Period,
        '=' | '+' => Equal,
        '-' | '_' => Minus,
        '\'' | '"' => Quote,
        ';' | ':' => Semicolon,
        '/' | '?' => Slash,
        ')' => Digit0,
        '!' => Digit1,
        '@' => Digit2,
        '#' => Digit3,
        '$' => Digit4,
        '%' => Digit5,
        '^' => Digit6,
        '&' => Digit7,
        '*' => Digit8,
        '(' => Digit9,
        _ => Unidentified,
    }
}

fn named_key(name: &str) -> key::Key {
    use key::Key::*;
    match name {
        "Enter" => Enter,
        "Backspace" => Backspace,
        "Tab" | "BackTab" => Tab,
        "Esc" => Escape,
        "Up" => ArrowUp,
        "Down" => ArrowDown,
        "Left" => ArrowLeft,
        "Right" => ArrowRight,
        "Home" => Home,
        "End" => End,
        "PageUp" => PageUp,
        "PageDown" => PageDown,
        "Insert" => Insert,
        "Delete" => Delete,
        "Null" => Space,
        "CapsLock" => CapsLock,
        "NumLock" => NumLock,
        "ScrollLock" => ScrollLock,
        "Pause" => Pause,
        "PrintScreen" => PrintScreen,
        "Menu" => ContextMenu,
        name => name
            .strip_prefix('F')
            .and_then(|n| n.parse::<i32>().ok())
            .filter(|n| (1..=25).contains(n))
            .and_then(|n| key::Key::try_from(F1 as i32 + n - 1).ok())
            .unwrap_or(Unidentified),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_copy_keeps_scrollback_and_viewport_after_live_output() -> Result<()> {
        let mut live = Ghostty::new(Size {
            cols: 20,
            rows: 3,
            ..Size::default()
        })?;
        live.feed_bytes(b"first\r\nsecond\r\nthird\r\nfourth\r\nfifth");
        live.scroll(-1);
        let row = live.viewport_row()?;
        assert_eq!(row, 1);
        live.feed_bytes(b"\x1b[3");
        let mut frozen = live.freeze()?;
        live.feed_bytes(b"J\x1b[2J\x1b[Hupdated");

        assert_eq!(frozen.viewport_row()?, row);
        let mut rows = Vec::new();
        frozen.update_cells(&mut rows)?;
        assert_eq!(rows[0][0].text, "s");
        frozen.scroll(-1);
        assert_eq!(frozen.viewport_row()?, 0);
        assert_eq!(
            frozen.copy_selection((0, 0), (5, 1), false)?,
            "first\nsecond"
        );
        assert_eq!(live.capture_text(1)?, "updated");
        Ok(())
    }

    #[test]
    fn program_status_probe_is_answered_before_device_attributes() -> Result<()> {
        let mut vt = Ghostty::new(Size::default())?;
        vt.feed_bytes(b"\x1b]75");
        vt.feed_bytes(b"01;?\x1b\\\x1b[c");
        let events = vt.osc_events();
        assert!(
            matches!(&events[..], [OscEvent::Reply(probe), OscEvent::Reply(attributes)]
            if probe.starts_with(b"\x1b]7501;?:states=") && attributes.starts_with(b"\x1b[?"))
        );
        Ok(())
    }

    #[test]
    fn terminal_preserves_color_unicode_and_shell_metadata() -> Result<()> {
        let mut vt = Ghostty::new(Size::default())?;
        vt.feed_bytes(b"\x1b]133;C");
        vt.feed_bytes("\x07\x1b]2;shell\x07\x1b[31m猫\x1b[0m\r\nsecond".as_bytes());
        let mut rows = Vec::new();
        vt.update_cells(&mut rows)?;
        assert_eq!(rows[0][0].text, "猫");
        assert_ne!(rows[0][0].fg, None);
        assert_ne!(rows[0][1].attrs & attr::WIDE_TAIL, 0);
        assert!(
            vt.osc_events()
                .iter()
                .any(|event| matches!(event, OscEvent::ShellStatus(Status::Working)))
        );
        assert_eq!(vt.capture_text(1)?, "second");
        assert_eq!(vt.capture_text(2)?, "猫\nsecond");
        Ok(())
    }

    #[test]
    fn horizontal_resize_keeps_blanks_from_scrollback_out_of_the_viewport() -> Result<()> {
        let original = Size {
            cols: 29,
            rows: 8,
            ..Size::default()
        };
        let mut vt = Ghostty::new(original)?;
        vt.feed_bytes(b"history\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\nbegin\r\nprevious\r\n");
        vt.feed_bytes(b"\x1b[2J\x1b[Hfirst row is text made long enough to span multiple lines when its pane gets narrower\r\nsecond");
        let mut rows = Vec::new();
        let mut first_rows = Vec::new();
        for cols in [29, 12, 25, 29] {
            vt.resize(Size { cols, ..original })?;
            vt.update_cells(&mut rows)?;
            first_rows.push(
                rows[0]
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>(),
            );
        }
        assert!(
            first_rows.iter().all(|row| !row.trim().is_empty()),
            "{first_rows:?}"
        );
        assert_eq!(first_rows.first(), first_rows.last());
        assert!(vt.capture_text(100)?.contains("history"));
        Ok(())
    }

    #[test]
    fn updates_colored_rows_without_rebuilding_clean_rows() -> Result<()> {
        let mut vt = Ghostty::new(Size {
            cols: 20,
            rows: 4,
            ..Size::default()
        })?;
        let mut rows = Vec::new();
        vt.feed_bytes(b"prompt\r\nsecond");
        vt.update_cells(&mut rows)?;
        let before = rows.clone();

        // The text is unchanged. A style-only update must still dirty the row.
        vt.feed_bytes(b"\x1b[2;1H\x1b[38;2;10;20;30msecond");
        vt.update_cells(&mut rows)?;
        assert!(Arc::ptr_eq(&before[0], &rows[0]));
        assert!(Arc::ptr_eq(&before[2], &rows[2]));
        assert_eq!(rows[1][0].text, "s");
        assert_eq!(rows[1][0].fg, Some([10, 20, 30]));

        vt.resize(Size {
            cols: 15,
            rows: 5,
            ..Size::default()
        })?;
        vt.update_cells(&mut rows)?;
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|row| row.len() == 15));
        Ok(())
    }

    #[test]
    fn kitty_decodes_tracks_and_deletes_real_placements() -> Result<()> {
        let mut vt = Ghostty::new(Size::default())?;
        vt.feed_bytes(b"\x1b[4;6H\x1b_Ga=T,f=24,s=2,v=1,i=11,q=2,C=1;/wAAAAD/\x1b\\");
        let images = vt.kitty_placements()?;
        assert_eq!(images.len(), 1);
        let image = &images[0];
        assert_eq!((image.col, image.row), (5, 3));
        assert_eq!((image.pixel_width, image.pixel_height), (2, 1));
        assert_eq!(vt.image(image.image_id, image.generation)?.data, "/wAAAAD/");
        let mut frozen = vt.freeze()?;
        vt.feed_bytes(b"\x1b_Ga=d,d=I,i=11,q=2\x1b\\");
        assert!(vt.kitty_placements()?.is_empty());
        let frozen_images = frozen.kitty_placements()?;
        assert_eq!(frozen_images.len(), 1);
        let image = &frozen_images[0];
        assert_eq!(
            frozen.image(image.image_id, image.generation)?.data,
            "/wAAAAD/"
        );
        Ok(())
    }

    #[test]
    fn kitty_png_and_query_work_through_vt() -> Result<()> {
        let mut vt = Ghostty::new(Size::default())?;
        vt.feed_bytes(b"\x1b_Ga=q,i=9,s=1,v=1,f=24;ESIz\x1b\\");
        assert!(vt.osc_events().iter().any(|event| matches!(event,
            OscEvent::Reply(bytes) if bytes.windows(2).any(|pair| pair == b"OK"))));
        vt.feed_bytes(concat!(
            "\x1b_Ga=T,f=100,i=12,q=2,C=1;",
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQVDL+DwACFAFmBODefwAAAABJRU5ErkJggg==",
            "\x1b\\",
        ).as_bytes());
        let placements = vt.kitty_placements()?;
        assert_eq!(placements.len(), 1);
        let decoded = vt.image(placements[0].image_id, placements[0].generation)?;
        assert_eq!((decoded.width, decoded.height, decoded.format), (1, 1, 32));
        assert_eq!(STANDARD.decode(decoded.data)?, [17, 34, 51, 255]);
        Ok(())
    }

    #[test]
    fn captures_terminal_scrollback_and_limits_lines() -> Result<()> {
        let mut vt = Ghostty::new(Size {
            cols: 20,
            rows: 3,
            ..Size::default()
        })?;
        for line in 0..150 {
            vt.feed_bytes(format!("row {line}\r\n").as_bytes());
        }
        assert_eq!(vt.capture_text(4)?, "row 146\nrow 147\nrow 148\nrow 149");
        assert!(vt.capture_text(200)?.starts_with("row 0\nrow 1"));
        Ok(())
    }

    #[test]
    fn legacy_alt_key_is_encoded_as_meta() -> Result<()> {
        let mut vt = Ghostty::new(Size::default())?;
        assert_eq!(
            vt.key(Key {
                code: String::new(),
                text: Some('h'),
                modifiers: mods::ALT,
                action: Action::Press,
            })?,
            b"\x1bh"
        );
        Ok(())
    }

    #[test]
    fn key_encoding_uses_terminal_modes_and_paste() -> Result<()> {
        let mut vt = Ghostty::new(Size::default())?;
        vt.feed_bytes(b"\x1b[?1h\x1b[?2004h");
        assert_eq!(
            vt.key(Key {
                code: "Up".into(),
                text: None,
                modifiers: 0,
                action: Action::Press
            })?,
            b"\x1bOA"
        );
        assert_eq!(
            vt.key(Key {
                code: String::new(),
                text: Some('c'),
                modifiers: mods::CTRL,
                action: Action::Press
            })?,
            b"\x03"
        );
        assert_eq!(
            vt.paste("hello\nworld".into())?,
            b"\x1b[200~hello\nworld\x1b[201~"
        );
        Ok(())
    }
}
