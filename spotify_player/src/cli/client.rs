use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::{create_dir_all, remove_dir_all},
    io::Write,
    net::SocketAddr,
};

use anyhow::{Context as _, Result};
use rand::seq::SliceRandom;
use tokio::net::UdpSocket;
use tracing::Instrument;

use crate::{
    cli::Request,
    client::{AppClient, ClientRequest, PlayerRequest},
    config::{self, get_cache_folder_path},
    state::{
        AlbumId, ArtistId, Context, ContextId, Id, PlayableId, Playback, PlaybackMetadata,
        PlaylistId, SharedState, TrackId,
    },
};
use rspotify::{
    model::LibraryId,
    prelude::{BaseClient, OAuthClient},
};

use super::{
    Command, Deserialize, EditAction, GetRequest, IdOrName, ItemId, ItemType, Key, PlaylistCommand,
    Response, Serialize, MAX_REQUEST_SIZE,
};

type RunningApp<'a> = (&'a SharedState, &'a flume::Sender<ClientRequest>);

pub async fn start_socket(
    client: &AppClient,
    app: Option<RunningApp<'_>>,
    socket: Option<tokio::net::UdpSocket>,
) {
    let socket = if let Some(s) = socket {
        s
    } else {
        let configs = config::get_config();
        let port = configs.app_config.client_port;
        tracing::info!("Starting a client socket at 127.0.0.1:{port}");

        match tokio::net::UdpSocket::bind(("127.0.0.1", port)).await {
            Ok(socket) => socket,
            Err(err) => {
                tracing::warn!(
                    "Failed to create a client socket for handling CLI commands: {err:#}"
                );
                return;
            }
        }
    };

    let mut buf = [0; MAX_REQUEST_SIZE];

    loop {
        match socket.recv_from(&mut buf).await {
            Err(err) => tracing::warn!("Failed to receive from the socket: {err:#}"),
            Ok((n_bytes, dest_addr)) => {
                if n_bytes == 0 {
                    // received a connection request from the destination address
                    socket.send_to(&[], dest_addr).await.unwrap_or_default();
                    continue;
                }

                let req_buf = &buf[0..n_bytes];
                let request: Request = match serde_json::from_slice(req_buf) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::error!("Cannot deserialize the socket request: {err:#}");
                        continue;
                    }
                };

                let span = tracing::info_span!("socket_request", request = ?request, dest_addr = ?dest_addr);

                async {
                    let response = match handle_socket_request(client, app, request).await {
                        Err(err) => {
                            tracing::error!("Failed to handle socket request: {err:#}");
                            let msg = format!("Bad request: {err:#}");
                            Response::Err(msg.into_bytes())
                        }
                        Ok(data) => Response::Ok(data),
                    };
                    send_response(response, &socket, dest_addr)
                        .await
                        .unwrap_or_default();

                    tracing::info!("Successfully handled the socket request.",);
                }
                .instrument(span)
                .await;
            }
        }
    }
}

async fn send_response(
    response: Response,
    socket: &UdpSocket,
    dest_addr: SocketAddr,
) -> Result<()> {
    let data = serde_json::to_vec(&response)?;

    // as the result data can be large and may not be sent in a single UDP datagram,
    // split it into smaller chunks
    for chunk in data.chunks(4096) {
        socket.send_to(chunk, dest_addr).await?;
    }
    // send an empty buffer to indicate end of chunk
    socket.send_to(&[], dest_addr).await?;
    Ok(())
}

async fn current_playback(
    client: &AppClient,
    state: Option<&SharedState>,
) -> Result<Option<rspotify::model::CurrentPlaybackContext>> {
    // get current playback from the application's state, if exists, or by making an API request
    match state {
        Some(state) => Ok(state.player.read().current_playback()),
        None => client
            .current_playback2()
            .await
            .context("get current playback"),
    }
}

