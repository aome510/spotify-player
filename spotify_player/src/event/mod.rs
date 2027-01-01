use crate::{
    client::{ClientRequest, LibraryCollection, PlayerRequest},
    command::{
        self, construct_artist_actions, Action, ActionContext, ActionTarget, Command,
        CommandOrAction,
    },
    config,
    key::{Key, KeySequence},
    state::{
        ActionListItem, Album, AlbumId, Artist, ArtistFocusState, ArtistId, ArtistPopupAction,
        BrowsePageUIState, ConfirmableAction, Context, ContextId, ContextPageType,
        ContextPageUIState, DataReadGuard, Focusable, Id, Item, ItemId, LibraryFocusState,
        LibraryPageUIState, PageState, PageType, PlayableId, Playback, PlaylistCreateCurrentField,
        PlaylistFolderItem, PlaylistId, PlaylistPopupAction, PopupState, SearchFocusState,
        SearchPageUIState, SharedState, ShowId, Track, TrackId, TrackOrder, TracksId, UIState,
        UIStateGuard, USER_LIKED_TRACKS_ID, USER_RECENTLY_PLAYED_TRACKS_ID, USER_TOP_TRACKS_ID,
    },
    ui::{single_line_input::LineInput, Orientation},
    utils::parse_uri,
};

use crate::utils::map_join;
use anyhow::{Context as _, Result};
use crossterm::event::{Event, KeyCode};

use clipboard::{execute_copy_command, get_clipboard_content};
use ratatui::widgets::ListState;

mod clipboard;
mod page;
mod popup;
mod window;

