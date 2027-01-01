use std::{collections::HashMap, io::Write};

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::{QueueableCommand, cursor};
use ratatui::layout::Rect;
use rimuru_protocol::{Image, PaneFrame, Placement, Reply, Request, Size, call};
use tokio::net::UnixStream;

#[derive(Clone, Copy)]
pub struct Metrics {
    pub width: u16,
    pub height: u16,
    pub measured: bool,
}

impl Metrics {
    pub fn query() -> Self {
        if let Ok(value) = std::env::var("RIMURU_CELL_PIXELS")
            && let Some((width, height)) = value.split_once('x')
            && let (Ok(width), Ok(height)) = (width.parse(), height.parse())
            && (1..=1024).contains(&width)
            && (1..=1024).contains(&height)
        {
            return Self {
                width,
                height,
                measured: true,
            };
        }
        if let Ok(size) = crossterm::terminal::window_size() {
            let width = size.width.checked_div(size.columns).unwrap_or(0);
            let height = size.height.checked_div(size.rows).unwrap_or(0);
            if width > 0 && height > 0 {
                return Self {
                    width,
                    height,
                    measured: true,
                };
            }
        }
        Self {
            width: 8,
            height: 16,
            measured: false,
        }
    }

    pub fn for_rect(self, rect: Rect) -> Size {
        Size {
            cols: rect.width,
            rows: rect.height,
            cell_width: self.width,
            cell_height: self.height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Geometry {
    x: u16,
    y: u16,
    offset_x: u32,
    offset_y: u32,
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
    crop: [u32; 4],
    drawn: [u32; 2],
    z: i32,
    measured: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Visible {
    pane: String,
    frozen: bool,
    image: u32,
    generation: u64,
    rect: Geometry,
    source: [u32; 4],
}

pub struct Graphics {
    active: Vec<(Visible, u32)>,
    next_id: u32,
}

impl Graphics {
    pub fn new() -> Self {
        Self {
            active: Vec::new(),
            next_id: 0x8000_0000 | ((std::process::id() & 0x7fff) << 16),
        }
    }

    pub async fn update<'a>(
        &mut self,
        socket: &mut UnixStream,
        output: &mut impl Write,
        metrics: Metrics,
        overlays: &[Rect],
        views: impl Iterator<Item = (&'a PaneFrame, Rect, bool)>,
    ) -> Result<()> {
        let mut wanted: Vec<_> = views
            .flat_map(|(frame, rect, frozen)| {
                frame.images.iter().filter_map(move |image| {
                    let rect = clip(image, frame.size, rect, metrics)?;
                    let occupied = Rect::new(rect.x, rect.y, rect.cols as u16, rect.rows as u16);
                    // Host Kitty graphics are drawn independently of the cell
                    // buffer. Clearing popup cells cannot cover an image.
                    if overlays.iter().any(|overlay| occupied.intersects(*overlay)) {
                        return None;
                    }
                    Some(Visible {
                        pane: frame.id.clone(),
                        frozen,
                        image: image.image_id,
                        generation: image.generation,
                        rect,
                        source: image.source,
                    })
                })
            })
            .collect();
        let mut index = 0;
        while index < self.active.len() {
            let (image, id) = &self.active[index];
            if let Some(found) = wanted.iter().position(|item| item == image) {
                wanted.swap_remove(found);
                index += 1;
            } else {
                delete(output, *id)?;
                self.active.swap_remove(index);
            }
        }
        wanted.sort_by_key(|image| image.rect.z);
        let mut images = HashMap::new();
        for visible in wanted {
            let key = (
                visible.pane.clone(),
                visible.image,
                visible.generation,
                visible.frozen,
            );
            let image = match images.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    // The image can be deleted or animated between the frame and this request.
                    let request = if visible.frozen {
                        Request::CopyImage {
                            pane: visible.pane.clone(),
                            id: visible.image,
                            generation: visible.generation,
                        }
                    } else {
                        Request::Image {
                            pane: visible.pane.clone(),
                            id: visible.image,
                            generation: visible.generation,
                        }
                    };
                    let Ok(Reply::Image(image)) = call(socket, &request).await else {
                        continue;
                    };
                    let Ok(pixels) = Pixels::decode(image) else {
                        continue;
                    };
                    entry.insert(pixels)
                }
            };
            let Some(data) = image.resample(&visible) else {
                continue;
            };
            self.next_id = self.next_id.wrapping_add(1).max(1);
            let id = self.next_id;
            self.active.push((visible, id));
            let rect = &self.active.last().expect("registered upload").0.rect;
            upload(output, id, rect, image.format, &data)?;
        }
        output.flush()?;
        Ok(())
    }

    pub fn clear(&mut self, output: &mut impl Write) {
        for (_, id) in self.active.drain(..) {
            let _ = delete(output, id);
        }
        let _ = output.flush();
    }
}

fn delete(output: &mut impl Write, id: u32) -> std::io::Result<()> {
    write!(output, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

fn upload(output: &mut impl Write, id: u32, rect: &Geometry, format: u8, data: &str) -> Result<()> {
    output
        .queue(cursor::SavePosition)?
        .queue(cursor::MoveTo(rect.x, rect.y))?;
    // The raw pixels already have the intended size. When the host cannot
    // report pixel metrics, constrain the result to its measured cell grid.
    let (x, y) = if rect.measured {
        (rect.offset_x, rect.offset_y)
    } else {
        (0, 0)
    };
    let fit = if rect.measured {
        String::new()
    } else {
        format!(",c={},r={}", rect.cols, rect.rows)
    };
    let mut chunks = data.as_bytes().chunks(4096).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        if first {
            write!(
                output,
                "\x1b_Ga=T,t=d,f={format},i={id},q=2,C=1,s={},v={},z={},X={x},Y={y}{fit},m={more};",
                rect.width, rect.height, rect.z
            )?;
            first = false;
        } else {
            write!(output, "\x1b_Gm={more};")?;
        }
        output.write_all(chunk)?;
        output.write_all(b"\x1b\\")?;
    }
    output.queue(cursor::RestorePosition)?;
    Ok(())
}

fn clip(image: &Placement, size: Size, pane: Rect, metrics: Metrics) -> Option<Geometry> {
    let cw = i64::from(metrics.width);
    let ch = i64::from(metrics.height);
    let ox = i64::from(image.offset_x) * cw / i64::from(size.cell_width);
    let oy = i64::from(image.offset_y) * ch / i64::from(size.cell_height);
    let x = i64::from(image.col) * cw + ox;
    let y = i64::from(image.row) * ch + oy;
    let dw = (i64::from(image.pixel_width) * cw / i64::from(size.cell_width)).max(1);
    let dh = (i64::from(image.pixel_height) * ch / i64::from(size.cell_height)).max(1);
    let left = x.max(0);
    let top = y.max(0);
    let right = (x + dw).min(i64::from(pane.width) * cw);
    let bottom = (y + dh).min(i64::from(pane.height) * ch);
    if right <= left || bottom <= top {
        return None;
    }
    Some(Geometry {
        x: pane.x + (left / cw) as u16,
        y: pane.y + (top / ch) as u16,
        offset_x: (left % cw) as u32,
        offset_y: (top % ch) as u32,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
        cols: ((right + cw - 1) / cw - left / cw) as u32,
        rows: ((bottom + ch - 1) / ch - top / ch) as u32,
        crop: [
            (left - x) as u32,
            (top - y) as u32,
            (right - x) as u32,
            (bottom - y) as u32,
        ],
        drawn: [u32::try_from(dw).ok()?, u32::try_from(dh).ok()?],
        z: image.z,
        measured: metrics.measured,
    })
}

struct Pixels {
    width: u32,
    height: u32,
    format: u8,
    channels: usize,
    data: Vec<u8>,
}

impl Pixels {
    fn decode(image: Image) -> Result<Self> {
        let channels = match image.format {
            24 => 3,
            32 => 4,
            _ => anyhow::bail!("expected decoded Kitty pixels"),
        };
        let data = STANDARD.decode(image.data)?;
        ensure!(
            u64::from(image.width) * u64::from(image.height) * channels as u64 == data.len() as u64,
            "invalid Kitty pixel buffer"
        );
        Ok(Self {
            width: image.width,
            height: image.height,
            format: image.format,
            channels,
            data,
        })
    }

    fn resample(&self, visible: &Visible) -> Option<String> {
        let rect = &visible.rect;
        let [sx, sy, sw, sh] = visible.source;
        let remaining_width = self.width.checked_sub(sx)?;
        let remaining_height = self.height.checked_sub(sy)?;
        let sw = if sw == 0 {
            remaining_width
        } else {
            remaining_width.min(sw)
        };
        let sh = if sh == 0 {
            remaining_height
        } else {
            remaining_height.min(sh)
        };
        let size = u64::from(rect.width) * u64::from(rect.height) * self.channels as u64;
        if sw == 0 || sh == 0 || size > 32 * 1024 * 1024 {
            return None;
        }
        let mut data = Vec::with_capacity(size as usize);
        let sample = |at, origin, extent, rendered| {
            origin + (u64::from(at) * u64::from(extent) / u64::from(rendered)) as u32
        };
        let columns: Vec<_> = (rect.crop[0]..rect.crop[2])
            .map(|x| sample(x, sx, sw, rect.drawn[0]) as usize * self.channels)
            .collect();
        for y in rect.crop[1]..rect.crop[3] {
            let row =
                sample(y, sy, sh, rect.drawn[1]) as usize * self.width as usize * self.channels;
            for &col in &columns {
                data.extend_from_slice(&self.data[row + col..row + col + self.channels]);
            }
        }
        Some(STANDARD.encode(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_negative_scrolled_origin_and_right_edge_in_pixels() {
        let metrics = Metrics {
            width: 8,
            height: 16,
            measured: true,
        };
        let pane = Rect::new(20, 3, 3, 2);
        let image = Placement {
            image_id: 1,
            generation: 1,
            col: -1,
            row: -1,
            pixel_width: 48,
            pixel_height: 32,
            offset_x: 4,
            offset_y: 0,
            source: [0; 4],
            z: -1,
        };
        let rect = clip(&image, metrics.for_rect(pane), pane, metrics).unwrap();
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (20, 3, 24, 16));
        assert_eq!(rect.crop, [4, 16, 28, 32]);
    }

    #[test]
    fn upload_is_chunked_and_deletion_targets_owned_id() -> Result<()> {
        let metrics = Metrics {
            width: 8,
            height: 16,
            measured: true,
        };
        let pane = Rect::new(20, 3, 3, 2);
        let image = Placement {
            image_id: 1,
            generation: 1,
            col: 0,
            row: 0,
            pixel_width: 8,
            pixel_height: 16,
            offset_x: 0,
            offset_y: 0,
            source: [0; 4],
            z: 0,
        };
        let rect = clip(&image, metrics.for_rect(pane), pane, metrics).unwrap();
        let mut output = Vec::new();
        upload(&mut output, 123, &rect, 32, &"A".repeat(4100))?;
        delete(&mut output, 123)?;
        let output = String::from_utf8(output)?;
        assert!(output.contains("\x1b[4;21H\x1b_Ga=T,t=d,f=32,i=123"));
        assert!(output.contains("\x1b_Gm=0;AAAA"));
        assert!(output.ends_with("\x1b_Ga=d,d=I,i=123,q=2\x1b\\"));
        Ok(())
    }
}