async fn handle_socket_request(
    client: &AppClient,
    app: Option<RunningApp<'_>>,
    request: super::Request,
) -> Result<Vec<u8>> {
    let state = app.map(|(state, _)| state);
    match request {
        Request::Get(GetRequest::Key(key)) => handle_get_key_request(client, state, key).await,
        Request::Get(GetRequest::Item(item_type, id_or_name)) => {
            handle_get_item_request(client, item_type, id_or_name).await
        }
        Request::Playback(command) => {
            handle_playback_request(client, app, command).await?;
            Ok(Vec::new())
        }
        Request::Connect(data) => {
            let id = match data {
                IdOrName::Id(id) => id,
                IdOrName::Name(name) => {
                    let devices = client.available_devices().await?;
                    match devices
                        .into_iter()
                        .find(|d| d.name == name)
                        .and_then(|d| d.id)
                    {
                        Some(id) => id,
                        None => {
                            anyhow::bail!("No device with name={name} found");
                        }
                    }
                }
            };

            if let Some((_, tx)) = app {
                let (reply, result) = flume::bounded(1);
                tx.send(ClientRequest::Connect {
                    device_id: id,
                    reply,
                })?;
                result
                    .recv_async()
                    .await
                    .context("waiting for device transfer")??;
            } else {
                client.transfer_playback(&id, None).await?;
            }
            Ok(Vec::new())
        }
        Request::Like { unlike } => {
            let playback = current_playback(client, state).await?;

            // get currently playing track from the playback
            let track = match playback {
                None => None,
                Some(ref playback) => match playback.item {
                    Some(rspotify::model::PlayableItem::Track(ref track)) => Some(track),
                    _ => None,
                },
            };

            if let Some(id) = track.and_then(|t| t.id.clone()) {
                if unlike {
                    client.library_remove([LibraryId::Track(id)]).await?;
                } else {
                    client.library_add([LibraryId::Track(id)]).await?;
                }
            }

            Ok(Vec::new())
        }
        Request::Playlist(command) => {
            let resp = handle_playlist_request(client, command).await?;
            Ok(resp.into_bytes())
        }
        Request::Search { query } => {
            let resp = handle_search_request(client, query).await?;
            Ok(resp)
        }
        Request::Lyrics { id_or_name } => handle_lyrics_request(client, state, id_or_name).await,
    }
}

async fn handle_get_key_request(
    client: &AppClient,
    state: Option<&SharedState>,
    key: Key,
) -> Result<Vec<u8>> {
    Ok(match key {
        Key::Playback => {
            let playback = current_playback(client, state).await?;
            serde_json::to_vec(&playback)?
        }
        Key::Devices => {
            let devices = client.available_devices().await?;
            serde_json::to_vec(&devices)?
        }
        Key::UserPlaylists => {
            let playlists = client.current_user_playlists().await?;
            serde_json::to_vec(&playlists)?
        }
        Key::UserLikedTracks => {
            let tracks = client.current_user_saved_tracks().await?;
            serde_json::to_vec(&tracks)?
        }
        Key::UserTopTracks => {
            let tracks = client.current_user_top_tracks().await?;
            serde_json::to_vec(&tracks)?
        }
        Key::UserSavedAlbums => {
            let albums = client.current_user_saved_albums().await?;
            serde_json::to_vec(&albums)?
        }
        Key::UserFollowedArtists => {
            let artists = client.current_user_followed_artists().await?;
            serde_json::to_vec(&artists)?
        }
        Key::Queue => {
            let queue = client.current_user_queue().await?;
            serde_json::to_vec(&queue)?
        }
    })
}

