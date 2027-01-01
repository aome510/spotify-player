use crate::{
    config,
    state::{
        Album, Artist, ArtistFocusState, BrowsePageUIState, Context, ContextPageUIState,
        DataReadGuard, Id, LibraryFocusState, MutableWindowState, PageState, PageType,
        PlaybackMetadata, PlaylistCreateCurrentField, PlaylistFolderItem, PlaylistPopupAction,
        PopupState, SearchFocusState, SharedState, Track, UIStateGuard,
    },
};
use anyhow::{Context as AnyhowContext, Result};
use ratatui::{
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, BorderType, Borders, Cell, Gauge, LineGauge, List, ListItem, ListState, Paragraph,
        Row, Table, TableState, Wrap,
    },
    Frame,
};
use std::time::Duration;

#[cfg(feature = "image")]
use crate::state::ImageRenderInfo;

type Terminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>;

#[cfg(feature = "image")]
pub mod cover_image;
mod page;
mod playback;
mod popup;
pub mod single_line_input;
#[cfg(feature = "streaming")]
pub mod streaming;
pub mod utils;

/// How long after the last terminal event the UI keeps redrawing at the configured rate.
/// Covers the delayed playback and catalog updates that follow a command.
const IDLE_AFTER: Duration = Duration::from_secs(5);

/// Interval between redraws when the UI is idle
const IDLE_REFRESH_DURATION: Duration = Duration::from_millis(250);

/// Run the application UI
pub fn run(state: &SharedState, mut terminal: Terminal) -> Result<()> {
    let ui_refresh_duration =
        Duration::from_millis(config::get_config().app_config.app_refresh_duration_in_ms);
    let mut last_terminal_size = None;

    loop {
        {
            let mut ui = state.ui.lock();
            if !ui.is_running {
                clean_up(terminal).context("clean up UI resources")?;
                std::process::exit(0);
            }

            let terminal_size = terminal.size()?;
            if Some(terminal_size) != last_terminal_size {
                last_terminal_size = Some(terminal_size);
                #[cfg(feature = "image")]
                {
                    // redraw the cover image when the terminal's size changes
                    ui.last_cover_image_render_info = ImageRenderInfo::default();
                }
            }

            if let Err(err) = draw_synchronized(&mut terminal, |frame| {
                // set the background and foreground colors for the application
                let rect = frame.area();
                let block = Block::default().style(ui.theme.app());
                frame.render_widget(block, rect);

                render_application(frame, state, &mut ui, rect);
            }) {
                tracing::error!("Failed to render the application: {err:#}");
            }
        }

        std::thread::sleep(ui_refresh_duration);

        let mut ui = state.ui.lock();
        if is_idle(state, &ui) {
            // a terminal event ends the wait early, so input is still handled at the configured rate
            state.terminal_event.wait_for(
                &mut ui,
                IDLE_REFRESH_DURATION.saturating_sub(ui_refresh_duration),
            );
        }
    }
}

/// Whether the UI can be redrawn less often: no recent terminal event and nothing on the screen
/// that has to be updated several times a second
fn is_idle(state: &SharedState, ui: &UIStateGuard) -> bool {
    #[cfg(feature = "streaming")]
    if state.is_local_streaming_active() {
        // the audio visualization is running
        return false;
    }

    let player = state.player.read();
    // synced lyrics follow the playback progress
    let lyrics_playing = matches!(ui.current_page(), PageState::Lyrics { .. })
        && player.playback.as_ref().is_some_and(|p| p.is_playing);

    ui.last_terminal_event_at.elapsed() >= IDLE_AFTER
        && !lyrics_playing
        // the loading indicator is shown until the first playback fetch
        && player.playback_last_updated_time.is_some()
}

fn draw_synchronized<W, F>(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
    render: F,
) -> std::io::Result<()>
where
    W: std::io::Write,
    F: FnOnce(&mut Frame),
{
    crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::BeginSynchronizedUpdate
    )?;
    let draw_res = terminal.draw(render).map(|_| ());
    let end_res = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::EndSynchronizedUpdate
    );
    draw_res?;
    end_res
}

