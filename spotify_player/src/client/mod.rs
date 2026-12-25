use std::collections::HashSet;
use std::ops::Deref;
use std::{borrow::Cow, collections::HashMap, sync::Arc};

use crate::state::Lyrics;
use crate::{auth, config};
use crate::{
    auth::AuthConfig,
    state::{
        store_data_into_file_cache, Album, AlbumId, Artist, ArtistId, Category, Context, ContextId,
        Device, FileCacheKey, Item, ItemId, MemoryCaches, Playback, PlaybackMetadata, Playlist,
        PlaylistFolderItem, PlaylistId, SearchResults, SharedState, Show, ShowId, Track, TrackId,
        UserId, TTL_CACHE_DURATION, USER_LIKED_TRACKS_URI, USER_RECENTLY_PLAYED_TRACKS_URI,
        USER_TOP_TRACKS_URI,
    },
};

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use anyhow::Result;

use librespot_core::SpotifyUri;
#[cfg(feature = "streaming")]
use parking_lot::Mutex;

use rspotify::model::LibraryId;
use rspotify::{http::Query, prelude::*};

mod handlers;
mod in_flight;
mod middleware;
mod request;
mod spotify;

pub use handlers::*;
use in_flight::{InFlightRequests, RequestGuard};
use middleware::SpotifyApiMiddleware;
pub use request::*;
use serde::Deserialize;
pub(crate) use spotify::{PkceWebApiClient, WebApiClient};

/// The application's Spotify client
#[derive(Clone)]
pub struct AppClient {
    http: reqwest::Client,
    in_flight: InFlightRequests,
    /// The integrated Spotify client, mainly used for streaming and librespot integration
    spotify: Arc<spotify::Spotify>,
    auth_config: AuthConfig,
    /// The Spotify Web API client, used for interacting with Spotify Web APIs
    api_client: WebApiClient,
    #[cfg(feature = "streaming")]
    stream_conn: Arc<Mutex<Option<librespot_connect::Spirc>>>,
}

impl Deref for AppClient {
    type Target = WebApiClient;
    fn deref(&self) -> &Self::Target {
        &self.api_client
    }
}

/// Build the Spotify Web API client from the configured client ID.
///
/// The returned client is unauthenticated; call [`auth::prompt_for_user_token`] to obtain an
/// access token.
pub fn new_api_client() -> Result<WebApiClient> {
    let configs = config::get_config();

    let id = configs.app_config.get_client_id()?;
    let ncspot_only_get_endpoints = configs.app_config.ncspot_only_get_endpoints.clone();
    let mut scopes = auth::OAUTH_SCOPES
        .iter()
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    // `user-personalized` scope is not supported by the Web API client and only available to the official Spotify client
    scopes.remove("user-personalized");

    let build_config = |cache_file: &str| rspotify::Config {
        token_cached: true,
        cache_path: configs.cache_folder.join(cache_file),
        ..Default::default()
    };
    let build_oauth = |redirect_uri: String| rspotify::OAuth {
        redirect_uri,
        scopes: scopes.clone(),
        ..Default::default()
    };
    let primary_cache_file = format!("{id}_token.json");

    if id == auth::NCSPOT_CLIENT_ID {
        let config = build_config(&primary_cache_file);
        let middleware = SpotifyApiMiddleware::new(
            &config.api_base_url,
            configs.app_config.api_rate_limit_retries,
        )?;
        let client = rspotify::AuthCodePkceSpotify::with_config(
            rspotify::Credentials { id, secret: None },
            // ncspot's app registers only this URI, whatever `login_redirect_uri` says.
            build_oauth(auth::NCSPOT_REDIRECT_URI.to_string()),
            config,
        )
        .with_middleware(middleware);
        return Ok(WebApiClient::new(client, None)
            .with_ncspot_only_get_endpoints(ncspot_only_get_endpoints));
    }

    tracing::info!(
        %id,
        "Using custom Spotify Web API client with ncspot fallback"
    );
    let primary = rspotify::AuthCodePkceSpotify::with_config(
        rspotify::Credentials { id, secret: None },
        build_oauth(configs.app_config.login_redirect_uri.clone()),
        build_config(&primary_cache_file),
    );

    let fallback_cache_file = format!("{}_token.json", auth::NCSPOT_CLIENT_ID);
    let fallback_config = build_config(&fallback_cache_file);
    let fallback_middleware = SpotifyApiMiddleware::new(
        &fallback_config.api_base_url,
        configs.app_config.api_rate_limit_retries,
    )?;
    let fallback = rspotify::AuthCodePkceSpotify::with_config(
        rspotify::Credentials {
            id: auth::NCSPOT_CLIENT_ID.to_string(),
            secret: None,
        },
        build_oauth(auth::NCSPOT_REDIRECT_URI.to_string()),
        fallback_config,
    )
    .with_middleware(fallback_middleware);

    Ok(WebApiClient::new(primary, Some(fallback))
        .with_ncspot_only_get_endpoints(ncspot_only_get_endpoints))
}

impl AppClient {
    /// Construct a new client
    pub async fn new() -> Result<Self> {
        let configs = config::get_config();
        let auth_config = AuthConfig::new(configs)?;

        let mut api_client = new_api_client()?;
        auth::prompt_for_user_token(&mut api_client, false)
            .await
            .context("authenticate Spotify Web API client")?;

        Ok(Self {
            spotify: Arc::new(spotify::Spotify::new()),
            http: reqwest::Client::new(),
            in_flight: InFlightRequests::default(),
            auth_config,
            api_client,

            #[cfg(feature = "streaming")]
            stream_conn: Arc::new(Mutex::new(None)),
        })
    }

    /// Initialize the application's playback upon creating a new session or during startup.
    ///
    /// `resume` controls whether playback should be (re)started on the device we connect to.
    pub fn initialize_playback(&self, state: &SharedState, resume: bool) {
        tokio::task::spawn({
            let client = self.clone();
            let state = state.clone();
            async move {
                // The main playback initialization logic is simple:
                // if there is no playback, connect to an available device
                //
                // However, because it takes time for Spotify server to show up new changes,
                // a retry logic is implemented to ensure the application's state is properly initialized
                let max_retries = 3;
                for i in 0..max_retries {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                    if let Err(err) = client.retrieve_current_playback(&state, false).await {
                        tracing::error!("Failed to retrieve current playback: {err:#}");
                        return;
                    }

                    // if playback exists, don't connect to a new device
                    if state.player.read().playback.is_some() {
                        tracing::info!("Playback already exists, skipping device connection.");
                        continue;
                    }

                    let id = match client.find_available_device(&state).await {
                        Ok(Some(id)) => Some(Cow::Owned(id)),
                        Ok(None) => None,
                        Err(err) => {
                            tracing::error!("Failed to find an available device: {err:#}");
                            None
                        }
                    };

                    if let Some(device_id) = id {
                        tracing::info!(
                            %device_id,
                            resume,
                            retry = i,
                            max_retries,
                            "Trying to connect to device"
                        );
                        if let Err(err) = client.transfer_playback(&device_id, Some(false)).await {
                            tracing::warn!(%device_id, "Connection failed: {err:#}");
                        } else {
                            tracing::info!(%device_id, "Connection succeeded!");
                            if resume {
                                if let Err(err) =
                                    client.resume_playback(Some(device_id.as_ref()), None).await
                                {
                                    tracing::warn!(
                                        "Failed to resume playback after reconnect: {err:#}"
                                    );
                                }
                            }
                            // upon new connection, reset the buffered playback
                            state.player.write().buffered_playback = None;
                            client.update_playback_non_blocking(&state);
                            break;
                        }
                    }
                }
            }
        });
    }

    /// Create a new client session
    pub async fn new_session(&self, state: Option<&SharedState>, reauth: bool) -> Result<()> {
        // Capture whether playback was active *before* tearing down any existing streaming
        // connection. Shutting down the old `librespot` spirc pauses playback Spotify-side
        // (and a broken session leaves it paused too), so we use this to resume on the new
        // device rather than reconnecting in a paused state.
        let was_playing = state.is_some_and(|state| {
            state
                .player
                .read()
                .buffered_playback
                .as_ref()
                .is_some_and(|p| p.is_playing)
        });

        let session = self.auth_config.session();
        let creds = auth::get_creds(&self.auth_config, reauth, true).context("get credentials")?;
        self.spotify.set_session(session.clone()).await;

        #[allow(unused_mut)]
        let mut connected = false;

        #[cfg(feature = "streaming")]
        if let Some(state) = state {
            if state.is_streaming_enabled() {
                self.new_streaming_connection(state.clone(), session.clone(), creds.clone())
                    .await
                    .context("new streaming connection")?;
                connected = true;
            }
        }

        if !connected {
            // if session is not connected (triggered by `new_streaming_connection`), connect to the session
            session
                .connect(creds, true)
                .await
                .context("connect to a session")?;
        }

        tracing::info!("Used a new session for Spotify client.");

        if let Err(err) = self.refresh_token().await {
            tracing::warn!("Failed to refresh auth token after creating a new session: {err:#}");
        }

        if let Some(state) = state {
            self.reset_caches(state);
            self.initialize_playback(state, was_playing);
        }

        Ok(())
    }

    fn reset_caches(&self, state: &SharedState) {
        let mut data = state.data.write();
        self.in_flight.clear();
        data.caches = MemoryCaches::new();
    }

    /// Check if the current session is valid and if invalid, create a new session
    pub async fn check_valid_session(&self, state: &SharedState) -> Result<()> {
        if self.spotify.session().await.is_invalid() {
            tracing::info!("Client's current session is invalid, creating a new session...");
            self.new_session(Some(state), false)
                .await
                .context("create new client session")?;
        }
        Ok(())
    }

    /// Create a new streaming connection
    #[cfg(feature = "streaming")]
    pub async fn new_streaming_connection(
        &self,
        state: SharedState,
        session: librespot_core::Session,
        creds: librespot_core::authentication::Credentials,
    ) -> Result<()> {
        let new_conn =
            crate::streaming::new_connection(self.clone(), state, session, creds).await?;
        let mut stream_conn = self.stream_conn.lock();
        // shutdown old streaming connection and replace it with a new connection
        if let Some(conn) = stream_conn.as_ref() {
            if let Err(err) = conn.shutdown() {
                tracing::error!("Failed to shut down old streaming connection: {err:#}");
            }
        }
        *stream_conn = Some(new_conn);
        Ok(())
    }

    /// Pause the integrated streaming client, if a connection exists.
    ///
    /// Returns `true` if a streaming connection was present and the pause
    /// command was issued. Used to suppress Spotify's auto-resume of the
    /// previous session on startup when `pause_on_startup` is enabled.
    #[cfg(feature = "streaming")]
    pub fn pause_streaming_on_startup(&self) -> bool {
        match self.stream_conn.lock().as_ref() {
            Some(spirc) => {
                if let Err(err) = spirc.pause() {
                    tracing::warn!("Failed to pause integrated client on startup: {err:#}");
                }
                true
            }
            None => false,
        }
    }

