//! File preview dispatch and shared rendering for text and images.

mod kitty;
mod markdown;
mod rows;
mod text;

use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use crossterm::event::KeyEvent;
use ratatui::{
    Frame,
    layout::{Position, Rect},
};

use crate::{
    Result,
    file::{MAX_TEXT_BYTES, as_text, image_format},
    refs::FileLocation,
};

use self::text::TextPreview;
use super::mouse;

pub(crate) use self::kitty::KittyOutput;
pub(crate) use self::kitty::Picture;
pub(super) use self::rows::wrap_comment;
pub(super) use self::text::Selection;

pub(super) struct Preview {
    content: Content,
}

enum Content {
    Text(Box<TextPreview>),
    Image(Picture),
}

impl Preview {
    pub fn open(path: &Path, location: FileLocation) -> Result<Self> {
        const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
        if !path.is_absolute() {
            return Err("Could not resolve this path from the source pane".into());
        }
        if !path.metadata()?.is_file() {
            return Err("Expected a regular file".into());
        }
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let format = image_format(path, reader.fill_buf()?);
        let (limit, limit_message) = if format.is_some() {
            (MAX_IMAGE_BYTES, "Image preview supports files up to 32 MiB")
        } else {
            (MAX_TEXT_BYTES, "Text preview supports files up to 4 MiB")
        };
        if size > limit {
            return Err(limit_message.into());
        }
        let mut bytes = Vec::new();
        reader.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(limit_message.into());
        }

        let content = if let Some(format) = format {
            Content::Image(Picture::decode(bytes, format)?)
        } else {
            let message = "Binary files cannot be displayed in the text preview";
            let source = as_text(&bytes).ok_or(message)?;
            Content::Text(Box::new(TextPreview::new(path, source, location)))
        };
        Ok(Self { content })
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if let Content::Text(text) = &mut self.content {
            text.handle_key(key);
        }
    }

    pub fn mouse(
        &mut self,
        action: mouse::Action,
        at: Position,
        review_context: Option<(&Path, Option<&Path>)>,
    ) -> bool {
        match &mut self.content {
            Content::Text(text) => text.mouse(action, at, review_context),
            Content::Image(_) => false,
        }
    }

    pub fn is_text(&self) -> bool {
        matches!(self.content, Content::Text(_))
    }

    pub fn awaiting_find(&self) -> bool {
        matches!(&self.content, Content::Text(text) if text.awaiting_find())
    }

    pub fn visual_text(&self) -> Option<String> {
        match &self.content {
            Content::Text(text) => text.visual_text(),
            Content::Image(_) => None,
        }
    }

    pub fn block_visual(&self) -> bool {
        matches!(&self.content, Content::Text(text) if text.block_visual())
    }

    pub fn display_column(&self) -> Option<usize> {
        match &self.content {
            Content::Text(text) => Some(text.display_column()),
            Content::Image(_) => None,
        }
    }

    pub fn text_progress(&self) -> Option<(usize, usize, usize, bool, bool)> {
        match &self.content {
            Content::Text(text) => Some(text.progress()),
            Content::Image(_) => None,
        }
    }

    pub fn is_markdown(&self) -> bool {
        matches!(&self.content, Content::Text(text) if text.is_markdown())
    }

    pub fn search(&self) -> Option<&super::search::Search> {
        match &self.content {
            Content::Text(text) => Some(&text.search),
            Content::Image(_) => None,
        }
    }

    pub fn editing_comment(&self) -> bool {
        matches!(&self.content, Content::Text(text) if text.editing_comment())
    }

    pub fn start_line_comment(&mut self, path: &Path, base: Option<&Path>) -> Option<bool> {
        match &mut self.content {
            Content::Text(text) if text.has_line_selection() => {
                Some(text.start_comment(path, base))
            }
            _ => None,
        }
    }

    pub fn handle_comment(&mut self, key: KeyEvent) -> bool {
        match &mut self.content {
            Content::Text(text) => text.handle_comment(key),
            Content::Image(_) => false,
        }
    }

    pub fn finish_selection(&mut self) -> bool {
        if let Content::Text(text) = &mut self.content {
            text.finish_visual();
            return text.has_line_selection();
        }
        false
    }

    pub fn selections(&self) -> Option<&[Selection]> {
        match &self.content {
            Content::Text(text) => Some(text.selections()),
            Content::Image(_) => None,
        }
    }

    pub fn escape(&mut self) {
        if let Content::Text(text) = &mut self.content {
            text.escape();
        }
    }

    pub fn clear_selections(&mut self) -> bool {
        match &mut self.content {
            Content::Text(text) => text.clear_selections(),
            Content::Image(_) => false,
        }
    }

    pub fn take_review(&mut self) -> Option<Vec<Selection>> {
        match &mut self.content {
            Content::Text(text) => {
                text.finish_visual();
                Some(text.take_review())
            }
            Content::Image(_) => None,
        }
    }

    pub fn restore_review(&mut self, selections: Vec<Selection>) {
        if let Content::Text(text) = &mut self.content {
            text.restore_review(selections);
        }
    }

    pub fn picture(&self) -> Option<&Picture> {
        match &self.content {
            Content::Image(picture) => Some(picture),
            Content::Text(_) => None,
        }
    }

    pub fn draw_content(&mut self, frame: &mut Frame, area: Rect, focused: bool) -> Option<Rect> {
        match &mut self.content {
            Content::Text(text) => {
                text.draw(frame, area, focused);
                None
            }
            Content::Image(_) => (!area.is_empty()).then_some(area),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn reports_binary_and_oversized_text_files() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("binary");
        fs::write(&binary, [0, 255, 1]).unwrap();
        let error = Preview::open(&binary, FileLocation::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("Binary files"));
        let large = directory.path().join("large.txt");
        File::create(&large)
            .unwrap()
            .set_len(4 * 1024 * 1024 + 1)
            .unwrap();
        let error = Preview::open(&large, FileLocation::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("4 MiB"));
    }
}
