use super::page::handle_navigation_command;
use super::*;
use crate::{
    command::{
        construct_album_actions, construct_artist_actions, construct_playlist_actions,
        construct_show_actions,
    },
    state::{Episode, LibraryItem, MutableWindowState, Show, UIStateGuard},
};
use command::Action;
use rand::RngExt;

pub fn handle_action_for_focused_context_page(
    action: Action,
    client_pub: &flume::Sender<ClientRequest>,
    ui: &mut UIStateGuard,
    state: &SharedState,
) -> Result<bool> {
    let PageState::Context { id: Some(id), .. } = ui.current_page() else {
        return Ok(false);
    };

    let data = state.data.read();
    match data.caches.context.get(&id.uri()) {
        Some(Context::Artist {
            artist,
            top_tracks,
            albums,
            related_artists,
        }) => {
            let PageState::Context {
                state: Some(ContextPageUIState::Artist { focus, .. }),
                ..
            } = ui.current_page()
            else {
                return Ok(false);
            };

            match focus {
                ArtistFocusState::Albums => handle_action_for_selected_item(
                    action,
                    &ui.search_filtered_items(albums),
                    &data,
                    ui,
                    client_pub,
                ),
                ArtistFocusState::RelatedArtists => handle_action_for_selected_item(
                    action,
                    &ui.search_filtered_items(related_artists),
                    &data,
                    ui,
                    client_pub,
                ),
                ArtistFocusState::TopTracks => handle_action_for_selected_item(
                    action,
                    &ui.search_filtered_items(top_tracks),
                    &data,
                    ui,
                    client_pub,
                ),
                ArtistFocusState::LikedSongs => {
                    let liked = data.user_data.liked_tracks_by_artist(artist);
                    let filtered = ui.search_filtered_items(&liked);
                    handle_action_for_selected_item(action, &filtered, &data, ui, client_pub)
                }
            }
        }
        Some(
            Context::Album { tracks, .. }
            | Context::Tracks { tracks, .. }
            | Context::Playlist { tracks, .. },
        ) => handle_action_for_selected_item(
            action,
            &ui.search_filtered_items(tracks),
            &data,
            ui,
            client_pub,
        ),
        Some(Context::Show { episodes, .. }) => handle_action_for_selected_item(
            action,
            &ui.search_filtered_items(episodes),
            &data,
            ui,
            client_pub,
        ),
        None => Ok(false),
    }
}

pub fn handle_action_for_selected_item<T: Into<ActionContext> + Clone>(
    action: Action,
    items: &[&T],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    client_pub: &flume::Sender<ClientRequest>,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= items.len() {
        return Ok(false);
    }

    handle_action_in_context(action, items[id].clone().into(), client_pub, data, ui)
}