    /// Run a player command and keep the application's buffered playback in sync.
    pub(crate) async fn handle_player_request_with_state(
        &self,
        state: &SharedState,
        request: PlayerRequest,
        playback: Option<PlaybackMetadata>,
    ) -> Result<()> {
        #[cfg(feature = "streaming")]
        let action = InactiveDeviceAction::from_request(
            &request,
            playback.as_ref().is_some_and(|p| p.is_playing),
        )
        .filter(|_| state.is_streaming_enabled());

        #[cfg(not(feature = "streaming"))]
        let target = playback.clone();
        #[cfg(feature = "streaming")]
        let target = if let (None, Some(action)) = (&playback, action) {
            match self.recover_playback(state, action, None).await? {
                RecoveryOutcome::Transferred => return Ok(()),
                RecoveryOutcome::Active => {
                    // Artwork and notification failures must not block playback commands.
                    let current = self.current_playback2().await?;
                    if current.is_none() {
                        self.update_playback_non_blocking(state);
                    }
                    current.as_ref().map(PlaybackMetadata::from_playback)
                }
                RecoveryOutcome::Unavailable => None,
            }
        } else {
            playback.clone()
        };

        let explicit_transfer = matches!(request, PlayerRequest::TransferPlayback(..));
        let err = match self.handle_player_request(request, target).await {
            Ok(updated) => {
                state.player.write().buffered_playback = updated;
                self.update_playback_non_blocking(state);
                return Ok(());
            }
            Err(err) if playback.is_some() && is_not_found_error(&err) => err,
            Err(err) => return Err(err),
        };

        // A failed explicit transfer says nothing about the currently buffered device.
        if !explicit_transfer {
            let mut player = state.player.write();
            if player.buffered_playback != playback {
                return Err(err);
            }
            // A refresh otherwise preserves stale flags for the same track and device.
            player.buffered_playback = None;
        }

        #[cfg(feature = "streaming")]
        if let Some(action) = action {
            if self
                .recover_playback(state, action, playback.as_ref())
                .await?
                == RecoveryOutcome::Transferred
            {
                return Ok(());
            }
        }
        self.update_playback_non_blocking(state);
        Err(err)
    }

    #[cfg(feature = "streaming")]
    async fn recover_playback(
        &self,
        state: &SharedState,
        action: InactiveDeviceAction,
        stale: Option<&PlaybackMetadata>,
    ) -> Result<RecoveryOutcome> {
        let Some(id) = self.spotify.session_device_id().await else {
            return Ok(RecoveryOutcome::Unavailable);
        };
        if stale.is_some_and(|p| p.device_id.as_deref() != Some(&id)) {
            return Ok(RecoveryOutcome::Unavailable);
        }
        let devices = match self.available_devices().await {
            Err(err) if stale.is_some() => {
                tracing::warn!("Failed to check devices after playback 404: {err:#}");
                return Ok(RecoveryOutcome::Unavailable);
            }
            result => result?,
        };
        if devices.iter().any(|d| d.is_active) {
            return Ok(RecoveryOutcome::Active);
        }
        if !devices.iter().any(|d| d.id.as_ref() == Some(&id)) {
            return Ok(RecoveryOutcome::Unavailable);
        }

        // Transfer paused for skips so the current track does not play briefly.
        let play = action == InactiveDeviceAction::Play;
        if let Err(err) = self.transfer_playback(&id, Some(play)).await {
            if stale.is_some() {
                self.update_playback_non_blocking(state);
            }
            return Err(err.into());
        }
        let result = match action {
            InactiveDeviceAction::Play => Ok(()),
            InactiveDeviceAction::Next => self.next_track(Some(&id)).await,
            InactiveDeviceAction::Previous => self.previous_track(Some(&id)).await,
        };
        // The device changed even if the follow-up skip failed.
        self.update_playback_non_blocking(state);
        result?;
        tracing::info!(device_id = %id, ?action, "Recovered playback on inactive integrated device");
        Ok(RecoveryOutcome::Transferred)
    }

    /// Handle a player request, return a new playback metadata on success
    pub async fn handle_player_request(
        &self,
        request: PlayerRequest,
        mut playback: Option<PlaybackMetadata>,
    ) -> Result<Option<PlaybackMetadata>> {
        // handle requests that don't require an active playback
        match request {
            PlayerRequest::TransferPlayback(device_id, force_play) => {
                // `TransferPlayback` needs to be handled separately from other player requests
                // because `TransferPlayback` doesn't require an active playback
                self.transfer_playback(&device_id, Some(force_play)).await?;
                tracing::info!("Transferred playback to device with id={}", device_id);
                return Ok(None);
            }
            PlayerRequest::StartPlayback(p, shuffle) => {
                // Set the playback's shuffle state if specified in the request
                if let (Some(shuffle), Some(playback)) = (shuffle, playback.as_mut()) {
                    playback.shuffle_state = shuffle;
                }
                let device_id = playback.as_ref().and_then(|p| p.device_id.as_deref());
                self.start_playback(p, device_id).await?;
                // For some reasons, when starting a new playback, the integrated `spotify_player`
                // client doesn't respect the initial shuffle state, so we need to manually update the state
                if let Some(ref playback) = playback {
                    self.shuffle(playback.shuffle_state, device_id).await?;
                }
                return Ok(None);
            }
            _ => {}
        }

        let mut playback = playback.context("no playback found")?;
        let device_id = playback.device_id.as_deref();

        match request {
            PlayerRequest::NextTrack => self.next_track(device_id).await?,
            PlayerRequest::PreviousTrack => self.previous_track(device_id).await?,
            PlayerRequest::Resume => {
                if !playback.is_playing {
                    self.resume_playback(device_id, None).await?;
                    playback.is_playing = true;
                }
            }

            PlayerRequest::Pause => {
                if playback.is_playing {
                    self.pause_playback(device_id).await?;
                    playback.is_playing = false;
                }
            }
            PlayerRequest::ResumePause => {
                if playback.is_playing {
                    self.pause_playback(device_id).await?;
                } else {
                    self.resume_playback(device_id, None).await?;
                }
                playback.is_playing = !playback.is_playing;
            }
            PlayerRequest::SeekTrack(position_ms) => {
                self.seek_track(position_ms, device_id).await?;
            }
            PlayerRequest::Repeat => {
                let next_repeat_state = match playback.repeat_state {
                    rspotify::model::RepeatState::Off => rspotify::model::RepeatState::Track,
                    rspotify::model::RepeatState::Track => rspotify::model::RepeatState::Context,
                    rspotify::model::RepeatState::Context => rspotify::model::RepeatState::Off,
                };

                self.repeat(next_repeat_state, device_id).await?;

                playback.repeat_state = next_repeat_state;
            }
            PlayerRequest::Shuffle => {
                self.shuffle(!playback.shuffle_state, device_id).await?;

                playback.shuffle_state = !playback.shuffle_state;
            }
            PlayerRequest::Volume(volume) => {
                self.volume(volume, device_id).await?;

                playback.volume = Some(u32::from(volume));
                playback.mute_state = None;
            }
            PlayerRequest::ToggleMute => {
                let new_mute_state = match playback.mute_state {
                    None => {
                        self.volume(0, device_id).await?;
                        Some(playback.volume.unwrap_or_default())
                    }
                    Some(volume) => {
                        self.volume(volume as u8, device_id).await?;
                        None
                    }
                };

                playback.mute_state = new_mute_state;
            }
            PlayerRequest::StartPlayback(..) => {
                anyhow::bail!("`StartPlayback` should be handled earlier")
            }
            PlayerRequest::TransferPlayback(..) => {
                anyhow::bail!("`TransferPlayback` should be handled earlier")
            }
        }

        Ok(Some(playback))
    }

    /// Handle a client request
    async fn handle_request(
        &self,
        state: &SharedState,
        request: ClientRequest,
        guard: Option<RequestGuard>,
    ) -> Result<()> {
        let timer = tokio::time::Instant::now();

        match request {
            ClientRequest::GetBrowseCategories => {
                let categories = self.browse_categories().await?;
                state.data.write().browse.categories = Some(categories);
            }
            ClientRequest::GetBrowseCategoryPlaylists(category) => {
                let playlists = self.browse_category_playlists(&category.id).await?;
                state
                    .data
                    .write()
                    .browse
                    .category_playlists
                    .insert(category.id, playlists);
            }
            ClientRequest::GetLyrics { track_id } => {
                let uri = track_id.uri();
                if !state.data.read().caches.lyrics.contains_key(&uri) {
                    let lyrics = self.lyrics(track_id).await?;
                    state
                        .data
                        .write()
                        .caches
                        .lyrics
                        .insert(uri, lyrics, *TTL_CACHE_DURATION);
                }
            }
            #[cfg(feature = "streaming")]
            ClientRequest::RestartIntegratedClient => {
                self.new_session(Some(state), false).await?;
            }
            ClientRequest::GetCurrentUser => {
                let user = self.current_user().await?;
                state.data.write().user_data.user = Some(user);
            }
            ClientRequest::Player(request) => {
                let playback = state.player.read().buffered_playback.clone();
                self.handle_player_request_with_state(state, request, playback)
                    .await?;
            }
            ClientRequest::GetCurrentPlayback => {
                self.retrieve_current_playback(state, true).await?;
            }
            ClientRequest::GetDevices => {
                #[allow(unused_mut)]
                let mut devices: Vec<Device> = self
                    .available_devices()
                    .await?
                    .into_iter()
                    .filter_map(Device::try_from_device)
                    .collect();

                #[cfg(feature = "streaming")]
                if state.is_streaming_enabled() {
                    self.ensure_integrated_device(&mut devices).await;
                }

                state.player.write().devices = devices;
            }
            ClientRequest::GetUserPlaylists => {
                let playlists = self.current_user_playlists().await?;
                let node = state.data.read().user_data.playlist_folder_node.clone();
                let playlists = if let Some(node) = node.filter(|n| !n.children.is_empty()) {
                    crate::playlist_folders::structurize(playlists, &node.children)
                } else {
                    playlists
                        .into_iter()
                        .map(PlaylistFolderItem::Playlist)
                        .collect()
                };
                store_data_into_file_cache(
                    FileCacheKey::Playlists,
                    &config::get_config().cache_folder,
                    &playlists,
                )
                .context("store user's playlists into the cache folder")?;
                state.data.write().user_data.playlists = playlists;
            }
            ClientRequest::GetUserFollowedArtists => {
                let artists = self.current_user_followed_artists().await?;
                store_data_into_file_cache(
                    FileCacheKey::FollowedArtists,
                    &config::get_config().cache_folder,
                    &artists,
                )
                .context("store user's followed artists into the cache folder")?;
                state.data.write().user_data.followed_artists = artists;
            }
            ClientRequest::GetUserSavedAlbums => {
                let albums = self.current_user_saved_albums().await?;
                store_data_into_file_cache(
                    FileCacheKey::SavedAlbums,
                    &config::get_config().cache_folder,
                    &albums,
                )
                .context("store user's saved albums into the cache folder")?;
                state.data.write().user_data.saved_albums = albums;
            }
            ClientRequest::GetUserSavedShows => {
                let shows = self.current_user_saved_shows().await?;
                store_data_into_file_cache(
                    FileCacheKey::SavedShows,
                    &config::get_config().cache_folder,
                    &shows,
                )
                .context("store user's saved shows into the cache folder")?;
                state.data.write().user_data.saved_shows = shows;
            }
            ClientRequest::GetContext(context) => {
                let guard = guard.context("missing context request reservation")?;
                self.handle_context_request(
                    state,
                    &context,
                    guard,
                    &config::get_config().cache_folder,
                )
                .await?;
            }
            ClientRequest::Search(query) => match self.search(&query).await {
                Ok(results) => state.data.write().caches.complete_search(query, results),
                Err(err) => {
                    state.data.write().caches.fail_search(query);
                    return Err(err);
                }
            },

            ClientRequest::AddPlayableToQueue(playable_id) => {
                self.add_item_to_queue(playable_id, None).await?;
            }
            ClientRequest::AddPlayableToPlaylist(playlist_id, playable_id) => {
                self.add_item_to_playlist(state, playlist_id, playable_id)
                    .await?;
            }
            ClientRequest::AddAlbumToQueue(album_id) => {
                let album_context = self.album_context(album_id).await?;

                if let Context::Album { album: _, tracks } = album_context {
                    for track in tracks {
                        self.add_item_to_queue(PlayableId::Track(track.id), None)
                            .await?;
                    }
                }
            }
            ClientRequest::DeleteTrackFromPlaylist(playlist_id, track_id) => {
                self.delete_track_from_playlist(state, playlist_id, track_id)
                    .await?;
            }
            ClientRequest::AddToLibrary(item) => {
                self.add_to_library(state, item).await?;
            }
            ClientRequest::DeleteFromLibrary(id) => {
                self.delete_from_library(state, id).await?;
            }
            ClientRequest::GetCurrentUserQueue => {
                let queue = self.current_user_queue().await?;
                state.player.write().queue = Some(queue);
            }
            ClientRequest::ReorderPlaylistItems {
                playlist_id,
                insert_index,
                range_start,
                range_length,
                snapshot_id,
            } => {
                self.reorder_playlist_items(
                    state,
                    playlist_id,
                    insert_index,
                    range_start,
                    range_length,
                    snapshot_id.as_deref(),
                )
                .await?;
            }
            ClientRequest::CreatePlaylist {
                playlist_name,
                public,
                collab,
                desc,
            } => {
                let cached_id = state
                    .data
                    .read()
                    .user_data
                    .user
                    .as_ref()
                    .map(|u| u.id.clone());
                let user_id = match cached_id {
                    Some(id) => id,
                    None => {
                        self.current_user()
                            .await
                            .context("get user for playlist creation")?
                            .id
                    }
                };
                self.create_new_playlist(
                    state,
                    user_id,
                    playlist_name.as_str(),
                    public,
                    collab,
                    desc.as_str(),
                )
                .await?;
            }
        }

        tracing::info!(
            "Successfully handled the client request, took: {}ms",
            timer.elapsed().as_millis()
        );

        Ok(())
    }

