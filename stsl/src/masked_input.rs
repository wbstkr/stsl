use cursive::direction::Direction;
use cursive::event::{Callback, Event, EventResult, Key};
use cursive::theme::{ColorStyle, Effect, Style};
use cursive::view::{CannotFocus, View};
use cursive::{Cursive, Printer, Vec2};
use std::sync::Arc;

type SubmitCallback = Arc<dyn Fn(&mut Cursive, &str) + Send + Sync>;

/// Password input view supporting either completely hidden input (`mask = None`)
/// or a custom mask character (e.g. `'*'` or `'•'`).
pub struct MaskedInput {
    content: String,
    /// Cursor position in Unicode scalar values (chars).
    cursor: usize,
    mask: Option<char>,
    on_submit: Option<SubmitCallback>,
    focused: bool,
}

impl MaskedInput {
    pub fn new(mask: Option<char>) -> Self {
        Self {
            content: String::new(),
            cursor: 0,
            mask,
            on_submit: None,
            focused: true,
        }
    }

    pub fn on_submit<F>(mut self, cb: F) -> Self
    where
        F: Fn(&mut Cursive, &str) + Send + Sync + 'static,
    {
        self.on_submit = Some(Arc::new(cb));
        self
    }

    pub fn clear(&mut self) {
        self.content.clear();
        self.cursor = 0;
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    fn char_count(&self) -> usize {
        self.content.chars().count()
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.content
            .char_indices()
            .nth(char_idx)
            .map(|(idx, _)| idx)
            .unwrap_or(self.content.len())
    }

    pub fn insert_char(&mut self, ch: char) {
        let byte_idx = self.byte_index(self.cursor);
        self.content.insert(byte_idx, ch);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index(self.cursor);
        let start = self.byte_index(self.cursor - 1);
        self.content.replace_range(start..end, "");
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.char_count() {
            return;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.content.replace_range(start..end, "");
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        if self.cursor < self.char_count() {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.char_count();
    }

    /// Return the visible masked string and cursor column clipped to `width`.
    pub fn render_masked(&self, width: usize) -> (String, usize) {
        if width == 0 {
            return (String::new(), 0);
        }
        let Some(mask_ch) = self.mask else {
            return (" ".repeat(width), 0);
        };
        let total = self.char_count();
        let visible_len = total.min(width);
        let mut s: String = std::iter::repeat_n(mask_ch, visible_len).collect();
        if visible_len < width {
            s.push_str(&" ".repeat(width - visible_len));
        }
        let cursor_col = if total >= width {
            width.saturating_sub(1)
        } else {
            self.cursor.min(width.saturating_sub(1))
        };
        (s, cursor_col)
    }
}

impl View for MaskedInput {
    fn draw(&self, printer: &Printer) {
        let width = printer.size.x;
        let (text, cursor_col) = self.render_masked(width);

        let base_style = Style::from(ColorStyle::secondary()).combine(Effect::Underline);
        printer.with_style(base_style, |printer| {
            printer.print((0, 0), &text);
        });

        if self.focused && printer.focused && width > 0 && self.mask.is_some() {
            let cell = text.chars().nth(cursor_col).unwrap_or(' ');
            printer.with_style(
                Style::from(ColorStyle::secondary()).combine(Effect::Reverse),
                |printer| {
                    printer.print((cursor_col, 0), &cell.to_string());
                },
            );
        }
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        Vec2::new(constraint.x.max(1), 1)
    }

    fn take_focus(&mut self, _: Direction) -> Result<EventResult, CannotFocus> {
        self.focused = true;
        Ok(EventResult::Consumed(None))
    }

    fn on_event(&mut self, event: Event) -> EventResult {
        match event {
            Event::Char(ch) if !ch.is_control() => {
                self.insert_char(ch);
                EventResult::Consumed(None)
            }
            Event::Key(Key::Backspace) => {
                self.backspace();
                EventResult::Consumed(None)
            }
            Event::Key(Key::Del) => {
                self.delete();
                EventResult::Consumed(None)
            }
            Event::Key(Key::Left) => {
                self.move_left();
                EventResult::Consumed(None)
            }
            Event::Key(Key::Right) => {
                self.move_right();
                EventResult::Consumed(None)
            }
            Event::Key(Key::Home) => {
                self.move_home();
                EventResult::Consumed(None)
            }
            Event::Key(Key::End) => {
                self.move_end();
                EventResult::Consumed(None)
            }
            Event::CtrlChar('u') => {
                self.clear();
                EventResult::Consumed(None)
            }
            Event::Key(Key::Enter) => {
                let Some(cb) = self.on_submit.clone() else {
                    return EventResult::Ignored;
                };
                let pw = self.content.clone();
                EventResult::Consumed(Some(Callback::from_fn(move |s| cb(s, &pw))))
            }
            _ => EventResult::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_editing_and_cursor_movement() {
        let mut input = MaskedInput::new(Some('•'));
        input.insert_char('a');
        input.insert_char('é');
        input.insert_char('🔒');
        assert_eq!(input.content(), "aé🔒");

        input.move_left();
        input.insert_char('x');
        assert_eq!(input.content(), "aéx🔒");

        input.backspace();
        assert_eq!(input.content(), "aé🔒");

        input.move_home();
        input.delete();
        assert_eq!(input.content(), "é🔒");

        input.clear();
        assert_eq!(input.content(), "");
    }

    #[test]
    fn render_masked_respects_mask_and_width() {
        let mut hidden = MaskedInput::new(None);
        hidden.insert_char('s');
        hidden.insert_char('e');
        hidden.insert_char('c');
        assert_eq!(hidden.render_masked(6), ("      ".to_string(), 0));

        let mut dots = MaskedInput::new(Some('•'));
        for c in "secret".chars() {
            dots.insert_char(c);
        }
        assert_eq!(dots.render_masked(8), ("••••••  ".to_string(), 6));
        assert_eq!(dots.render_masked(4), ("••••".to_string(), 3));
    }
}