/// Handle a command for the currently focused context window
///
/// The function will need to determine the focused window then
/// assign the handling job to the window's command handler
pub fn handle_command_for_focused_context_window(
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    ui: &mut UIStateGuard,
    state: &SharedState,
) -> Result<bool> {
    let context_id = match ui.current_page() {
        PageState::Context { id, .. } => match id {
            None => return Ok(false),
            Some(id) => id,
        },
        _ => anyhow::bail!("expect a context page"),
    };

    // handle commands that require access to data's mutable state
    {
        let order = match command {
            Command::SortTrackByTitle => Some(TrackOrder::TrackName),
            Command::SortTrackByAlbum => Some(TrackOrder::Album),
            Command::SortTrackByArtists => Some(TrackOrder::Artists),
            Command::SortTrackByAddedDate => Some(TrackOrder::AddedAt),
            Command::SortTrackByDuration => Some(TrackOrder::Duration),
            _ => None,
        };

        // sort ordering commands
        if let Some(order) = order {
            let mut data = state.data.write();
            if let Some(tracks) = data.context_tracks_mut(context_id) {
                tracks.sort_by(|x, y| order.compare(x, y));
            }
            return Ok(true);
        }
        // reverse ordering command
        if command == Command::ReverseTrackOrder {
            let mut data = state.data.write();
            if let Some(tracks) = data.context_tracks_mut(context_id) {
                tracks.reverse();
            }
            return Ok(true);
        }
    }

    let data = state.data.read();

    match data.caches.context.get(&context_id.uri()) {
        Some(context) => match context {
            Context::Artist {
                artist,
                top_tracks,
                albums,
                related_artists,
            } => {
                let PageState::Context {
                    state: Some(ContextPageUIState::Artist { focus, .. }),
                    ..
                } = ui.current_page()
                else {
                    anyhow::bail!("expect an arist context page with a state")
                };

                match focus {
                    ArtistFocusState::Albums => {
                        let albums = ui.search_filtered_items(albums);
                        if config::library_shows_covers()
                            && handle_grid_navigation(command, ui, albums.len())
                        {
                            return Ok(true);
                        }
                        handle_command_for_album_list_window(
                            command, &albums, &data, ui, client_pub,
                        )
                    }
                    ArtistFocusState::RelatedArtists => {
                        let artists = ui.search_filtered_items(related_artists);
                        if config::library_shows_covers()
                            && handle_grid_navigation(command, ui, artists.len())
                        {
                            return Ok(true);
                        }
                        Ok(handle_command_for_artist_list_window(
                            command, &artists, &data, ui,
                        ))
                    }
                    ArtistFocusState::TopTracks => handle_command_for_track_table_window(
                        command, client_pub, None, top_tracks, &data, ui, state,
                    ),
                    ArtistFocusState::LikedSongs => {
                        let liked = data.user_data.liked_tracks_by_artist(artist);
                        handle_command_for_track_table_window(
                            command, client_pub, None, &liked, &data, ui, state,
                        )
                    }
                }
            }
            Context::Album { tracks, .. }
            | Context::Playlist { tracks, .. }
            | Context::Tracks { tracks, .. } => handle_command_for_track_table_window(
                command,
                client_pub,
                Some(context_id.clone()),
                tracks,
                &data,
                ui,
                state,
            ),
            Context::Show { show, episodes } => handle_command_for_episode_table_window(
                command,
                client_pub,
                &show.id,
                &ui.search_filtered_items(episodes),
                &data,
                ui,
                state,
            ),
        },
        None => Ok(false),
    }
}

/// Handle commands that may modify a playlist
struct PlaylistTrackSelection<'a> {
    visible_index: usize,
    source_index: usize,
    source_len: usize,
    track: &'a Track,
}

fn handle_playlist_modify_command(
    selection: &PlaylistTrackSelection<'_>,
    playlist_id: &PlaylistId<'static>,
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
) -> Result<bool> {
    match command {
        Command::MovePlaylistItemUp => {
            if selection.source_index > 0 {
                client_pub.send(ClientRequest::ReorderPlaylistItems {
                    playlist_id: playlist_id.clone_static(),
                    insert_index: selection.source_index - 1,
                    range_start: selection.source_index,
                    range_length: None,
                    snapshot_id: None,
                })?;
                if !matches!(ui.popup, Some(PopupState::Search { .. })) {
                    ui.current_page_mut().select(selection.visible_index - 1);
                }
            }
            return Ok(true);
        }
        Command::MovePlaylistItemDown => {
            if selection.source_index + 1 < selection.source_len {
                client_pub.send(ClientRequest::ReorderPlaylistItems {
                    playlist_id: playlist_id.clone_static(),
                    insert_index: selection.source_index + 1,
                    range_start: selection.source_index,
                    range_length: None,
                    snapshot_id: None,
                })?;
                if !matches!(ui.popup, Some(PopupState::Search { .. })) {
                    ui.current_page_mut().select(selection.visible_index + 1);
                }
            }
            return Ok(true);
        }
        Command::ShowActionsOnSelectedItem => {
            let mut actions = command::construct_track_actions(selection.track, data);
            actions.push(Action::DeleteFromPlaylist);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Track(selection.track.clone(), actions)),
                ListState::default(),
            ));
            return Ok(true);
        }
        _ => {}
    }

    Ok(false)
}