    async fn handle_context_request(
        &self,
        state: &SharedState,
        id: &ContextId,
        guard: RequestGuard,
        cache_folder: &Path,
    ) -> Result<()> {
        loop {
            let result = self.load_context(state, id, &guard, cache_folder).await;
            if !guard.finish_or_repeat() {
                return result;
            }
            if let Err(err) = result {
                tracing::error!("Failed to load context before pending refresh: {err:#}");
            }
        }
    }

    async fn load_context(
        &self,
        state: &SharedState,
        id: &ContextId,
        guard: &RequestGuard,
        cache_folder: &Path,
    ) -> Result<()> {
        let uri = id.uri();
        if uri != USER_LIKED_TRACKS_URI && state.data.read().caches.context.contains_key(&uri) {
            return Ok(());
        }

        let mut saved_tracks = None;
        let context = match id {
            ContextId::Playlist(id) => self.playlist_context(id.as_ref()).await?,
            ContextId::Album(id) => self.album_context(id.as_ref()).await?,
            ContextId::Artist(id) => self.artist_context(id.as_ref()).await?,
            ContextId::Show(id) => self.show_context(id.as_ref()).await?,
            ContextId::Tracks(id) => match uri.as_str() {
                USER_TOP_TRACKS_URI => Context::Tracks {
                    tracks: self.current_user_top_tracks().await?,
                    desc: "User's top tracks".to_string(),
                },
                USER_RECENTLY_PLAYED_TRACKS_URI => Context::Tracks {
                    tracks: self.current_user_recently_played_tracks().await?,
                    desc: "User's recently played tracks".to_string(),
                },
                USER_LIKED_TRACKS_URI => {
                    let tracks = self.current_user_saved_tracks().await?;
                    if !guard.can_commit() {
                        return Ok(());
                    }
                    let folder = cache_folder.to_owned();
                    // Stage the large file outside the data lock. Only the current load
                    // may replace the on-disk cache and both in-memory views.
                    let (tracks, by_uri, file) =
                        tokio::task::spawn_blocking(move || -> Result<_> {
                            let by_uri = tracks
                                .iter()
                                .map(|t| (t.id.uri(), t.clone()))
                                .collect::<HashMap<_, _>>();
                            let file = tempfile::NamedTempFile::new_in(folder)?;
                            crate::state::write_file_cache(file.as_file(), &by_uri)?;
                            Ok((tracks, by_uri, file))
                        })
                        .await?
                        .context("stage user's saved tracks in the cache folder")?;
                    saved_tracks = Some((by_uri, file));
                    Context::Tracks {
                        tracks,
                        desc: "User's liked tracks".to_string(),
                    }
                }
                u if u.starts_with("radio:") => Context::Tracks {
                    tracks: self.radio_tracks(u["radio:".len()..].to_string()).await?,
                    desc: id.kind.clone(),
                },
                uri => anyhow::bail!("unsupported Tracks context: {uri}"),
            },
        };

        let mut data = state.data.write();
        if !guard.can_commit() {
            tracing::debug!(%uri, "Discarded superseded context load");
            return Ok(());
        }
        if let Some((by_uri, file)) = saved_tracks {
            file.persist(FileCacheKey::SavedTracks.path(cache_folder))
                .context("store user's saved tracks into the cache folder")?;
            data.user_data.saved_tracks = by_uri;
        }
        data.caches
            .context
            .insert(uri, context, *TTL_CACHE_DURATION);
        Ok(())
    }

    /// Get lyrics of a given track, return None if no lyrics is available
    pub async fn lyrics(&self, track_id: TrackId<'static>) -> Result<Option<Lyrics>> {
        let session = self.spotify.session().await;
        let uri = SpotifyUri::from_uri(&track_id.uri())?;
        match uri {
            SpotifyUri::Track { id } => {
                match librespot_metadata::Lyrics::get(&session, &id).await {
                    Ok(lyrics) => Ok(Some(lyrics.into())),
                    Err(err) => {
                        if err.to_string().to_lowercase().contains("not found") {
                            Ok(None)
                        } else {
                            Err(err.into())
                        }
                    }
                }
            }
            _ => Ok(None),
        }
    }

    /// Get user available devices
    pub async fn available_devices(&self) -> Result<Vec<rspotify::model::Device>> {
        Ok(self.device().await?)
    }