/// Get a Spotify item's ID from its `IdOrName` representation
async fn get_spotify_id(client: &AppClient, typ: ItemType, id_or_name: IdOrName) -> Result<ItemId> {
    // For `IdOrName::Name`, we search for the first item matching the name and return its Spotify id.
    // The item's id is then used to retrieve the item's data.

    let sid = match typ {
        ItemType::Playlist => match id_or_name {
            IdOrName::Id(id) => ItemId::Playlist(PlaylistId::from_id(id)?),
            IdOrName::Name(name) => {
                let results = client
                    .search_specific_type(&name, rspotify::model::SearchType::Playlist)
                    .await?;

                match results {
                    rspotify::model::SearchResult::Playlists(page) => {
                        if page.items.is_empty() {
                            anyhow::bail!("Cannot find playlist with name='{name}'");
                        }
                        ItemId::Playlist(page.items[0].id.clone())
                    }
                    _ => unreachable!(),
                }
            }
        },
        ItemType::Album => match id_or_name {
            IdOrName::Id(id) => ItemId::Album(AlbumId::from_id(id)?),
            IdOrName::Name(name) => {
                let results = client
                    .search_specific_type(&name, rspotify::model::SearchType::Album)
                    .await?;

                match results {
                    rspotify::model::SearchResult::Albums(page) => {
                        if !page.items.is_empty() && page.items[0].id.is_some() {
                            ItemId::Album(page.items[0].id.clone().unwrap())
                        } else {
                            anyhow::bail!("Cannot find album with name='{name}'");
                        }
                    }
                    _ => unreachable!(),
                }
            }
        },
        ItemType::Artist => match id_or_name {
            IdOrName::Id(id) => ItemId::Artist(ArtistId::from_id(id)?),
            IdOrName::Name(name) => {
                let results = client
                    .search_specific_type(&name, rspotify::model::SearchType::Artist)
                    .await?;

                match results {
                    rspotify::model::SearchResult::Artists(page) => {
                        if page.items.is_empty() {
                            anyhow::bail!("Cannot find artist with name='{name}'");
                        }
                        ItemId::Artist(page.items[0].id.clone())
                    }
                    _ => unreachable!(),
                }
            }
        },
        ItemType::Track => match id_or_name {
            IdOrName::Id(id) => ItemId::Track(TrackId::from_id(id)?),
            IdOrName::Name(name) => {
                let results = client
                    .search_specific_type(&name, rspotify::model::SearchType::Track)
                    .await?;

                match results {
                    rspotify::model::SearchResult::Tracks(page) => {
                        if !page.items.is_empty() && page.items[0].id.is_some() {
                            ItemId::Track(page.items[0].id.clone().unwrap())
                        } else {
                            anyhow::bail!("Cannot find track with name='{name}'");
                        }
                    }
                    _ => unreachable!(),
                }
            }
        },
    };

    Ok(sid)
}

async fn handle_get_item_request(
    client: &AppClient,
    item_type: ItemType,
    id_or_name: IdOrName,
) -> Result<Vec<u8>> {
    let sid = get_spotify_id(client, item_type, id_or_name).await?;
    Ok(match sid {
        ItemId::Playlist(id) => serde_json::to_vec(&client.playlist_context(id).await?)?,
        ItemId::Album(id) => serde_json::to_vec(&client.album_context(id).await?)?,
        ItemId::Artist(id) => serde_json::to_vec(&client.artist_context(id).await?)?,
        ItemId::Track(id) => serde_json::to_vec(&client.track(id).await?)?,
    })
}

async fn handle_search_request(client: &AppClient, query: String) -> Result<Vec<u8>> {
    let search_result = client.search(&query).await?;

    Ok(serde_json::to_vec(&search_result)?)
}

