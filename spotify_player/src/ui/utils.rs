use super::{
    config, Block, BorderType, Borders, Frame, List, ListItem, ListState, Rect, Span, Style, Table,
    TableState,
};
use std::ops::Range;
use unicode_bidi::BidiInfo;

/// Construct and render a block.
///
/// This function should only be used to render a window's borders and its title.
/// It returns the rectangle to render the inner widgets inside the block.
pub fn construct_and_render_block(
    title: &str,
    theme: &config::Theme,
    borders: Borders,
    frame: &mut Frame,
    rect: Rect,
) -> Rect {
    let mut title = title.to_string();

    let configs = config::get_config();

    let (borders, border_type) = match configs.app_config.border_type {
        config::BorderType::Hidden | config::BorderType::Plain => (borders, BorderType::Plain),
        config::BorderType::Rounded => (borders, BorderType::Rounded),
        config::BorderType::Double => (borders, BorderType::Double),
        config::BorderType::Thick => (borders, BorderType::Thick),
    };

    let mut block = Block::default()
        .borders(borders)
        .border_style(theme.border())
        .border_type(border_type);

    let inner_rect = block.inner(rect);

    // Handle `BorderType::Hidden` after determining the inner rectangle
    // `Hidden` border can be done by setting the borders to be `NONE`.
    // NOTE: we want to handle the border after the inner rectangle computation,
    // so that paddings between windows are properly determined.
    if configs.app_config.border_type == config::BorderType::Hidden {
        block = block.borders(Borders::NONE);
        // add padding to the title to ensure the inner text is aligned with the title
        title = format!(" {title}");
    }

    // Set `title` for the block
    block = block.title(Span::styled(title, theme.block_title()));

    frame.render_widget(block, rect);
    inner_rect
}

/// Construct a generic list widget
pub fn construct_list_widget<'a>(
    theme: &config::Theme,
    items: Vec<(String, bool)>,
    is_active: bool,
    selected_index: Option<usize>,
) -> (List<'a>, usize) {
    let configs = config::get_config();
    let n_items = items.len();

    (
        List::new(
            items
                .into_iter()
                .enumerate()
                .map(|(i, (s, is_playing))| {
                    let text = if is_active && configs.app_config.enable_relative_line_number {
                        if let Some(selected_index) = selected_index {
                            let diff = (i as isize - selected_index as isize).abs();
                            let width = std::cmp::min(n_items.to_string().len(), 2);
                            format!("{diff:>width$}  {s}")
                        } else {
                            s
                        }
                    } else {
                        s
                    };
                    ListItem::new(text).style(if is_playing {
                        theme.current_playing()
                    } else {
                        Style::default()
                    })
                })
                .collect::<Vec<_>>(),
        )
        .highlight_style(theme.selection(is_active)),
        n_items,
    )
}

/// adjust the `selected` position of a `ListState` if that position is invalid
fn adjust_list_state(state: &mut ListState, len: usize) {
    if let Some(p) = state.selected() {
        if p >= len {
            state.select(if len > 0 { Some(len - 1) } else { Some(0) });
        }
    } else if len > 0 {
        state.select(Some(0));
    }
}

pub fn render_list_window(
    frame: &mut Frame,
    widget: List,
    rect: Rect,
    len: usize,
    state: &mut ListState,
) {
    adjust_list_state(state, len);
    frame.render_stateful_widget(widget, rect, state);
}

/// adjust the `selected` position of a `TableState` if that position is invalid
fn adjust_table_state(state: &mut TableState, len: usize) {
    if let Some(p) = state.selected() {
        if p >= len {
            state.select(if len > 0 { Some(len - 1) } else { Some(0) });
        }
    } else if len > 0 {
        state.select(Some(0));
    }
}

/// Get the range of rows that are visible when rendering a table of single-line rows
/// with a single-line header inside `rect`.
///
/// Building a row's content is expensive, so callers should only do it for rows in this range.
/// Rows outside of it still need a (blank) placeholder to keep the row indices valid.
pub fn visible_table_rows(state: &mut TableState, len: usize, rect: Rect) -> Range<usize> {
    adjust_table_state(state, len);

    let height = usize::from(rect.height.saturating_sub(1));
    let selected = state.selected().unwrap_or_default();
    // must match how `Table` scrolls to keep the selected row visible
    let start = state
        .offset()
        .min(selected)
        .max((selected + 1).saturating_sub(height));

    start..(start + height).min(len)
}