    /// After handling a request changing the player's playback,
    /// update the playback state **in a non-blocking manner**.
    pub fn update_playback_non_blocking(&self, state: &SharedState) {
        // Q: Why do we need more than one request to update the playback?
        // A: It might take a while for Spotify server to reflect the new change,
        // making additional requests can help ensure that the playback state is always up-to-date.
        let client = self.clone();
        let state = state.clone();
        tokio::task::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let _ = client.retrieve_current_playback(&state, false).await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let _ = client.retrieve_current_playback(&state, false).await;
        });
    }

    /// Get Spotify's available browse categories
    pub async fn browse_categories(&self) -> Result<Vec<Category>> {
        #[allow(deprecated)]
        let first_page = self
            .categories_manual(Some("EN"), None, Some(50), None)
            .await?;

        Ok(first_page.items.into_iter().map(Category::from).collect())
    }

    /// Get Spotify's available browse playlists of a given category
    pub async fn browse_category_playlists(&self, category_id: &str) -> Result<Vec<Playlist>> {
        // TODO: this should use `rspotify::category_playlists_manual` API instead of `http_get`
        // The current implementation is a workaround for https://github.com/ramsayleung/rspotify/issues/535

        // Ok(self
        //     .category_playlists_manual(
        //         category_id,
        //         Some(rspotify::model::Market::FromToken),
        //         Some(50),
        //         None,
        //     )
        //     .await?
        //     .items
        //     .into_iter()
        //     .map(Into::into)
        //     .collect())

        #[derive(Deserialize, Debug)]
        struct BrowseCategoryPlaylistsResponse {
            playlists: rspotify::model::Page<serde_json::Value>,
        }

        Ok(self
            .http_get::<BrowseCategoryPlaylistsResponse>(
                &format!("browse/categories/{category_id}/playlists"),
                &Query::from([("limit", "50")]),
            )
            .await?
            .playlists
            .items
            .into_iter()
            .filter_map(|item| {
                serde_json::from_value::<rspotify::model::SimplifiedPlaylist>(item).ok()
            })
            .map(Into::into)
            .collect())
    }

    /// Find an available device. If found, return the device's ID.
    #[cfg_attr(not(feature = "streaming"), allow(unused_variables))]
    async fn find_available_device(&self, state: &SharedState) -> Result<Option<String>> {
        let devices = self.available_devices().await?;

        // if there is an active device, return it
        if let Some(d) = devices.iter().find(|d| d.is_active) {
            return Ok(d.id.clone());
        }

        #[allow(unused_mut)]
        let mut devices = devices
            .into_iter()
            .filter_map(Device::try_from_device)
            .collect::<Vec<_>>();

        #[cfg(feature = "streaming")]
        if state.is_streaming_enabled() {
            self.ensure_integrated_device(&mut devices).await;
        }

        tracing::info!("no active device found, available devices: {devices:?}");

        if devices.is_empty() {
            return Ok(None);
        }

        // Prioritize the integrated device; otherwise, use the first available device.
        let id = devices
            .iter()
            .position(|d| d.is_integrated)
            .unwrap_or_default();

        Ok(Some(devices.remove(id).id))
    }

    /// Ensures the integrated librespot device (of *this* running instance) is present in `devices`.
    ///
    /// The integrated device may not show up in the device list returned by the Spotify API because
    /// 1. The device is just initialized and hasn't been registered in Spotify server.
    ///    Related issue/discussion: <https://github.com/aome510/spotify-player/issues/79>
    /// 2. The device list is empty. This might be because user doesn't specify their own client ID.
    ///    By default, the application uses Spotify web app's client ID, which doesn't have
    ///    access to user's active devices.
    ///
    /// Callers must check [`SharedState::is_streaming_enabled`] first. The `streaming` feature
    /// being compiled in does not mean *this* instance runs an integrated player: with
    /// `enable_streaming = "DaemonOnly"` only the daemon does, so a non-daemon instance would
    /// otherwise advertise a device that does not exist.
    #[cfg(feature = "streaming")]
    async fn ensure_integrated_device(&self, devices: &mut Vec<Device>) {
        let session = self.spotify.session().await;
        let session_device_id = session.device_id().to_string();

        // Mark the integrated device if it's already in the list; otherwise, add it, so it's
        // always present without duplicating an entry the API already returned.
        match devices.iter_mut().find(|d| d.id == session_device_id) {
            Some(device) => device.is_integrated = true,
            None => devices.insert(
                0,
                Device {
                    id: session_device_id,
                    name: config::get_config().app_config.device.name.clone(),
                    is_integrated: true,
                },
            ),
        }
    }

    /// Get the saved (liked) tracks of the current user
    pub async fn current_user_saved_tracks(&self) -> Result<Vec<Track>> {
        let tracks = self
            .all_paging_items::<rspotify::model::SavedTrack>(
                "me/tracks",
                0, // we don't know the total number of saved tracks beforehand
            )
            .await?;

        Ok(tracks
            .into_iter()
            .filter_map(|t| Track::try_from_full_track(t.track))
            .collect())
    }

    /// Get the recently played tracks of the current user
    pub async fn current_user_recently_played_tracks(&self) -> Result<Vec<Track>> {
        let play_histories = self
            .current_user_recently_played(Some(50), None)
            .await?
            .items;

        // de-duplicate the tracks returned from the recently-played API
        let mut tracks = Vec::<Track>::new();
        for history in play_histories {
            if !tracks.iter().any(|t| t.name == history.track.name) {
                if let Some(track) = Track::try_from_full_track(history.track) {
                    tracks.push(track);
                }
            }
        }
        Ok(tracks)
    }

    /// Get the top tracks of the current user
    pub async fn current_user_top_tracks(&self) -> Result<Vec<Track>> {
        let limit = config::get_config().app_config.top_tracks_limit;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let tracks = self
            .all_paging_items::<rspotify::model::FullTrack>("me/top/tracks", limit)
            .await?;

        Ok(tracks
            .into_iter()
            .filter_map(Track::try_from_full_track)
            .collect())
    }

    /// Get all playlists of the current user
    pub async fn current_user_playlists(&self) -> Result<Vec<Playlist>> {
        let playlists = self
            .all_paging_items::<rspotify::model::SimplifiedPlaylist>(
                "me/playlists",
                0, // we don't know the total number of playlists beforehand
            )
            .await?;

        Ok(playlists
            .into_iter()
            .map(std::convert::Into::into)
            .collect())
    }

    /// Get all followed artists of the current user
    pub async fn current_user_followed_artists(&self) -> Result<Vec<Artist>> {
        let first_page = self
            .deref()
            .current_user_followed_artists(None, None)
            .await?;

        // followed artists pagination is handled different from
        // other paginations. The endpoint uses cursor-based pagination.
        let mut artists = first_page.items;
        let mut maybe_next = first_page.next;
        while let Some(url) = maybe_next {
            let endpoint = url
                .split_once("/v1/")
                .map_or(url.as_str(), |(_, endpoint)| endpoint);
            let mut next_page = self
                .http_get::<rspotify::model::CursorPageFullArtists>(endpoint, &Query::new())
                .await?
                .artists;
            artists.append(&mut next_page.items);
            maybe_next = next_page.next;
        }

        // converts `rspotify::model::FullArtist` into `state::Artist`
        Ok(artists.into_iter().map(std::convert::Into::into).collect())
    }

    /// Get all saved albums of the current user
    pub async fn current_user_saved_albums(&self) -> Result<Vec<Album>> {
        let albums = self
            .all_paging_items::<rspotify::model::SavedAlbum>(
                "me/albums",
                0, // we don't know the total number of saved albums beforehand
            )
            .await?;

        // Converts `rspotify::model::SavedAlbum` into `state::Album`
        Ok(albums.into_iter().map(Album::from).collect())
    }

    /// Get all saved shows of the current user
    pub async fn current_user_saved_shows(&self) -> Result<Vec<Show>> {
        let shows = self
            .all_paging_items::<rspotify::model::Show>(
                "me/shows", 0, // we don't know the total number of saved shows beforehand
            )
            .await?;

        Ok(shows.into_iter().map(|s| s.show.into()).collect())
    }

    /// Get all albums of an artist
    pub async fn artist_albums(&self, artist_id: ArtistId<'_>) -> Result<Vec<Album>> {
        let albums = self
            .all_paging_items::<rspotify::model::SimplifiedAlbum>(
                &format!(
                    "artists/{}/albums?include_groups=album,single",
                    artist_id.id()
                ),
                0, // we don't know the total number of artist albums beforehand
            )
            .await?
            .into_iter()
            .filter_map(Album::try_from_simplified_album)
            .collect();

        Ok(AppClient::process_artist_albums(albums))
    }

    /// Start a playback
    async fn start_playback(&self, playback: Playback, device_id: Option<&str>) -> Result<()> {
        match playback {
            Playback::Context(id, offset) => match id {
                ContextId::Album(id) => {
                    self.start_context_playback(PlayContextId::from(id), device_id, offset, None)
                        .await?;
                }
                ContextId::Artist(id) => {
                    self.start_context_playback(PlayContextId::from(id), device_id, offset, None)
                        .await?;
                }
                ContextId::Playlist(id) => {
                    self.start_context_playback(PlayContextId::from(id), device_id, offset, None)
                        .await?;
                }
                ContextId::Show(id) => {
                    self.start_context_playback(PlayContextId::from(id), device_id, offset, None)
                        .await?;
                }
                ContextId::Tracks(_) => {
                    anyhow::bail!("`StartPlayback` request for `tracks` context is not supported")
                }
            },
            Playback::URIs(ids, offset) => {
                self.start_uris_playback(ids, device_id, offset, None)
                    .await?;
            }
        }

        Ok(())
    }

    /// Get recommendation (radio) tracks based on a seed
    pub async fn radio_tracks(&self, seed_uri: String) -> Result<Vec<Track>> {
        #[derive(Debug, Deserialize)]
        struct TrackData {
            original_gid: String,
        }
        #[derive(Debug, Deserialize)]
        struct RadioStationResponse {
            tracks: Vec<TrackData>,
        }

        let session = self.spotify.session().await;

        // Get an autoplay URI from the seed URI.
        // The return URI is a Spotify station's URI
        let autoplay_query_url = format!("hm://autoplay-enabled/query?uri={seed_uri}");
        let response = session
            .mercury()
            .get(autoplay_query_url)
            .map_err(|err| anyhow::anyhow!("Failed to get autoplay URI: {err:#}"))?
            .await?;
        if response.status_code != 200 {
            anyhow::bail!(
                "Failed to get autoplay URI: got non-OK status code: {}",
                response.status_code
            );
        }
        let autoplay_uri = String::from_utf8(response.payload[0].clone())?;

        // Retrieve radio's data based on the autoplay URI
        let radio_query_url = format!("hm://radio-apollo/v3/stations/{autoplay_uri}");
        let response = session
            .mercury()
            .get(radio_query_url)
            .map_err(|err| anyhow::anyhow!("Failed to get radio data of {autoplay_uri}: {err:#}"))?
            .await?;
        if response.status_code != 200 {
            anyhow::bail!(
                "Failed to get radio data of {autoplay_uri}: got non-OK status code: {}",
                response.status_code
            );
        }

        // Parse a list consisting of IDs of tracks inside the radio station
        let track_ids = serde_json::from_slice::<RadioStationResponse>(&response.payload[0])?
            .tracks
            .into_iter()
            .filter_map(|t| TrackId::from_id(t.original_gid).ok());

        // Retrieve tracks based on IDs
        #[allow(deprecated)]
        let tracks = self
            .tracks(track_ids, Some(rspotify::model::Market::FromToken))
            .await?;
        let mut tracks: Vec<_> = tracks
            .into_iter()
            .filter_map(Track::try_from_full_track)
            .collect();

        // Track-seeded radios in the official Spotify clients include the seed track itself
        // as the first item in the generated session.
        if let Ok(track_id) = TrackId::from_uri(&seed_uri) {
            match self.track(track_id).await {
                Ok(track) => move_seed_track_to_front(&mut tracks, track),
                Err(err) => {
                    tracing::warn!("Failed to fetch track radio seed {seed_uri}: {err:#}");
                }
            }
        }

        Ok(tracks)
    }

    /// Search for items (tracks, artists, albums, playlists) matching a given query
    pub async fn search(&self, query: &str) -> Result<SearchResults> {
        use rspotify::model::SearchType;

        let result = self
            .deref()
            .search_multiple(
                query,
                [
                    SearchType::Track,
                    SearchType::Artist,
                    SearchType::Album,
                    SearchType::Playlist,
                    SearchType::Show,
                    SearchType::Episode,
                ],
                None,
                None,
                Some(10),
                None,
            )
            .await?;

        let tracks = result
            .tracks
            .into_iter()
            .flat_map(|page| page.items)
            .filter_map(Track::try_from_full_track)
            .collect();
        let artists = result
            .artists
            .into_iter()
            .flat_map(|page| page.items)
            .map(std::convert::Into::into)
            .collect();
        let albums = result
            .albums
            .into_iter()
            .flat_map(|page| page.items)
            .filter_map(Album::try_from_simplified_album)
            .collect();
        let playlists = result
            .playlists
            .into_iter()
            .flat_map(|page| page.items)
            .map(std::convert::Into::into)
            .collect();
        let shows = result
            .shows
            .into_iter()
            .flat_map(|page| page.items)
            .map(std::convert::Into::into)
            .collect();
        let episodes = result
            .episodes
            .into_iter()
            .flat_map(|page| page.items)
            .map(std::convert::Into::into)
            .collect();

        Ok(SearchResults {
            tracks,
            artists,
            albums,
            playlists,
            shows,
            episodes,
        })
    }

    /// Search for items of a specific type matching a given query
    pub async fn search_specific_type(
        &self,
        query: &str,
        typ: rspotify::model::SearchType,
    ) -> Result<rspotify::model::SearchResult> {
        Ok(self
            .deref()
            .search(query, typ, None, None, None, None)
            .await?)
    }

    /// Add a playable item to a playlist
    pub async fn add_item_to_playlist(
        &self,
        state: &SharedState,
        playlist_id: PlaylistId<'_>,
        playable_id: PlayableId<'_>,
    ) -> Result<()> {
        // remove all the occurrences of the track to ensure no duplication in the playlist
        self.playlist_remove_all_occurrences_of_items(
            playlist_id.as_ref(),
            [playable_id.as_ref()],
            None,
        )
        .await?;

        let result = self
            .playlist_add_items(playlist_id.as_ref(), [playable_id.as_ref()], None)
            .await;
        // The removal already succeeded even if adding the item back failed.
        let uri = playlist_id.uri();
        let mut data = state.data.write();
        self.in_flight.invalidate(&RequestKey::Context(uri.clone()));
        data.caches.context.remove(&uri);
        result.context("add playlist item after removing existing occurrences")?;
        Ok(())
    }

    /// Remove a track from a playlist
    pub async fn delete_track_from_playlist(
        &self,
        state: &SharedState,
        playlist_id: PlaylistId<'_>,
        track_id: TrackId<'_>,
    ) -> Result<()> {
        // remove all the occurrences of the track to ensure no duplication in the playlist
        self.playlist_remove_all_occurrences_of_items(
            playlist_id.as_ref(),
            [PlayableId::Track(track_id.as_ref())],
            None,
        )
        .await?;

        // After making a delete request, update the playlist in-memory data stored inside the app caches.
        let uri = playlist_id.uri();
        let mut data = state.data.write();
        self.in_flight.invalidate(&RequestKey::Context(uri.clone()));
        if let Some(Context::Playlist { tracks, .. }) = data.caches.context.get_mut(&uri) {
            tracks.retain(|t| t.id != track_id);
        }

        Ok(())
    }

    /// Reorder items in a playlist
    async fn reorder_playlist_items(
        &self,
        state: &SharedState,
        playlist_id: PlaylistId<'_>,
        insert_index: usize,
        range_start: usize,
        range_length: Option<usize>,
        snapshot_id: Option<&str>,
    ) -> Result<()> {
        let insert_before = if insert_index > range_start {
            insert_index + 1
        } else {
            insert_index
        };

        self.playlist_reorder_items(
            playlist_id.clone(),
            Some(range_start as i32),
            Some(insert_before as i32),
            range_length.map(|range_length| range_length as u32),
            snapshot_id,
        )
        .await?;

        let uri = playlist_id.uri();
        let mut data = state.data.write();
        self.in_flight.invalidate(&RequestKey::Context(uri.clone()));
        if let Some(Context::Playlist { tracks, .. }) = data.caches.context.get_mut(&uri) {
            if range_length.unwrap_or(1) != 1
                || range_start >= tracks.len()
                || insert_index >= tracks.len()
            {
                tracing::warn!(%uri, "Cannot apply playlist reorder to cached tracks; invalidating context");
                data.caches.context.remove(&uri);
                return Ok(());
            }
            let track = tracks.remove(range_start);
            tracks.insert(insert_index, track);
        }

        Ok(())
    }

    pub(crate) async fn is_in_library(&self, id: LibraryId<'_>) -> Result<bool> {
        let result = self.library_contains([id]).await?;
        let [contains] = result.as_slice() else {
            anyhow::bail!(
                "Expected one library membership result, received {}",
                result.len()
            );
        };
        Ok(*contains)
    }

    async fn add_to_library(&self, state: &SharedState, item: Item) -> Result<()> {
        let id = match &item {
            Item::Track(track) => LibraryId::Track(track.id.as_ref()),
            Item::Album(album) => LibraryId::Album(album.id.as_ref()),
            Item::Artist(artist) => LibraryId::Artist(artist.id.as_ref()),
            Item::Playlist(playlist) => LibraryId::Playlist(playlist.id.as_ref()),
            Item::Show(show) => LibraryId::Show(show.id.as_ref()),
        };
        if self.is_in_library(id.as_ref()).await? {
            return Ok(());
        }
        self.library_add([id]).await?;

        let user_data = &mut state.data.write().user_data;
        match item {
            Item::Track(track) => {
                self.in_flight
                    .refresh_if_active(&RequestKey::Context(USER_LIKED_TRACKS_URI.to_owned()));
                user_data.saved_tracks.insert(track.id.uri(), track);
            }
            Item::Album(album) => user_data.saved_albums.insert(0, album),
            Item::Artist(artist) => user_data.followed_artists.insert(0, artist),
            Item::Playlist(playlist) => user_data
                .playlists
                .insert(0, PlaylistFolderItem::Playlist(playlist)),
            Item::Show(show) => user_data.saved_shows.insert(0, show),
        }
        Ok(())
    }

    async fn delete_from_library(&self, state: &SharedState, id: ItemId) -> Result<()> {
        let library_id = match &id {
            ItemId::Track(id) => LibraryId::Track(id.as_ref()),
            ItemId::Album(id) => LibraryId::Album(id.as_ref()),
            ItemId::Artist(id) => LibraryId::Artist(id.as_ref()),
            ItemId::Playlist(id) => LibraryId::Playlist(id.as_ref()),
            ItemId::Show(id) => LibraryId::Show(id.as_ref()),
        };
        self.library_remove([library_id]).await?;

        let user_data = &mut state.data.write().user_data;
        match id {
            ItemId::Track(id) => {
                self.in_flight
                    .refresh_if_active(&RequestKey::Context(USER_LIKED_TRACKS_URI.to_owned()));
                user_data.saved_tracks.remove(&id.uri());
            }
            ItemId::Album(id) => user_data.saved_albums.retain(|a| a.id != id),
            ItemId::Artist(id) => user_data.followed_artists.retain(|a| a.id != id),
            ItemId::Playlist(id) => user_data.playlists.retain(|item| match item {
                PlaylistFolderItem::Playlist(p) => p.id != id,
                PlaylistFolderItem::Folder(_) => true,
            }),
            ItemId::Show(id) => user_data.saved_shows.retain(|s| s.id != id),
        }
        Ok(())
    }

    /// Get a track data
    pub async fn track(&self, track_id: TrackId<'_>) -> Result<Track> {
        Track::try_from_full_track(
            self.deref()
                .track(track_id, Some(rspotify::model::Market::FromToken))
                .await?,
        )
        .context("convert FullTrack into Track")
    }

    /// Get a playlist context data
    pub async fn playlist_context(&self, playlist_id: PlaylistId<'_>) -> Result<Context> {
        let playlist_uri = playlist_id.uri();
        tracing::info!("Get playlist context: {}", playlist_uri);

        let playlist = self
            .playlist(
                playlist_id.clone(),
                None,
                Some(rspotify::model::Market::FromToken),
            )
            .await?;

        let tracks = self
            .all_paging_items(
                &format!("playlists/{}/items", playlist_id.id()),
                playlist.items.total as usize,
            )
            .await?
            .into_iter()
            .filter_map(Track::try_from_playlist_item)
            .collect::<Vec<_>>();

        Ok(Context::Playlist {
            playlist: playlist.into(),
            tracks,
        })
    }

    /// Get an album context data
    pub async fn album_context(&self, album_id: AlbumId<'_>) -> Result<Context> {
        let album_uri = album_id.uri();
        tracing::info!("Get album context: {}", album_uri);

        let album = self
            .album(album_id.clone(), Some(rspotify::model::Market::FromToken))
            .await?;

        let total_tracks = album.tracks.total as usize;

        // converts `rspotify::model::FullAlbum` into `state::Album`
        let album: Album = album.into();

        // get the album's tracks
        let tracks = self
            .all_paging_items(&format!("albums/{}/tracks", album_id.id()), total_tracks)
            .await?
            .into_iter()
            .filter_map(|t| {
                // simplified track doesn't have album so
                // we need to manually include one during
                // converting into `state::Track`
                Track::try_from_simplified_track(t).map(|mut t| {
                    t.album = Some(album.clone());
                    t
                })
            })
            .collect::<Vec<_>>();

        Ok(Context::Album { album, tracks })
    }

    /// Get an artist context data
    pub async fn artist_context(&self, artist_id: ArtistId<'_>) -> Result<Context> {
        let artist_uri = artist_id.uri();
        tracing::info!("Get artist context: {}", artist_uri);

        // get the artist's information, including top tracks, related artists, and albums

        let artist = self
            .artist(artist_id.as_ref())
            .await
            .context("get artist")?
            .into();

        #[allow(deprecated)]
        let top_tracks = self
            .artist_top_tracks(artist_id.as_ref(), Some(rspotify::model::Market::FromToken))
            .await
            .context("get artist's top tracks")?
            .into_iter()
            .filter_map(Track::try_from_full_track)
            .collect::<Vec<_>>();

        #[allow(deprecated)]
        let related_artists = self
            .artist_related_artists(artist_id.as_ref())
            .await
            .ok()
            .unwrap_or_default()
            .into_iter()
            .map(std::convert::Into::into)
            .collect::<Vec<_>>();

        let albums = self
            .artist_albums(artist_id.as_ref())
            .await
            .context("get artist's albums")?;

        Ok(Context::Artist {
            artist,
            top_tracks,
            albums,
            related_artists,
        })
    }

    /// Get a show context data
    pub async fn show_context(&self, show_id: ShowId<'_>) -> Result<Context> {
        let show_uri = show_id.uri();
        tracing::info!("Get show context: {}", show_uri);

        let show = self.get_a_show(show_id.clone(), None).await?;

        // get the show's episodes
        let episodes = self
            .all_paging_items::<rspotify::model::SimplifiedEpisode>(
                &format!("shows/{}/episodes", show_id.id()),
                show.episodes.total as usize,
            )
            .await?
            .into_iter()
            .map(std::convert::Into::into)
            .collect::<Vec<_>>();

        // converts `rspotify::model::FullShow` into `state::Show`
        let show: Show = show.into();

        Ok(Context::Show { show, episodes })
    }

    /// Make a GET HTTP request to the Spotify server
    async fn http_get<T>(&self, url: &str, payload: &Query<'_>) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let text = self.api_client.api_get(url, payload).await?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn all_paging_items<T>(&self, base_url: &str, mut count: usize) -> Result<Vec<T>>
    where
        T: serde::de::DeserializeOwned + std::fmt::Debug,
    {
        const PAGE_LIMIT: usize = 50;
        const MAX_PARALLEL: usize = 4;

        let mut all_items = Vec::new();
        let mut offset = 0;
        let mut n_jobs = 1;

        // if count is 0 (i.e., unknown), set it to usize::MAX to fetch until no more items
        if count == 0 {
            count = usize::MAX;
        }

        while offset < count {
            n_jobs = std::cmp::min(n_jobs, (count - offset).div_ceil(PAGE_LIMIT));

            let mut futures = Vec::with_capacity(n_jobs);

            for i in 0..n_jobs {
                let current_offset = offset + i * PAGE_LIMIT;
                let limit_str = PAGE_LIMIT.to_string();
                let offset_str = current_offset.to_string();

                futures.push(async move {
                    let params = Query::from([
                        ("market", "from_token"),
                        ("limit", &limit_str),
                        ("offset", &offset_str),
                    ]);
                    self.http_get::<rspotify::model::Page<T>>(base_url, &params)
                        .await
                });
            }

            let results = futures::future::try_join_all(futures).await?;

            let mut found_partial_page = false;
            for mut page in results {
                if page.items.len() < PAGE_LIMIT {
                    found_partial_page = true;
                }
                all_items.append(&mut page.items);
            }

            if found_partial_page {
                break;
            }

            offset += n_jobs * PAGE_LIMIT;
            // gradually increase the number of parallel jobs, but do not exceed MAX_PARALLEL
            n_jobs = std::cmp::min(n_jobs + 1, MAX_PARALLEL);
        }

        Ok(all_items)
    }

    pub async fn current_playback2(
        &self,
    ) -> Result<Option<rspotify::model::CurrentPlaybackContext>> {
        Ok(self
            .current_playback(
                None,
                Some(&[
                    rspotify::model::AdditionalType::Track,
                    rspotify::model::AdditionalType::Episode,
                ]),
            )
            .await?)
    }

    /// Retrieve the latest playback state
    pub async fn retrieve_current_playback(
        &self,
        state: &SharedState,
        reset_buffered_playback: bool,
    ) -> Result<()> {
        let new_playback = {
            // update the playback state
            let playback = self.current_playback2().await?;
            let mut player = state.player.write();

            let prev_item = player.currently_playing();

            let prev_name = match prev_item {
                Some(rspotify::model::PlayableItem::Track(track)) => track.name.clone(),
                Some(rspotify::model::PlayableItem::Episode(episode)) => episode.name.clone(),
                Some(rspotify::model::PlayableItem::Unknown(_)) | None => String::new(),
            };

            player.playback = playback;
            player.playback_last_updated_time = Some(std::time::Instant::now());

            let curr_item = player.currently_playing();

            let curr_name = match curr_item {
                Some(rspotify::model::PlayableItem::Track(track)) => track.name.clone(),
                Some(rspotify::model::PlayableItem::Episode(episode)) => episode.name.clone(),
                Some(rspotify::model::PlayableItem::Unknown(_)) | None => String::new(),
            };

            let new_playback = prev_name != curr_name && !curr_name.is_empty();
            // check if we need to update the buffered playback
            let needs_update = match (&player.buffered_playback, &player.playback) {
                (Some(bp), Some(p)) => bp.device_id != p.device.id || new_playback,
                (None, None) => false,
                _ => true,
            };

            if reset_buffered_playback || needs_update {
                player.buffered_playback = player.playback.as_ref().map(|p| {
                    let mut playback = PlaybackMetadata::from_playback(p);

                    // handle additional data from the previous buffered state
                    // that is not available in a standard Spotify playback's state
                    if let Some(bp) = &player.buffered_playback {
                        if let Some(volume) = bp.mute_state {
                            playback.volume = Some(volume);
                        }
                        playback.mute_state = bp.mute_state;
                    }
                    playback
                });
            }

            new_playback
        };

        if !new_playback {
            return Ok(());
        }
        self.handle_new_playback_event(state).await?;

        Ok(())
    }

    // Handle new track event
    async fn handle_new_playback_event(&self, state: &SharedState) -> Result<()> {
        let configs = config::get_config();

        let curr_item = {
            let player = state.player.read();
            let Some(track_or_episode) = player.currently_playing() else {
                return Ok(());
            };
            track_or_episode.clone()
        };

        let url = match &curr_item {
            rspotify::model::PlayableItem::Track(track) => {
                if let Some(id) = track
                    .artists
                    .first()
                    .filter(|a| !state.data.read().caches.genres.contains_key(&a.name))
                    .and_then(|a| a.id.as_ref())
                {
                    #[allow(deprecated)]
                    match self.artist(id.as_ref()).await {
                        Ok(artist) if !artist.genres.is_empty() => {
                            state.data.write().caches.genres.insert(
                                artist.name,
                                artist.genres,
                                *TTL_CACHE_DURATION,
                            );
                        }
                        Ok(_) => {}
                        Err(err) => tracing::warn!("Failed to retrieve artist genres: {err:#}"),
                    }
                }
                crate::utils::get_track_album_image_url(track)
            }
            rspotify::model::PlayableItem::Episode(episode) => {
                crate::utils::get_episode_show_image_url(episode)
            }
            rspotify::model::PlayableItem::Unknown(_) => return Ok(()),
        };

        let cache_dir = configs
            .app_config
            .enable_cover_image_cache
            .then(|| configs.cache_folder.join("image"));
        #[cfg_attr(not(feature = "notify"), allow(unused_variables))]
        let cover_path = if let Some(url) = url {
            match self.load_cover(state, url, cache_dir.as_deref()).await {
                Ok(path) => path,
                Err(err) => {
                    tracing::warn!("Failed to load playback cover: {err:#}");
                    None
                }
            }
        } else {
            None
        };

        #[cfg(feature = "notify")]
        if configs.app_config.enable_notify {
            #[cfg(feature = "streaming")]
            if configs.app_config.notify_streaming_only && self.stream_conn.lock().is_none() {
                return Ok(());
            }
            tokio::task::spawn_blocking(move || {
                Self::playback_notification(&curr_item, cover_path.as_deref())
                    .show()
                    .map(|_| ())
            })
            .await??;
        }

        Ok(())
    }

    /// Create a new playlist
    async fn create_new_playlist(
        &self,
        state: &SharedState,
        user_id: UserId<'static>,
        playlist_name: &str,
        public: bool,
        collab: bool,
        desc: &str,
    ) -> Result<()> {
        let playlist: Playlist = self
            .user_playlist_create(
                user_id,
                playlist_name,
                Some(public),
                Some(collab),
                Some(desc),
            )
            .await?
            .into();
        tracing::info!(
            "new playlist (name={},id={}) was successfully created",
            playlist.name,
            playlist.id
        );
        state
            .data
            .write()
            .user_data
            .playlists
            .insert(0, PlaylistFolderItem::Playlist(playlist));
        Ok(())
    }

    #[cfg(feature = "notify")]
    /// Create a notification for a new playback
    fn playback_notification(
        playable: &rspotify::model::PlayableItem,
        cover_img_path: Option<&Path>,
    ) -> notify_rust::Notification {
        let mut n = notify_rust::Notification::new();

        let re = regex::Regex::new(r"\{.*?\}").unwrap();
        // Generate a text described a track from a format string.
        // For example, a format string "{track} - {artists}" will generate
        // a text consisting of the track's name followed by a dash then artists' names.
        let get_text_from_format_str = |format_str: &str| {
            let mut text = String::new();

            let mut ptr = 0;
            for m in re.find_iter(format_str) {
                let s = m.start();
                let e = m.end();

                if ptr < s {
                    text += &format_str[ptr..s];
                }
                ptr = e;
                match m.as_str() {
                    "{track}" => {
                        let name = match playable {
                            rspotify::model::PlayableItem::Track(ref track) => &track.name,
                            rspotify::model::PlayableItem::Episode(ref episode) => &episode.name,
                            rspotify::model::PlayableItem::Unknown(_) => continue,
                        };
                        text += name;
                    }
                    "{artists}" => {
                        if let rspotify::model::PlayableItem::Track(ref track) = playable {
                            text += &crate::utils::map_join(&track.artists, |a| &a.name, ", ");
                        }
                    }
                    "{album}" => match playable {
                        rspotify::model::PlayableItem::Track(ref track) => {
                            text += &track.album.name;
                        }
                        rspotify::model::PlayableItem::Episode(ref episode) => {
                            text += &episode.show.name;
                        }
                        rspotify::model::PlayableItem::Unknown(_) => {}
                    },
                    &_ => {}
                }
            }
            if ptr < format_str.len() {
                text += &format_str[ptr..];
            }

            text
        };

        let configs = config::get_config();

        n.appname("spotify_player")
            .summary(&get_text_from_format_str(
                &configs.app_config.notify_format.summary,
            ))
            .body(&get_text_from_format_str(
                &configs.app_config.notify_format.body,
            ));
        if let Some(path) = cover_img_path.and_then(Path::to_str) {
            n.icon(path);
        }
        if configs.app_config.notify_timeout_in_secs > 0 {
            n.timeout(std::time::Duration::from_secs(
                configs.app_config.notify_timeout_in_secs,
            ));
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if configs.app_config.notify_transient {
            use notify_rust::Hint;
            n.hint(Hint::Transient(true));
        }
        n
    }

    /// Populate the enabled cover caches and return the on-disk icon, if available.
    async fn load_cover(
        &self,
        #[cfg_attr(not(feature = "image"), allow(unused_variables))] state: &SharedState,
        url: &str,
        cache_dir: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        use sha2::{Digest as _, Sha256};

        let path = cache_dir.map(|dir| {
            let key = URL_SAFE_NO_PAD.encode(Sha256::digest(url));
            dir.join(format!("{key}.jpg"))
        });
        #[cfg(feature = "image")]
        let needs_image = !state.data.read().caches.images.contains_key(url);
        #[cfg(not(feature = "image"))]
        let needs_image = false;

        let cached = match &path {
            None if !needs_image => return Ok(None),
            None => None,
            Some(path) if !needs_image => {
                if tokio::fs::try_exists(path).await? {
                    return Ok(Some(path.clone()));
                }
                None
            }
            Some(path) => match tokio::fs::read(path).await {
                Ok(bytes) => Some(bytes),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => {
                    tracing::warn!("Failed to read cached cover {}: {err:#}", path.display());
                    None
                }
            },
        };
        let downloaded = cached.is_none();
        let bytes = match cached {
            Some(bytes) => bytes,
            None => self
                .http
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?
                .to_vec(),
        };

        #[cfg(feature = "image")]
        let bytes = if needs_image {
            let (image, bytes) = tokio::task::spawn_blocking(move || -> Result<_> {
                let image = image::load_from_memory(&bytes).context("decode playback cover")?;
                #[cfg(feature = "pixelate")]
                let image = {
                    let mut image = image;
                    Self::pixelate_image(&mut image);
                    image
                };
                Ok((image, bytes))
            })
            .await??;
            state
                .data
                .write()
                .caches
                .images
                .insert(url.to_owned(), image, *TTL_CACHE_DURATION);
            bytes
        } else {
            bytes
        };

        if let Some(path) = &path {
            if downloaded {
                tokio::fs::write(path, bytes)
                    .await
                    .with_context(|| format!("save playback cover to {}", path.display()))?;
            }
        }
        Ok(path)
    }

    #[cfg(feature = "pixelate")]
    fn pixelate_image(image: &mut image::DynamicImage) {
        let pixels = config::get_config().app_config.cover_img_pixels;
        let pixelated_image = image.resize(pixels, pixels, image::imageops::FilterType::Nearest);
        *image = pixelated_image.resize(
            image.width(),
            image.height(),
            image::imageops::FilterType::Nearest,
        );
    }

    /// Process a list of albums, which includes
    /// - sort albums by the release date
    /// - sort albums by the type if `sort_artist_albums_by_type` config is enabled
    fn process_artist_albums(mut albums: Vec<Album>) -> Vec<Album> {
        albums.sort_by(|x, y| y.release_date.partial_cmp(&x.release_date).unwrap());

        if config::get_config().app_config.sort_artist_albums_by_type {
            fn get_priority(album_type: &str) -> usize {
                match album_type {
                    "album" => 0,
                    "single" => 1,
                    "appears_on" => 2,
                    "compilation" => 3,
                    _ => 4,
                }
            }
            albums.sort_by_key(|a| get_priority(&a.album_type()));
        }

        albums
    }
}

fn move_seed_track_to_front(tracks: &mut Vec<Track>, seed_track: Track) {
    tracks.retain(|track| track.id != seed_track.id);
    tracks.insert(0, seed_track);
}

fn is_not_found_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rspotify::ClientError>(),
            Some(rspotify::ClientError::Http(http_err))
                if matches!(
                    http_err.as_ref(),
                    rspotify::http::HttpError::StatusCode(resp)
                        if resp.status() == reqwest::StatusCode::NOT_FOUND
                )
        )
    })
}

