use super::{
    config, utils::construct_and_render_block, Alignment, Borders, Constraint, Frame, Gauge,
    Layout, Line, LineGauge, Modifier, Paragraph, PlaybackMetadata, Rect, SharedState, Span, Style,
    Text, UIStateGuard, Wrap,
};
#[cfg(feature = "image")]
use crate::state::ImageRenderInfo;
use crate::{
    state::Track,
    ui::utils::{format_genres, to_bidi_string},
};
use rspotify::model::Id;

/// Render a playback window showing information about the current playback, which includes
/// - track title, artists, album
/// - playback metadata (playing state, repeat state, shuffle state, volume, device, etc)
/// - cover image (if `image` feature is enabled)
/// - playback progress bar
pub fn render_playback_window(
    frame: &mut Frame,
    state: &SharedState,
    ui: &mut UIStateGuard,
    rect: Rect,
) -> Rect {
    let (rect, other_rect) = split_rect_for_playback_window(state, rect);
    let rect = construct_and_render_block("Playback", &ui.theme, Borders::ALL, frame, rect);

    let player = state.player.read();
    if let Some(ref playback) = player.playback {
        if let Some(item) = &playback.item {
            // Carve off the visualization rows here, inside the active-playback
            // branch, so the full rect is used when there is nothing playing.
            #[cfg(feature = "streaming")]
            let (rect, vis_rect) = {
                let configs = config::get_config();
                if configs.app_config.enable_audio_visualization
                    && state.is_local_streaming_active()
                {
                    let chunks = Layout::vertical([
                        Constraint::Fill(0),
                        Constraint::Length(super::streaming::VIS_HEIGHT),
                    ])
                    .split(rect);
                    (chunks[0], Some(chunks[1]))
                } else {
                    (rect, None)
                }
            };

            let (metadata_rect, progress_bar_rect) = {
                // Render the track's cover image if `image` feature is enabled
                #[cfg(feature = "image")]
                {
                    let config = &config::get_config().app_config;
                    let url = match item {
                        rspotify::model::PlayableItem::Track(track) => {
                            crate::utils::get_track_album_image_url(track)
                        }
                        rspotify::model::PlayableItem::Episode(episode) => {
                            crate::utils::get_episode_show_image_url(episode)
                        }
                        rspotify::model::PlayableItem::Unknown(_) => None,
                    };
                    let data = state.data.read();
                    let img = url.and_then(|url| data.caches.images.get(url));
                    let split_cover =
                        |area| split_rect_for_cover_img(area, config, ui.picker.font_size(), img);
                    let (metadata_rect, cover_img_rect, progress_bar_rect) =
                        match config.progress_bar_position {
                            config::ProgressBarPosition::Bottom => {
                                let (area, progress) = split_rect_for_progress_bar(rect);
                                let (cover, metadata) = split_cover(area);
                                (metadata, cover, progress)
                            }
                            config::ProgressBarPosition::Right => {
                                let (cover, area) = split_cover(rect);
                                let (metadata, progress) = split_rect_for_progress_bar(area);
                                (metadata, cover, progress)
                            }
                        };

                    if let Some((url, img)) = url.zip(img).filter(|_| !cover_img_rect.is_empty()) {
                        if ui.last_cover_image_render_info.url != url
                            || ui.last_cover_image_render_info.render_area != cover_img_rect
                        {
                            let state = match crate::ui::cover_image::CoverImage::new(
                                &ui.picker,
                                img,
                                cover_img_rect,
                            ) {
                                Ok(cover) => Some(cover),
                                Err(err) => {
                                    tracing::error!("Failed to encode cover image: {err:#}");
                                    None
                                }
                            };
                            ui.last_cover_image_render_info = ImageRenderInfo {
                                url: url.to_owned(),
                                render_area: cover_img_rect,
                                state,
                            };
                        }
                        if let Some(cover) = ui.last_cover_image_render_info.state.as_mut() {
                            cover.render(frame, cover_img_rect);
                        }
                    } else {
                        ui.last_cover_image_render_info = ImageRenderInfo::default();
                    }
                    (metadata_rect, progress_bar_rect)
                }

                #[cfg(not(feature = "image"))]
                {
                    let chunks = split_rect_for_progress_bar(rect);
                    (chunks.0, chunks.1)
                }
            };

            if let Some(ref playback) = player.buffered_playback {
                let playback_text = construct_playback_text(ui, state, item, playback);
                let playback_desc = Paragraph::new(playback_text);
                frame.render_widget(playback_desc, metadata_rect);
            }

            let duration = match item {
                rspotify::model::PlayableItem::Track(track) => track.duration,
                rspotify::model::PlayableItem::Episode(episode) => episode.duration,
                rspotify::model::PlayableItem::Unknown(item) => {
                    tracing::warn!("Unknown playback item: {item:?}");
                    return other_rect;
                }
            };

            if let Some(progress) = player.playback_progress() {
                render_playback_progress_bar(
                    frame,
                    ui,
                    progress.min(duration),
                    duration,
                    progress_bar_rect,
                );
            }
            #[cfg(feature = "streaming")]
            if let Some(vis_r) = vis_rect {
                super::streaming::render_audio_visualization(frame, state, &ui.theme, vis_r);
            }
            return other_rect;
        }
    }

    // Previously rendered image can result in a weird rendering text,
    // clear the previous widget's area before rendering the text.
    #[cfg(feature = "image")]
    {
        ui.last_cover_image_render_info = ImageRenderInfo::default();
    }

    if player.playback_last_updated_time.is_none() {
        // Still waiting for the first successful playback fetch — show animated loading indicator
        const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame_idx = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            / 100) as usize
            % SPINNER_FRAMES.len();
        let vertical_chunks = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .split(rect);
        frame.render_widget(
            Paragraph::new(format!("{} Loading...", SPINNER_FRAMES[frame_idx]))
                .style(ui.theme.playback_metadata())
                .alignment(Alignment::Center),
            vertical_chunks[1],
        );
    } else {
        frame.render_widget(
            Paragraph::new(
                "No playback found. Please start a new playback.\n \
                 Make sure there is a running Spotify device and try to connect to one using the `SwitchDevice` command."
            )
            .wrap(Wrap { trim: true }),
            rect,
        );
    }

    other_rect
}