fn handle_command_for_track_table_window(
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    context_id: Option<ContextId>,
    tracks: &[Track],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    state: &SharedState,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    let filtered_tracks = ui.search_filtered_items(tracks);
    if id >= filtered_tracks.len() {
        return Ok(false);
    }
    let selected_track = filtered_tracks[id];
    let source_index = tracks
        .iter()
        .position(|track| std::ptr::eq(track, selected_track))
        .expect("filtered track should reference the source list");

    if let Some(ContextId::Playlist(ref playlist_id)) = context_id {
        let modifiable =
            data.user_data.modifiable_playlist_items(None).iter().any(
                |item| matches!(item, PlaylistFolderItem::Playlist(p) if p.id.eq(playlist_id)),
            );
        if modifiable
            && handle_playlist_modify_command(
                &PlaylistTrackSelection {
                    visible_index: id,
                    source_index,
                    source_len: tracks.len(),
                    track: selected_track,
                },
                playlist_id,
                command,
                client_pub,
                data,
                ui,
            )?
        {
            return Ok(true);
        }
    }

    let count = ui.count_prefix;
    if handle_navigation_command(
        command,
        ui.current_page_mut(),
        id,
        filtered_tracks.len(),
        count,
    ) {
        return Ok(true);
    }

    match command {
        Command::PlayRandom | Command::ChooseSelected => {
            let uri = if command == Command::PlayRandom {
                tracks[rand::rng().random_range(0..tracks.len())].id.uri()
            } else {
                selected_track.id.uri()
            };

            // Update currently_playing_tracks_id based on the context
            match context_id {
                Some(ContextId::Tracks(ref tracks_id)) => {
                    state.player.write().currently_playing_tracks_id = Some(tracks_id.clone());
                }
                _ => {
                    state.player.write().currently_playing_tracks_id = None;
                }
            }

            let base_playback = match context_id {
                None | Some(ContextId::Tracks(_)) => {
                    Playback::URIs(tracks.iter().map(|t| t.id.clone().into()).collect(), None)
                }
                Some(ContextId::Show(_)) => unreachable!(
                    "show context should be handled by handle_command_for_episode_table_window"
                ),
                Some(context_id) => Playback::Context(context_id, None),
            };

            client_pub.send(ClientRequest::Player(PlayerRequest::StartPlayback(
                base_playback
                    .uri_offset(uri, config::get_config().app_config.tracks_playback_limit),
                None,
            )))?;
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = command::construct_track_actions(selected_track, data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Track(selected_track.clone(), actions)),
                ListState::default(),
            ));
        }
        Command::AddSelectedItemToQueue => {
            client_pub.send(ClientRequest::AddPlayableToQueue(
                selected_track.id.clone().into(),
            ))?;
        }
        Command::JumpToHighlightTrackInContext => {
            ui.popup = None;

            // Move selection and change the offset so selection is at the top
            ui.current_page_mut().select(source_index);
            match ui.current_page_mut().focus_window_state_mut().unwrap() {
                MutableWindowState::Table(table) => *table.offset_mut() = source_index,
                _ => unreachable!("playlist context should be a table"),
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub fn handle_command_for_track_list_window(
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    tracks: &[&Track],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    state: &SharedState,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= tracks.len() {
        return Ok(false);
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, tracks.len(), count) {
        return Ok(true);
    }
    match command {
        Command::ChooseSelected => {
            // for a track list, `ChooseSelected` on a track
            // will start a `URIs` playback containing only that track.
            // This is different from the track table, which handles
            // `ChooseSelected` by starting a `URIs` playback
            // containing all the tracks in the table.

            // Track lists are used for search results, so clear the Tracks context
            state.player.write().currently_playing_tracks_id = None;

            client_pub.send(ClientRequest::Player(PlayerRequest::StartPlayback(
                Playback::URIs(vec![tracks[id].id.clone().into()], None),
                None,
            )))?;
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = command::construct_track_actions(tracks[id], data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Track(tracks[id].clone(), actions)),
                ListState::default(),
            ));
        }
        Command::AddSelectedItemToQueue => {
            client_pub.send(ClientRequest::AddPlayableToQueue(
                tracks[id].id.clone().into(),
            ))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub fn handle_command_for_artist_list_window(
    command: Command,
    artists: &[&Artist],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
) -> bool {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= artists.len() {
        return false;
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, artists.len(), count) {
        return true;
    }
    match command {
        Command::ChooseSelected => {
            let context_id = ContextId::Artist(artists[id].id.clone());
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(context_id),
                state: None,
            });
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = construct_artist_actions(artists[id], data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Artist(artists[id].clone(), actions)),
                ListState::default(),
            ));
        }
        _ => return false,
    }
    true
}

