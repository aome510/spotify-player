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

use std::io::Write;

use anyhow::Context as _;
use anyhow::Result;

use librespot_core::SpotifyUri;
#[cfg(feature = "streaming")]
use parking_lot::Mutex;

use rspotify::model::LibraryId;
use rspotify::{http::Query, prelude::*};

mod handlers;
mod middleware;
mod request;
mod spotify;

pub use handlers::*;
use middleware::SpotifyApiMiddleware;
pub use request::*;
use serde::Deserialize;
pub(crate) use spotify::{PkceWebApiClient, WebApiClient};

/// The application's Spotify client
#[derive(Clone)]
pub struct AppClient {
    http: reqwest::Client,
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
            // reset the application's caches
            state.data.write().caches = MemoryCaches::new();
            self.initialize_playback(state, was_playing);
        }

        Ok(())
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
                log::error!("Failed to shutdown old streaming connection: {err:#}");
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

    /// Handle a player request using application state to recover when the integrated device is
    /// registered but inactive (`is_active: false`).
    pub(crate) async fn handle_player_request_with_state(
        &self,
        state: &SharedState,
        request: PlayerRequest,
        playback: Option<PlaybackMetadata>,
    ) -> Result<Option<PlaybackMetadata>> {
        #[cfg(feature = "streaming")]
        if playback.is_none() && state.is_streaming_enabled() {
            if let Some(action) = InactiveDeviceAction::from_request(&request) {
                if let Some(device_id) = self.spotify.session_device_id().await {
                    let devices = self.available_devices().await?;
                    match classify_inactive_device(&devices, &device_id) {
                        InactiveDeviceLookup::IntegratedDevice => {
                            return self
                                .recover_on_inactive_integrated_device(
                                    state, action, &device_id, false,
                                )
                                .await;
                        }
                        InactiveDeviceLookup::ActiveDevicePresent => {
                            // A device is already active even though `buffered_playback` is `None`
                            // (e.g. right after a transfer, or another device started playing while
                            // periodic refresh is disabled). Fetch only playback metadata here so
                            // artwork/notification failures cannot block the command.
                            let refreshed = self
                                .current_playback2()
                                .await?
                                .as_ref()
                                .map(PlaybackMetadata::from_playback);
                            if refreshed.is_some() {
                                return self.handle_player_request(request, refreshed).await;
                            }
                            self.update_playback_non_blocking(state);
                        }
                        InactiveDeviceLookup::Unavailable => {}
                    }
                }
            }
        }

        let explicit_transfer = matches!(request, PlayerRequest::TransferPlayback(..));
        #[cfg(feature = "streaming")]
        let stale_recovery = playback.as_ref().and_then(|p| {
            let action = InactiveDeviceAction::from_stale_request(&request, p.is_playing)?;
            Some((p.device_id.as_deref()?, action))
        });

        match self.handle_player_request(request, playback.clone()).await {
            Ok(playback) => Ok(playback),
            Err(err) if playback.is_some() && is_not_found_error(&err) => {
                // A failed explicit transfer says nothing about the currently buffered device.
                if !explicit_transfer {
                    let mut player = state.player.write();
                    if player.buffered_playback != playback {
                        return Err(err);
                    }
                    // A background refresh otherwise preserves stale flags for the same track and device.
                    player.buffered_playback = None;
                }

                #[cfg(feature = "streaming")]
                if state.is_streaming_enabled() {
                    if let Some((stale_device_id, action)) = stale_recovery {
                        if self.spotify.session_device_id().await.as_deref()
                            == Some(stale_device_id)
                        {
                            match self.available_devices().await {
                                Ok(devices)
                                    if classify_inactive_device(&devices, stale_device_id)
                                        == InactiveDeviceLookup::IntegratedDevice =>
                                {
                                    return self
                                        .recover_on_inactive_integrated_device(
                                            state,
                                            action,
                                            stale_device_id,
                                            true,
                                        )
                                        .await;
                                }
                                Ok(_) => {}
                                Err(dev_err) => {
                                    tracing::warn!(
                                        "Failed to check devices after 404 playback error: {dev_err:#}"
                                    );
                                }
                            }
                        }
                    }
                }

                self.update_playback_non_blocking(state);
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(feature = "streaming")]
    async fn recover_on_inactive_integrated_device(
        &self,
        state: &SharedState,
        action: InactiveDeviceAction,
        device_id: &str,
        refresh_on_err: bool,
    ) -> Result<Option<PlaybackMetadata>> {
        match execute_inactive_device_action(&self.api_client, action, device_id).await {
            Ok(()) => {
                tracing::info!(
                    %device_id,
                    ?action,
                    "Recovered player request on inactive integrated device"
                );
                Ok(None)
            }
            Err(InactiveDeviceError { transferred, err }) => {
                if transferred || refresh_on_err {
                    self.update_playback_non_blocking(state);
                }
                Err(err)
            }
        }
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
    pub(crate) async fn handle_request(
        &self,
        state: &SharedState,
        request: ClientRequest,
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
                let playback = self
                    .handle_player_request_with_state(state, request, playback)
                    .await?;
                state.player.write().buffered_playback = playback;
                self.update_playback_non_blocking(state);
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
                let uri = context.uri();
                // Liked tracks must always be refreshed to keep user_data.saved_tracks in sync.
                let cache_miss = uri != USER_LIKED_TRACKS_URI
                    && !state.data.read().caches.context.contains_key(&uri);
                let is_liked = uri == USER_LIKED_TRACKS_URI;
                if cache_miss || is_liked {
                    let ctx = match context {
                        ContextId::Playlist(playlist_id) => {
                            self.playlist_context(playlist_id).await?
                        }
                        ContextId::Album(album_id) => self.album_context(album_id).await?,
                        ContextId::Artist(artist_id) => self.artist_context(artist_id).await?,
                        ContextId::Tracks(tracks_id) => match tracks_id.uri.as_str() {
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
                                let tracks_hm = tracks
                                    .iter()
                                    .map(|t| (t.id.uri(), t.clone()))
                                    .collect::<HashMap<_, _>>();
                                store_data_into_file_cache(
                                    FileCacheKey::SavedTracks,
                                    &config::get_config().cache_folder,
                                    &tracks_hm,
                                )
                                .context("store user's saved tracks into the cache folder")?;
                                state.data.write().user_data.saved_tracks = tracks_hm;
                                Context::Tracks {
                                    tracks,
                                    desc: "User's liked tracks".to_string(),
                                }
                            }
                            u if u.starts_with("radio:") => Context::Tracks {
                                tracks: self.radio_tracks(u["radio:".len()..].to_string()).await?,
                                desc: tracks_id.kind.clone(),
                            },
                            uri => anyhow::bail!("unsupported Tracks context: {uri}"),
                        },
                        ContextId::Show(show_id) => self.show_context(show_id).await?,
                    };

                    state
                        .data
                        .write()
                        .caches
                        .context
                        .insert(uri, ctx, *TTL_CACHE_DURATION);
                }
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
                let user_id = state
                    .data
                    .read()
                    .user_data
                    .user
                    .as_ref()
                    .map(|u| u.id.clone())
                    .unwrap();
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

        self.playlist_add_items(playlist_id.as_ref(), [playable_id.as_ref()], None)
            .await?;

        // After adding a new track to a playlist, remove the cache of that playlist to force refetching new data
        state.data.write().caches.context.remove(&playlist_id.uri());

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
        if let Some(Context::Playlist { tracks, .. }) = state
            .data
            .write()
            .caches
            .context
            .get_mut(&playlist_id.uri())
        {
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

        // After making a reorder request, update the playlist in-memory data stored inside the app caches.
        if let Some(Context::Playlist { tracks, .. }) = state
            .data
            .write()
            .caches
            .context
            .get_mut(&playlist_id.uri())
        {
            let track = tracks.remove(range_start);
            tracks.insert(insert_index, track);
        }

        Ok(())
    }

    /// Add a Spotify item to current user's library.
    async fn add_to_library(&self, state: &SharedState, item: Item) -> Result<()> {
        // Before adding new item, checks if that item already exists in the library to avoid adding a duplicated item.
        match item {
            Item::Track(track) => {
                let contains = self
                    .library_contains([LibraryId::Track(track.id.as_ref())])
                    .await?;
                if !contains[0] {
                    self.library_add([LibraryId::Track(track.id.as_ref())])
                        .await?;
                    // update the in-memory `user_data`
                    state
                        .data
                        .write()
                        .user_data
                        .saved_tracks
                        .insert(track.id.uri(), track);
                }
            }
            Item::Album(album) => {
                let contains = self
                    .library_contains([LibraryId::Album(album.id.as_ref())])
                    .await?;
                if !contains[0] {
                    self.library_add([LibraryId::Album(album.id.as_ref())])
                        .await?;
                    // update the in-memory `user_data`
                    state.data.write().user_data.saved_albums.insert(0, album);
                }
            }
            Item::Artist(artist) => {
                let follows = self
                    .library_contains([LibraryId::Artist(artist.id.as_ref())])
                    .await?;
                if !follows[0] {
                    self.library_add([LibraryId::Artist(artist.id.as_ref())])
                        .await?;
                    // update the in-memory `user_data`
                    state
                        .data
                        .write()
                        .user_data
                        .followed_artists
                        .insert(0, artist);
                }
            }
            Item::Playlist(playlist) => {
                let user_id = state
                    .data
                    .read()
                    .user_data
                    .user
                    .as_ref()
                    .map(|u| u.id.clone());

                if let Some(_user_id) = user_id {
                    let follows = self
                        .library_contains([LibraryId::Playlist(playlist.id.as_ref())])
                        .await?;
                    if !follows[0] {
                        self.library_add([LibraryId::Playlist(playlist.id.as_ref())])
                            .await?;
                        // update the in-memory `user_data`
                        state
                            .data
                            .write()
                            .user_data
                            .playlists
                            .insert(0, PlaylistFolderItem::Playlist(playlist));
                    }
                }
            }
            Item::Show(show) => {
                let follows = self
                    .library_contains([LibraryId::Show(show.id.as_ref())])
                    .await?;
                if !follows[0] {
                    self.library_add([LibraryId::Show(show.id.as_ref())])
                        .await?;
                    // update the in-memory `user_data`
                    state.data.write().user_data.saved_shows.insert(0, show);
                }
            }
        }
        Ok(())
    }

    // Delete a Spotify item from user's library
    async fn delete_from_library(&self, state: &SharedState, id: ItemId) -> Result<()> {
        match id {
            ItemId::Track(id) => {
                let uri = id.uri();
                self.library_remove([LibraryId::Track(id)]).await?;
                state.data.write().user_data.saved_tracks.remove(&uri);
            }
            ItemId::Album(id) => {
                state
                    .data
                    .write()
                    .user_data
                    .saved_albums
                    .retain(|a| a.id != id);
                self.library_remove([LibraryId::Album(id)]).await?;
            }
            ItemId::Artist(id) => {
                state
                    .data
                    .write()
                    .user_data
                    .followed_artists
                    .retain(|a| a.id != id);
                self.library_remove([LibraryId::Artist(id)]).await?;
            }
            ItemId::Playlist(id) => {
                state
                    .data
                    .write()
                    .user_data
                    .playlists
                    .retain(|item| match item {
                        PlaylistFolderItem::Playlist(p) => p.id != id,
                        PlaylistFolderItem::Folder(_) => true,
                    });
                self.library_remove([LibraryId::Playlist(id)]).await?;
            }
            ItemId::Show(id) => {
                state
                    .data
                    .write()
                    .user_data
                    .saved_shows
                    .retain(|s| s.id != id);
                self.library_remove([LibraryId::Show(id)]).await?;
            }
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

        // retrieve current artist for genres if not in cache
        let curr_artist = match &curr_item {
            rspotify::model::PlayableItem::Track(full_track) => {
                let cached = state
                    .data
                    .read()
                    .caches
                    .genres
                    .contains_key(&full_track.artists[0].name);

                if cached {
                    None
                } else {
                    match &full_track.artists[0].id {
                        Some(id) => self.artist(id.clone()).await.ok(),
                        None => None,
                    }
                }
            }
            rspotify::model::PlayableItem::Episode(_)
            | rspotify::model::PlayableItem::Unknown(_) => None,
        };

        if let Some(artist) = curr_artist {
            #[allow(deprecated)]
            if !artist.genres.is_empty() {
                state.data.write().caches.genres.insert(
                    artist.name,
                    artist.genres,
                    *TTL_CACHE_DURATION,
                );
            }
        }

        let url = match curr_item {
            rspotify::model::PlayableItem::Track(ref track) => {
                crate::utils::get_track_album_image_url(track)
                    .ok_or(anyhow::anyhow!("missing image"))?
            }
            rspotify::model::PlayableItem::Episode(ref episode) => {
                crate::utils::get_episode_show_image_url(episode)
                    .ok_or(anyhow::anyhow!("missing image"))?
            }
            rspotify::model::PlayableItem::Unknown(_) => return Ok(()),
        };

        let filename = (match curr_item {
            rspotify::model::PlayableItem::Track(ref track) => {
                format!(
                    "{}-{}-cover-{}.jpg",
                    track.album.name,
                    track.album.artists.first().unwrap().name,
                    // first 6 characters of the album's id
                    &track.album.id.as_ref().unwrap().id()[..6]
                )
            }
            #[allow(deprecated)]
            rspotify::model::PlayableItem::Episode(ref episode) => {
                format!(
                    "{}-{}-cover-{}.jpg",
                    episode.show.name,
                    episode.show.publisher,
                    // first 6 characters of the show's id
                    &episode.show.id.as_ref().id()[..6]
                )
            }
            rspotify::model::PlayableItem::Unknown(_) => return Ok(()),
        })
        .replace('/', ""); // remove invalid characters from the file's name
        let path = configs.cache_folder.join("image").join(filename);

        if configs.app_config.enable_cover_image_cache {
            self.retrieve_image(url, &path, true).await?;
        }

        #[cfg(feature = "image")]
        if !state.data.read().caches.images.contains_key(url) {
            let bytes = self.retrieve_image(url, &path, false).await?;

            #[cfg(not(feature = "pixelate"))]
            let image =
                image::load_from_memory(&bytes).context("Failed to load image from memory")?;
            #[cfg(feature = "pixelate")]
            let mut image =
                image::load_from_memory(&bytes).context("Failed to load image from memory")?;

            #[cfg(feature = "pixelate")]
            {
                Self::pixelate_image(&mut image);
            }

            state
                .data
                .write()
                .caches
                .images
                .insert(url.to_owned(), image, *TTL_CACHE_DURATION);
        }

        // notify user about the playback's change if any
        #[cfg(all(feature = "notify", feature = "streaming"))]
        if configs.app_config.enable_notify
            && (!configs.app_config.notify_streaming_only || self.stream_conn.lock().is_some())
        {
            Self::notify_new_playback(&curr_item, &path)?;
        }

        #[cfg(all(feature = "notify", not(feature = "streaming")))]
        if configs.app_config.enable_notify {
            Self::notify_new_playback(&curr_item, &path)?;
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
    fn notify_new_playback(
        playable: &rspotify::model::PlayableItem,
        cover_img_path: &std::path::Path,
    ) -> Result<()> {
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
        if cover_img_path.exists() {
            n.icon(cover_img_path.to_str().context("valid cover_img_path")?);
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
        n.show()?;

        Ok(())
    }

    /// Retrieve an image from a `url` or a cached `path`.
    /// If `saved` is specified, the retrieved image is saved to the cached `path`.
    async fn retrieve_image(
        &self,
        url: &str,
        path: &std::path::Path,
        saved: bool,
    ) -> Result<Vec<u8>> {
        if path.exists() {
            tracing::debug!("Retrieving image from file: {}", path.display());
            return Ok(std::fs::read(path)?);
        }

        tracing::info!("Retrieving image from url: {url}");

        let bytes = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("get image from url {url}"))?
            .bytes()
            .await?;

        if saved {
            tracing::info!("Saving the retrieved image into {}", path.display());
            let mut file = std::fs::File::create(path)?;
            file.write_all(&bytes)?;
        }

        Ok(bytes.to_vec())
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

#[cfg(any(feature = "streaming", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InactiveDeviceAction {
    Play,
    Next,
    Previous,
}

#[cfg(any(feature = "streaming", test))]
impl InactiveDeviceAction {
    fn from_request(request: &PlayerRequest) -> Option<Self> {
        match request {
            PlayerRequest::Resume | PlayerRequest::ResumePause => Some(Self::Play),
            PlayerRequest::NextTrack => Some(Self::Next),
            PlayerRequest::PreviousTrack => Some(Self::Previous),
            _ => None,
        }
    }

    /// Recovery action when a buffered playback command failed with 404 (no active device).
    /// Skips `ResumePause` if the stale buffer believed playback was playing, since the
    /// user intended to pause rather than start playback.
    fn from_stale_request(request: &PlayerRequest, was_playing: bool) -> Option<Self> {
        match request {
            PlayerRequest::ResumePause if was_playing => None,
            _ => Self::from_request(request),
        }
    }
}

#[cfg(any(feature = "streaming", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InactiveDeviceLookup {
    /// No device is active and this instance's integrated device is registered.
    IntegratedDevice,
    /// A device is already active; do not transfer playback.
    ActiveDevicePresent,
    /// No device is active and this instance's integrated device is not registered.
    Unavailable,
}

/// Only target the integrated device when no device is active and Spotify already lists it,
/// avoiding hijacking another active device or waking an unregistered one.
#[cfg(any(feature = "streaming", test))]
fn classify_inactive_device(
    devices: &[rspotify::model::Device],
    integrated_id: &str,
) -> InactiveDeviceLookup {
    if devices.iter().any(|d| d.is_active) {
        InactiveDeviceLookup::ActiveDevicePresent
    } else if devices
        .iter()
        .any(|d| d.id.as_deref() == Some(integrated_id))
    {
        InactiveDeviceLookup::IntegratedDevice
    } else {
        InactiveDeviceLookup::Unavailable
    }
}

#[cfg(any(feature = "streaming", test))]
#[derive(Debug)]
struct InactiveDeviceError {
    transferred: bool,
    err: anyhow::Error,
}

#[cfg(any(feature = "streaming", test))]
async fn execute_inactive_device_action(
    api_client: &WebApiClient,
    action: InactiveDeviceAction,
    device_id: &str,
) -> std::result::Result<(), InactiveDeviceError> {
    // For skip actions, transfer without resuming first so Spotify does not briefly play the current track.
    let transfer_play = matches!(action, InactiveDeviceAction::Play);
    api_client
        .transfer_playback(device_id, Some(transfer_play))
        .await
        .map_err(|err| InactiveDeviceError {
            transferred: false,
            err: err.into(),
        })?;

    let follow_up = match action {
        InactiveDeviceAction::Play => return Ok(()),
        InactiveDeviceAction::Next => api_client.next_track(Some(device_id)).await,
        InactiveDeviceAction::Previous => api_client.previous_track(Some(device_id)).await,
    };

    follow_up.map_err(|err| InactiveDeviceError {
        transferred: true,
        err: err.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        classify_inactive_device, execute_inactive_device_action, is_not_found_error,
        move_seed_track_to_front, InactiveDeviceAction, InactiveDeviceLookup, PlayerRequest,
        WebApiClient,
    };
    use crate::state::Track;
    use rspotify::{
        clients::{BaseClient, OAuthClient},
        model::{Device as ApiDevice, TrackId},
        AuthCodePkceSpotify, Config, Credentials, OAuth, Token,
    };
    use std::collections::HashSet;
    use wiremock::{
        matchers::{body_json, method, path, query_param},
        Mock, MockServer, ResponseTemplate,
    };

    fn sample_device(id: Option<&str>, is_active: bool) -> ApiDevice {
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
        let config = Config {
            api_base_url: format!("{}/v1", server.uri()),
            ..Default::default()
        };
        let client = AuthCodePkceSpotify::with_config(
            Credentials::new_pkce("client-id"),
            OAuth::default(),
            config,
        );
        *client.get_token().lock().await.unwrap() = Some(Token {
            access_token: "access-token".to_string(),
            expires_in: chrono::Duration::hours(1),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            scopes: HashSet::new(),
            refresh_token: Some("refresh-token".to_string()),
        });
        WebApiClient::new(client, None)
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

    #[test]
    fn classify_inactive_device_returns_integrated_when_idle() {
        let devices = vec![
            sample_device(Some("other-id"), false),
            sample_device(Some("integrated-id"), false),
        ];

        assert_eq!(
            classify_inactive_device(&devices, "integrated-id"),
            InactiveDeviceLookup::IntegratedDevice
        );
    }

    #[test]
    fn classify_inactive_device_detects_active_device() {
        let devices = vec![
            sample_device(Some("phone-id"), true),
            sample_device(Some("integrated-id"), false),
        ];

        assert_eq!(
            classify_inactive_device(&devices, "integrated-id"),
            InactiveDeviceLookup::ActiveDevicePresent
        );

        let active_integrated = vec![sample_device(Some("integrated-id"), true)];
        assert_eq!(
            classify_inactive_device(&active_integrated, "integrated-id"),
            InactiveDeviceLookup::ActiveDevicePresent
        );
    }

    #[test]
    fn classify_inactive_device_returns_unavailable_for_missing_or_idless_devices() {
        let devices = vec![
            sample_device(None, false),
            sample_device(Some("other-id"), false),
        ];

        assert_eq!(
            classify_inactive_device(&devices, "integrated-id"),
            InactiveDeviceLookup::Unavailable
        );
        assert_eq!(
            classify_inactive_device(&[], "integrated-id"),
            InactiveDeviceLookup::Unavailable
        );
    }

    #[test]
    fn inactive_device_action_matches_playback_commands() {
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::Resume),
            Some(InactiveDeviceAction::Play)
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::ResumePause),
            Some(InactiveDeviceAction::Play)
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::NextTrack),
            Some(InactiveDeviceAction::Next)
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::PreviousTrack),
            Some(InactiveDeviceAction::Previous)
        );

        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::Pause),
            None
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::Repeat),
            None
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::Shuffle),
            None
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::Volume(50)),
            None
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::ToggleMute),
            None
        );
        assert_eq!(
            InactiveDeviceAction::from_request(&PlayerRequest::SeekTrack(
                chrono::Duration::seconds(10)
            )),
            None
        );

        // Stale-playback recovery must not start playing when the user intended to pause.
        assert_eq!(
            InactiveDeviceAction::from_stale_request(&PlayerRequest::ResumePause, true),
            None
        );
        assert_eq!(
            InactiveDeviceAction::from_stale_request(&PlayerRequest::ResumePause, false),
            Some(InactiveDeviceAction::Play)
        );
        assert_eq!(
            InactiveDeviceAction::from_stale_request(&PlayerRequest::NextTrack, true),
            Some(InactiveDeviceAction::Next)
        );
    }

    #[tokio::test]
    async fn inactive_device_resume_and_resume_pause_transfer_with_play() {
        for request in [PlayerRequest::Resume, PlayerRequest::ResumePause] {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .and(path("/v1/me/player"))
                .and(body_json(serde_json::json!({
                    "device_ids": ["integrated-id"],
                    "play": true
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let client = mock_api_client(&server).await;
            let action = InactiveDeviceAction::from_request(&request).unwrap();
            execute_inactive_device_action(&client, action, "integrated-id")
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn inactive_device_next_and_previous_transfer_paused_then_skip() {
        for (request, skip_path) in [
            (PlayerRequest::NextTrack, "/v1/me/player/next"),
            (PlayerRequest::PreviousTrack, "/v1/me/player/previous"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .and(path("/v1/me/player"))
                .and(body_json(serde_json::json!({
                    "device_ids": ["integrated-id"],
                    "play": false
                })))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path(skip_path))
                .and(query_param("device_id", "integrated-id"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let client = mock_api_client(&server).await;
            let action = InactiveDeviceAction::from_request(&request).unwrap();
            execute_inactive_device_action(&client, action, "integrated-id")
                .await
                .unwrap();

            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].url.path(), "/v1/me/player");
            assert_eq!(requests[1].url.path(), skip_path);
        }
    }

    #[tokio::test]
    async fn inactive_device_skip_failure_tracks_whether_transfer_succeeded() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/me/player/next"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_api_client(&server).await;
        let err =
            execute_inactive_device_action(&client, InactiveDeviceAction::Next, "integrated-id")
                .await
                .unwrap_err();
        assert!(err.transferred);
        assert!(err.err.is::<rspotify::ClientError>());

        let failing_transfer_server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&failing_transfer_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/me/player/next"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&failing_transfer_server)
            .await;

        let client = mock_api_client(&failing_transfer_server).await;
        let err =
            execute_inactive_device_action(&client, InactiveDeviceAction::Next, "integrated-id")
                .await
                .unwrap_err();
        assert!(!err.transferred);
        assert!(err.err.is::<rspotify::ClientError>());
    }

    #[tokio::test]
    #[cfg(feature = "streaming")]
    async fn player_404_invalidates_only_the_failed_playback_even_if_recovery_fails() {
        use crate::{config, state::State};
        use std::sync::Arc;

        config::set_config(config::Configs {
            app_config: Default::default(),
            keymap_config: Default::default(),
            theme_config: Default::default(),
            cache_folder: std::env::temp_dir()
                .join(format!("spotify-player-{}", std::process::id())),
        });
        let state = Arc::new(State::new(false, Default::default()));
        let server = MockServer::start().await;
        let client = super::AppClient {
            http: reqwest::Client::new(),
            spotify: Arc::new(super::spotify::Spotify::new()),
            auth_config: Default::default(),
            api_client: mock_api_client(&server).await,
            stream_conn: Default::default(),
        };
        let session = client.auth_config.session();
        let device_id = session.device_id().to_string();
        client.spotify.set_session(session).await;
        let playback = super::PlaybackMetadata {
            device_id: Some(device_id.clone()),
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
        Mock::given(method("GET"))
            .and(path("/v1/me/player/devices"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "devices": [sample_device(Some(&device_id), false)]
            })))
            .expect(1)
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