pub fn init_terminal() -> Result<Terminal> {
    let mut stdout = std::io::stdout();
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(
        stdout,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture
    )?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;
    terminal.clear()?;
    // Only Crossterm's Unix input backend decodes bracketed paste.
    #[cfg(unix)]
    if let Err(err) = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::event::EnableBracketedPaste
    ) {
        tracing::warn!("Failed to enable bracketed paste: {err:#}");
    }
    Ok(terminal)
}

#[cfg(feature = "image")]
pub fn init_image_picker(state: &SharedState) -> Result<()> {
    let mut ui = state.ui.lock();
    crossterm::terminal::enable_raw_mode()?;
    ui.picker = match ratatui_image::picker::Picker::from_query_stdio() {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!("Failed to initialize query_stdio picker, error: {err:#}");
            ratatui_image::picker::Picker::halfblocks()
        }
    };
    crossterm::terminal::disable_raw_mode()?;

    // ratatui_image might detect the wrong protocol for iTerm2, so override it to the native iTerm2 protocol if detected
    // https://github.com/ratatui/ratatui-image/issues/158
    if is_iterm2() && ui.picker.protocol_type() != ratatui_image::picker::ProtocolType::Iterm2 {
        ui.picker
            .set_protocol_type(ratatui_image::picker::ProtocolType::Iterm2);
        tracing::info!("Detected iTerm2; overriding image protocol to native iTerm2");
    }
    tracing::info!("Image protocol: {:?}", ui.picker.protocol_type());
    Ok(())
}

/// Whether the application is running inside iTerm2.
///
/// iTerm2 sets `TERM_PROGRAM=iTerm.app` locally and forwards `LC_TERMINAL=iTerm2`
/// over SSH, so checking both covers the common cases.
#[cfg(feature = "image")]
fn is_iterm2() -> bool {
    std::env::var("TERM_PROGRAM").is_ok_and(|v| v == "iTerm.app")
        || std::env::var("LC_TERMINAL").is_ok_and(|v| v.eq_ignore_ascii_case("iTerm2"))
}

/// Clean up UI resources before quitting the application
fn clean_up(mut terminal: Terminal) -> Result<()> {
    #[cfg(unix)]
    if let Err(err) = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::event::DisableBracketedPaste
    ) {
        tracing::warn!("Failed to disable bracketed paste: {err:#}");
    }
    crossterm::terminal::disable_raw_mode()?;
    crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture,
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// Render the application
fn render_application(frame: &mut Frame, state: &SharedState, ui: &mut UIStateGuard, rect: Rect) {
    // rendering order: playback window -> shortcut help popup -> other popups -> main layout

    // render playback window before other popups and windows to ensure nothing is rendered on top
    // of the playback window, which is to avoid "duplicated images" issue
    // See: https://github.com/aome510/spotify-player/issues/498
    let rect = playback::render_playback_window(frame, state, ui, rect);

    let rect = popup::render_shortcut_help_popup(frame, ui, rect);

    let (rect, is_active) = popup::render_popup(frame, state, ui, rect);

    render_main_layout(is_active, frame, state, ui, rect);
}