pub fn render_table_window(
    frame: &mut Frame,
    widget: Table,
    rect: Rect,
    len: usize,
    state: &mut TableState,
) {
    adjust_table_state(state, len);
    frame.render_stateful_widget(widget, rect, state);
}

/// Convert a string to a bidirectional string.
/// Used to handle RTL text properly in the UI.
pub fn to_bidi_string(s: &str) -> String {
    let bidi_info = BidiInfo::new(s, None);

    if !bidi_info.has_rtl() || bidi_info.paragraphs.is_empty() {
        return s.to_string();
    }

    let mut result = String::with_capacity(s.len());
    for para in &bidi_info.paragraphs {
        let mut line_end = para.range.end;
        // Keep trailing paragraph separators at the end of the paragraph
        // instead of letting RTL reordering move them to the front.
        while line_end > para.range.start
            && bidi_info.original_classes[line_end - 1] == unicode_bidi::BidiClass::B
        {
            line_end -= 1;
        }
        result.push_str(&bidi_info.reorder_line(para, para.range.start..line_end));
        result.push_str(&s[line_end..para.range.end]);
    }
    result
}

/// formats genres depending on the number of genres and `genre_num`
///
/// Examples for `genre_num = 2`
/// - 1 genre: "genre1"
/// - 2 genres: "genre1, genre2"
/// - \>= 3 genres: "genre1, genre2, ..."
pub fn format_genres(genres: &[String], genre_num: u8) -> String {
    let mut genre_str = String::with_capacity(64);

    if genre_num > 0 {
        for i in 0..genres.len() {
            genre_str.push_str(&genres[i]);

            if i + 1 != genres.len() {
                genre_str.push_str(", ");

                if i + 1 >= genre_num as usize {
                    genre_str.push_str("...");
                    break;
                }
            }
        }
    }

    genre_str
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, buffer::Buffer, layout::Constraint, widgets::Row};

    fn render(
        len: usize,
        height: u16,
        mut state: TableState,
        only_visible: bool,
    ) -> (Buffer, TableState) {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(10, height)).unwrap();
        terminal
            .draw(|frame| {
                let rect = frame.area();
                let visible_rows = if only_visible {
                    visible_table_rows(&mut state, len, rect)
                } else {
                    0..len
                };
                let rows = (0..len).map(|i| {
                    if !visible_rows.contains(&i) {
                        Row::default().height(1)
                    } else {
                        Row::new([i.to_string()])
                    }
                });
                let table = Table::new(rows, [Constraint::Fill(1)]).header(Row::new(["#"]));
                render_table_window(frame, table, rect, len, &mut state);
            })
            .unwrap();
        (terminal.backend().buffer().clone(), state)
    }

    #[test]
    fn to_bidi_string_reorders_each_paragraph_independently() {
        assert_eq!(to_bidi_string(""), "");
        assert_eq!(to_bidi_string("hello world"), "hello world");
        assert_eq!(to_bidi_string("שלום"), "םולש");
        assert_eq!(to_bidi_string("שלום\nעולם"), "םולש\nםלוע");
        assert_eq!(to_bidi_string("שלום\nhello"), "םולש\nhello");
        assert_eq!(to_bidi_string("hello\nשלום"), "hello\nםולש");
        assert_eq!(to_bidi_string("שלום\r\nעולם"), "םולש\r\nםלוע");
        assert_eq!(to_bidi_string("שלום\n\nעולם"), "םולש\n\nםלוע");
        assert_eq!(to_bidi_string("שלום\n"), "םולש\n");
    }

    #[test]
    fn rendering_only_visible_rows_matches_rendering_all_rows() {
        for len in [0, 1, 5, 30] {
            for height in [1, 2, 6, 40] {
                for offset in [0, 3, 12, 29, 50] {
                    for selected in [None, Some(0), Some(4), Some(15), Some(29), Some(50)] {
                        let state = TableState::new()
                            .with_offset(offset)
                            .with_selected(selected);
                        assert_eq!(
                            render(len, height, state, true),
                            render(len, height, state, false),
                            "len={len}, height={height}, offset={offset}, selected={selected:?}"
                        );
                    }
                }
            }
        }
    }
}