async fn handle_playback_request(
    client: &AppClient,
    app: Option<RunningApp<'_>>,
    command: Command,
) -> Result<()> {
    let action = match command {
        Command::StartRadio(item_type, id_or_name) => {
            let sid = get_spotify_id(client, item_type, id_or_name).await?;
            let tracks = client.radio_tracks(sid.uri()).await?;

            PlayerRequest::StartPlayback(
                Playback::URIs(tracks.into_iter().map(|t| t.id.into()).collect(), None),
                None,
            )
        }
        Command::StartLikedTracks { limit, random } => {
            // get a list of liked tracks' ids
            let mut ids: Vec<PlayableId> = if let Some((state, _)) = app {
                state
                    .data
                    .read()
                    .user_data
                    .saved_tracks
                    .values()
                    .map(|t| t.id.clone().into())
                    .collect()
            } else {
                client
                    .current_user_saved_tracks()
                    .await?
                    .into_iter()
                    .map(|t| t.id.into())
                    .collect()
            };

            if random {
                let mut rng = rand::rng();
                ids.shuffle(&mut rng);
            }

            ids.truncate(limit);

            PlayerRequest::StartPlayback(Playback::URIs(ids, None), None)
        }
        Command::StartContext {
            context_type,
            id_or_name,
            shuffle,
        } => {
            let sid = get_spotify_id(client, context_type.into(), id_or_name).await?;
            let context_id = match sid {
                ItemId::Playlist(id) => ContextId::Playlist(id),
                ItemId::Album(id) => ContextId::Album(id),
                ItemId::Artist(id) => ContextId::Artist(id),
                ItemId::Track(_) => unreachable!(),
            };

            PlayerRequest::StartPlayback(Playback::Context(context_id, None), Some(shuffle))
        }
        Command::StartTrack(id_or_name) => {
            let ItemId::Track(id) = get_spotify_id(client, ItemType::Track, id_or_name).await?
            else {
                anyhow::bail!("Unable to get track id")
            };

            let track = client.track(id).await?;
            PlayerRequest::StartPlayback(Playback::URIs(vec![track.id.into()], None), None)
        }
        Command::PlayPause => PlayerRequest::ResumePause,
        Command::Play => PlayerRequest::Resume,
        Command::Pause => PlayerRequest::Pause,
        Command::Next => PlayerRequest::NextTrack,
        Command::Previous => PlayerRequest::PreviousTrack,
        Command::Shuffle => PlayerRequest::Shuffle,
        Command::Repeat => PlayerRequest::Repeat,
        Command::Volume { percent, is_offset } => {
            if let Some((state, _)) = app {
                state
                    .player
                    .read()
                    .playback
                    .as_ref()
                    .and_then(|p| p.device.volume_percent)
                    .context("playback has no volume")?;
            }
            if is_offset {
                PlayerRequest::ChangeVolume(i32::from(percent))
            } else {
                PlayerRequest::Volume(percent.try_into()?)
            }
        }
        Command::Seek(offset) => {
            let delta =
                chrono::Duration::try_milliseconds(offset).context("invalid seek offset")?;
            if let Some((state, _)) = app {
                state
                    .player
                    .read()
                    .playback_progress()
                    .context("playback has no progress")?;
            }
            PlayerRequest::SeekBy(delta)
        }
    };

    if let Some((_, tx)) = app {
        tx.send(ClientRequest::Player(action))?;
    } else {
        let playback = client.current_playback2().await?;
        let metadata = playback.as_ref().map(PlaybackMetadata::from_playback);
        client
            .handle_player_request(action, metadata.as_ref())
            .await?;
    }
    Ok(())
}