fn split_rect_for_progress_bar(rect: Rect) -> (Rect, Rect) {
    let chunks = Layout::vertical([Constraint::Fill(0), Constraint::Length(1)]).split(rect);
    (chunks[0], chunks[1])
}

#[cfg(feature = "image")]
fn split_rect_for_cover_img(
    rect: Rect,
    config: &config::AppConfig,
    font: ratatui_image::FontSize,
    image: Option<&image::DynamicImage>,
) -> (Rect, Rect) {
    let rows = rect.height.min(config.cover_img_width as u16);
    if rows == 0 {
        return (Rect::ZERO, rect);
    }
    let columns = if config.cover_img_length == 0 {
        let available = ratatui::layout::Size::new(rect.width / 2, rows);
        // Reserve a square until the decoded image is available.
        let width = match image {
            Some(img) => {
                ratatui_image::Resize::Scale(None)
                    .size_for(img, font, available)
                    .width
            }
            None => (u32::from(rows) * u32::from(font.height))
                .div_ceil(u32::from(font.width.max(1)))
                .min(u32::from(available.width)) as u16,
        };
        width.min(available.width)
    } else {
        config.cover_img_length as u16
    };
    if columns == 0 {
        return (Rect::ZERO, rect);
    }
    let chunks = Layout::horizontal([Constraint::Length(columns), Constraint::Fill(0)])
        .spacing(1)
        .split(rect);
    (
        Rect {
            height: rows,
            ..chunks[0]
        },
        chunks[1],
    )
}