/// Render the application's main layout
fn render_main_layout(
    is_active: bool,
    frame: &mut Frame,
    state: &SharedState,
    ui: &mut UIStateGuard,
    rect: Rect,
) {
    let page_type = ui.current_page().page_type();
    match page_type {
        PageType::Library => page::render_library_page(is_active, frame, state, ui, rect),
        PageType::Search => page::render_search_page(is_active, frame, state, ui, rect),
        PageType::Context => page::render_context_page(is_active, frame, state, ui, rect),
        PageType::Browse => page::render_browse_page(is_active, frame, state, ui, rect),
        PageType::Lyrics => page::render_lyrics_page(is_active, frame, state, ui, rect),
        PageType::Queue => page::render_queue_page(frame, state, ui, rect),
        PageType::CommandHelp => page::render_commands_help_page(frame, ui, rect),
        PageType::Logs => page::render_logs_page(frame, state, ui, rect),
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Orientation {
    Vertical,
    #[default]
    Horizontal,
}

impl Orientation {
    /// Construct screen orientation based on the terminal's size
    pub fn from_size(columns: u16, rows: u16) -> Self {
        let ratio = f64::from(columns) / f64::from(rows);

        // a larger ratio has to be used since terminal cells aren't square
        if ratio > 2.3 {
            Self::Horizontal
        } else {
            Self::Vertical
        }
    }

    pub fn layout<I>(self, constraints: I) -> Layout
    where
        I: IntoIterator,
        I::Item: Into<Constraint>,
    {
        match self {
            Self::Vertical => Layout::vertical(constraints),
            Self::Horizontal => Layout::horizontal(constraints),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::CrosstermBackend, TerminalOptions, Viewport};

    #[test]
    fn draw_synchronized_wraps_frame_in_dec_2026_markers() {
        let mut buf = Vec::<u8>::new();
        {
            let backend = CrosstermBackend::new(&mut buf);
            let mut terminal = ratatui::Terminal::with_options(
                backend,
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, 20, 4)),
                },
            )
            .expect("create terminal");

            draw_synchronized(&mut terminal, |frame| {
                frame.render_widget(Paragraph::new("hello"), frame.area());
            })
            .expect("draw synchronized frame");
        }

        let output = String::from_utf8(buf).expect("utf8 output");
        let begin_idx = output
            .find("\x1b[?2026h")
            .expect("BeginSynchronizedUpdate marker");
        let content_idx = output.find("hello").expect("rendered widget content");
        let end_idx = output
            .find("\x1b[?2026l")
            .expect("EndSynchronizedUpdate marker");
        assert!(begin_idx < content_idx && content_idx < end_idx);
    }

    fn idle_state() -> SharedState {
        config::init_test_config();
        let state = std::sync::Arc::new(crate::state::State::new(false, std::sync::Arc::default()));
        state.player.write().apply_playback(None);
        state.ui.lock().last_terminal_event_at -= IDLE_AFTER;
        state
    }

    #[test]
    fn ui_is_idle_only_without_input_and_animations() {
        let state = idle_state();
        assert!(is_idle(&state, &state.ui.lock()));

        state.ui.lock().new_page(PageState::Lyrics {
            track_uri: String::new(),
            track: String::new(),
            artists: String::new(),
            scroll_offset: 0,
            scrolled_at: None,
        });
        assert!(is_idle(&state, &state.ui.lock()), "lyrics, not playing");
        let playback = crate::client::tests::local_playback();
        state.player.write().apply_playback(Some(playback));
        assert!(!is_idle(&state, &state.ui.lock()), "lyrics, playing");
        state.ui.lock().history.pop();
        assert!(is_idle(&state, &state.ui.lock()), "library, playing");

        #[cfg(feature = "streaming")]
        {
            let bands = streaming::SharedVisBands::default();
            bands.lock().is_active = true;
            *state.vis_bands.lock() = Some(bands);
            assert!(!is_idle(&state, &state.ui.lock()), "audio visualization");
            *state.vis_bands.lock() = None;
            assert!(is_idle(&state, &state.ui.lock()));
        }

        state.player.write().playback_last_updated_time = None;
        assert!(!is_idle(&state, &state.ui.lock()), "loading indicator");
    }

    #[test]
    fn terminal_event_wakes_the_idle_ui() {
        let state = idle_state();
        let mut ui = state.ui.lock();
        let handler = std::thread::spawn({
            let state = state.clone();
            // blocked on the `ui` lock until the wait below releases it
            move || state.on_terminal_event()
        });
        let wait = state
            .terminal_event
            .wait_for(&mut ui, Duration::from_secs(60));
        assert!(!wait.timed_out());
        assert!(!is_idle(&state, &ui));
        drop(ui);
        handler.join().unwrap();
    }
}