async fn handle_playlist_request(client: &AppClient, command: PlaylistCommand) -> Result<String> {
    let uid = client.current_user().await?.id;

    match command {
        PlaylistCommand::New {
            name,
            public,
            collab,
            description,
        } => {
            let resp = client
                .user_playlist_create(
                    uid,
                    name.as_str(),
                    Some(public),
                    Some(collab),
                    Some(description.as_str()),
                )
                .await?;
            Ok(format!(
                "Playlist '{}' with id '{}' was created.",
                resp.name, resp.id
            ))
        }
        PlaylistCommand::Delete { id } => {
            let following = client
                .is_in_library(LibraryId::Playlist(id.as_ref()))
                .await
                .with_context(|| format!("Could not find playlist '{}'", id.id()))?;

            // Won't delete if not following
            if following {
                client
                    .library_remove([LibraryId::Playlist(id.clone())])
                    .await?;
                Ok(format!("Playlist '{id}' was deleted/unfollowed"))
            } else {
                Ok(format!(
                    "Playlist '{id}' was not followed by the user, nothing to be done.",
                ))
            }
        }
        PlaylistCommand::List => {
            let resp = client.current_user_playlists().await?;

            let mut out = String::new();
            for pl in resp {
                writeln!(out, "{}: {}", pl.id.id(), pl.name).unwrap();
            }
            out = out.trim().to_string();

            Ok(out)
        }
        PlaylistCommand::Import {
            from: import_from,
            to: import_to,
            delete,
        } => playlist_import(client, import_from, import_to, delete).await,
        PlaylistCommand::Fork { id } => {
            let from = client
                .playlist(id.clone(), None, None)
                .await
                .context(format!("Cannot import from {}.", id.id()))?;
            let from_desc = from.description.unwrap_or_default();

            let to = client
                .user_playlist_create(
                    uid,
                    &from.name,
                    from.public,
                    Some(from.collaborative),
                    Some(from_desc.as_str()),
                )
                .await?;

            let mut result = format!(
                "Forked {}.\nNew playlist: {}:{}\n",
                id.id(),
                to.id.id(),
                to.name
            );

            result += &playlist_import(client, id, to.id, false).await?;

            Ok(result)
        }
        PlaylistCommand::Sync { id, delete } => {
            // Get import dir/file
            let imports_dir = get_cache_folder_path()?.join("imports");

            let mut result = String::new();

            // Iterate through the playlist `imports` folder in the cache folder to
            // get all playlists' import data represented as subdirectories with `import_to` name.
            // Inside each `import_to` subdirectory, an import `import_from -> import_to`
            // data is represented as a file with `import_from` name.
            for dir in imports_dir.read_dir()? {
                let to_dir = dir?.path();
                let to_id = PlaylistId::from_id(to_dir.file_name().unwrap().to_str().unwrap())?;

                // If a playlist id is specified, only consider sync imports of that playlist
                if let Some(id) = &id {
                    if to_id != *id {
                        continue;
                    }
                }

                let pl_follow = client
                    .is_in_library(LibraryId::Playlist(to_id.as_ref()))
                    .await?;

                if pl_follow {
                    for i in to_dir.read_dir()? {
                        let from_id =
                            PlaylistId::from_id(i?.file_name().to_str().unwrap().to_owned())?;
                        result +=
                            &playlist_import(client, from_id, to_id.clone_static(), delete).await?;
                        result += "\n";
                    }
                } else {
                    remove_dir_all(&to_dir)?;
                    writeln!(result, "Not following playlist '{}'. Deleted its import data in the cache folder...", to_id.id()).unwrap();
                }
            }

            Ok(result)
        }
        PlaylistCommand::Edit {
            playlist_id_or_name,
            action,
            track_id,
            track_name,
            album_id,
            album_name,
        } => {
            let playlist_id = match playlist_id_or_name {
                IdOrName::Id(id) => PlaylistId::from_id(id)?,
                // only user's playlists: global search returns foreign, non-editable ones
                IdOrName::Name(name) => client
                    .current_user_playlists()
                    .await?
                    .into_iter()
                    .find(|playlist| playlist.name == name)
                    .map(|playlist| playlist.id)
                    .with_context(|| format!("Cannot find user playlist with name='{name}'"))?,
            };

            match action {
                EditAction::Add => {
                    if track_id.is_some() || track_name.is_some() {
                        let track_id = if let Some(track_id) = track_id {
                            track_id
                        } else if let Some(track_name) = track_name {
                            match get_spotify_id(
                                client,
                                ItemType::Track,
                                IdOrName::Name(track_name),
                            )
                            .await?
                            {
                                ItemId::Track(id) => id,
                                _ => unreachable!(),
                            }
                        } else {
                            unreachable!()
                        };

                        client
                            .playlist_add_items(
                                playlist_id.clone(),
                                [rspotify::model::PlayableId::Track(track_id.as_ref())],
                                None,
                            )
                            .await?;
                        Ok(format!(
                            "Track '{}' added to playlist '{}'",
                            track_id.id(),
                            playlist_id.id()
                        ))
                    } else if album_id.is_some() || album_name.is_some() {
                        let album_id = if let Some(album_id) = album_id {
                            album_id
                        } else if let Some(album_name) = album_name {
                            match get_spotify_id(
                                client,
                                ItemType::Album,
                                IdOrName::Name(album_name),
                            )
                            .await?
                            {
                                ItemId::Album(id) => id,
                                _ => unreachable!(),
                            }
                        } else {
                            unreachable!()
                        };

                        let album = client.album(album_id, None).await?;
                        let track_ids: Vec<rspotify::model::PlayableId> = album
                            .tracks
                            .items
                            .into_iter()
                            .filter_map(|t| t.id.map(rspotify::model::PlayableId::Track))
                            .collect();
                        let track_count = track_ids.len();

                        if !track_ids.is_empty() {
                            client
                                .playlist_add_items(playlist_id.clone(), track_ids, None)
                                .await?;
                        }

                        Ok(format!(
                            "Album '{}' ({} tracks) added to playlist '{}'",
                            album.name,
                            track_count,
                            playlist_id.id()
                        ))
                    } else {
                        anyhow::bail!(
                            "track_id, track_name, album_id or album_name must be provided"
                        )
                    }
                }
                EditAction::Delete => {
                    if track_id.is_some() || track_name.is_some() {
                        let track_id = if let Some(track_id) = track_id {
                            track_id
                        } else if let Some(track_name) = track_name {
                            match get_spotify_id(
                                client,
                                ItemType::Track,
                                IdOrName::Name(track_name),
                            )
                            .await?
                            {
                                ItemId::Track(id) => id,
                                _ => unreachable!(),
                            }
                        } else {
                            unreachable!()
                        };

                        client
                            .playlist_remove_all_occurrences_of_items(
                                playlist_id.clone(),
                                [rspotify::model::PlayableId::Track(track_id.as_ref())],
                                None,
                            )
                            .await?;
                        Ok(format!(
                            "Track '{}' removed from playlist '{}'",
                            track_id.id(),
                            playlist_id.id()
                        ))
                    } else if album_id.is_some() || album_name.is_some() {
                        let album_id = if let Some(album_id) = album_id {
                            album_id
                        } else if let Some(album_name) = album_name {
                            match get_spotify_id(
                                client,
                                ItemType::Album,
                                IdOrName::Name(album_name),
                            )
                            .await?
                            {
                                ItemId::Album(id) => id,
                                _ => unreachable!(),
                            }
                        } else {
                            unreachable!()
                        };

                        let album = client.album(album_id, None).await?;
                        let track_ids: Vec<rspotify::model::PlayableId> = album
                            .tracks
                            .items
                            .into_iter()
                            .filter_map(|t| t.id.map(rspotify::model::PlayableId::Track))
                            .collect();
                        let track_count = track_ids.len();

                        if !track_ids.is_empty() {
                            client
                                .playlist_remove_all_occurrences_of_items(
                                    playlist_id.clone(),
                                    track_ids,
                                    None,
                                )
                                .await?;
                        }

                        Ok(format!(
                            "Album '{}' ({} tracks) removed from playlist '{}'",
                            album.name,
                            track_count,
                            playlist_id.id()
                        ))
                    } else {
                        anyhow::bail!(
                            "track_id, track_name, album_id or album_name must be provided"
                        )
                    }
                }
            }
        }
    }
}

