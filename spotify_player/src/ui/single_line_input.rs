use std::ops::Range;

use crossterm::event::KeyCode;
use ratatui::{
    buffer::{Buffer, CellWidth},
    widgets::Widget,
};

use super::{Line, Modifier, Rect, Span, Style};
use crate::key::Key;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LineInput {
    line: String,
    // UTF-8 insertion point. A sequence of Char events can temporarily
    // join the inserted text to the next grapheme.
    cursor: usize,
}

pub enum InputEffect {
    TextChanged,
    CursorMoved,
    // Consume a key even when it has no effect, e.g. backspace at the start.
    Ack,
}

impl LineInput {
    // Use the same grapheme boundaries as Ratatui uses to draw the line.
    fn grapheme_at(&self, byte: usize) -> Range<usize> {
        if byte < self.line.len() {
            let span = Span::raw(&self.line);
            let mut start = 0;
            for grapheme in span.styled_graphemes(Style::default()) {
                let end = start + grapheme.symbol.len();
                if byte < end {
                    return start..end;
                }
                start = end;
            }
        }
        self.line.len()..self.line.len()
    }

    // Draw and move at grapheme boundaries without moving the insertion point
    // past existing text between consecutive Char events.
    fn caret(&self) -> usize {
        if self.cursor == 0 || self.cursor == self.line.len() {
            self.cursor
        } else {
            self.grapheme_at(self.cursor - 1).end
        }
    }

    pub fn input(&mut self, key: &Key) -> Option<InputEffect> {
        match key {
            // Ratatui skips control characters when segmenting a span.
            Key::None(KeyCode::Char(c)) if !c.is_control() => {
                self.line.insert(self.cursor, *c);
                self.cursor += c.len_utf8();
                Some(InputEffect::TextChanged)
            }
            Key::None(KeyCode::Backspace | KeyCode::Left) if self.cursor == 0 => {
                Some(InputEffect::Ack)
            }
            Key::None(KeyCode::Backspace) => {
                let previous = self.grapheme_at(self.cursor - 1);
                self.cursor = previous.start;
                self.line.replace_range(previous, "");
                // Removing a separator can join the graphemes on either side.
                self.cursor = self.caret();
                Some(InputEffect::TextChanged)
            }
            Key::None(KeyCode::Left) => {
                self.cursor = self.grapheme_at(self.cursor - 1).start;
                Some(InputEffect::CursorMoved)
            }
            Key::None(KeyCode::Right) => {
                self.cursor = self.caret();
                if self.cursor == self.line.len() {
                    return Some(InputEffect::Ack);
                }
                self.cursor = self.grapheme_at(self.cursor).end;
                Some(InputEffect::CursorMoved)
            }
            _ => None,
        }
    }

    pub fn widget(&self, is_active: bool) -> impl Widget + '_ {
        InputWidget {
            line: &self.line,
            cursor: is_active.then(|| self.grapheme_at(self.caret())),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.line.is_empty()
    }

    pub fn get_text(&self) -> String {
        self.line.clone()
    }
}

struct InputWidget<'a> {
    line: &'a str,
    cursor: Option<Range<usize>>,
}

// Measure each grapheme as Buffer::set_line does. The width of a whole span
// can differ, for example for Arabic ligatures and halfwidth kana.
fn visible_prefix(text: &str, available: u16) -> (&str, u16) {
    let prefix = Span::raw(text);
    let mut width: usize = prefix
        .styled_graphemes(Style::default())
        .map(|g| usize::from(g.symbol.cell_width()))
        .sum();
    if width <= usize::from(available) {
        return (text, 0);
    }

    let mut start = 0;
    for g in prefix.styled_graphemes(Style::default()) {
        start += g.symbol.len();
        width -= usize::from(g.symbol.cell_width());
        if width <= usize::from(available) {
            break;
        }
    }
    // Leave the first cell blank if the viewport cuts through a wide grapheme.
    (&text[start..], available - width as u16)
}

