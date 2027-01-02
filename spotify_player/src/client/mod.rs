use std::{
    collections::HashSet,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::state::Lyrics;
use crate::{auth, config};
use crate::{
    auth::AuthConfig,
    state::{
        Album, AlbumId, Artist, ArtistId, Category, Context, ContextId, Device, Item, ItemId,
        Playback, PlaybackMetadata, PlaybackUpdate, Playlist, PlaylistId, SearchResults,
        SharedState, Show, ShowId, Track, TrackId, UserId, TTL_CACHE_DURATION,
        USER_LIKED_TRACKS_URI, USER_RECENTLY_PLAYED_TRACKS_URI, USER_TOP_TRACKS_URI,
    },
};

use anyhow::Context as _;
use anyhow::Result;
use futures::{stream::FuturesOrdered, StreamExt as _};

use librespot_core::SpotifyUri;
#[cfg(feature = "streaming")]
use parking_lot::Mutex;

use rspotify::model::{LibraryId, Page};
use rspotify::{http::Query, prelude::*};

mod dispatcher;
mod handlers;
mod middleware;
mod request;
mod response;
mod spotify;

pub use dispatcher::RequestDispatcher;
pub use handlers::*;
pub use request::*;
use response::{ClientResponse, PlaylistChange};
use serde::Deserialize;
pub(crate) use spotify::{PkceWebApiClient, WebApiClient};

#[derive(Clone, Debug)]
pub struct PlaybackInit {
    resume: bool,
    retired_device_id: Option<String>,
    streaming: bool,
}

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
        let client = rspotify::AuthCodePkceSpotify::with_config(
            rspotify::Credentials { id, secret: None },
            // ncspot's app registers only this URI, whatever `login_redirect_uri` says.
            build_oauth(auth::NCSPOT_REDIRECT_URI.to_string()),
            config,
        );
        return Ok(WebApiClient::new(client, None)
            .with_ncspot_middleware(configs.app_config.api_rate_limit_retries)?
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
    let fallback = rspotify::AuthCodePkceSpotify::with_config(
        rspotify::Credentials {
            id: auth::NCSPOT_CLIENT_ID.to_string(),
            secret: None,
        },
        build_oauth(auth::NCSPOT_REDIRECT_URI.to_string()),
        fallback_config,
    );

    Ok(WebApiClient::new(primary, Some(fallback))
        .with_ncspot_middleware(configs.app_config.api_rate_limit_retries)?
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

    /// Discover existing playback before trying to connect a device on startup or reconnect.
    async fn initialize_playback(&self, init: PlaybackInit) -> Result<ClientResponse> {
        let retired_device_id = init.retired_device_id.as_deref();
        let resume = init.resume;
        for attempt in 1..=3 {
            // Only retries need to wait for Spotify to register the device.
            if attempt > 1 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            if let Some(playback) = self
                .current_playback2()
                .await?
                .filter(|p| retired_device_id.is_none_or(|id| p.device.id.as_deref() != Some(id)))
            {
                tracing::info!("Playback already exists, skipping device connection.");
                return Ok(ClientResponse::CurrentPlayback(Some(Box::new(playback))));
            }

            let device_id = match self
                .find_available_device(init.streaming, retired_device_id)
                .await
            {
                Ok(Some(id)) => id,
                Ok(None) => continue,
                Err(err) => {
                    tracing::error!("Failed to find an available device: {err:#}");
                    continue;
                }
            };
            tracing::info!(%device_id, resume, attempt, "Trying to connect to device");
            if let Err(err) = self.transfer_playback(&device_id, Some(false)).await {
                tracing::warn!(%device_id, "Connection failed: {err:#}");
                continue;
            }
            tracing::info!(%device_id, "Connection succeeded!");
            if resume {
                if let Err(err) = self.resume_playback(Some(&device_id), None).await {
                    tracing::warn!("Failed to resume playback after reconnect: {err:#}");
                }
            }
            return Ok(ClientResponse::PlaybackInvalidated(Ok(())));
        }
        Ok(ClientResponse::CurrentPlayback(None))
    }

    /// Connect the session. Callers with a UI or daemon start playback initialization
    /// after invalidating any caches belonging to the previous session.
    pub async fn new_session(
        &self,
        state: Option<&SharedState>,
        reauth: bool,
    ) -> Result<PlaybackInit> {
        // Capture whether playback was active *before* tearing down any existing streaming
        // connection. Shutting down the old `librespot` spirc pauses playback Spotify-side
        // (and a broken session leaves it paused too), so we use this to resume on the new
        // device rather than reconnecting in a paused state.
        let was_playing = state.is_some_and(|state| {
            state
                .player
                .read()
                .playback
                .as_ref()
                .is_some_and(|p| p.is_playing)
        });

        let session = self.auth_config.session();
        let creds = auth::get_creds(&self.auth_config, reauth, true).context("get credentials")?;

        let streaming = match state {
            #[cfg(feature = "streaming")]
            Some(state) if state.is_streaming_enabled() => {
                self.new_streaming_connection(state.clone(), session.clone(), creds)
                    .await
                    .context("new streaming connection")?;
                true
            }
            _ => {
                session
                    .connect(creds, true)
                    .await
                    .context("connect to a session")?;
                false
            }
        };

        // Keep the invalid session visible to the watcher until a replacement connects.
        let retired_device_id = self.spotify.set_session(session).await;
        tracing::info!("Used a new session for Spotify client.");

        if let Err(err) = self.refresh_token().await {
            tracing::warn!("Failed to refresh auth token after creating a new session: {err:#}");
        }

        Ok(PlaybackInit {
            resume: was_playing,
            retired_device_id: retired_device_id.filter(|_| streaming),
            streaming,
        })
    }

    /// Create a new streaming connection
    #[cfg(feature = "streaming")]
    pub async fn new_streaming_connection(
        &self,
        state: SharedState,
        session: librespot_core::Session,
        creds: librespot_core::authentication::Credentials,
    ) -> Result<()> {
        let (new_conn, vis_bands) =
            crate::streaming::new_connection(self.clone(), state.clone(), session, creds).await?;
        let mut stream_conn = self.stream_conn.lock();
        // shutdown old streaming connection and replace it with a new connection
        if let Some(conn) = stream_conn.as_ref() {
            if let Err(err) = conn.shutdown() {
                tracing::error!("Failed to shut down old streaming connection: {err:#}");
            }
        }
        *stream_conn = Some(new_conn);
        *state.vis_bands.lock() = vis_bands;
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

    async fn execute_player_command(
        &self,
        request: PlayerRequest,
        playback: Option<PlaybackMetadata>,
        #[cfg(feature = "streaming")] streaming: bool,
    ) -> Result<ClientResponse> {
        #[cfg(feature = "streaming")]
        let action = InactiveDeviceAction::from_request(
            &request,
            playback.as_ref().is_some_and(|p| p.is_playing),
        )
        .filter(|_| streaming);

        #[cfg(feature = "streaming")]
        let needs_snapshot = playback.is_none();
        #[cfg(feature = "streaming")]
        let playback = if let (None, Some(action)) = (&playback, action) {
            match self.recover_playback(action, None).await? {
                RecoveryOutcome::Transferred(result) => {
                    return Ok(ClientResponse::PlaybackInvalidated(result))
                }
                RecoveryOutcome::Active => {
                    let current = self.current_playback2().await?;
                    current.as_ref().map(PlaybackMetadata::from_playback)
                }
                RecoveryOutcome::Unavailable => None,
            }
        } else {
            playback
        };

        let explicit_transfer = matches!(request, PlayerRequest::TransferPlayback(..));
        let starting = matches!(request, PlayerRequest::StartPlayback(..));
        match self.handle_player_request(request, playback.as_ref()).await {
            #[cfg(feature = "streaming")]
            Ok(_) if needs_snapshot => Ok(ClientResponse::PlaybackInvalidated(Ok(()))),
            Ok(Some(update)) => Ok(ClientResponse::PlayerUpdated(update)),
            Ok(None) => Ok(ClientResponse::PlaybackInvalidated(Ok(()))),
            Err(error)
                if !explicit_transfer && playback.is_some() && is_not_found_error(&error) =>
            {
                // Recover at most once. Discovery can turn a tentative play into a pause.
                #[cfg(feature = "streaming")]
                if let Some(action) = action.filter(|_| !needs_snapshot) {
                    match self.recover_playback(action, playback.as_ref()).await {
                        Ok(RecoveryOutcome::Transferred(result)) => {
                            return Ok(ClientResponse::PlaybackInvalidated(result))
                        }
                        Err(err) => return Ok(ClientResponse::PlaybackNotFound(err)),
                        Ok(_) => {}
                    }
                }
                Ok(ClientResponse::PlaybackNotFound(error))
            }
            // Playback may have started even if the subsequent shuffle request failed.
            Err(err) if starting => Ok(ClientResponse::PlaybackInvalidated(Err(err))),
            Err(err) => Err(err),
        }
    }

    #[cfg(feature = "streaming")]
    async fn recover_playback(
        &self,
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
        self.transfer_playback(&id, Some(play)).await?;
        let result = match action {
            InactiveDeviceAction::Play => Ok(()),
            InactiveDeviceAction::Next => self.next_track(Some(&id)).await,
            InactiveDeviceAction::Previous => self.previous_track(Some(&id)).await,
        };
        // The device changed even if the follow-up skip failed.
        if result.is_ok() {
            tracing::info!(device_id = %id, ?action, "Recovered playback on inactive integrated device");
        }
        Ok(RecoveryOutcome::Transferred(result.map_err(Into::into)))
    }

    /// `None` means the new track or device must be read from Spotify.
    pub async fn handle_player_request(
        &self,
        request: PlayerRequest,
        playback: Option<&PlaybackMetadata>,
    ) -> Result<Option<PlaybackUpdate>> {
        let active = || playback.context("no playback found");
        let device_id = playback.and_then(|p| p.device_id.as_deref());
        let update = match request {
            PlayerRequest::TransferPlayback(device_id) => {
                let playing = playback.is_some_and(|p| p.is_playing);
                self.transfer_playback(&device_id, Some(playing)).await?;
                return Ok(None);
            }
            PlayerRequest::StartPlayback(p, shuffle) => {
                self.start_playback(p, device_id).await?;
                // The integrated player can ignore the initial shuffle state.
                if let Some(playback) = playback {
                    self.shuffle(shuffle.unwrap_or(playback.shuffle_state), device_id)
                        .await?;
                }
                return Ok(None);
            }
            PlayerRequest::NextTrack => {
                self.next_track(active()?.device_id.as_deref()).await?;
                return Ok(None);
            }
            PlayerRequest::PreviousTrack => {
                self.previous_track(active()?.device_id.as_deref()).await?;
                return Ok(None);
            }
            PlayerRequest::Resume => {
                if !active()?.is_playing {
                    self.resume_playback(device_id, None).await?;
                }
                PlaybackUpdate::Playing(true)
            }
            PlayerRequest::Pause => {
                if active()?.is_playing {
                    self.pause_playback(device_id).await?;
                }
                PlaybackUpdate::Playing(false)
            }
            PlayerRequest::ResumePause => {
                let was_playing = active()?.is_playing;
                if was_playing {
                    self.pause_playback(device_id).await?;
                } else {
                    self.resume_playback(device_id, None).await?;
                }
                PlaybackUpdate::Playing(!was_playing)
            }
            PlayerRequest::SeekTrack(position) => {
                self.seek_track(position, active()?.device_id.as_deref())
                    .await?;
                PlaybackUpdate::Seek(position)
            }
            PlayerRequest::SeekBy(offset) => {
                let playback = active()?;
                let target = playback
                    .progress
                    .context("playback has no progress")?
                    .checked_add(&offset)
                    .context("invalid seek position")?
                    .max(chrono::Duration::zero());
                let position = playback.duration.map_or(target, |end| target.min(end));
                self.seek_track(position, device_id).await?;
                PlaybackUpdate::Seek(position)
            }
            PlayerRequest::Repeat => {
                let next_repeat_state = match active()?.repeat_state {
                    rspotify::model::RepeatState::Off => rspotify::model::RepeatState::Track,
                    rspotify::model::RepeatState::Track => rspotify::model::RepeatState::Context,
                    rspotify::model::RepeatState::Context => rspotify::model::RepeatState::Off,
                };

                self.repeat(next_repeat_state, device_id).await?;

                PlaybackUpdate::Repeat(next_repeat_state)
            }
            PlayerRequest::Shuffle => {
                let shuffle = !active()?.shuffle_state;
                self.shuffle(shuffle, device_id).await?;
                PlaybackUpdate::Shuffle(shuffle)
            }
            PlayerRequest::Volume(volume) => {
                active()?.volume.context("playback has no volume")?;
                self.volume(volume, device_id).await?;
                PlaybackUpdate::Volume(u32::from(volume))
            }
            PlayerRequest::ChangeVolume(offset) => {
                let current = active()?.volume.context("playback has no volume")?;
                let volume = current.saturating_add_signed(offset).min(100) as u8;
                self.volume(volume, device_id).await?;
                PlaybackUpdate::Volume(u32::from(volume))
            }
            PlayerRequest::ToggleMute => match active()?.mute_state {
                None => {
                    let volume = active()?.volume.context("playback has no volume")?;
                    self.volume(0, device_id).await?;
                    PlaybackUpdate::Mute(volume)
                }
                Some(volume) => {
                    self.volume(volume as u8, device_id).await?;
                    PlaybackUpdate::Volume(volume)
                }
            },
        };
        Ok(Some(update))
    }

    async fn handle_request(
        &self,
        request: ClientRequest,
        playback: Option<PlaybackMetadata>,
        #[cfg(feature = "streaming")] streaming: bool,
    ) -> Result<ClientResponse> {
        use ClientResponse as Response;
        Ok(match request {
            ClientRequest::GetBrowseCategories => {
                Response::BrowseCategories(self.browse_categories().await?)
            }
            ClientRequest::GetBrowseCategoryPlaylists(category) => {
                let playlists = self.browse_category_playlists(&category.id).await?;
                Response::BrowseCategoryPlaylists {
                    category_id: category.id,
                    playlists,
                }
            }
            ClientRequest::GetLyrics { track_id } => Response::Lyrics {
                track_uri: track_id.uri(),
                lyrics: self.lyrics(track_id).await?,
            },
            ClientRequest::GetCurrentUser => {
                Response::CurrentUser(Box::new(self.current_user().await?))
            }
            ClientRequest::InitializePlayback(init) => self.initialize_playback(init).await?,
            ClientRequest::Player(command) => {
                self.execute_player_command(
                    command,
                    playback,
                    #[cfg(feature = "streaming")]
                    streaming,
                )
                .await?
            }
            ClientRequest::Connect { device_id, reply } => {
                let result = self
                    .transfer_playback(&device_id, None)
                    .await
                    .map_err(Into::into);
                let success = result.is_ok();
                if reply.send(result).is_err() {
                    tracing::warn!("Socket closed before device transfer completed");
                }
                if success {
                    Response::PlaybackInvalidated(Ok(()))
                } else {
                    Response::Done
                }
            }
            ClientRequest::GetCurrentPlayback => {
                Response::CurrentPlayback(self.current_playback2().await?.map(Box::new))
            }
            ClientRequest::GetDevices => {
                #[allow(unused_mut)]
                let mut devices = self
                    .available_devices()
                    .await?
                    .into_iter()
                    .filter_map(Device::try_from_device)
                    .collect();
                #[cfg(feature = "streaming")]
                if streaming {
                    self.ensure_integrated_device(&mut devices).await;
                }
                Response::Devices(devices)
            }
            ClientRequest::GetLibrary(LibraryCollection::Playlists) => {
                Response::UserPlaylists(self.current_user_playlists().await?)
            }
            ClientRequest::GetLibrary(LibraryCollection::FollowedArtists) => {
                Response::UserFollowedArtists(self.current_user_followed_artists().await?)
            }
            ClientRequest::GetLibrary(LibraryCollection::SavedAlbums) => {
                Response::UserSavedAlbums(self.current_user_saved_albums().await?)
            }
            ClientRequest::GetLibrary(LibraryCollection::SavedShows) => {
                Response::UserSavedShows(self.current_user_saved_shows().await?)
            }
            ClientRequest::GetContext(id) => self.get_context(id).await?,
            ClientRequest::Search(query) => {
                let result = self.search(&query).await;
                Response::Search { query, result }
            }
            ClientRequest::AddPlayableToQueue(playable_id) => {
                self.add_item_to_queue(playable_id, None).await?;
                Response::Done
            }
            ClientRequest::AddPlayableToPlaylist(playlist_id, playable_id) => {
                self.add_item_to_playlist(playlist_id, playable_id).await?
            }
            ClientRequest::AddAlbumToQueue(album_id) => {
                let album_context = self.album_context(album_id).await?;

                if let Context::Album { album: _, tracks } = album_context {
                    for track in tracks {
                        self.add_item_to_queue(PlayableId::Track(track.id), None)
                            .await?;
                    }
                }
                Response::Done
            }
            ClientRequest::DeleteTrackFromPlaylist(playlist_id, track_id) => {
                self.delete_track_from_playlist(playlist_id, track_id)
                    .await?
            }
            ClientRequest::AddToLibrary(item) => self.add_to_library(item).await?,
            ClientRequest::DeleteFromLibrary(id) => self.delete_from_library(id).await?,
            ClientRequest::ToggleLiked(_) => {
                anyhow::bail!("dispatcher did not resolve ToggleLiked")
            }
            ClientRequest::GetCurrentUserQueue => {
                Response::CurrentUserQueue(Box::new(self.current_user_queue().await?))
            }
            ClientRequest::ReorderPlaylistItems {
                playlist_id,
                insert_index,
                range_start,
                range_length,
                snapshot_id,
            } => {
                self.reorder_playlist_items(
                    playlist_id,
                    insert_index,
                    range_start,
                    range_length,
                    snapshot_id.as_deref(),
                )
                .await?
            }
            ClientRequest::CreatePlaylist {
                user_id,
                playlist_name,
                public,
                collab,
                desc,
            } => {
                let user_id = match user_id {
                    Some(id) => id,
                    None => {
                        self.current_user()
                            .await
                            .context("get user for playlist creation")?
                            .id
                    }
                };
                let playlist = self
                    .create_new_playlist(
                        user_id,
                        playlist_name.as_str(),
                        public,
                        collab,
                        desc.as_str(),
                    )
                    .await?;
                Response::AddedToLibrary(Box::new(Item::Playlist(playlist)))
            }
        })
    }

    async fn get_context(&self, id: ContextId) -> Result<ClientResponse> {
        let uri = id.uri();
        let context = match id {
            ContextId::Playlist(id) => self.playlist_context(id).await?,
            ContextId::Album(id) => self.album_context(id).await?,
            ContextId::Artist(id) => self.artist_context(id).await?,
            ContextId::Show(id) => self.show_context(id).await?,
            ContextId::Tracks(id) => match uri.as_str() {
                USER_TOP_TRACKS_URI => Context::Tracks {
                    tracks: self.current_user_top_tracks().await?,
                    desc: "User's top tracks".to_string(),
                },
                USER_RECENTLY_PLAYED_TRACKS_URI => Context::Tracks {
                    tracks: self.current_user_recently_played_tracks().await?,
                    desc: "User's recently played tracks".to_string(),
                },
                USER_LIKED_TRACKS_URI => Context::Tracks {
                    tracks: self.current_user_saved_tracks().await?,
                    desc: "User's liked tracks".to_string(),
                },
                u if u.starts_with("radio:") => Context::Tracks {
                    tracks: self.radio_tracks(u["radio:".len()..].to_string()).await?,
                    desc: id.kind,
                },
                uri => anyhow::bail!("unsupported Tracks context: {uri}"),
            },
        };
        Ok(ClientResponse::Context {
            uri,
            context: Box::new(context),
        })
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
    async fn find_available_device(
        &self,
        streaming: bool,
        retired_device_id: Option<&str>,
    ) -> Result<Option<String>> {
        let mut devices = self.available_devices().await?;
        if let Some(id) = retired_device_id {
            devices.retain(|d| d.id.as_deref() != Some(id));
        }

        // if there is an active device, return it
        if let Some(d) = devices.iter().find(|d| d.is_active) {
            #[cfg(feature = "streaming")]
            if retired_device_id.is_some() && d.id != self.spotify.session_device_id().await {
                // The devices endpoint may see remote playback before /me/player catches up.
                return Ok(None);
            }
            return Ok(d.id.clone());
        }

        #[allow(unused_mut)]
        let mut devices = devices
            .into_iter()
            .filter_map(Device::try_from_device)
            .collect::<Vec<_>>();

        #[cfg(feature = "streaming")]
        if streaming {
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
            .all_paging_items::<rspotify::model::SavedTrack>("me/tracks", 50, None, None)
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
        let tracks = self
            .all_paging_items::<rspotify::model::FullTrack>("me/top/tracks", 50, None, Some(limit))
            .await?;

        Ok(tracks
            .into_iter()
            .filter_map(Track::try_from_full_track)
            .collect())
    }

    /// Get all playlists of the current user
    pub async fn current_user_playlists(&self) -> Result<Vec<Playlist>> {
        let playlists = self
            .all_paging_items::<rspotify::model::SimplifiedPlaylist>("me/playlists", 50, None, None)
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
            .all_paging_items::<rspotify::model::SavedAlbum>("me/albums", 50, None, None)
            .await?;

        // Converts `rspotify::model::SavedAlbum` into `state::Album`
        Ok(albums.into_iter().map(Album::from).collect())
    }

    /// Get all saved shows of the current user
    pub async fn current_user_saved_shows(&self) -> Result<Vec<Show>> {
        let shows = self
            .all_paging_items::<rspotify::model::Show>("me/shows", 50, None, None)
            .await?;

        Ok(shows.into_iter().map(|s| s.show.into()).collect())
    }

    /// Get all albums of an artist
    pub async fn artist_albums(&self, artist_id: ArtistId<'_>) -> Result<Vec<Album>> {
        let url = format!(
            "artists/{}/albums?include_groups=album,single",
            artist_id.id()
        );
        // Development-mode clients reject artist album pages larger than 10.
        let page_size = if self.api_client.get_uses_ncspot(&url) {
            50
        } else {
            10
        };
        let albums = self
            .all_paging_items::<rspotify::model::SimplifiedAlbum>(&url, page_size, None, None)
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
    async fn add_item_to_playlist(
        &self,
        playlist_id: PlaylistId<'_>,
        playable_id: PlayableId<'_>,
    ) -> Result<ClientResponse> {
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
        Ok(ClientResponse::PlaylistUpdated {
            playlist_uri: playlist_id.uri(),
            change: PlaylistChange::Invalidate(
                result
                    .map(|_| ())
                    .context("add playlist item after removing existing occurrences"),
            ),
        })
    }

    /// Remove a track from a playlist
    async fn delete_track_from_playlist(
        &self,
        playlist_id: PlaylistId<'_>,
        track_id: TrackId<'static>,
    ) -> Result<ClientResponse> {
        // remove all the occurrences of the track to ensure no duplication in the playlist
        self.playlist_remove_all_occurrences_of_items(
            playlist_id.as_ref(),
            [PlayableId::Track(track_id.as_ref())],
            None,
        )
        .await?;

        Ok(ClientResponse::PlaylistUpdated {
            playlist_uri: playlist_id.uri(),
            change: PlaylistChange::Removed(track_id),
        })
    }

    /// Reorder items in a playlist
    async fn reorder_playlist_items(
        &self,
        playlist_id: PlaylistId<'_>,
        insert_index: usize,
        range_start: usize,
        range_length: Option<usize>,
        snapshot_id: Option<&str>,
    ) -> Result<ClientResponse> {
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

        Ok(ClientResponse::PlaylistUpdated {
            playlist_uri: playlist_id.uri(),
            change: PlaylistChange::Reordered {
                from: range_start,
                to: insert_index,
                length: range_length.unwrap_or(1),
            },
        })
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

    async fn add_to_library(&self, item: Item) -> Result<ClientResponse> {
        let id = item.library_id();
        if self.is_in_library(id.as_ref()).await? {
            return Ok(ClientResponse::Done);
        }
        self.library_add([id]).await?;
        Ok(ClientResponse::AddedToLibrary(Box::new(item)))
    }

    async fn delete_from_library(&self, id: ItemId) -> Result<ClientResponse> {
        self.library_remove([id.library_id()]).await?;
        Ok(ClientResponse::DeletedFromLibrary(id))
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

        let mut playlist = self
            .playlist(
                playlist_id.clone(),
                None,
                Some(rspotify::model::Market::FromToken),
            )
            .await?;

        let tracks = self
            .all_paging_items(
                &format!("playlists/{}/items", playlist_id.id()),
                100,
                Some(&mut playlist.items),
                None,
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

        let mut album = self
            .album(album_id.clone(), Some(rspotify::model::Market::FromToken))
            .await?;

        let tracks = self
            .all_paging_items(
                &format!("albums/{}/tracks", album_id.id()),
                50,
                Some(&mut album.tracks),
                None,
            )
            .await?;
        let album: Album = album.into();
        let tracks = tracks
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

        let mut show = self
            .get_a_show(show_id.clone(), Some(rspotify::model::Market::FromToken))
            .await?;

        // get the show's episodes
        let episodes = self
            .all_paging_items(
                &format!("shows/{}/episodes", show_id.id()),
                50,
                Some(&mut show.episodes),
                None,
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

    /// Collect offset pages in order, draining an embedded first page when available.
    async fn all_paging_items<T>(
        &self,
        base_url: &str,
        mut page_size: usize,
        first_page: Option<&mut Page<T>>,
        max_items: Option<usize>,
    ) -> Result<Vec<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        const MAX_PARALLEL: usize = 4;

        let mut all_items = Vec::new();
        let mut offset = 0;
        let mut end = max_items.unwrap_or(usize::MAX);
        let mut n_jobs = 1;

        // A metadata response can contain just the count, not a usable first page.
        if let Some(page) = first_page.filter(|p| p.offset == 0) {
            if page.total == 0 {
                return Ok(all_items);
            }
            if page.limit > 0
                && !page.items.is_empty()
                && (page.next.is_some() || page.total <= page.limit)
            {
                end = end.min(page.total as usize);
                offset = next_page_offset(page)?.unwrap_or(end);
                all_items = std::mem::take(&mut page.items);
                n_jobs = 2;
            }
        }

        'paging: while offset < end {
            let offsets = (offset..end).step_by(page_size).take(n_jobs);
            // An earlier page can invalidate later requests, including their errors.
            let mut pages = FuturesOrdered::from_iter(offsets.map(|start| async move {
                let limit = page_size.min(end - start).to_string();
                let start = start.to_string();
                let params = Query::from([
                    ("market", "from_token"),
                    ("limit", &limit),
                    ("offset", &start),
                ]);
                self.http_get::<Page<T>>(base_url, &params).await
            }));
            while let Some(result) = pages.next().await {
                let mut page = result?;
                if page.offset as usize != offset {
                    anyhow::bail!(
                        "Unexpected page offset {} for {base_url}, expected {offset}",
                        page.offset
                    );
                }
                end = end.min(page.total as usize);
                all_items.append(&mut page.items);
                let Some(next) = next_page_offset(&page)? else {
                    break 'paging;
                };
                let stride = next - offset;
                offset = next;
                if offset >= end {
                    break 'paging;
                }
                if stride != page_size {
                    // Replan misaligned offsets, but don't treat one short page as a new limit.
                    page_size = page_size.min(page.limit as usize);
                    break;
                }
            }
            n_jobs = (n_jobs + 1).min(MAX_PARALLEL);
        }
        if let Some(max_items) = max_items {
            all_items.truncate(max_items);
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
        user_id: UserId<'static>,
        playlist_name: &str,
        public: bool,
        collab: bool,
        desc: &str,
    ) -> Result<Playlist> {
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
        Ok(playlist)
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
            #[cfg(feature = "image")]
            let ext = "png";
            #[cfg(not(feature = "image"))]
            let ext = "jpg";
            dir.join(format!("{key}.{ext}"))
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
        let bytes = {
            const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
            // FreeDesktop notification daemons require PNG/SVG/XPM icons rather than JPEG.
            let encode_png = path.is_some() && downloaded && !bytes.starts_with(PNG_SIGNATURE);
            if needs_image || encode_png {
                let (image, bytes) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let image = image::load_from_memory(&bytes).context("decode playback cover")?;
                    // Encode before pixelating so on-disk notification icons stay unpixelated.
                    let bytes = if encode_png {
                        let mut png = std::io::Cursor::new(Vec::new());
                        image
                            .write_to(&mut png, image::ImageFormat::Png)
                            .context("encode playback cover as PNG")?;
                        png.into_inner()
                    } else {
                        bytes
                    };
                    #[cfg(feature = "pixelate")]
                    let image = if needs_image {
                        let mut image = image;
                        Self::pixelate_image(&mut image);
                        image
                    } else {
                        image
                    };
                    Ok((image, bytes))
                })
                .await??;
                if needs_image {
                    state.data.write().caches.images.insert(
                        url.to_owned(),
                        image,
                        *TTL_CACHE_DURATION,
                    );
                }
                bytes
            } else {
                bytes
            }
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

// A page may be short, and rspotify removes null entries. Use Spotify's continuation
// offset, but keep sending requests to the configured endpoint with its original filters.
fn next_page_offset<T: serde::de::DeserializeOwned>(page: &Page<T>) -> Result<Option<usize>> {
    let Some(next) = &page.next else {
        return Ok(None);
    };
    let url = reqwest::Url::parse(next).context("invalid Spotify next page URL")?;
    let offset = url
        .query_pairs()
        .find(|(key, _)| key == "offset")
        .context("missing Spotify next page offset")?
        .1
        .parse::<usize>()
        .context("invalid Spotify next page offset")?;
    if page.limit == 0 || offset <= page.offset as usize {
        anyhow::bail!("Non-advancing Spotify page at offset {}", page.offset);
    }
    Ok(Some(offset))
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
#[derive(Debug)]
enum RecoveryOutcome {
    Transferred(Result<()>),
    Active,
    Unavailable,
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(feature = "streaming")]
    use super::{is_not_found_error, InactiveDeviceAction, RecoveryOutcome};
    use super::{
        move_seed_track_to_front, spotify::tests::client, AppClient, ClientRequest, PlayerRequest,
        RequestDispatcher, SharedState, WebApiClient,
    };
    use crate::state::{Context, Item, ItemId, Playlist, Track, TTL_CACHE_DURATION};
    use rspotify::model::{Id, PlayableId, PlayableItem, TrackId};
    #[cfg(feature = "streaming")]
    use wiremock::matchers::body_json;
    use wiremock::{
        matchers::{method, path, query_param},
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

    pub(super) fn sample_track(id: &'static str) -> Track {
        Track {
            id: TrackId::from_id(id).unwrap(),
            name: id.to_string(),
            artists: vec![],
            album: None,
            duration: std::time::Duration::default(),
            explicit: false,
            added_at: 0,
        }
    }

    #[test]
    fn radio_starts_with_exactly_one_seed_and_preserves_track_order() {
        for ids in [vec!["a", "b"], vec!["a", "seed", "b"]] {
            let mut tracks = ids.into_iter().map(sample_track).collect();
            move_seed_track_to_front(&mut tracks, sample_track("seed"));
            let ids: Vec<_> = tracks.iter().map(|track| track.id.id()).collect();
            assert_eq!(ids, ["seed", "a", "b"]);
        }
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn recovery_requires_a_registered_integrated_device_and_no_active_device() {
        use RecoveryOutcome::{Active, Unavailable};

        let server = MockServer::start().await;
        let (client, _, id) = mock_player(&server).await;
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
                .recover_playback(InactiveDeviceAction::Play, None)
                .await
                .unwrap();
            assert!(matches!(
                (outcome, expected),
                (Active, Active) | (Unavailable, Unavailable)
            ));
        }
    }

    pub(crate) async fn mock_app(server: &MockServer) -> (AppClient, SharedState) {
        use crate::{config, state::State};
        use std::sync::Arc;

        config::init_test_config();
        let state = Arc::new(State::new(false, Arc::default()));
        let client = AppClient {
            http: reqwest::Client::new(),
            spotify: Arc::new(super::spotify::Spotify::new()),
            auth_config: super::AuthConfig::default(),
            api_client: WebApiClient::new(client(server, false).await, None),
            #[cfg(feature = "streaming")]
            stream_conn: Arc::default(),
        };
        client
            .spotify
            .set_session(client.auth_config.session())
            .await;
        (client, state)
    }

    pub(super) fn playlist_response() -> serde_json::Value {
        serde_json::json!({
            "name": "mix", "id": "mix", "collaborative": false, "snapshot_id": "before",
            "owner": {"id": "user", "href": "", "external_urls": {}},
            "href": "", "external_urls": {}, "followers": {"total": 0}, "images": [],
            "items": {"href": "", "items": [], "limit": 50, "offset": 0, "total": 0}
        })
    }

    fn page_response(
        offset: usize,
        limit: usize,
        total: usize,
        items: impl serde::Serialize,
    ) -> serde_json::Value {
        let end = offset + limit;
        serde_json::json!({
            "href": "", "offset": offset, "limit": limit, "total": total, "items": items,
            "next": (end < total).then(|| format!("https://api.spotify.com/v1/items?offset={end}"))
        })
    }

    async fn expect_page(
        server: &MockServer,
        url: &str,
        offset: usize,
        limit: usize,
        body: serde_json::Value,
    ) {
        Mock::given(method("GET"))
            .and(path(url))
            .and(query_param("offset", offset.to_string()))
            .and(query_param("limit", limit.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn pagination_reuses_playlist_items_and_preserves_order_across_pages() {
        let server = MockServer::start().await;
        let (app, _) = mock_app(&server).await;
        let mut playlist = playlist_response();
        let mut track = serde_json::to_value(local_playback()).unwrap()["item"].take();
        let mut page = |offset: usize, limit: usize| {
            let items: Vec<_> = (offset..offset + limit)
                .map(|i| {
                    track["id"] = i.to_string().into();
                    serde_json::json!({"is_local": false, "item": track})
                })
                .collect();
            page_response(offset, limit, 548, items)
        };
        playlist["items"] = page(0, 100);
        expect_get(&server, "/v1/playlists/mix", playlist).await;
        for offset in (100..548).step_by(100) {
            let limit = 100.min(548 - offset);
            let mut response = ResponseTemplate::new(200).set_body_json(page(offset, limit));
            if offset == 100 {
                response = response.set_delay(std::time::Duration::from_millis(30));
            }
            Mock::given(method("GET"))
                .and(path("/v1/playlists/mix/items"))
                .and(query_param("offset", offset.to_string()))
                .and(query_param("limit", limit.to_string()))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        let Context::Playlist { tracks, .. } = app
            .playlist_context(rspotify::model::PlaylistId::from_id("mix").unwrap())
            .await
            .unwrap()
        else {
            panic!("expected playlist")
        };
        assert_eq!(tracks.len(), 548);
        assert!(tracks
            .iter()
            .enumerate()
            .all(|(i, t)| t.id.id() == i.to_string()));
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn pagination_bounds_requests_by_total_and_cap() {
        for (total, cap, limits) in [
            (100, Some(0), vec![]),
            (100, Some(10), vec![10]),
            (100, Some(51), vec![50, 1]),
            (50, None, vec![50]),
            (51, None, vec![50, 1]),
        ] {
            let server = MockServer::start().await;
            let (app, _) = mock_app(&server).await;
            let mut offset = 0;
            for limit in limits {
                let end = offset + limit;
                let page = page_response(offset, limit, total, (offset..end).collect::<Vec<_>>());
                expect_page(&server, "/v1/me/top/tracks", offset, limit, page).await;
                offset = end;
            }
            let items = app
                .all_paging_items::<usize>("me/top/tracks", 50, None, cap)
                .await
                .unwrap();
            assert_eq!(items, (0..offset).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn pagination_uses_server_stride_even_when_null_items_are_filtered() {
        let server = MockServer::start().await;
        let (app, _) = mock_app(&server).await;
        expect_get(
            &server,
            "/v1/me/tracks",
            page_response(0, 2, 4, [Some(1), None]),
        )
        .await;
        expect_page(
            &server,
            "/v1/me/tracks",
            2,
            2,
            page_response(2, 2, 4, [3, 4]),
        )
        .await;
        assert_eq!(
            app.all_paging_items::<usize>("me/tracks", 50, None, None)
                .await
                .unwrap(),
            [1, 3, 4]
        );
    }

    #[tokio::test]
    async fn pagination_follows_the_next_offset_when_a_page_is_short() {
        for embedded in [true, false] {
            let server = MockServer::start().await;
            let (app, _) = mock_app(&server).await;
            let mut first = page_response(0, 2, 5, [1, 2]);
            first["limit"] = 50.into();
            let mut page = if embedded {
                Some(serde_json::from_value(first).unwrap())
            } else {
                expect_get(&server, "/v1/albums/id/tracks", first).await;
                None
            };
            expect_page(
                &server,
                "/v1/albums/id/tracks",
                2,
                3,
                page_response(2, 3, 5, [3, 4, 5]),
            )
            .await;
            let items = app
                .all_paging_items::<usize>("albums/id/tracks", 50, page.as_mut(), None)
                .await
                .unwrap();
            assert_eq!(items, [1, 2, 3, 4, 5]);
        }

        // A short page inside a parallel batch discards misaligned prefetched pages without shrinking page_size.
        let server = MockServer::start().await;
        let (app, _) = mock_app(&server).await;
        let mut first = serde_json::from_value(page_response(0, 2, 6, [1, 2])).unwrap();
        let mut short = page_response(2, 1, 6, [3]);
        short["limit"] = 2.into();
        // The obsolete prefetch may be cancelled before it reaches the server.
        Mock::given(method("GET"))
            .and(path("/v1/albums/id/tracks"))
            .and(query_param("offset", "4"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_response(4, 2, 6, [5, 6])))
            .expect(0..=1)
            .mount(&server)
            .await;
        for (offset, limit, body) in [
            (2, 2, short),
            (3, 2, page_response(3, 2, 6, [4, 5])),
            (5, 1, page_response(5, 1, 6, [6])),
        ] {
            expect_page(&server, "/v1/albums/id/tracks", offset, limit, body).await;
        }
        assert_eq!(
            app.all_paging_items::<usize>("albums/id/tracks", 2, Some(&mut first), None)
                .await
                .unwrap(),
            [1, 2, 3, 4, 5, 6]
        );
    }

    #[tokio::test]
    async fn pagination_does_not_truncate_uncapped_results_when_total_shrinks() {
        let server = MockServer::start().await;
        let (app, _) = mock_app(&server).await;
        let mut first = serde_json::from_value(page_response(0, 2, 6, [1, 2])).unwrap();
        let mut shrunk = page_response(2, 2, 6, [3, 4]);
        shrunk["total"] = 3.into();
        // The speculative request fails before the earlier page makes it obsolete.
        Mock::given(method("GET"))
            .and(path("/v1/albums/id/tracks"))
            .and(query_param("offset", "2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(shrunk)
                    .set_delay(std::time::Duration::from_millis(30)),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/albums/id/tracks"))
            .and(query_param("offset", "4"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            app.all_paging_items::<usize>("albums/id/tracks", 2, Some(&mut first), None)
                .await
                .unwrap(),
            [1, 2, 3, 4]
        );
    }

    #[tokio::test]
    async fn pagination_fetches_offset_zero_when_embedded_page_is_count_only() {
        let server = MockServer::start().await;
        let (app, _) = mock_app(&server).await;
        let mut count_only =
            serde_json::from_value(page_response(0, 0, 2, Vec::<usize>::new())).unwrap();
        expect_page(
            &server,
            "/v1/albums/id/tracks",
            0,
            50,
            page_response(0, 50, 2, [1, 2]),
        )
        .await;
        assert_eq!(
            app.all_paging_items::<usize>("albums/id/tracks", 50, Some(&mut count_only), None)
                .await
                .unwrap(),
            [1, 2]
        );
    }

    #[tokio::test]
    async fn pagination_does_not_return_partial_results_on_failure() {
        let server = MockServer::start().await;
        let (app, _) = mock_app(&server).await;
        let mut page = serde_json::from_value(page_response(0, 1, 2, [1])).unwrap();
        expect_status(&server, "GET", "/v1/albums/id/tracks", 500).await;
        assert!(app
            .all_paging_items::<usize>("albums/id/tracks", 50, Some(&mut page), None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn pagination_artist_albums_uses_initial_get_route() {
        let primary = MockServer::start().await;
        let ncspot = MockServer::start().await;
        let (mut app, _) = mock_app(&primary).await;
        app.api_client = WebApiClient::new(
            client(&primary, false).await,
            Some(client(&ncspot, false).await),
        );
        for (server, limit) in [(&primary, "10"), (&ncspot, "50")] {
            Mock::given(method("GET"))
                .and(path("/v1/artists/artist/albums"))
                .and(query_param("limit", limit))
                .and(query_param("include_groups", "album,single"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page_response(
                    0,
                    50,
                    0,
                    Vec::<usize>::new(),
                )))
                .expect(1)
                .mount(server)
                .await;
        }
        let artist = rspotify::model::ArtistId::from_id("artist").unwrap();
        app.artist_albums(artist.as_ref()).await.unwrap();
        app.api_client = app
            .api_client
            .with_ncspot_only_get_endpoints(vec!["artists/".into()]);
        app.artist_albums(artist).await.unwrap();
        assert_eq!(primary.received_requests().await.unwrap().len(), 1);
    }

    fn sample_playlist() -> Playlist {
        serde_json::from_value::<rspotify::model::FullPlaylist>(playlist_response())
            .unwrap()
            .into()
    }

    pub(crate) async fn expect_request(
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

    pub(super) async fn expect_get(
        server: &MockServer,
        endpoint: &str,
        body: impl serde::Serialize,
    ) {
        expect_request(
            server,
            "GET",
            endpoint,
            ResponseTemplate::new(200).set_body_json(body),
        )
        .await;
    }

    pub(super) async fn expect_status(
        server: &MockServer,
        verb: &'static str,
        endpoint: &str,
        status: u16,
    ) {
        expect_request(server, verb, endpoint, ResponseTemplate::new(status)).await;
    }

    #[tokio::test]
    async fn create_playlist_before_user_loads() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let playlist = playlist_response();
        expect_get(&server, "/v1/me/", &playlist["owner"]).await;
        let created = ResponseTemplate::new(201).set_body_json(playlist);
        expect_request(&server, "POST", "/v1/me/playlists", created).await;

        let request = ClientRequest::CreatePlaylist {
            user_id: None,
            playlist_name: "mix".into(),
            public: false,
            collab: false,
            desc: String::new(),
        };
        RequestDispatcher::new(&client, &state)
            .execute(request)
            .await
            .unwrap();
        let data = state.data.read();
        assert!(data.user_data.is_followed_playlist(&sample_playlist()));
    }

    #[tokio::test]
    async fn playlist_follow_needs_no_cached_user_and_unfollow_requires_success() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let playlist = sample_playlist();
        expect_get(&server, "/v1/me/library/contains", [false]).await;
        expect_status(&server, "PUT", "/v1/me/library", 204).await;

        let mut dispatcher = RequestDispatcher::new(&client, &state);
        dispatcher
            .execute(ClientRequest::AddToLibrary(Item::Playlist(
                playlist.clone(),
            )))
            .await
            .unwrap();
        assert!(state.data.read().user_data.is_followed_playlist(&playlist));
        for (status, success) in [(429, false), (204, true)] {
            expect_status(&server, "DELETE", "/v1/me/library", status).await;
            let id = ItemId::Playlist(playlist.id.clone());
            assert_eq!(
                dispatcher
                    .execute(ClientRequest::DeleteFromLibrary(id))
                    .await
                    .is_ok(),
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
        let (client, _) = mock_app(&server).await;
        expect_get(&server, "/v1/me/library/contains", Vec::<bool>::new()).await;
        let result = client
            .add_to_library(Item::Track(sample_track("track")))
            .await;
        assert!(result.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    fn cache_playlist(state: &SharedState, playlist: &Playlist) {
        let tracks = vec![sample_track("first"), sample_track("second")];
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
            assert!(RequestDispatcher::new(&client, &state)
                .execute(ClientRequest::AddPlayableToPlaylist(
                    playlist.id.clone(),
                    track
                ))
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
            RequestDispatcher::new(&client, &state)
                .execute(ClientRequest::ReorderPlaylistItems {
                    playlist_id: playlist.id.clone(),
                    insert_index: to,
                    range_start: from,
                    range_length: length,
                    snapshot_id: None,
                })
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

    pub(crate) fn local_playback() -> rspotify::model::CurrentPlaybackContext {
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
    async fn startup_finds_existing_playback_without_waiting_or_polling_again() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        expect_get(&server, "/v1/me/player", local_playback()).await;

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            RequestDispatcher::new(&client, &state).execute(ClientRequest::InitializePlayback(
                super::PlaybackInit {
                    resume: false,
                    retired_device_id: None,
                    streaming: false,
                },
            )),
        )
        .await
        .expect("existing playback should be available before the first retry")
        .unwrap();
        assert!(state.player.read().playback.is_some());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn reconnect_ignores_only_the_retired_device_in_playback_and_devices() {
        let server = MockServer::start().await;
        let (client, state, old) = mock_player(&server).await;
        let previous = client.spotify.session().await;
        assert!(client.spotify.set_session(previous.clone()).await.is_none());
        previous.shutdown();
        let session = client.auth_config.session();
        let current = session.device_id().to_string();
        let retired_device_id = client.spotify.set_session(session).await;
        assert_eq!(retired_device_id.as_ref(), Some(&old));

        {
            let _devices = mock_devices(&[
                sample_device(Some(&old), true),
                sample_device(Some("phone"), true),
            ])
            .mount_as_scoped(&server)
            .await;
            assert_eq!(
                client
                    .find_available_device(true, retired_device_id.as_deref())
                    .await
                    .unwrap(),
                None
            );
        }
        let mut playback = local_playback();
        playback.device.id = Some(old);
        mock_devices(&[playback.device.clone()])
            .mount(&server)
            .await;
        expect_get(&server, "/v1/me/player", playback).await;
        expect_transfer(&server, &current, false).await;
        RequestDispatcher::new(&client, &state)
            .execute(ClientRequest::InitializePlayback(super::PlaybackInit {
                resume: false,
                retired_device_id: retired_device_id.clone(),
                streaming: true,
            }))
            .await
            .unwrap();
        assert!(state.player.read().playback.is_none());

        for device in ["phone", current.as_str()] {
            let mut playback = local_playback();
            playback.device.id = Some(device.to_string());
            expect_get(&server, "/v1/me/player", playback).await;
            RequestDispatcher::new(&client, &state)
                .execute(ClientRequest::InitializePlayback(super::PlaybackInit {
                    resume: true,
                    retired_device_id: retired_device_id.clone(),
                    streaming: true,
                }))
                .await
                .unwrap();
            let player = state.player.read();
            assert_eq!(
                player.playback.as_ref().unwrap().device.id.as_deref(),
                Some(device)
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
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
    async fn jpeg_cover_is_cached_as_png() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("{}/cover.jpg", server.uri());

        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2,
            2,
            image::Rgb([10, 20, 30]),
        ));
        let mut jpeg = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg_bytes = jpeg.into_inner();
        assert_eq!(
            image::guess_format(&jpeg_bytes).unwrap(),
            image::ImageFormat::Jpeg
        );

        Mock::given(method("GET"))
            .and(path("/cover.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(jpeg_bytes))
            .expect(1)
            .mount(&server)
            .await;

        let first = client
            .load_cover(&state, &url, Some(dir.path()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.extension().and_then(|e| e.to_str()), Some("png"));
        let saved = std::fs::read(&first).unwrap();
        assert!(saved.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(
            image::guess_format(&saved).unwrap(),
            image::ImageFormat::Png
        );
        #[cfg(feature = "notify")]
        {
            let item = local_playback().item.unwrap();
            let n = AppClient::playback_notification(&item, Some(&first));
            assert!(n.icon.ends_with(".png"));
        }

        // Reusing from disk must not re-fetch.
        assert!(state.data.write().caches.images.remove(&url).is_some());
        let second = client
            .load_cover(&state, &url, Some(dir.path()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, first);

        // Even when already cached in memory, a missing disk cache file must be saved as PNG.
        let dir2 = tempfile::tempdir().unwrap();
        let url2 = format!("{}/cover2.jpg", server.uri());
        let mut jpeg2 = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpeg2, image::ImageFormat::Jpeg).unwrap();
        Mock::given(method("GET"))
            .and(path("/cover2.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(jpeg2.into_inner()))
            .expect(1)
            .mount(&server)
            .await;
        state
            .data
            .write()
            .caches
            .images
            .insert(url2.clone(), img, *TTL_CACHE_DURATION);
        let written = client
            .load_cover(&state, &url2, Some(dir2.path()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(written.extension().and_then(|e| e.to_str()), Some("png"));
        assert!(std::fs::read(&written)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n"));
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
        let device_id = client.spotify.session().await.device_id().to_string();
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
    async fn expect_transfer(server: &MockServer, id: &str, play: bool) {
        Mock::given(method("PUT"))
            .and(path("/v1/me/player"))
            .and(body_json(
                serde_json::json!({"device_ids": [id], "play": play}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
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
    async fn toggle_discovered_as_pause_does_not_resume_on_404() {
        let server = MockServer::start().await;
        let (client, state, id) = mock_player(&server).await;
        let mut playback = local_playback();
        playback.device = sample_device(Some(&id), true);
        mock_devices(&[playback.device.clone()])
            .up_to_n_times(1)
            .mount(&server)
            .await;
        expect_get(&server, "/v1/me/player", playback).await;
        expect_status(&server, "PUT", "/v1/me/player/pause", 404).await;
        // A second recovery would see the device as inactive and transfer with play=true.
        mock_devices(&[sample_device(Some(&id), false)])
            .with_priority(10)
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let err = RequestDispatcher::new(&client, &state)
            .execute(ClientRequest::Player(PlayerRequest::ResumePause))
            .await
            .unwrap_err();
        assert!(is_not_found_error(&err));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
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
            expect_transfer(&server, &id, skip.is_none()).await;
            if let Some(skip) = skip {
                Mock::given(method("POST"))
                    .and(path(skip))
                    .and(query_param("device_id", id))
                    .respond_with(ResponseTemplate::new(204))
                    .expect(1)
                    .mount(&server)
                    .await;
            }

            RequestDispatcher::new(&client, &state)
                .execute(ClientRequest::Player(request))
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests[1].url.path(), "/v1/me/player");
            assert_eq!(requests.get(2).map(|r| r.url.path()), skip);
        }
    }

    #[cfg(feature = "streaming")]
    #[tokio::test]
    async fn failed_skip_preserves_the_transfer_or_skip_error() {
        for (status, transferred) in [(204, true), (500, false)] {
            let server = MockServer::start().await;
            let (client, state, _) = inactive_player(&server).await;
            expect_status(&server, "PUT", "/v1/me/player", status).await;
            Mock::given(method("POST"))
                .and(path("/v1/me/player/next"))
                .respond_with(ResponseTemplate::new(403))
                .expect(u64::from(transferred))
                .mount(&server)
                .await;
            let err = RequestDispatcher::new(&client, &state)
                .execute(ClientRequest::Player(PlayerRequest::NextTrack))
                .await
                .unwrap_err();
            assert!(err.is::<rspotify::ClientError>());
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                if transferred { 3 } else { 2 }
            );
        }
    }

    #[tokio::test]
    async fn failed_skip_only_clears_playback_for_a_missing_device() {
        for status in [404, 403, 500] {
            let server = MockServer::start().await;
            let (client, state) = mock_app(&server).await;
            let mut playback = local_playback();
            let id = client.spotify.session().await.device_id().to_string();
            #[cfg(feature = "streaming")]
            if status == 404 {
                mock_devices(&[sample_device(Some(&id), false)])
                    .mount(&server)
                    .await;
                expect_status(&server, "PUT", "/v1/me/player", 500).await;
            }
            playback.device.id = Some(id);
            state.player.write().apply_playback(Some(playback));
            expect_status(&server, "POST", "/v1/me/player/next", status).await;
            RequestDispatcher::new(&client, &state)
                .execute(ClientRequest::Player(PlayerRequest::NextTrack))
                .await
                .unwrap_err();
            assert_eq!(
                state.player.read().playback.is_none(),
                status == 404,
                "status {status}"
            );
        }
    }
}