const TRACK_BUFFER_CAP: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
struct TrackData {
    id: TrackId<'static>,
    name: String,
}

/// Returns the unique tracks of `from` that are not in `to`, in the order of `from`.
fn missing_tracks<'a>(from: &'a [TrackData], to: &HashSet<TrackData>) -> Vec<&'a TrackData> {
    let mut seen = HashSet::new();
    from.iter()
        .filter(|t| !to.contains(t) && seen.insert(*t))
        .collect()
}

/// Imports a playlist into another playlist.
///
/// All tracks from the `import_from` playlist are added to the `import_to` playlist if they are not in there already.
///
/// The state of `import_from` playlist is stored into a cache file to add/delete the differed tracks between
/// subsequent imports of the same two playlists.
async fn playlist_import(
    client: &AppClient,
    import_from: PlaylistId<'static>,
    import_to: PlaylistId<'static>,
    delete: bool,
) -> Result<String> {
    // Get playlists' info
    let (from_tracks, from_name) = match client.playlist_context(import_from.clone()).await? {
        Context::Playlist { tracks, playlist } => (
            tracks.into_iter().map(|t| TrackData {
                id: t.id,
                name: t.name,
            }),
            playlist.name,
        ),
        _ => unreachable!(),
    };
    let (to_tracks, to_name) = match client.playlist_context(import_to.clone()).await? {
        Context::Playlist { tracks, playlist } => (
            tracks.into_iter().map(|t| TrackData {
                id: t.id,
                name: t.name,
            }),
            playlist.name,
        ),
        _ => unreachable!(),
    };

    // Get import dir/file
    let cache_dir = get_cache_folder_path()?;
    let imports_dir = cache_dir.join("imports");
    let to_dir = imports_dir.join(import_to.id());
    let from_file = to_dir.join(import_from.id());

    if !to_dir.exists() {
        create_dir_all(to_dir)?;
    }
    // Construct hash sets of the playlists' track IDs
    let to_hash_set: HashSet<TrackData> = to_tracks.collect::<HashSet<_>>();
    let from_tracks: Vec<TrackData> = from_tracks.collect();
    let from_hash_set: HashSet<TrackData> = from_tracks.iter().cloned().collect();

    let mut new_tracks = missing_tracks(&from_tracks, &to_hash_set);

    let mut result = String::new();
    writeln!(
        result,
        "Importing from {}:{} to {}:{}...",
        import_from.id(),
        from_name,
        import_to.id(),
        to_name
    )
    .unwrap();

    let mut track_buff = Vec::new();
    if from_file.exists() {
        let hash_set_bytes = std::fs::read(&from_file).context(format!(
            "Read cached playlist import data from {}",
            from_file.display()
        ))?;
        std::fs::remove_file(&from_file)?;
        let old_from_hash_set: HashSet<TrackData> =
            serde_json::from_slice(&hash_set_bytes).context("Deserialize playlist import data")?;

        // Only consider new tracks that were not included in the previous import.
        new_tracks.retain(|t| !old_from_hash_set.contains(t));

        // If `delete` option is specified, delete previously imported tracks that are not in the current `from` playlist
        let deleted_hash_set = &old_from_hash_set - &from_hash_set;
        if delete {
            for t in &deleted_hash_set {
                track_buff.push(PlayableId::Track(t.id.as_ref()));

                if track_buff.len() == TRACK_BUFFER_CAP {
                    client
                        .playlist_remove_all_occurrences_of_items(
                            import_to.as_ref(),
                            track_buff,
                            None,
                        )
                        .await?;
                    track_buff = Vec::new();
                }
            }

            if !track_buff.is_empty() {
                client
                    .playlist_remove_all_occurrences_of_items(import_to.as_ref(), track_buff, None)
                    .await?;
            }
            writeln!(result, "Tracks deleted from {from_name}: \n").unwrap();
        } else {
            writeln!(
                result,
                "Tracks that are no longer in {from_name} since last import: "
            )
            .unwrap();
        }

        for t in &deleted_hash_set {
            writeln!(result, "    {}: {}", t.id.id(), t.name).unwrap();
        }
    }

    writeln!(result, "New tracks imported to {to_name}: ").unwrap();

    track_buff = Vec::new();
    for t in &new_tracks {
        track_buff.push(PlayableId::Track(t.id.as_ref()));

        if track_buff.len() == TRACK_BUFFER_CAP {
            client
                .playlist_add_items(import_to.as_ref(), track_buff, None)
                .await?;
            track_buff = Vec::new();
        }

        writeln!(result, "    {}: {}", t.id.id(), t.name).unwrap();
    }

    if !track_buff.is_empty() {
        client
            .playlist_add_items(import_to.as_ref(), track_buff, None)
            .await?;
    }

    // Create a new cache file storing the latest import data
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&from_file)?;
    let hash_set_bytes =
        serde_json::to_vec(&from_hash_set).context("Serialize new playlist import data")?;
    f.write_all(&hash_set_bytes).context(format!(
        "Save new playlist import data into a cache file {}",
        from_file.display()
    ))?;

    Ok(result)
}