#[cfg(feature = "streaming")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InactiveDeviceAction {
    Play,
    Next,
    Previous,
}

#[cfg(feature = "streaming")]
impl InactiveDeviceAction {
    fn from_request(request: &PlayerRequest, was_playing: bool) -> Option<Self> {
        match request {
            // A toggle on playing audio was intended to pause, not resume.
            PlayerRequest::ResumePause if was_playing => None,
            PlayerRequest::Resume | PlayerRequest::ResumePause => Some(Self::Play),
            PlayerRequest::NextTrack => Some(Self::Next),
            PlayerRequest::PreviousTrack => Some(Self::Previous),
            _ => None,
        }
    }
}

#[cfg(feature = "streaming")]
#[derive(Debug, PartialEq, Eq)]
enum RecoveryOutcome {
    Transferred,
    Active,
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::{
        is_not_found_error, move_seed_track_to_front, spotify::tests::client, AppClient,
        ClientRequest, SharedState, WebApiClient,
    };
    #[cfg(feature = "streaming")]
    use super::{InactiveDeviceAction, PlayerRequest, RecoveryOutcome};
    use crate::state::{Context, ContextId, Item, ItemId, Playlist, Track, TTL_CACHE_DURATION};
    use rspotify::model::{Id, PlayableId, PlayableItem};
    use rspotify::{clients::OAuthClient, model::TrackId};
    #[cfg(feature = "streaming")]
    use wiremock::matchers::{body_json, query_param};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    fn sample_device(id: Option<&str>, is_active: bool) -> rspotify::model::Device {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "is_active": is_active,
            "is_private_session": false,
            "is_restricted": false,
            "name": "spotify-player",
            "type": "Computer",
            "volume_percent": 50
        }))
        .unwrap()
    }

    async fn mock_api_client(server: &MockServer) -> WebApiClient {
        WebApiClient::new(client(server, false).await, None)
    }

    fn sample_track(id: &'static str, name: &str) -> Track {
        Track {
            id: TrackId::from_id(id).unwrap().into_static(),
            name: name.to_string(),
            artists: vec![],
            album: None,
            duration: std::time::Duration::default(),
            explicit: false,
            added_at: 0,
        }
    }

    #[test]
    fn move_seed_track_to_front_prepends_missing_seed() {
        let seed = sample_track("3n3Ppam7vgaVa1iaRUc9Lp", "seed");
        let second = sample_track("4uLU6hMCjMI75M1A2tKUQC", "second");
        let third = sample_track("1301WleyT98MSxVHPZCA6M", "third");
        let mut tracks = vec![second.clone(), third];

        move_seed_track_to_front(&mut tracks, seed.clone());

        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].id, seed.id);
        assert_eq!(tracks[1].id, second.id);
    }

    #[test]
    fn move_seed_track_to_front_reorders_existing_seed_without_duplication() {
        let seed = sample_track("3n3Ppam7vgaVa1iaRUc9Lp", "seed");
        let second = sample_track("4uLU6hMCjMI75M1A2tKUQC", "second");
        let mut tracks = vec![second.clone(), seed.clone()];

        move_seed_track_to_front(&mut tracks, seed.clone());

        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, seed.id);
        assert_eq!(tracks[1].id, second.id);
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn recovery_requires_a_registered_integrated_device_and_no_active_device() {
        use RecoveryOutcome::{Active, Unavailable};

        let server = MockServer::start().await;
        let (client, state, id) = mock_player(&server).await;
        let local = sample_device(Some(&id), false);
        let phone = sample_device(Some("phone"), true);
        for (devices, expected) in [
            (vec![local, phone], Active),
            (vec![sample_device(Some(&id), true)], Active),
            (
                vec![
                    sample_device(None, false),
                    sample_device(Some("other"), false),
                ],
                Unavailable,
            ),
            (vec![], Unavailable),
        ] {
            let _devices = mock_devices(&devices).mount_as_scoped(&server).await;
            let outcome = client
                .recover_playback(&state, InactiveDeviceAction::Play, None)
                .await
                .unwrap();
            assert_eq!(outcome, expected);
        }
    }

    #[cfg(feature = "streaming")]
    #[test]
    fn inactive_device_action_matches_playback_commands() {
        use InactiveDeviceAction::{Next, Play, Previous};
        use PlayerRequest::{
            NextTrack, Pause, PreviousTrack, Repeat, Resume, ResumePause, SeekTrack, Shuffle,
            ToggleMute, Volume,
        };

        for (request, was_playing, expected) in [
            (Resume, false, Some(Play)),
            (ResumePause, false, Some(Play)),
            (ResumePause, true, None),
            (NextTrack, true, Some(Next)),
            (PreviousTrack, false, Some(Previous)),
            (Pause, true, None),
            (Repeat, false, None),
            (Shuffle, false, None),
            (Volume(50), false, None),
            (ToggleMute, false, None),
            (SeekTrack(chrono::Duration::seconds(10)), false, None),
        ] {
            assert_eq!(
                InactiveDeviceAction::from_request(&request, was_playing),
                expected,
                "{request:?}"
            );
        }
    }

    async fn mock_app(server: &MockServer) -> (AppClient, SharedState) {
        use crate::{config, state::State};
        use std::sync::Arc;

        config::init_test_config();
        let state = Arc::new(State::new(false, Arc::default()));
        let client = AppClient {
            http: reqwest::Client::new(),
            in_flight: super::InFlightRequests::default(),
            spotify: Arc::new(super::spotify::Spotify::new()),
            auth_config: super::AuthConfig::default(),
            api_client: mock_api_client(server).await,
            #[cfg(feature = "streaming")]
            stream_conn: Arc::default(),
        };
        (client, state)
    }

    fn playlist_response() -> serde_json::Value {
        serde_json::json!({
            "name": "mix", "id": "mix", "collaborative": false, "snapshot_id": "before",
            "owner": {"id": "user", "href": "", "external_urls": {}},
            "href": "", "external_urls": {}, "followers": {"total": 0}, "images": [],
            "items": {"href": "", "items": [], "limit": 50, "offset": 0, "total": 0}
        })
    }

    fn sample_playlist() -> Playlist {
        serde_json::from_value::<rspotify::model::FullPlaylist>(playlist_response())
            .unwrap()
            .into()
    }

    async fn mock_playlist_load(server: &MockServer, count: u64) {
        let playlist = playlist_response();
        for (url, body) in [
            ("/v1/playlists/mix", &playlist),
            ("/v1/playlists/mix/items", &playlist["items"]),
        ] {
            Mock::given(method("GET"))
                .and(path(url))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(count)
                .mount(server)
                .await;
        }
    }

    #[tokio::test]
    async fn context_dispatch_coalesces_slow_loads_by_uri_and_skips_cached_reads() {
        use rspotify::clients::BaseClient;

        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        mock_playlist_load(&server, 1).await;
        let id = ContextId::Playlist(sample_playlist().id);
        let request = ClientRequest::GetContext(id.clone());
        let top = ContextId::Tracks(crate::state::USER_TOP_TRACKS_ID.clone());
        expect_request(
            &server,
            "GET",
            "/v1/me/top/tracks",
            ResponseTemplate::new(200).set_body_json(&playlist_response()["items"]),
        )
        .await;

        // Hold the first API call before it reaches the wire, across two watcher retries.
        let token = client.get_token();
        let gate = token.lock().await.unwrap();
        let first = client.dispatch_request(&state, request.clone()).unwrap();
        tokio::time::pause();
        for _ in 0..2 {
            tokio::time::advance(std::time::Duration::from_secs(6)).await;
            assert!(client
                .clone()
                .dispatch_request(&state, request.clone())
                .is_none());
        }
        tokio::time::resume();
        let other = client
            .dispatch_request(&state, ClientRequest::GetContext(top.clone()))
            .unwrap();
        drop(gate);
        first.await.unwrap();
        other.await.unwrap();
        assert!(state.data.read().caches.context.contains_key(&id.uri()));
        assert!(state.data.read().caches.context.contains_key(&top.uri()));
        client
            .dispatch_request(&state, request)
            .unwrap()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn context_dispatch_retries_after_cancellation_and_failure() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let id = ContextId::Playlist(sample_playlist().id);
        let request = ClientRequest::GetContext(id.clone());
        let cancelled = client.dispatch_request(&state, request.clone()).unwrap();
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());

        expect_request(
            &server,
            "GET",
            "/v1/playlists/mix",
            ResponseTemplate::new(500),
        )
        .await;
        client
            .dispatch_request(&state, request.clone())
            .unwrap()
            .await
            .unwrap();
        assert!(!state.data.read().caches.context.contains_key(&id.uri()));
        mock_playlist_load(&server, 1).await;
        client
            .dispatch_request(&state, request)
            .unwrap()
            .await
            .unwrap();
        assert!(state.data.read().caches.context.contains_key(&id.uri()));
    }

    #[tokio::test]
    async fn context_replacement_survives_obsolete_completion_after_edit_or_reset() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        mock_playlist_load(&server, 4).await;
        let playlist = sample_playlist();
        let request = ClientRequest::GetContext(ContextId::Playlist(playlist.id.clone()));
        let key = request.dedup_key().unwrap();
        for reset in [false, true] {
            let old = client.in_flight.try_begin(key.clone()).unwrap();
            if reset {
                client.reset_caches(&state);
            } else {
                expect_request(
                    &server,
                    "DELETE",
                    "/v1/playlists/mix/items",
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"snapshot_id": "removed"})),
                )
                .await;
                client
                    .delete_track_from_playlist(
                        &state,
                        playlist.id.as_ref(),
                        TrackId::from_id("first").unwrap(),
                    )
                    .await
                    .unwrap();
            }
            let new = client.in_flight.try_begin(key.clone()).unwrap();
            client
                .handle_request(&state, request.clone(), Some(old))
                .await
                .unwrap();
            assert!(!state
                .data
                .read()
                .caches
                .context
                .contains_key(&playlist.id.uri()));
            assert!(client.in_flight.try_begin(key.clone()).is_none());
            client
                .handle_request(&state, request.clone(), Some(new))
                .await
                .unwrap();
            assert!(state
                .data
                .read()
                .caches
                .context
                .contains_key(&playlist.id.uri()));
        }
    }

    #[tokio::test]
    async fn liked_context_coalesces_pending_refresh_and_publishes_only_current_data() {
        use crate::state::{load_data_from_file_cache, FileCacheKey, USER_LIKED_TRACKS_ID};

        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let id = ContextId::Tracks(USER_LIKED_TRACKS_ID.clone());
        let request = ClientRequest::GetContext(id.clone());
        let key = request.dedup_key().unwrap();
        let mut page = playlist_response()["items"].clone();
        for track in ["initial", "invalidated", "superseded", "latest"] {
            page["items"] = serde_json::json!([{
                "added_at": "2026-01-01T00:00:00Z",
                "track": {
                    "id": track, "name": track, "type": "track", "artists": [], "is_local": false,
                    "track_number": 1, "disc_number": 1, "duration_ms": 60000, "explicit": false,
                    "external_urls": {}, "album": rspotify::model::SimplifiedAlbum::default()
                }
            }]);
            expect_request(
                &server,
                "GET",
                "/v1/me/tracks",
                ResponseTemplate::new(200).set_body_json(&page),
            )
            .await;
        }
        let assert_saved = |expected: &str| {
            let data = state.data.read();
            let track = &data.context_tracks(&id).unwrap()[0];
            assert_eq!(track.name, expected);
            assert!(data.user_data.is_liked_track(track));
            let disk: std::collections::HashMap<String, Track> =
                load_data_from_file_cache(FileCacheKey::SavedTracks, dir.path()).unwrap();
            assert_eq!(disk[&track.id.uri()].name, expected);
        };
        let begin = || client.in_flight.try_begin(key.clone()).unwrap();
        client
            .handle_context_request(&state, &id, begin(), dir.path())
            .await
            .unwrap();
        assert_saved("initial");

        let obsolete = begin();
        client.in_flight.invalidate(&key);
        client
            .handle_context_request(&state, &id, obsolete, dir.path())
            .await
            .unwrap();
        assert_saved("initial");

        let refresh = begin();
        for _ in 0..3 {
            assert!(client.dispatch_request(&state, request.clone()).is_none());
        }
        client
            .handle_context_request(&state, &id, refresh, dir.path())
            .await
            .unwrap();
        assert_saved("latest");
    }

    async fn expect_request(
        server: &MockServer,
        verb: &'static str,
        endpoint: &str,
        response: ResponseTemplate,
    ) {
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(response)
            .up_to_n_times(1)
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn create_playlist_before_user_loads() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let playlist = playlist_response();
        let user = ResponseTemplate::new(200).set_body_json(&playlist["owner"]);
        expect_request(&server, "GET", "/v1/me/", user).await;
        let created = ResponseTemplate::new(201).set_body_json(playlist);
        expect_request(&server, "POST", "/v1/me/playlists", created).await;

        let request = ClientRequest::CreatePlaylist {
            playlist_name: "mix".into(),
            public: false,
            collab: false,
            desc: String::new(),
        };
        client.handle_request(&state, request, None).await.unwrap();
        let data = state.data.read();
        assert!(data.user_data.is_followed_playlist(&sample_playlist()));
    }

    #[tokio::test]
    async fn playlist_follow_needs_no_cached_user_and_unfollow_requires_success() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let playlist = sample_playlist();
        let absent = ResponseTemplate::new(200).set_body_json([false]);
        expect_request(&server, "GET", "/v1/me/library/contains", absent).await;
        expect_request(&server, "PUT", "/v1/me/library", ResponseTemplate::new(204)).await;

        client
            .add_to_library(&state, Item::Playlist(playlist.clone()))
            .await
            .unwrap();
        assert!(state.data.read().user_data.is_followed_playlist(&playlist));
        for (status, success) in [(429, false), (204, true)] {
            expect_request(
                &server,
                "DELETE",
                "/v1/me/library",
                ResponseTemplate::new(status),
            )
            .await;
            let id = ItemId::Playlist(playlist.id.clone());
            assert_eq!(
                client.delete_from_library(&state, id).await.is_ok(),
                success
            );
            assert_eq!(
                state.data.read().user_data.is_followed_playlist(&playlist),
                !success
            );
        }
    }

    #[tokio::test]
    async fn missing_membership_result_does_not_trigger_a_write() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let empty = ResponseTemplate::new(200).set_body_json(Vec::<bool>::new());
        expect_request(&server, "GET", "/v1/me/library/contains", empty).await;
        let result = client
            .add_to_library(&state, Item::Track(sample_track("track", "song")))
            .await;
        assert!(result.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    fn cache_playlist(state: &SharedState, playlist: &Playlist) {
        let tracks = vec![
            sample_track("first", "first"),
            sample_track("second", "second"),
        ];
        state.data.write().caches.context.insert(
            playlist.id.uri(),
            Context::Playlist {
                playlist: playlist.clone(),
                tracks,
            },
            *TTL_CACHE_DURATION,
        );
    }

    #[tokio::test]
    async fn failed_playlist_add_invalidates_only_after_successful_removal() {
        for removed in [false, true] {
            let server = MockServer::start().await;
            let (client, state) = mock_app(&server).await;
            let playlist = sample_playlist();
            cache_playlist(&state, &playlist);
            let response = ResponseTemplate::new(if removed { 200 } else { 403 })
                .set_body_json(serde_json::json!({"snapshot_id": "removed"}));
            expect_request(&server, "DELETE", "/v1/playlists/mix/items", response).await;
            Mock::given(method("POST"))
                .and(path("/v1/playlists/mix/items"))
                .respond_with(ResponseTemplate::new(429))
                .expect(u64::from(removed))
                .mount(&server)
                .await;
            let track = PlayableId::Track(TrackId::from_id("first").unwrap());
            assert!(client
                .add_item_to_playlist(&state, playlist.id.as_ref(), track)
                .await
                .is_err());
            let data = state.data.read();
            assert_eq!(
                data.caches.context.contains_key(&playlist.id.uri()),
                !removed
            );
        }
    }

    #[tokio::test]
    async fn reorder_updates_valid_cache_and_evicts_inconsistent_ranges() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let playlist = sample_playlist();
        Mock::given(method("PUT"))
            .and(path("/v1/playlists/mix/items"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"snapshot_id": "moved"})),
            )
            .mount(&server)
            .await;
        for (from, to, length) in [
            (0, 1, None),
            (1, 0, None),
            (2, 1, None),
            (1, 2, None),
            (0, 1, Some(2)),
        ] {
            cache_playlist(&state, &playlist);
            client
                .reorder_playlist_items(&state, playlist.id.as_ref(), to, from, length, None)
                .await
                .unwrap();
            let data = state.data.read();
            let cached = data.caches.context.get(&playlist.id.uri());
            if from == 2 || to == 2 || length.is_some() {
                assert!(cached.is_none());
            } else {
                let Some(Context::Playlist { tracks, .. }) = cached else {
                    panic!("missing playlist")
                };
                assert_eq!(tracks[0].name, "second");
                assert_eq!(tracks[1].name, "first");
            }
        }
    }

    pub(super) fn local_playback() -> rspotify::model::CurrentPlaybackContext {
        let track = serde_json::from_value(serde_json::json!({
            "name": "Local song", "type": "track", "is_local": true, "artists": [],
            "track_number": 1, "disc_number": 1, "duration_ms": 60000, "explicit": false,
            "external_urls": {}, "album": rspotify::model::SimplifiedAlbum::default()
        }))
        .unwrap();
        rspotify::model::CurrentPlaybackContext {
            device: sample_device(Some("local"), true),
            repeat_state: rspotify::model::RepeatState::Off,
            shuffle_state: false,
            context: None,
            timestamp: chrono::Utc::now(),
            progress: None,
            is_playing: true,
            item: Some(PlayableItem::Track(track)),
            currently_playing_type: rspotify::model::CurrentlyPlayingType::Track,
            actions: rspotify::model::Actions::default(),
        }
    }

    #[tokio::test]
    async fn missing_track_metadata_does_not_require_cover_art() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        state.player.write().playback = Some(local_playback());
        client.handle_new_playback_event(&state).await.unwrap();
        #[cfg(feature = "notify")]
        {
            let player = state.player.read();
            let n = AppClient::playback_notification(player.currently_playing().unwrap(), None);
            assert!(n.summary.contains("Local song"));
            assert_eq!(n.icon, "");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cover_http_errors_are_not_cached() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let err = client
            .load_cover(&state, &server.uri(), Some(dir.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    fn cover_bytes() -> Vec<u8> {
        use base64::Engine as _;
        // 1x1 PNG, including for builds without the image crate.
        base64::engine::general_purpose::STANDARD.decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
        ).unwrap()
    }

    #[tokio::test]
    async fn cover_download_is_reused_across_playbacks() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("{}/cover", server.uri());
        let bytes = cover_bytes();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .expect(1)
            .mount(&server)
            .await;
        for _ in 0..2 {
            let file = client
                .load_cover(&state, &url, Some(dir.path()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(std::fs::read(file).unwrap(), bytes);
            #[cfg(feature = "image")]
            assert!(state.data.write().caches.images.remove(&url).is_some());
        }
    }

    #[tokio::test]
    async fn disabled_disk_cache_only_downloads_for_rendering() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let url = server.uri();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(cover_bytes()))
            .expect(u64::from(cfg!(feature = "image")))
            .mount(&server)
            .await;
        for _ in 0..2 {
            assert!(client
                .load_cover(&state, &url, None)
                .await
                .unwrap()
                .is_none());
        }
    }

    #[cfg(feature = "image")]
    #[tokio::test]
    async fn failed_disk_write_keeps_decoded_image() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let url = server.uri();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(cover_bytes()))
            .expect(1)
            .mount(&server)
            .await;
        assert!(client
            .load_cover(&state, &url, Some(&dir.path().join("missing")))
            .await
            .is_err());
        assert!(state.data.read().caches.images.contains_key(&url));
    }

    #[cfg(feature = "streaming")]
    async fn mock_player(server: &MockServer) -> (AppClient, SharedState, String) {
        let (client, state) = mock_app(server).await;
        let session = client.auth_config.session();
        let device_id = session.device_id().to_string();
        client.spotify.set_session(session).await;
        (client, state, device_id)
    }

    #[cfg(feature = "streaming")]
    fn mock_devices(devices: &[rspotify::model::Device]) -> Mock {
        Mock::given(method("GET"))
            .and(path("/v1/me/player/devices"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"devices": devices})),
            )
            .expect(1)
    }

    #[cfg(feature = "streaming")]
    async fn inactive_player(server: &MockServer) -> (AppClient, SharedState, String) {
        let (client, state, device_id) = mock_player(server).await;
        mock_devices(&[sample_device(Some(&device_id), false)])
            .mount(server)
            .await;
        (client, state, device_id)
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn inactive_player_transfers_before_skipping() {
        for (request, skip) in [
            (PlayerRequest::Resume, None),
            (PlayerRequest::ResumePause, None),
            (PlayerRequest::NextTrack, Some("/v1/me/player/next")),
            (PlayerRequest::PreviousTrack, Some("/v1/me/player/previous")),
        ] {
            let server = MockServer::start().await;
            let (client, state, id) = inactive_player(&server).await;
            Mock::given(method("PUT"))
                .and(path("/v1/me/player"))
                .and(body_json(
                    serde_json::json!({"device_ids": [id], "play": skip.is_none()}),
                ))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            if let Some(skip) = skip {
                Mock::given(method("POST"))
                    .and(path(skip))
                    .and(query_param("device_id", id))
                    .respond_with(ResponseTemplate::new(204))
                    .expect(1)
                    .mount(&server)
                    .await;
            }

            client
                .handle_player_request_with_state(&state, request, None)
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests[1].url.path(), "/v1/me/player");
            assert_eq!(requests.get(2).map(|r| r.url.path()), skip);
        }
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn failed_skip_refreshes_playback_only_after_transfer() {
        for (status, transferred) in [(204, true), (500, false)] {
            let server = MockServer::start().await;
            let (client, state, _) = inactive_player(&server).await;
            Mock::given(method("PUT"))
                .and(path("/v1/me/player"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/me/player/next"))
                .respond_with(ResponseTemplate::new(403))
                .expect(u64::from(transferred))
                .mount(&server)
                .await;
            let refresh = Mock::given(method("GET"))
                .and(path("/v1/me/player"))
                .respond_with(ResponseTemplate::new(204))
                .expect(u64::from(transferred))
                .mount_as_scoped(&server)
                .await;
            let err = client
                .handle_player_request_with_state(&state, PlayerRequest::NextTrack, None)
                .await
                .unwrap_err();
            assert!(err.is::<rspotify::ClientError>());
            if transferred {
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    refresh.wait_until_satisfied(),
                )
                .await
                .unwrap();
            }
        }
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn player_404_invalidates_only_the_failed_playback_even_if_recovery_fails() {
        let server = MockServer::start().await;
        let (client, state, device_id) = inactive_player(&server).await;
        let playback = super::PlaybackMetadata {
            device_id: Some(device_id),
            device_name: "spotify-player".into(),
            is_playing: true,
            volume: Some(50),
            repeat_state: rspotify::model::RepeatState::Off,
            shuffle_state: false,
            mute_state: None,
        };

        Mock::given(method("POST"))
            .and(path("/v1/me/player/next"))
            .respond_with(ResponseTemplate::new(404))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;

        state.player.write().buffered_playback = Some(playback.clone());
        client
            .handle_player_request_with_state(
                &state,
                PlayerRequest::NextTrack,
                Some(playback.clone()),
            )
            .await
            .unwrap_err();
        assert!(state.player.read().buffered_playback.is_none());

        // A different request refreshed the buffer while the failed request was in flight.
        let mut newer = playback.clone();
        newer.is_playing = false;
        state.player.write().buffered_playback = Some(newer.clone());
        let err = client
            .handle_player_request_with_state(&state, PlayerRequest::NextTrack, Some(playback))
            .await
            .unwrap_err();
        assert!(is_not_found_error(&err));
        assert_eq!(state.player.read().buffered_playback, Some(newer));
    }

    #[tokio::test]
    async fn is_not_found_error_matches_only_404_responses() {
        for (status, expected) in [(404, true), (403, false), (500, false)] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/me/player/next"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;

            let client = mock_api_client(&server).await;
            let err: anyhow::Error = client
                .next_track(Some("integrated-id"))
                .await
                .unwrap_err()
                .into();
            assert_eq!(is_not_found_error(&err), expected, "status {status}");
        }

        assert!(!is_not_found_error(&anyhow::anyhow!("no playback found")));
    }
}