pub fn handle_command_for_album_list_window(
    command: Command,
    albums: &[&Album],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    client_pub: &flume::Sender<ClientRequest>,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= albums.len() {
        return Ok(false);
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, albums.len(), count) {
        return Ok(true);
    }
    match command {
        Command::ChooseSelected => {
            let context_id = ContextId::Album(albums[id].id.clone());
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(context_id),
                state: None,
            });
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = construct_album_actions(albums[id], data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Album(albums[id].clone(), actions)),
                ListState::default(),
            ));
        }
        Command::AddSelectedItemToQueue => {
            client_pub.send(ClientRequest::AddAlbumToQueue(albums[id].id.clone()))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub fn handle_command_for_playlist_list_window(
    command: Command,
    playlists: &[&PlaylistFolderItem],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
) -> bool {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= playlists.len() {
        return false;
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, playlists.len(), count) {
        return true;
    }
    match command {
        Command::ChooseSelected => {
            let playlist = playlists[id];
            match playlist {
                PlaylistFolderItem::Folder(f) => {
                    // currently folders are only supported in the library page
                    match ui.current_page_mut() {
                        PageState::Library { state } => {
                            state.playlist_list.select(Some(0));
                            state.focus = LibraryFocusState::Playlists;
                            state.playlist_folder_id = f.target_id;
                        }
                        _ => return false,
                    }
                }
                PlaylistFolderItem::Playlist(p) => {
                    let context_id = ContextId::Playlist(p.id.clone());
                    ui.new_page(PageState::Context {
                        id: None,
                        context_page_type: ContextPageType::Browsing(context_id),
                        state: None,
                    });
                }
            }
        }
        Command::ShowActionsOnSelectedItem => {
            if let PlaylistFolderItem::Playlist(p) = playlists[id] {
                let actions = construct_playlist_actions(p, data);
                ui.popup = Some(PopupState::ActionList(
                    Box::new(ActionListItem::Playlist(p.clone(), actions)),
                    ListState::default(),
                ));
            }
        }
        _ => return false,
    }
    true
}

/// Move the selection of a grid with `len` items: up and down by a whole row, left and right by
/// one item. Returns whether `command` was a grid move.
pub fn handle_grid_navigation(command: Command, ui: &mut UIStateGuard, len: usize) -> bool {
    let Some(id) = ui.current_page_mut().selected().filter(|id| *id < len) else {
        return false;
    };
    let count = ui.count_prefix.unwrap_or(1);
    let Some(target) = grid_move_target(command, id, len - 1, ui.grid_columns, count) else {
        return false;
    };
    ui.current_page_mut().select(target);
    true
}

/// Where a grid move from item `id` lands, in a grid of `columns` items per row whose last item
/// is `last`. A move past the first or last row stops in that row.
fn grid_move_target(
    command: Command,
    id: usize,
    last: usize,
    columns: usize,
    count: usize,
) -> Option<usize> {
    let (row, last_row) = (id / columns, last / columns);
    Some(match command {
        Command::SelectNextOrScrollDown => {
            std::cmp::min(id + count.min(last_row - row) * columns, last)
        }
        Command::SelectPreviousOrScrollUp => id - count.min(row) * columns,
        Command::SelectRight => std::cmp::min(id + count, last),
        Command::SelectLeft => id.saturating_sub(count),
        _ => return None,
    })
}

/// Handle a command for the Library page's `Grid` and `CoverList` views.
pub fn handle_command_for_library_grid(
    command: Command,
    items: &[&LibraryItem],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    client_pub: &flume::Sender<ClientRequest>,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= items.len() {
        return Ok(false);
    }
    if handle_grid_navigation(command, ui, items.len()) {
        return Ok(true);
    }
    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, items.len(), count) {
        return Ok(true);
    }

    match (command, *items[id]) {
        (Command::ChooseSelected, LibraryItem::Playlist(PlaylistFolderItem::Folder(f))) => {
            if let PageState::Library { state } = ui.current_page_mut() {
                state.grid.select(Some(0));
                state.playlist_folder_id = f.target_id;
            }
        }
        (Command::ChooseSelected, item) => {
            let Some(context_id) = item.context_id() else {
                return Ok(false);
            };
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(context_id),
                state: None,
            });
        }
        (
            Command::ShowActionsOnSelectedItem,
            LibraryItem::Playlist(PlaylistFolderItem::Playlist(p)),
        ) => {
            let actions = construct_playlist_actions(p, data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Playlist(p.clone(), actions)),
                ListState::default(),
            ));
        }
        (Command::ShowActionsOnSelectedItem, LibraryItem::Album(a)) => {
            let actions = construct_album_actions(a, data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Album(a.clone(), actions)),
                ListState::default(),
            ));
        }
        (Command::ShowActionsOnSelectedItem, LibraryItem::Artist(a)) => {
            let actions = construct_artist_actions(a, data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Artist(a.clone(), actions)),
                ListState::default(),
            ));
        }
        (Command::AddSelectedItemToQueue, LibraryItem::Album(a)) => {
            client_pub.send(ClientRequest::AddAlbumToQueue(a.id.clone()))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub fn handle_command_for_show_list_window(
    command: Command,
    shows: &[&Show],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
) -> bool {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= shows.len() {
        return false;
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, shows.len(), count) {
        return true;
    }
    match command {
        Command::ChooseSelected => {
            let context_id = ContextId::Show(shows[id].id.clone());
            ui.new_page(PageState::Context {
                id: None,
                context_page_type: ContextPageType::Browsing(context_id),
                state: None,
            });
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = construct_show_actions(shows[id], data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Show(shows[id].clone(), actions)),
                ListState::default(),
            ));
        }
        _ => return false,
    }
    true
}