async fn handle_lyrics_request(
    client: &AppClient,
    state: Option<&SharedState>,
    id_or_name: Option<IdOrName>,
) -> Result<Vec<u8>> {
    let track_id = if let Some(id_or_name) = id_or_name {
        let ItemId::Track(id) = get_spotify_id(client, ItemType::Track, id_or_name).await? else {
            anyhow::bail!("Unable to get track ID")
        };
        id
    } else {
        let playback = current_playback(client, state).await?;
        match playback {
            Some(ref p) => match p.item {
                Some(rspotify::model::PlayableItem::Track(ref t)) => {
                    t.id.as_ref().context("Track has no ID")?.clone_static()
                }
                _ => anyhow::bail!("No track currently playing"),
            },
            None => anyhow::bail!("No active playback"),
        }
    };

    let track = client.track(track_id.clone()).await?;
    let lyrics = client.lyrics(track_id).await?;

    let mut output = format!(
        "{} - {}\n\n",
        track.name,
        track
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    match lyrics {
        Some(lyrics) => {
            for (_, line) in &lyrics.lines {
                output.push_str(line);
                output.push('\n');
            }
        }
        None => output.push_str("Lyrics not found"),
    }

    Ok(output.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::{local_playback, mock_app};
    use wiremock::MockServer;

    #[test]
    fn missing_tracks_keep_the_source_playlist_order() {
        let track = |i: usize| TrackData {
            id: TrackId::from_id(format!("track{i}")).unwrap(),
            name: format!("Track {i}"),
        };
        let mut from: Vec<_> = (0..20).rev().map(track).collect();
        from.push(track(5));
        let to = HashSet::from([track(3), track(30)]);

        let expected: Vec<_> = (0..20).rev().filter(|i| *i != 3).map(track).collect();
        let missing: Vec<_> = missing_tracks(&from, &to).into_iter().cloned().collect();
        assert_eq!(missing, expected);
    }

    #[tokio::test]
    async fn tui_and_socket_controls_share_one_fifo_without_extra_reads() {
        use crate::client::tests::expect_request;
        use wiremock::{
            matchers::{method, path, query_param},
            Mock, ResponseTemplate,
        };
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut playback = local_playback();
        playback.progress = Some(chrono::Duration::seconds(2));
        state.player.write().apply_playback(Some(playback));
        expect_request(
            &server,
            "PUT",
            "/v1/me/player/pause",
            ResponseTemplate::new(204).set_delay(std::time::Duration::from_millis(50)),
        )
        .await;
        expect_request(
            &server,
            "PUT",
            "/v1/me/player/play",
            ResponseTemplate::new(204),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player/seek"))
            .and(query_param("position_ms", "0"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let (tx, rx) = flume::unbounded();
        crate::event::handle_key_event(crossterm::event::KeyCode::Char(' ').into(), &tx, &state)
            .unwrap();
        handle_playback_request(&client, Some((&state, &tx)), Command::PlayPause)
            .await
            .unwrap();
        handle_playback_request(&client, Some((&state, &tx)), Command::Seek(-5000))
            .await
            .unwrap();
        drop(tx);
        crate::client::RequestDispatcher::new(&client, &state)
            .run(rx)
            .await;
        let calls = server.received_requests().await.unwrap();
        assert_eq!(
            calls.iter().map(|r| r.url.path()).collect::<Vec<_>>(),
            [
                "/v1/me/player/pause",
                "/v1/me/player/play",
                "/v1/me/player/seek"
            ]
        );
    }

    #[tokio::test]
    async fn socket_connect_waits_for_the_ordered_transfer_and_reports_errors() {
        use wiremock::{
            matchers::{body_json, method, path},
            Mock, ResponseTemplate,
        };
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let playback = local_playback();
        state.player.write().apply_playback(Some(playback));
        Mock::given(method("PUT"))
            .and(path("/v1/me/player"))
            .and(body_json(serde_json::json!({"device_ids": ["phone"]})))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let (tx, rx) = flume::unbounded();
        let connect = async {
            let result = handle_socket_request(
                &client,
                Some((&state, &tx)),
                Request::Connect(IdOrName::Id("phone".into())),
            )
            .await;
            drop(tx);
            result
        };
        let handle = crate::client::RequestDispatcher::new(&client, &state).run(rx);
        let (response, ()) = tokio::join!(connect, handle);
        assert!(response.unwrap_err().is::<rspotify::ClientError>());
        assert_eq!(
            state
                .player
                .read()
                .playback
                .as_ref()
                .unwrap()
                .device
                .id
                .as_deref(),
            Some("local")
        );
    }

    #[tokio::test]
    async fn socket_rejects_relative_controls_without_required_playback_metadata() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let (tx, rx) = flume::unbounded();
        let mut playback = local_playback();
        playback.progress = None;
        playback.device.volume_percent = None;
        state.player.write().apply_playback(Some(playback));
        for command in [
            Command::Seek(5000),
            Command::Volume {
                percent: 5,
                is_offset: true,
            },
        ] {
            assert!(
                handle_playback_request(&client, Some((&state, &tx)), command)
                    .await
                    .is_err()
            );
        }
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn socket_absolute_volume_requires_a_known_volume_but_accepts_zero() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let (tx, rx) = flume::unbounded();
        let set_volume = || {
            handle_playback_request(
                &client,
                Some((&state, &tx)),
                Command::Volume {
                    percent: 25,
                    is_offset: false,
                },
            )
        };
        assert!(set_volume().await.is_err());
        let mut playback = local_playback();
        playback.device.volume_percent = None;
        state.player.write().apply_playback(Some(playback.clone()));
        assert!(set_volume().await.is_err());
        assert!(rx.is_empty());
        playback.device.volume_percent = Some(0);
        state.player.write().apply_playback(Some(playback));
        set_volume().await.unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientRequest::Player(PlayerRequest::Volume(25))
        ));
    }
}