/// Start a terminal event handler (key pressed, mouse clicked, etc)
pub fn start_event_handler(state: &SharedState, client_pub: &flume::Sender<ClientRequest>) {
    while let Ok(event) = crossterm::event::read() {
        let _enter = if let Event::Paste(_) = event {
            tracing::info_span!("terminal_event", event = "Paste")
        } else {
            tracing::info_span!("terminal_event", event = ?event)
        }
        .entered();
        if let Err(err) = match event {
            Event::Paste(text) => {
                handle_paste(&mut state.ui.lock(), &text);
                Ok(())
            }
            Event::Mouse(event) => handle_mouse_event(event, client_pub, state),
            Event::Resize(columns, rows) => {
                state.ui.lock().orientation = Orientation::from_size(columns, rows);
                Ok(())
            }
            Event::Key(event) => {
                if event.kind == crossterm::event::KeyEventKind::Press {
                    // only handle key press event to avoid handling a key event multiple times
                    // context:
                    // - https://github.com/crossterm-rs/crossterm/issues/752
                    // - https://github.com/aome510/spotify-player/issues/136
                    handle_key_event(event, client_pub, state)
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        } {
            tracing::error!("Failed to handle terminal event: {err:#}");
        }
        state.on_terminal_event();
    }
}

fn handle_paste(ui: &mut UIState, text: &str) {
    let mut text = text.replace("\r\n", "\n").replace(
        [
            '\r', '\n', '\t', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
        ],
        " ",
    );
    text.retain(|c| !c.is_control());
    if text.is_empty() {
        return;
    }

    match &mut ui.popup {
        Some(PopupState::Search { query }) => {
            query.push_str(&text);
            ui.current_page_mut().select(0);
        }
        Some(PopupState::UserPlaylistList(action, list)) => {
            popup::playlist_search_query_mut(action).push_str(&text);
            list.select(Some(0));
        }
        Some(PopupState::PlaylistCreate {
            name,
            desc,
            current_field,
        }) => match current_field {
            PlaylistCreateCurrentField::Name => name.insert_text(&text),
            PlaylistCreateCurrentField::Desc => desc.insert_text(&text),
        },
        Some(_) => return,
        None => match ui.current_page_mut() {
            PageState::Search {
                state, line_input, ..
            } if state.focus == SearchFocusState::Input => {
                line_input.insert_text(&text);
            }
            _ => return,
        },
    }
    ui.input_key_sequence.keys.clear();
    ui.count_prefix = None;
}

// Handle a terminal mouse event
fn handle_mouse_event(
    event: crossterm::event::MouseEvent,
    client_pub: &flume::Sender<ClientRequest>,
    state: &SharedState,
) -> Result<()> {
    tracing::debug!("Handling mouse event: {event:?}");

    let configs = &config::get_config().app_config;
    let enable_scroll = configs.enable_mouse_scroll_volume;
    let step = i32::from(configs.volume_scroll_step);

    match event.kind {
        crossterm::event::MouseEventKind::ScrollUp if enable_scroll => {
            client_pub.send(ClientRequest::Player(PlayerRequest::ChangeVolume(step)))?;
        }
        crossterm::event::MouseEventKind::ScrollDown if enable_scroll => {
            client_pub.send(ClientRequest::Player(PlayerRequest::ChangeVolume(-step)))?;
        }
        // a left click event
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            let rect = state.ui.lock().playback_progress_bar_rect;
            if event.row == rect.y && event.column >= rect.x && event.column < rect.x + rect.width {
                let duration = state
                    .player
                    .read()
                    .playback_metadata()
                    .and_then(|p| p.duration);
                if let Some(duration) = duration {
                    let ms = duration
                        .num_milliseconds()
                        .checked_mul(i64::from(event.column - rect.x))
                        .context("invalid track duration")?
                        / i64::from(rect.width);
                    client_pub.send(ClientRequest::Player(PlayerRequest::SeekTrack(
                        chrono::Duration::milliseconds(ms),
                    )))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// Handle a terminal key pressed event
pub(crate) fn handle_key_event(
    event: crossterm::event::KeyEvent,
    client_pub: &flume::Sender<ClientRequest>,
    state: &SharedState,
) -> Result<()> {
    let key: Key = event.into();
    let mut ui = state.ui.lock();

    let mut key_sequence = ui.input_key_sequence.clone();
    key_sequence.keys.push(key);

    // check if the current key sequence matches any keymap's prefix
    // if not, reset the key sequence
    let keymap_config = &config::get_config().keymap_config;
    if !keymap_config.has_matched_prefix(&key_sequence) {
        key_sequence = KeySequence { keys: vec![key] };
    }

    tracing::debug!(
        "Handling key event: {event:?}, current key sequence: {key_sequence:?}, count prefix: {:?}",
        ui.count_prefix
    );
    let count = ui.count_prefix;
    let handled = {
        if ui.popup.is_none() {
            page::handle_key_sequence_for_page(&key_sequence, client_pub, state, &mut ui)?
        } else {
            popup::handle_key_sequence_for_popup(&key_sequence, client_pub, state, &mut ui)?
        }
    };

    // if the key sequence is not handled, let the global handler handle it
    let handled = if handled {
        true
    } else {
        match keymap_config.find_command_or_action_from_key_sequence(&key_sequence) {
            Some(CommandOrAction::Action(action, target)) => {
                handle_global_action(action, target, client_pub, state, &mut ui)?
            }
            Some(CommandOrAction::Command(command)) => {
                handle_global_command(command, client_pub, state, &mut ui, count)?
            }
            None => false,
        }
    };

    // if handled, clear the key sequence and count prefix
    // otherwise, the current key sequence can be a prefix of a command's shortcut
    if handled {
        ui.input_key_sequence.keys = vec![];
        ui.count_prefix = None;
    } else {
        // update the count prefix if the key is a digit
        match key {
            Key::None(KeyCode::Char(c)) if c.is_ascii_digit() => {
                let digit = c.to_digit(10).unwrap() as usize;
                ui.input_key_sequence.keys = vec![];
                ui.count_prefix = match ui.count_prefix {
                    Some(count) => Some(count * 10 + digit),
                    None => {
                        if digit > 0 {
                            Some(digit)
                        } else {
                            None
                        }
                    }
                };
            }
            _ => {
                ui.input_key_sequence = key_sequence;
                ui.count_prefix = None;
            }
        }
    }
    Ok(())
}

pub fn handle_action_in_context(
    action: Action,
    context: ActionContext,
    client_pub: &flume::Sender<ClientRequest>,
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
) -> Result<bool> {
    match context {
        ActionContext::Track(track) => match action {
            Action::GoToAlbum => {
                if let Some(album) = track.album {
                    let context_id = ContextId::Album(
                        AlbumId::from_uri(&parse_uri(&album.id.uri()))?.into_static(),
                    );
                    ui.new_page(PageState::Context {
                        id: None,
                        context_page_type: ContextPageType::Browsing(context_id),
                        state: None,
                    });
                    return Ok(true);
                }
                Ok(false)
            }
            Action::GoToArtist => {
                handle_go_to_artist(track.artists, ui);
                Ok(true)
            }
            Action::AddToQueue => {
                client_pub.send(ClientRequest::AddPlayableToQueue(track.id.into()))?;
                ui.popup = None;
                Ok(true)
            }
            Action::CopyLink => {
                let track_url = format!("https://open.spotify.com/track/{}", track.id.id());
                execute_copy_command(track_url)?;
                ui.popup = None;
                Ok(true)
            }
            Action::AddToPlaylist => {
                client_pub.send(ClientRequest::GetLibrary(LibraryCollection::Playlists))?;
                ui.popup = Some(PopupState::UserPlaylistList(
                    PlaylistPopupAction::AddTrack {
                        folder_id: 0,
                        track_id: track.id,
                        search_query: String::new(),
                    },
                    ListState::default(),
                ));
                Ok(true)
            }
            Action::ToggleLiked => {
                client_pub.send(ClientRequest::ToggleLiked(track))?;
                ui.popup = None;
                Ok(true)
            }
            Action::AddToLiked => {
                client_pub.send(ClientRequest::AddToLibrary(Item::Track(track)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::DeleteFromLiked => {
                client_pub.send(ClientRequest::DeleteFromLibrary(ItemId::Track(track.id)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::GoToRadio => {
                handle_go_to_radio(&track.id.uri(), &track.name, ui, client_pub)?;
                Ok(true)
            }
            Action::ShowActionsOnArtist => {
                handle_show_actions_on_artist(track.artists, data, ui);
                Ok(true)
            }
            Action::ShowActionsOnAlbum => {
                if let Some(album) = track.album {
                    let context = ActionContext::Album(album.clone());
                    ui.popup = Some(PopupState::ActionList(
                        Box::new(ActionListItem::Album(
                            album,
                            context.get_available_actions(data),
                        )),
                        ListState::default(),
                    ));
                    return Ok(true);
                }
                Ok(false)
            }
            Action::DeleteFromPlaylist => {
                if let PageState::Context {
                    id: Some(ContextId::Playlist(playlist_id)),
                    ..
                } = ui.current_page()
                {
                    ui.popup = Some(PopupState::ConfirmAction {
                        message: format!("Delete {} from this playlist?", track.name),
                        action: ConfirmableAction::DeleteTrackFromPlaylist {
                            playlist_id: playlist_id.clone_static(),
                            track_id: track.id,
                        },
                    });
                }
                Ok(true)
            }
            _ => Ok(false),
        },
        ActionContext::Album(album) => match action {
            Action::GoToArtist => {
                handle_go_to_artist(album.artists, ui);
                Ok(true)
            }
            Action::GoToRadio => {
                handle_go_to_radio(&album.id.uri(), &album.name, ui, client_pub)?;
                Ok(true)
            }
            Action::ShowActionsOnArtist => {
                handle_show_actions_on_artist(album.artists, data, ui);
                Ok(true)
            }
            Action::AddToLibrary => {
                client_pub.send(ClientRequest::AddToLibrary(Item::Album(album)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::DeleteFromLibrary => {
                ui.popup = Some(PopupState::ConfirmAction {
                    message: format!("Delete {} from your library?", album.name),
                    action: ConfirmableAction::DeleteFromLibrary(ItemId::Album(album.id)),
                });
                Ok(true)
            }
            Action::CopyLink => {
                let album_url = format!("https://open.spotify.com/album/{}", album.id.id());
                execute_copy_command(album_url)?;
                ui.popup = None;
                Ok(true)
            }
            Action::AddToQueue => {
                client_pub.send(ClientRequest::AddAlbumToQueue(album.id))?;
                ui.popup = None;
                Ok(true)
            }
            _ => Ok(false),
        },
        ActionContext::Artist(artist) => match action {
            Action::Follow => {
                client_pub.send(ClientRequest::AddToLibrary(Item::Artist(artist)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::Unfollow => {
                client_pub.send(ClientRequest::DeleteFromLibrary(ItemId::Artist(artist.id)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::CopyLink => {
                let artist_url = format!("https://open.spotify.com/artist/{}", artist.id.id());
                execute_copy_command(artist_url)?;
                ui.popup = None;
                Ok(true)
            }
            Action::GoToRadio => {
                handle_go_to_radio(&artist.id.uri(), &artist.name, ui, client_pub)?;
                Ok(true)
            }
            _ => Ok(false),
        },
        ActionContext::Playlist(playlist) => match action {
            Action::AddToLibrary => {
                client_pub.send(ClientRequest::AddToLibrary(Item::Playlist(playlist)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::GoToRadio => {
                handle_go_to_radio(&playlist.id.uri(), &playlist.name, ui, client_pub)?;
                Ok(true)
            }
            Action::CopyLink => {
                let playlist_url =
                    format!("https://open.spotify.com/playlist/{}", playlist.id.id());
                execute_copy_command(playlist_url)?;
                ui.popup = None;
                Ok(true)
            }
            Action::DeleteFromLibrary => {
                ui.popup = Some(PopupState::ConfirmAction {
                    message: format!("Delete {} from your library?", playlist.name),
                    action: ConfirmableAction::DeleteFromLibrary(ItemId::Playlist(playlist.id)),
                });
                Ok(true)
            }
            _ => Ok(false),
        },
        ActionContext::Show(show) => match action {
            Action::CopyLink => {
                let show_url = format!("https://open.spotify.com/show/{}", show.id.id());
                execute_copy_command(show_url)?;
                ui.popup = None;
                Ok(true)
            }
            Action::AddToLibrary => {
                client_pub.send(ClientRequest::AddToLibrary(Item::Show(show)))?;
                ui.popup = None;
                Ok(true)
            }
            Action::DeleteFromLibrary => {
                ui.popup = Some(PopupState::ConfirmAction {
                    message: format!("Delete {} from your library?", show.name),
                    action: ConfirmableAction::DeleteFromLibrary(ItemId::Show(show.id)),
                });
                Ok(true)
            }
            _ => Ok(false),
        },
        ActionContext::Episode(episode) => match action {
            Action::GoToShow => {
                if let Some(show) = episode.show {
                    let context_id = ContextId::Show(
                        ShowId::from_uri(&parse_uri(&show.id.uri()))?.into_static(),
                    );
                    ui.new_page(PageState::Context {
                        id: None,
                        context_page_type: ContextPageType::Browsing(context_id),
                        state: None,
                    });
                    return Ok(true);
                }
                Ok(false)
            }
            Action::AddToQueue => {
                client_pub.send(ClientRequest::AddPlayableToQueue(episode.id.into()))?;
                ui.popup = None;
                Ok(true)
            }
            Action::CopyLink => {
                let episode_url = format!("https://open.spotify.com/episode/{}", episode.id.id());
                execute_copy_command(episode_url)?;
                ui.popup = None;
                Ok(true)
            }
            Action::AddToPlaylist => {
                client_pub.send(ClientRequest::GetLibrary(LibraryCollection::Playlists))?;
                ui.popup = Some(PopupState::UserPlaylistList(
                    PlaylistPopupAction::AddEpisode {
                        folder_id: 0,
                        episode_id: episode.id,
                        search_query: String::new(),
                    },
                    ListState::default(),
                ));
                Ok(true)
            }
            Action::ShowActionsOnShow => {
                if let Some(show) = episode.show {
                    let context = ActionContext::Show(show.clone());
                    ui.popup = Some(PopupState::ActionList(
                        Box::new(ActionListItem::Show(
                            show,
                            context.get_available_actions(data),
                        )),
                        ListState::default(),
                    ));
                    return Ok(true);
                }
                Ok(false)
            }
            _ => Ok(false),
        },
        // TODO: support actions for playlist folders
        ActionContext::PlaylistFolder(_) => Ok(false),
    }
}

fn handle_go_to_radio(
    seed_uri: &str,
    seed_name: &str,
    ui: &mut UIStateGuard,
    client_pub: &flume::Sender<ClientRequest>,
) -> anyhow::Result<()> {
    let radio_id = TracksId::new(format!("radio:{seed_uri}"), format!("{seed_name} Radio"));
    ui.new_page(PageState::Context {
        id: None,
        context_page_type: ContextPageType::Browsing(ContextId::Tracks(radio_id.clone())),
        state: None,
    });
    client_pub.send(ClientRequest::GetContext(ContextId::Tracks(radio_id)))?;
    Ok(())
}

fn handle_go_to_artist(artists: Vec<Artist>, ui: &mut UIStateGuard) {
    if artists.len() == 1 {
        let context_id = ContextId::Artist(artists[0].id.clone());
        ui.new_page(PageState::Context {
            id: None,
            context_page_type: ContextPageType::Browsing(context_id),
            state: None,
        });
    } else {
        ui.popup = Some(PopupState::ArtistList(
            ArtistPopupAction::Browse,
            artists,
            ListState::default(),
        ));
    }
}

fn handle_show_actions_on_artist(
    artists: Vec<Artist>,
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
) {
    if artists.len() == 1 {
        let actions = construct_artist_actions(&artists[0], data);
        ui.popup = Some(PopupState::ActionList(
            Box::new(ActionListItem::Artist(artists[0].clone(), actions)),
            ListState::default(),
        ));
    } else {
        ui.popup = Some(PopupState::ArtistList(
            ArtistPopupAction::ShowActions,
            artists,
            ListState::default(),
        ));
    }
}

/// Handle a global action, currently this is only used to target
/// the currently playing item instead of the selection.
fn handle_global_action(
    action: Action,
    target: ActionTarget,
    client_pub: &flume::Sender<ClientRequest>,
    state: &SharedState,
    ui: &mut UIStateGuard,
) -> Result<bool> {
    if target == ActionTarget::PlayingTrack {
        let player = state.player.read();
        let data = state.data.read();

        if let Some(currently_playing) = player.currently_playing() {
            match currently_playing {
                rspotify::model::PlayableItem::Track(track) => {
                    if let Some(track) = Track::try_from_full_track(track.clone()) {
                        return handle_action_in_context(
                            action,
                            ActionContext::Track(track),
                            client_pub,
                            &data,
                            ui,
                        );
                    }
                }
                rspotify::model::PlayableItem::Episode(episode) => {
                    return handle_action_in_context(
                        action,
                        ActionContext::Episode(episode.clone().into()),
                        client_pub,
                        &data,
                        ui,
                    );
                }
                rspotify::model::PlayableItem::Unknown(_) => {
                    return Ok(false);
                }
            }
        }
    }

    Ok(false)
}

/// Handle a global command that is not specific to any page/popup
fn handle_global_command(
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    state: &SharedState,
    ui: &mut UIStateGuard,
    count: Option<usize>,
) -> Result<bool> {
    match command {
        Command::Quit => {
            ui.is_running = false;
        }
        Command::NextTrack => {
            client_pub.send(ClientRequest::Player(PlayerRequest::NextTrack))?;
        }
        Command::PreviousTrack => {
            client_pub.send(ClientRequest::Player(PlayerRequest::PreviousTrack))?;
        }
        Command::ResumePause => {
            client_pub.send(ClientRequest::Player(PlayerRequest::ResumePause))?;
        }
        Command::Repeat => {
            client_pub.send(ClientRequest::Player(PlayerRequest::Repeat))?;
        }
        Command::Shuffle => {
            client_pub.send(ClientRequest::Player(PlayerRequest::Shuffle))?;
        }
        Command::VolumeChange { offset } => {
            client_pub.send(ClientRequest::Player(PlayerRequest::ChangeVolume(offset)))?;
        }
        Command::Mute => {
            client_pub.send(ClientRequest::Player(PlayerRequest::ToggleMute))?;
        }
        Command::SeekStart => {
            client_pub.send(ClientRequest::Player(PlayerRequest::SeekTrack(
                chrono::Duration::zero(),
            )))?;
        }
        Command::SeekForward { duration } | Command::SeekBackward { duration } => {
            let repeats: u16 = count.unwrap_or(1) as u16;
            let seconds = duration.unwrap_or(config::get_config().app_config.seek_duration_secs);
            let mut delta = chrono::Duration::seconds(i64::from(seconds) * i64::from(repeats));
            if matches!(command, Command::SeekBackward { .. }) {
                delta = -delta;
            }
            client_pub.send(ClientRequest::Player(PlayerRequest::SeekBy(delta)))?;
        }
        Command::OpenCommandHelp => {
            ui.new_page(PageState::CommandHelp { scroll_offset: 0 });
        }
        Command::OpenLogs => {
            ui.new_page(PageState::Logs { scroll_offset: 0 });
        }
        Command::RefreshPlayback => {
            client_pub.send(ClientRequest::GetCurrentPlayback)?;
        }
        Command::ShowActionsOnCurrentTrack => {
            if let Some(currently_playing) = state.player.read().currently_playing() {
                match currently_playing {
                    rspotify::model::PlayableItem::Track(track) => {
                        if let Some(track) = Track::try_from_full_track(track.clone()) {
                            let data = state.data.read();
                            let actions = command::construct_track_actions(&track, &data);
                            ui.popup = Some(PopupState::ActionList(
                                Box::new(ActionListItem::Track(track, actions)),
                                ListState::default(),
                            ));
                        }
                    }
                    rspotify::model::PlayableItem::Episode(episode) => {
                        let episode = episode.clone().into();
                        let data = state.data.read();
                        let actions = command::construct_episode_actions(&episode, &data);
                        ui.popup = Some(PopupState::ActionList(
                            Box::new(ActionListItem::Episode(episode, actions)),
                            ListState::default(),
                        ));
                    }
                    rspotify::model::PlayableItem::Unknown(_) => {}
                }
            }
        }
        Command::CurrentlyPlayingContextPage => {
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::CurrentPlaying,
                state: None,
            });
        }
        Command::BrowseUserPlaylists => {
            client_pub.send(ClientRequest::GetLibrary(LibraryCollection::Playlists))?;
            ui.popup = Some(PopupState::UserPlaylistList(
                PlaylistPopupAction::Browse {
                    folder_id: 0,
                    search_query: String::new(),
                },
                ListState::default(),
            ));
        }
        Command::BrowseUserFollowedArtists => {
            client_pub.send(ClientRequest::GetLibrary(
                LibraryCollection::FollowedArtists,
            ))?;
            ui.popup = Some(PopupState::UserFollowedArtistList(ListState::default()));
        }
        Command::BrowseUserSavedAlbums => {
            client_pub.send(ClientRequest::GetLibrary(LibraryCollection::SavedAlbums))?;
            ui.popup = Some(PopupState::UserSavedAlbumList(ListState::default()));
        }
        Command::TopTrackPage => {
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(ContextId::Tracks(
                    USER_TOP_TRACKS_ID.to_owned(),
                )),
                state: None,
            });
            client_pub.send(ClientRequest::GetContext(ContextId::Tracks(
                USER_TOP_TRACKS_ID.to_owned(),
            )))?;
        }
        Command::RecentlyPlayedTrackPage => {
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(ContextId::Tracks(
                    USER_RECENTLY_PLAYED_TRACKS_ID.to_owned(),
                )),
                state: None,
            });
            client_pub.send(ClientRequest::GetContext(ContextId::Tracks(
                USER_RECENTLY_PLAYED_TRACKS_ID.to_owned(),
            )))?;
        }
        Command::LikedTrackPage => {
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(ContextId::Tracks(
                    USER_LIKED_TRACKS_ID.to_owned(),
                )),
                state: None,
            });
            client_pub.send(ClientRequest::GetContext(ContextId::Tracks(
                USER_LIKED_TRACKS_ID.to_owned(),
            )))?;
        }
        Command::LibraryPage => {
            ui.new_page(PageState::Library {
                state: LibraryPageUIState::new(),
            });
        }
        Command::SearchPage => {
            ui.new_page(PageState::Search {
                line_input: LineInput::default(),
                current_query: String::new(),
                state: SearchPageUIState::new(),
            });
        }
        Command::BrowsePage => {
            ui.new_page(PageState::Browse {
                state: BrowsePageUIState::CategoryList {
                    state: ListState::default(),
                },
            });
            client_pub.send(ClientRequest::GetBrowseCategories)?;
        }
        Command::PreviousPage => {
            if ui.history.len() > 1 {
                ui.history.pop();
                ui.popup = None;
            }
        }
        Command::OpenSpotifyLinkFromClipboard => {
            let content = get_clipboard_content().context("get clipboard's content")?;
            let re = regex::Regex::new(
                r"https://open.spotify.com/(?P<type>.*?)/(?P<id>[[:alnum:]]*).*",
            )?;
            if let Some(cap) = re.captures(&content) {
                let typ = cap.name("type").expect("valid capture").as_str();
                let id = cap.name("id").expect("valid capture").as_str();
                match typ {
                    // for track link, play the song
                    "track" => {
                        let id = TrackId::from_id(id)?.into_static();

                        // Clear Tracks context when playing from clipboard link
                        state.player.write().currently_playing_tracks_id = None;

                        client_pub.send(ClientRequest::Player(PlayerRequest::StartPlayback(
                            Playback::URIs(vec![id.into()], None),
                            None,
                        )))?;
                    }
                    // for playlist/artist/album link, go to the corresponding context page
                    "playlist" => {
                        let id = PlaylistId::from_id(id)?.into_static();
                        ui.new_page(PageState::Context {
                            id: None,
                            context_page_type: ContextPageType::Browsing(ContextId::Playlist(id)),
                            state: None,
                        });
                    }
                    "artist" => {
                        let id = ArtistId::from_id(id)?.into_static();
                        ui.new_page(PageState::Context {
                            id: None,
                            context_page_type: ContextPageType::Browsing(ContextId::Artist(id)),
                            state: None,
                        });
                    }
                    "album" => {
                        let id = AlbumId::from_id(id)?.into_static();
                        ui.new_page(PageState::Context {
                            id: None,
                            context_page_type: ContextPageType::Browsing(ContextId::Album(id)),
                            state: None,
                        });
                    }
                    e => anyhow::bail!("unsupported Spotify type {e}!"),
                }
            } else {
                tracing::warn!("clipboard's content ({content}) is not a valid Spotify link!");
            }
        }
        Command::LyricsPage => {
            if let Some(rspotify::model::PlayableItem::Track(track)) =
                state.player.read().currently_playing()
            {
                if let Some(id) = &track.id {
                    // `new_page` dedups by equality, which the lyrics scroll state would defeat
                    let is_shown = matches!(
                        ui.current_page(),
                        PageState::Lyrics { track_uri, .. } if *track_uri == id.uri()
                    );
                    if !is_shown {
                        let artists = map_join(&track.artists, |a| &a.name, ", ");
                        ui.new_page(PageState::Lyrics {
                            track_uri: id.uri(),
                            track: track.name.clone(),
                            artists,
                            scroll_offset: 0,
                            scrolled_at: None,
                        });
                    }

                    client_pub.send(ClientRequest::GetLyrics {
                        track_id: id.clone_static(),
                    })?;
                }
            }
        }
        Command::SwitchDevice => {
            ui.popup = Some(PopupState::DeviceList(ListState::default()));
            client_pub.send(ClientRequest::GetDevices)?;
        }
        Command::SwitchTheme => {
            // get the available themes with the current theme moved to the first position
            let mut themes = config::get_config().theme_config.themes.clone();
            let id = themes.iter().position(|t| t.name == ui.theme.name);
            if let Some(id) = id {
                let theme = themes.remove(id);
                themes.insert(0, theme);
            }

            ui.popup = Some(PopupState::ThemeList(themes, ListState::default()));
        }
        #[cfg(feature = "streaming")]
        Command::RestartIntegratedClient => {
            state.restart_integrated_client.notify_one();
        }
        Command::FocusNextWindow => {
            if !ui.has_focused_popup() {
                ui.current_page_mut().next();
            }
        }
        Command::FocusPreviousWindow => {
            if !ui.has_focused_popup() {
                ui.current_page_mut().previous();
            }
        }
        Command::Queue => {
            ui.new_page(PageState::Queue { scroll_offset: 0 });
            client_pub.send(ClientRequest::GetCurrentUserQueue)?;
        }
        Command::CreatePlaylist => {
            ui.popup = Some(PopupState::PlaylistCreate {
                name: LineInput::default(),
                desc: LineInput::default(),
                current_field: PlaylistCreateCurrentField::Name,
            });
        }
        Command::JumpToCurrentTrackInContext => {
            let track_id = match state.player.read().currently_playing() {
                Some(rspotify::model::PlayableItem::Track(track)) => {
                    PlayableId::Track(track.id.clone().expect("all non-local tracks have ids"))
                }
                Some(rspotify::model::PlayableItem::Episode(episode)) => {
                    PlayableId::Episode(episode.id.clone())
                }
                Some(rspotify::model::PlayableItem::Unknown(_)) | None => return Ok(false),
            };

            if let PageState::Context {
                id: Some(context_id),
                ..
            } = ui.current_page()
            {
                let context_track_pos = state
                    .data
                    .read()
                    .context_tracks(context_id)
                    .and_then(|tracks| tracks.iter().position(|t| t.id.uri() == track_id.uri()));

                if let Some(p) = context_track_pos {
                    ui.current_page_mut().select(p);
                }
            }
        }
        Command::ClosePopup => {
            ui.popup = None;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
#[test]
fn paste_inserts_unicode_at_the_search_cursor_without_submitting() {
    config::init_test_config();
    let state = std::sync::Arc::new(crate::state::State::new(false, std::sync::Arc::default()));
    let (tx, rx) = flume::unbounded();
    state.ui.lock().new_page(PageState::Search {
        line_input: LineInput::default(),
        current_query: String::new(),
        state: SearchPageUIState::new(),
    });
    for key in [KeyCode::Char('a'), KeyCode::Char('😀'), KeyCode::Left] {
        handle_key_event(key.into(), &tx, &state).unwrap();
    }
    handle_paste(&mut state.ui.lock(), "👩‍💻\r\nq\t한\n\x1b");
    assert!(rx.is_empty());
    handle_key_event(KeyCode::Char('!').into(), &tx, &state).unwrap();
    handle_key_event(KeyCode::Enter.into(), &tx, &state).unwrap();
    assert!(matches!(
        rx.try_recv().unwrap(),
        ClientRequest::Search(query) if query == "a👩‍💻 q 한 !😀"
    ));
}

#[cfg(test)]
#[test]
fn paste_respects_playlist_field_focus_and_popup_precedence() {
    config::init_test_config();
    let state = std::sync::Arc::new(crate::state::State::new(false, std::sync::Arc::default()));
    let (tx, rx) = flume::unbounded();
    {
        let mut ui = state.ui.lock();
        ui.new_page(PageState::Search {
            line_input: LineInput::default(),
            current_query: String::new(),
            state: SearchPageUIState::new(),
        });
        ui.popup = Some(PopupState::DeviceList(ListState::default()));
        handle_paste(&mut ui, "q");
        ui.popup = Some(PopupState::PlaylistCreate {
            name: LineInput::default(),
            desc: LineInput::default(),
            current_field: PlaylistCreateCurrentField::Name,
        });
        handle_paste(&mut ui, "New\tMix");
    }
    handle_key_event(KeyCode::Tab.into(), &tx, &state).unwrap();
    handle_paste(&mut state.ui.lock(), "Day\rNight");
    handle_key_event(KeyCode::Enter.into(), &tx, &state).unwrap();
    assert!(matches!(
        rx.try_recv().unwrap(),
        ClientRequest::CreatePlaylist { playlist_name, desc, .. }
            if playlist_name == "New Mix" && desc == "Day Night"
    ));
    let mut ui = state.ui.lock();
    ui.current_page_mut().next();
    handle_paste(&mut ui, "q");
    assert!(
        matches!(ui.current_page(), PageState::Search { line_input, .. } if line_input.is_empty())
    );
    assert!(ui.is_running);
}

#[cfg(test)]
#[test]
fn paste_appends_to_filters_and_resets_selection() {
    let mut ui = UIState::default();
    ui.new_search_popup();
    handle_paste(&mut ui, "a");
    ui.current_page_mut().select(3);
    handle_paste(&mut ui, "b");
    assert!(matches!(&ui.popup, Some(PopupState::Search { query }) if query == "ab"));
    assert_eq!(ui.current_page_mut().selected(), Some(0));

    ui.popup = Some(PopupState::UserPlaylistList(
        PlaylistPopupAction::Browse {
            folder_id: 0,
            search_query: "mix".into(),
        },
        ListState::default().with_selected(Some(2)),
    ));
    handle_paste(&mut ui, "\0");
    assert_eq!(ui.popup.as_ref().unwrap().list_selected(), Some(2));
    handle_paste(&mut ui, " 42");
    assert!(matches!(&ui.popup, Some(PopupState::UserPlaylistList(
        PlaylistPopupAction::Browse { search_query, .. }, list
    )) if search_query == "mix 42" && list.selected() == Some(0)));
}

#[cfg(test)]
#[test]
fn mouse_seek_requires_duration_and_reports_send_failures() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    config::init_test_config();
    let state = std::sync::Arc::new(crate::state::State::new(false, std::sync::Arc::default()));
    let (tx, rx) = flume::unbounded();
    state.ui.lock().playback_progress_bar_rect = ratatui::layout::Rect::new(0, 0, 10, 1);
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse_event(click, &tx, &state).unwrap();
    assert!(rx.is_empty());
    let playback = crate::client::tests::local_playback();
    state.player.write().apply_playback(Some(playback));
    drop(rx);
    assert!(handle_mouse_event(click, &tx, &state).is_err());
}

#[cfg(test)]
#[test]
fn relative_controls_queue_without_playback_and_consume_the_key_sequence_and_count() {
    config::init_test_config();
    let state = std::sync::Arc::new(crate::state::State::new(false, std::sync::Arc::default()));
    let (tx, rx) = flume::unbounded();
    for key in ['>', '<', '+', '-'] {
        for c in ['5', key] {
            handle_key_event(KeyCode::Char(c).into(), &tx, &state).unwrap();
        }
        let ui = state.ui.lock();
        assert_eq!(ui.count_prefix, None);
        assert!(ui.input_key_sequence.keys.is_empty());
    }
    for seconds in [25, -25] {
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientRequest::Player(PlayerRequest::SeekBy(delta))
                if delta == chrono::Duration::seconds(seconds)
        ));
    }
    for offset in [5, -5] {
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientRequest::Player(PlayerRequest::ChangeVolume(value)) if value == offset
        ));
    }
}