fn construct_playback_text(
    ui: &UIStateGuard,
    state: &SharedState,
    playable: &rspotify::model::PlayableItem,
    playback: &PlaybackMetadata,
) -> Text<'static> {
    // Construct a "styled" text (`playback_text`) from playback's data
    // based on a user-configurable format string (app_config.playback_format)
    let configs = config::get_config();
    let format_str = &configs.app_config.playback_format;
    let data = state.data.read();

    let mut playback_text = Text::default();
    let mut spans = vec![];

    // this regex is to handle a format argument or a newline
    let re = regex::Regex::new(r"\{.*?\}|\n").unwrap();

    let mut ptr = 0;
    for m in re.find_iter(format_str) {
        let s = m.start();
        let e = m.end();
        if ptr < s {
            spans.push(Span::raw(format_str[ptr..s].to_string()));
        }
        ptr = e;

        let (text, style) = match m.as_str() {
            // upon encountering a newline, create a new `Spans`
            "\n" => {
                let mut tmp = vec![];
                std::mem::swap(&mut tmp, &mut spans);
                playback_text.lines.push(Line::from(tmp));
                continue;
            }
            "{status}" => (
                if playback.is_playing {
                    &configs.app_config.play_icon
                } else {
                    &configs.app_config.pause_icon
                }
                .to_owned(),
                ui.theme.playback_status(),
            ),
            "{liked}" => match playable {
                rspotify::model::PlayableItem::Track(track) => match &track.id {
                    Some(id) => {
                        if data.user_data.saved_tracks.contains_key(&id.uri()) {
                            (configs.app_config.liked_icon.clone(), ui.theme.like())
                        } else {
                            continue;
                        }
                    }
                    None => continue,
                },
                rspotify::model::PlayableItem::Episode(_)
                | rspotify::model::PlayableItem::Unknown(_) => continue,
            },
            "{track}" => match playable {
                rspotify::model::PlayableItem::Track(track) => (
                    {
                        let display = Track::try_from_full_track(track.clone()).map_or_else(
                            || "Unknown Track".to_string(),
                            |t| to_bidi_string(&t.display_name()),
                        );
                        display
                    },
                    ui.theme.playback_track(),
                ),
                rspotify::model::PlayableItem::Episode(episode) => (
                    {
                        let bidi_string = to_bidi_string(&episode.name);
                        if episode.explicit {
                            format!("{bidi_string} (E)")
                        } else {
                            bidi_string
                        }
                    },
                    ui.theme.playback_track(),
                ),
                rspotify::model::PlayableItem::Unknown(_) => {
                    continue;
                }
            },
            "{track_number}" => match playable {
                rspotify::model::PlayableItem::Track(track) => (
                    { to_bidi_string(&track.track_number.to_string()) },
                    ui.theme.playback_track(),
                ),
                rspotify::model::PlayableItem::Episode(_)
                | rspotify::model::PlayableItem::Unknown(_) => {
                    continue;
                }
            },
            "{artists}" => match playable {
                rspotify::model::PlayableItem::Track(track) => (
                    to_bidi_string(&crate::utils::map_join(&track.artists, |a| &a.name, ", ")),
                    ui.theme.playback_artists(),
                ),
                #[allow(deprecated)]
                rspotify::model::PlayableItem::Episode(episode) => {
                    (episode.show.publisher.clone(), ui.theme.playback_artists())
                }
                rspotify::model::PlayableItem::Unknown(_) => {
                    continue;
                }
            },
            "{album}" => match playable {
                rspotify::model::PlayableItem::Track(track) => {
                    (to_bidi_string(&track.album.name), ui.theme.playback_album())
                }
                rspotify::model::PlayableItem::Episode(episode) => (
                    to_bidi_string(&episode.show.name),
                    ui.theme.playback_album(),
                ),
                rspotify::model::PlayableItem::Unknown(_) => {
                    continue;
                }
            },
            "{genres}" => match playable {
                rspotify::model::PlayableItem::Track(full_track) => {
                    let genre = match full_track
                        .artists
                        .first()
                        .and_then(|artist| data.caches.genres.get(&artist.name))
                    {
                        Some(genres) => &format_genres(genres, configs.app_config.genre_num),
                        None => "no genre",
                    };
                    (to_bidi_string(genre), ui.theme.playback_genres())
                }
                rspotify::model::PlayableItem::Episode(_) => {
                    (to_bidi_string("no genre"), ui.theme.playback_genres())
                }
                rspotify::model::PlayableItem::Unknown(_) => {
                    continue;
                }
            },
            "{metadata}" => {
                let repeat_value = <&'static str>::from(playback.repeat_state).to_string();

                let volume_value = if let Some(volume) = playback.mute_state {
                    format!("{volume}% (muted)")
                } else {
                    format!("{}%", playback.volume.unwrap_or_default())
                };

                let mut parts = vec![];

                for field in &configs.app_config.playback_metadata_fields {
                    match field.as_str() {
                        "repeat" => parts.push(format!("repeat: {repeat_value}")),
                        "shuffle" => parts.push(format!("shuffle: {}", playback.shuffle_state)),
                        "volume" => parts.push(format!("volume: {volume_value}")),
                        "device" => parts.push(format!("device: {}", playback.device_name)),
                        _ => {}
                    }
                }

                let metadata_str = parts.join(" | ");
                (metadata_str, ui.theme.playback_metadata())
            }
            _ => continue,
        };

        spans.push(Span::styled(text, style));
    }
    if ptr < format_str.len() {
        spans.push(Span::raw(format_str[ptr..].to_string()));
    }
    if !spans.is_empty() {
        playback_text.lines.push(Line::from(spans));
    }

    playback_text
}