impl Widget for InputWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(buf.area);
        if area.is_empty() {
            return;
        }
        let Some(cursor) = self.cursor else {
            buf.set_line(area.x, area.y, &Line::raw(self.line), area.width);
            return;
        };

        let symbol = &self.line[cursor.clone()];
        let (caret, width) = match symbol.cell_width() {
            0 => (" ", 1),
            w if w > area.width => (" ", 1),
            w => (symbol, w),
        };
        let (prefix, indent) = visible_prefix(&self.line[..cursor.start], area.width - width);
        let line = Line::from(vec![
            Span::raw(prefix),
            Span::styled(caret, Style::default().add_modifier(Modifier::REVERSED)),
            Span::raw(&self.line[cursor.end..]),
        ]);
        buf.set_line(area.x + indent, area.y, &line, area.width - indent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

    fn type_text(input: &mut LineInput, text: &str) {
        for c in text.chars() {
            input.input(&Key::None(KeyCode::Char(c)));
        }
    }

    fn render(input: &LineInput, width: u16, active: bool) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(input.widget(active), frame.area()))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn move_and_erase_whole_graphemes() {
        let mut input = LineInput::default();
        type_text(&mut input, "a👋🏾e\u{301}");
        input.input(&Key::None(KeyCode::Left));
        input.input(&Key::None(KeyCode::Backspace));
        assert_eq!(input.get_text(), "ae\u{301}");
        input.input(&Key::None(KeyCode::Right));
        type_text(&mut input, "한");
        assert_eq!(input.get_text(), "ae\u{301}한");
        input.input(&Key::None(KeyCode::Backspace));
        input.input(&Key::None(KeyCode::Backspace));
        assert_eq!(input.get_text(), "a");
    }

    #[test]
    fn insert_flag_before_another_flag() {
        let mut input = LineInput::default();
        type_text(&mut input, "🇺🇸");
        input.input(&Key::None(KeyCode::Left));
        type_text(&mut input, "🇨");
        let _ = render(&input, 6, true);
        type_text(&mut input, "🇦");
        assert_eq!(input.get_text(), "🇨🇦🇺🇸");
        input.input(&Key::None(KeyCode::Backspace));
        assert_eq!(input.get_text(), "🇺🇸");
    }

    #[test]
    fn insert_joined_emoji_before_another_emoji() {
        let mut input = LineInput::default();
        type_text(&mut input, "😀");
        input.input(&Key::None(KeyCode::Left));
        type_text(&mut input, "👩\u{200d}");
        let _ = render(&input, 6, true);
        type_text(&mut input, "💻");
        assert_eq!(input.get_text(), "👩‍💻😀");
        input.input(&Key::None(KeyCode::Left));
        input.input(&Key::None(KeyCode::Right));
        input.input(&Key::None(KeyCode::Backspace));
        assert_eq!(input.get_text(), "😀");
    }

    #[test]
    fn edits_that_join_graphemes_keep_the_cursor_after_the_emoji() {
        let mut input = LineInput::default();
        type_text(&mut input, "👩💻");
        input.input(&Key::None(KeyCode::Left));
        type_text(&mut input, "\u{200d}");
        assert!(render(&input, 4, true)[(2, 0)]
            .modifier
            .contains(Modifier::REVERSED));
        let mut erased = input.clone();
        erased.input(&Key::None(KeyCode::Backspace));
        assert!(erased.is_empty());
        input.input(&Key::None(KeyCode::Right));
        type_text(&mut input, "!");
        assert_eq!(input.get_text(), "👩‍💻!");

        let mut input = LineInput::default();
        type_text(&mut input, "🇰-🇷");
        input.input(&Key::None(KeyCode::Left));
        input.input(&Key::None(KeyCode::Backspace));
        type_text(&mut input, "!");
        assert_eq!(input.get_text(), "🇰🇷!");
    }

    #[test]
    fn narrow_input_keeps_the_cursor_visible_without_splitting_wide_text() {
        let mut input = LineInput::default();
        type_text(&mut input, "a한👋🏾");
        let end = render(&input, 4, true);
        assert_eq!(end[(1, 0)].symbol(), "👋🏾");
        assert!(end[(3, 0)].modifier.contains(Modifier::REVERSED));

        input.input(&Key::None(KeyCode::Left));
        let middle = render(&input, 4, true);
        assert_eq!(middle[(0, 0)].symbol(), "한");
        assert_eq!(middle[(2, 0)].symbol(), "👋🏾");
        assert!(middle[(2, 0)].modifier.contains(Modifier::REVERSED));
        assert!(render(&input, 1, true)[(0, 0)]
            .modifier
            .contains(Modifier::REVERSED));

        let inactive = render(&input, 4, false);
        assert_eq!(inactive[(0, 0)].symbol(), "a");
        assert!(!inactive[(0, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn arabic_letters_each_occupy_a_cell_before_the_cursor() {
        let mut input = LineInput::default();
        type_text(&mut input, "لا");
        let line = render(&input, 10, true);
        assert_eq!(line[(0, 0)].symbol(), "ل");
        assert_eq!(line[(1, 0)].symbol(), "ا");
        assert!(line[(2, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn scroll_past_ascii_before_an_arabic_ligature() {
        let mut input = LineInput::default();
        type_text(&mut input, "aaلا");
        let line = render(&input, 3, true);
        assert_eq!(line[(0, 0)].symbol(), "ل");
        assert_eq!(line[(1, 0)].symbol(), "ا");
        assert!(line[(2, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn cursor_stays_visible_on_and_after_halfwidth_voiced_kana() {
        let mut input = LineInput::default();
        type_text(&mut input, "ｶﾞ");
        let end = render(&input, 3, true);
        assert!(end[(2, 0)].modifier.contains(Modifier::REVERSED));

        input.input(&Key::None(KeyCode::Left));
        let start = render(&input, 3, true);
        assert_eq!(start[(0, 0)].symbol(), "ｶﾞ");
        assert!(start[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(render(&input, 2, true)[(0, 0)]
            .modifier
            .contains(Modifier::REVERSED));
    }
}