pub fn handle_command_for_episode_list_window(
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    episodes: &[&Episode],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    state: &SharedState,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= episodes.len() {
        return Ok(false);
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, episodes.len(), count) {
        return Ok(true);
    }
    match command {
        Command::ChooseSelected => {
            // Episodes don't have a Tracks context, so clear it
            state.player.write().currently_playing_tracks_id = None;

            client_pub.send(ClientRequest::Player(PlayerRequest::StartPlayback(
                Playback::URIs(vec![episodes[id].id.clone().into()], None),
                None,
            )))?;
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = command::construct_episode_actions(episodes[id], data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Episode(episodes[id].clone(), actions)),
                ListState::default(),
            ));
        }
        Command::AddSelectedItemToQueue => {
            client_pub.send(ClientRequest::AddPlayableToQueue(
                episodes[id].id.clone().into(),
            ))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn handle_command_for_episode_table_window(
    command: Command,
    client_pub: &flume::Sender<ClientRequest>,
    show_id: &ShowId,
    episodes: &[&Episode],
    data: &DataReadGuard,
    ui: &mut UIStateGuard,
    state: &SharedState,
) -> Result<bool> {
    let id = ui.current_page_mut().selected().unwrap_or_default();
    if id >= episodes.len() {
        return Ok(false);
    }

    let count = ui.count_prefix;
    if handle_navigation_command(command, ui.current_page_mut(), id, episodes.len(), count) {
        return Ok(true);
    }
    match command {
        Command::ChooseSelected => {
            let uri = episodes[id].id.uri();

            // Show context doesn't have a Tracks context, so clear it
            state.player.write().currently_playing_tracks_id = None;

            client_pub.send(ClientRequest::Player(PlayerRequest::StartPlayback(
                Playback::Context(
                    ContextId::Show(show_id.clone_static()),
                    Some(rspotify::model::Offset::Uri(uri)),
                ),
                None,
            )))?;
        }
        Command::ShowActionsOnSelectedItem => {
            let actions = command::construct_episode_actions(episodes[id], data);
            ui.popup = Some(PopupState::ActionList(
                Box::new(ActionListItem::Episode(episodes[id].clone(), actions)),
                ListState::default(),
            ));
        }
        Command::AddSelectedItemToQueue => {
            client_pub.send(ClientRequest::AddPlayableToQueue(
                episodes[id].id.clone().into(),
            ))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_moves_stop_at_the_first_and_last_row() {
        // 14 items, 6 per row: rows 0..=5, 6..=11 and 12..=13
        let target = |command, id, count| grid_move_target(command, id, 13, 6, count);
        let (down, up) = (
            Command::SelectNextOrScrollDown,
            Command::SelectPreviousOrScrollUp,
        );

        assert_eq!(target(down, 2, 1), Some(8));
        assert_eq!(target(down, 10, 1), Some(13), "no item below: last item");
        assert_eq!(target(down, 12, 1), Some(12), "already in the last row");
        assert_eq!(target(down, 0, 9), Some(12));
        assert_eq!(target(up, 8, 1), Some(2));
        assert_eq!(target(up, 2, 1), Some(2), "already in the first row");
        assert_eq!(target(up, 13, 9), Some(1));
        assert_eq!(target(Command::SelectRight, 12, 5), Some(13));
        assert_eq!(target(Command::SelectLeft, 1, 5), Some(0));
        assert_eq!(target(Command::ChooseSelected, 1, 1), None);
    }
}