fn render_playback_progress_bar(
    frame: &mut Frame,
    ui: &mut UIStateGuard,
    progress: chrono::Duration,
    duration: chrono::Duration,
    rect: Rect,
) {
    // Negative numbers can sometimes appear from progress.num_seconds() so this stops
    // them coming through into the ratios
    let ratio = (progress.num_seconds() as f64 / duration.num_seconds() as f64).clamp(0.0, 1.0);

    match config::get_config().app_config.progress_bar_type {
        config::ProgressBarType::Line => frame.render_widget(
            LineGauge::default()
                .filled_style(ui.theme.playback_progress_bar())
                .unfilled_style(ui.theme.playback_progress_bar_unfilled())
                .ratio(ratio)
                .label(Span::styled(
                    format!(
                        "{}/{}",
                        crate::utils::format_duration(&progress),
                        crate::utils::format_duration(&duration),
                    ),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
            rect,
        ),
        config::ProgressBarType::Rectangle => frame.render_widget(
            Gauge::default()
                .gauge_style(ui.theme.playback_progress_bar())
                .ratio(ratio)
                .label(Span::styled(
                    format!(
                        "{}/{}",
                        crate::utils::format_duration(&progress),
                        crate::utils::format_duration(&duration),
                    ),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
            rect,
        ),
    }

    // update the progress bar's position stored inside the UI state
    ui.playback_progress_bar_rect = rect;
}

/// Split the given area into two, the first one for the playback window
/// and the second one for the main application's layout (popup, page, etc).
#[allow(unused_variables)]
fn split_rect_for_playback_window(state: &SharedState, rect: Rect) -> (Rect, Rect) {
    let configs = config::get_config();
    let playback_width = configs.app_config.layout.playback_window_height;
    // the playback window's width should not be smaller than the cover image's width + 1
    #[cfg(feature = "image")]
    let playback_width = std::cmp::max(configs.app_config.cover_img_width + 1, playback_width);

    // When visualization is enabled *and* librespot is actively streaming,
    // reserve extra rows for the bar chart. When the local player is idle
    // (e.g. playback on an external Spotify Connect device) the rows are not
    // reserved so the space is available to the rest of the layout.
    #[cfg(feature = "streaming")]
    let playback_width = playback_width
        + if configs.app_config.enable_audio_visualization && state.is_local_streaming_active() {
            super::streaming::VIS_HEIGHT as usize
        } else {
            0
        };

    // add lines for top/bottom borders depending on the progress bar's position
    let num_lines = match configs.app_config.progress_bar_position {
        config::ProgressBarPosition::Bottom => 2,
        config::ProgressBarPosition::Right => 1,
    };
    let playback_width = (playback_width + num_lines) as u16;

    match configs.app_config.layout.playback_window_position {
        config::Position::Top => {
            let chunks =
                Layout::vertical([Constraint::Length(playback_width), Constraint::Fill(0)])
                    .split(rect);

            (chunks[0], chunks[1])
        }
        config::Position::Bottom => {
            let chunks =
                Layout::vertical([Constraint::Fill(0), Constraint::Length(playback_width)])
                    .split(rect);

            (chunks[1], chunks[0])
        }
    }
}

#[cfg(all(test, feature = "image"))]
mod tests {
    use super::{config::AppConfig, split_rect_for_cover_img, Rect};
    use image::DynamicImage;
    use ratatui_image::FontSize;

    const CELL: FontSize = FontSize {
        width: 8,
        height: 16,
    };

    #[test]
    fn auto_cover_width_follows_image_and_cell_aspect_ratios() {
        let config = AppConfig {
            cover_img_width: 5,
            cover_img_length: 0,
            ..AppConfig::default()
        };
        let area = Rect::new(1, 1, 80, 5);
        for (width, height, columns) in [(160, 160, 10), (160, 90, 18), (80, 160, 5)] {
            let image = DynamicImage::new_rgb8(width, height);
            let (cover, metadata) = split_rect_for_cover_img(area, &config, CELL, Some(&image));
            assert_eq!(cover, Rect::new(1, 1, columns, 5));
            assert_eq!(metadata.left(), cover.right() + 1);
        }
        let (loading, _) = split_rect_for_cover_img(area, &config, CELL, None);
        assert_eq!(loading.width, 10);
    }

    #[test]
    fn narrow_windows_limit_only_automatic_cover_width() {
        let mut config = AppConfig {
            cover_img_width: 5,
            cover_img_length: 0,
            ..AppConfig::default()
        };
        let area = Rect::new(0, 0, 24, 5);
        let image = DynamicImage::new_rgb8(160, 90);
        let (cover, metadata) = split_rect_for_cover_img(area, &config, CELL, Some(&image));
        assert_eq!(cover.width, 12);
        assert_eq!(metadata.width, 11);

        config.cover_img_length = 15;
        let (cover, _) = split_rect_for_cover_img(area, &config, CELL, Some(&image));
        assert_eq!(cover.width, 15);
    }

    #[test]
    fn empty_cover_dimensions_leave_full_width_for_metadata() {
        let image = DynamicImage::new_rgb8(160, 160);
        let zero_rows_config = AppConfig {
            cover_img_width: 0,
            cover_img_length: 0,
            ..AppConfig::default()
        };
        let area = Rect::new(1, 1, 80, 5);
        for img in [Some(&image), None] {
            let (cover, metadata) = split_rect_for_cover_img(area, &zero_rows_config, CELL, img);
            assert_eq!(cover, Rect::ZERO);
            assert_eq!(metadata, area);
        }

        let default_config = AppConfig {
            cover_img_width: 5,
            cover_img_length: 0,
            ..AppConfig::default()
        };
        for tight_area in [Rect::new(1, 1, 80, 0), Rect::new(1, 1, 1, 5)] {
            let (cover, metadata) =
                split_rect_for_cover_img(tight_area, &default_config, CELL, Some(&image));
            assert_eq!(cover, Rect::ZERO);
            assert_eq!(metadata, tight_area);
        }
    }
}
