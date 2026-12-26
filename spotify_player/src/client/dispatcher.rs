use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use anyhow::{Context as _, Result};
use rspotify::model::Id as _;
use tokio::{
    task::{Id, JoinSet},
    time::Instant,
};
use tracing::{Instrument, Span};

use super::{handlers, AppClient, ClientRequest, ClientResponse, PlaylistChange};
use crate::state::{
    store_data_into_file_cache, Context, ContextId, ContextPageType, FileCacheKey, Item, ItemId,
    MemoryCaches, PageState, PlaylistFolderItem, SharedState, Track, TTL_CACHE_DURATION,
    USER_LIKED_TRACKS_ID, USER_LIKED_TRACKS_URI,
};

// Spotify can acknowledge a command or emit a player event before GET /me/player
// reflects it. This delay is a best effort, not a consistency guarantee. We trust
// the next snapshot rather than retrying until it matches our local prediction.
const PLAYBACK_REFRESH_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Background,
    // A track or device changed. The next command needs a new snapshot.
    Required,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaybackTask {
    Idle,
    Pending(Instant, Refresh),
    Reading(Id, Refresh),
    Writing(Id),
}

impl PlaybackTask {
    fn blocks_commands(self) -> bool {
        matches!(
            self,
            Self::Writing(_)
                | Self::Pending(_, Refresh::Required)
                | Self::Reading(_, Refresh::Required)
        )
    }

    async fn wait_for_refresh(self) -> Refresh {
        match self {
            Self::Pending(at, refresh) => {
                tokio::time::sleep_until(at).await;
                refresh
            }
            _ => std::future::pending().await,
        }
    }
}

struct CompletedRequest {
    output: TaskOutput,
    started: Instant,
    span: Span,
}

enum TaskOutput {
    Client(ClientResponse),
    CachedPlaylists(Vec<PlaylistFolderItem>),
    LikedTracks {
        context: Box<Context>,
        by_uri: HashMap<String, Track>,
    },
}

fn cache_library(key: FileCacheKey, items: &impl serde::Serialize) {
    if let Err(err) =
        store_data_into_file_cache(key, &crate::config::get_config().cache_folder, items)
    {
        tracing::warn!("Failed to cache {key:?}: {err:#}");
    }
}

async fn prepare_response(response: ClientResponse) -> Result<TaskOutput> {
    use ClientResponse as Response;
    let task = match response {
        Response::UserFollowedArtists(artists) => tokio::task::spawn_blocking(move || {
            cache_library(FileCacheKey::FollowedArtists, &artists);
            Ok(TaskOutput::Client(Response::UserFollowedArtists(artists)))
        }),
        Response::UserSavedAlbums(albums) => tokio::task::spawn_blocking(move || {
            cache_library(FileCacheKey::SavedAlbums, &albums);
            Ok(TaskOutput::Client(Response::UserSavedAlbums(albums)))
        }),
        Response::UserSavedShows(shows) => tokio::task::spawn_blocking(move || {
            cache_library(FileCacheKey::SavedShows, &shows);
            Ok(TaskOutput::Client(Response::UserSavedShows(shows)))
        }),
        Response::Context { uri, context } if uri == USER_LIKED_TRACKS_URI => {
            tokio::task::spawn_blocking(move || {
                let Context::Tracks { tracks, .. } = context.as_ref() else {
                    anyhow::bail!("expected a tracks context for liked tracks");
                };
                let by_uri = tracks.iter().map(|t| (t.id.uri(), t.clone())).collect();
                cache_library(FileCacheKey::SavedTracks, &by_uri);
                Ok(TaskOutput::LikedTracks { context, by_uri })
            })
        }
        other => return Ok(TaskOutput::Client(other)),
    };
    task.await?
}

#[derive(PartialEq, Eq)]
enum LikedRefresh {
    None,
    Queued,
    // A library edit makes the in-flight read stale, unlike a second read.
    Invalidated,
}

pub struct RequestDispatcher<'a> {
    client: &'a AppClient,
    state: &'a SharedState,
    tasks: JoinSet<Result<CompletedRequest>>,
    // A URI can be reused after invalidation while its old task is still running.
    contexts: HashMap<String, Id>,
    liked_refresh: LikedRefresh,
    playback: PlaybackTask,
    commands: VecDeque<ClientRequest>,
    closed: bool,
}

impl<'a> RequestDispatcher<'a> {
    pub fn new(client: &'a AppClient, state: &'a SharedState) -> Self {
        Self {
            client,
            state,
            tasks: JoinSet::new(),
            contexts: HashMap::new(),
            liked_refresh: LikedRefresh::None,
            playback: PlaybackTask::Idle,
            commands: VecDeque::new(),
            closed: false,
        }
    }

    pub async fn run(mut self, requests: flume::Receiver<ClientRequest>) {
        let mut reconnect = std::pin::pin!(handlers::wait_for_reconnect(self.state, self.client));
        while !self.closed || !self.tasks.is_empty() || !self.commands.is_empty() {
            let playback = self.playback;
            tokio::select! {
                request = requests.recv_async(), if !self.closed => match request {
                    Ok(request) => self.dispatch(request),
                    Err(_) => self.closed = true,
                },
                // Notify retains one follow-up for events during the delay or fetch.
                // A transfer's first GET can still be empty after streaming starts.
                () = self.state.playback_changed.notified(), if !self.closed && playback == PlaybackTask::Idle => {
                    self.schedule_refresh(Refresh::Background);
                }
                refresh = playback.wait_for_refresh(), if !self.closed || !self.commands.is_empty() => {
                    self.refresh_playback(refresh);
                }
                result = self.complete_next(), if !self.tasks.is_empty() => {
                    if let Err(err) = result {
                        tracing::error!("Failed to handle client request: {err:#}");
                    }
                }
                init = &mut reconnect, if !self.closed => {
                    self.reset_caches();
                    self.dispatch(ClientRequest::InitializePlayback(init));
                    reconnect.set(handlers::wait_for_reconnect(self.state, self.client));
                }
            }
        }
    }

    fn schedule_refresh(&mut self, refresh: Refresh) {
        self.playback = PlaybackTask::Pending(Instant::now() + PLAYBACK_REFRESH_DELAY, refresh);
    }

    fn refresh_playback(&mut self, refresh: Refresh) {
        self.playback = PlaybackTask::Reading(
            self.spawn_request(ClientRequest::GetCurrentPlayback),
            refresh,
        );
    }

    fn start_command(&mut self, request: ClientRequest) {
        // Replacing the read's ID revokes its right to publish, without waiting for it.
        self.playback = if matches!(request, ClientRequest::InitializePlayback(_)) {
            PlaybackTask::Reading(self.spawn_request(request), Refresh::Required)
        } else {
            PlaybackTask::Writing(self.spawn_request(request))
        };
    }

    fn reset_caches(&mut self) {
        self.contexts.clear();
        self.liked_refresh = LikedRefresh::None;
        self.state.data.write().caches = MemoryCaches::new();

        // The page watcher doesn't load Tracks contexts, even when the page is still opening.
        let displayed = match self.state.ui.lock().current_page() {
            PageState::Context {
                id,
                context_page_type,
                ..
            } => match context_page_type {
                ContextPageType::Browsing(id) => Some(id.clone()),
                ContextPageType::CurrentPlaying => id
                    .clone()
                    .or_else(|| self.state.player.read().playing_context_id()),
            },
            _ => None,
        };
        if let Some(id @ ContextId::Tracks(_)) = displayed {
            self.dispatch(ClientRequest::GetContext(id));
        }
    }

    fn invalidate_liked_tracks(&mut self) {
        if self.contexts.contains_key(USER_LIKED_TRACKS_URI) {
            self.liked_refresh = LikedRefresh::Invalidated;
        }
    }

    fn finish_context_task(&mut self, uri: &str, id: Id) -> bool {
        if self.contexts.get(uri) != Some(&id) {
            return false;
        }
        self.contexts.remove(uri);
        uri != USER_LIKED_TRACKS_URI || self.liked_refresh != LikedRefresh::Invalidated
    }

    fn dispatch(&mut self, request: ClientRequest) {
        let data = &self.state.data;
        match &request {
            ClientRequest::Player(_)
            | ClientRequest::Connect { .. }
            | ClientRequest::InitializePlayback(_) => {
                if self.playback.blocks_commands() {
                    self.commands.push_back(request);
                } else {
                    self.start_command(request);
                }
                return;
            }
            ClientRequest::GetCurrentPlayback => {
                if self.playback == PlaybackTask::Idle {
                    self.refresh_playback(Refresh::Background);
                }
                return;
            }
            ClientRequest::GetContext(id) => {
                let uri = id.uri();
                if self.contexts.contains_key(&uri) {
                    if uri == USER_LIKED_TRACKS_URI && self.liked_refresh == LikedRefresh::None {
                        self.liked_refresh = LikedRefresh::Queued;
                    }
                    return;
                }
                if uri != USER_LIKED_TRACKS_URI && data.read().caches.context.contains_key(&uri) {
                    return;
                }
                let task = self.spawn_request(request);
                self.contexts.insert(uri, task);
                return;
            }
            ClientRequest::GetLyrics { track_id }
                if data.read().caches.lyrics.contains_key(&track_id.uri()) =>
            {
                return
            }
            _ => {}
        }
        self.spawn_request(request);
    }

    fn spawn_request(&mut self, request: ClientRequest) -> Id {
        let client = self.client.clone();
        let span = tracing::info_span!("client_request", ?request);
        let playback = if matches!(request, ClientRequest::Player(_)) {
            self.state.player.read().playback_metadata()
        } else {
            None
        };
        #[cfg(feature = "streaming")]
        let streaming = self.state.is_streaming_enabled();
        self.spawn(
            async move {
                client
                    .handle_request(
                        request,
                        playback,
                        #[cfg(feature = "streaming")]
                        streaming,
                    )
                    .await
            },
            span,
            Instant::now(),
        )
    }

    fn spawn(
        &mut self,
        operation: impl std::future::Future<Output = Result<ClientResponse>> + Send + 'static,
        span: Span,
        started: Instant,
    ) -> Id {
        self.tasks
            .spawn(async move {
                let response = operation.instrument(span.clone()).await?;
                Ok(CompletedRequest {
                    output: prepare_response(response).await?,
                    started,
                    span,
                })
            })
            .id()
    }

    async fn complete_next(&mut self) -> Result<()> {
        let result = self
            .tasks
            .join_next_with_id()
            .await
            .context("no pending requests")?;
        let (id, response) = match result {
            Ok(pair) => pair,
            Err(err) => (err.id(), Err(err.into())),
        };
        self.finish(id, response)
    }

    fn finish(&mut self, id: Id, response: Result<CompletedRequest>) -> Result<()> {
        let result = response.and_then(|response| self.apply(id, response));
        match self.playback {
            PlaybackTask::Writing(owner) if owner == id => {
                self.schedule_refresh(Refresh::Background);
            }
            PlaybackTask::Reading(owner, refresh) if owner == id => {
                if refresh == Refresh::Required && result.is_err() {
                    // Do not target the previous device or track after a failed sync.
                    self.state.player.write().apply_playback(None);
                }
                self.playback = PlaybackTask::Idle;
            }
            _ => {}
        }
        if !self.playback.blocks_commands() {
            if let Some(next) = self.commands.pop_front() {
                self.start_command(next);
            }
        }
        if result.is_err() {
            self.contexts.retain(|_, owner| *owner != id);
        }
        if !self.closed
            && self.liked_refresh != LikedRefresh::None
            && !self.contexts.contains_key(USER_LIKED_TRACKS_URI)
        {
            self.liked_refresh = LikedRefresh::None;
            self.dispatch(ClientRequest::GetContext(ContextId::Tracks(
                USER_LIKED_TRACKS_ID.clone(),
            )));
        }
        result
    }

    #[cfg(test)]
    pub(super) async fn execute(&mut self, request: ClientRequest) -> Result<()> {
        self.dispatch(request);
        while !self.tasks.is_empty() {
            self.complete_next().await?;
        }
        Ok(())
    }

    fn apply(&mut self, id: Id, completed: CompletedRequest) -> Result<()> {
        use ClientResponse as Response;
        use TaskOutput::Client;
        let _entered = completed.span.enter();
        let state = self.state;
        match completed.output {
            Client(Response::Done) => {}
            Client(Response::CurrentPlayback(playback)) => {
                if !matches!(self.playback, PlaybackTask::Reading(owner, _) if owner == id) {
                    return Ok(());
                }
                let changed = state.player.write().apply_playback(playback.map(|p| *p));
                if changed {
                    let client = self.client.clone();
                    let state = state.clone();
                    self.spawn(
                        async move {
                            client.handle_new_playback_event(&state).await?;
                            Ok(Response::Done)
                        },
                        completed.span.clone(),
                        completed.started,
                    );
                    return Ok(());
                }
            }
            Client(Response::PlayerUpdated(update)) => {
                state.player.write().apply_player_update(update);
            }
            Client(Response::PlaybackInvalidated(result)) => {
                // A failed start or follow-up shuffle doesn't mean playback stopped.
                self.schedule_refresh(Refresh::Required);
                result?;
            }
            Client(Response::PlaybackNotFound(error)) => {
                state.player.write().apply_playback(None);
                self.schedule_refresh(Refresh::Required);
                return Err(error);
            }
            Client(Response::CurrentUser(user)) => state.data.write().user_data.user = Some(*user),
            Client(Response::Devices(devices)) => state.player.write().devices = devices,
            Client(Response::CurrentUserQueue(queue)) => state.player.write().queue = Some(*queue),
            Client(Response::BrowseCategories(categories)) => {
                state.data.write().browse.categories = Some(categories);
            }
            Client(Response::BrowseCategoryPlaylists {
                category_id,
                playlists,
            }) => {
                state
                    .data
                    .write()
                    .browse
                    .category_playlists
                    .insert(category_id, playlists);
            }
            Client(Response::UserPlaylists(playlists)) => {
                let node = state.data.read().user_data.playlist_folder_node.clone();
                let span = completed.span.clone();
                self.tasks.spawn_blocking(move || {
                    let playlists = if let Some(node) = node.filter(|n| !n.children.is_empty()) {
                        crate::playlist_folders::structurize(playlists, &node.children)
                    } else {
                        playlists
                            .into_iter()
                            .map(PlaylistFolderItem::Playlist)
                            .collect()
                    };
                    cache_library(FileCacheKey::Playlists, &playlists);
                    Ok(CompletedRequest {
                        output: TaskOutput::CachedPlaylists(playlists),
                        started: completed.started,
                        span,
                    })
                });
                return Ok(());
            }
            TaskOutput::CachedPlaylists(playlists) => {
                state.data.write().user_data.playlists = playlists;
            }
            Client(Response::UserSavedAlbums(albums)) => {
                state.data.write().user_data.saved_albums = albums;
            }
            Client(Response::UserSavedShows(shows)) => {
                state.data.write().user_data.saved_shows = shows;
            }
            Client(Response::UserFollowedArtists(artists)) => {
                state.data.write().user_data.followed_artists = artists;
            }
            Client(Response::Lyrics { track_uri, lyrics }) => {
                state
                    .data
                    .write()
                    .caches
                    .lyrics
                    .insert(track_uri, lyrics, *TTL_CACHE_DURATION);
            }
            Client(Response::Search { query, result }) => match result {
                Ok(results) => state.data.write().caches.complete_search(query, results),
                Err(err) => {
                    state.data.write().caches.fail_search(query);
                    return Err(err);
                }
            },
            Client(Response::Context { uri, context }) => {
                if !self.finish_context_task(&uri, id) {
                    return Ok(());
                }
                state
                    .data
                    .write()
                    .caches
                    .context
                    .insert(uri, *context, *TTL_CACHE_DURATION);
            }
            TaskOutput::LikedTracks { context, by_uri } => {
                if !self.finish_context_task(USER_LIKED_TRACKS_URI, id) {
                    return Ok(());
                }
                let mut data = state.data.write();
                data.user_data.saved_tracks = by_uri;
                data.caches.context.insert(
                    USER_LIKED_TRACKS_URI.to_owned(),
                    *context,
                    *TTL_CACHE_DURATION,
                );
            }
            Client(Response::PlaylistUpdated {
                playlist_uri,
                change,
            }) => {
                self.contexts.remove(&playlist_uri);
                let mut data = state.data.write();
                match change {
                    PlaylistChange::Invalidate(result) => {
                        data.caches.context.remove(&playlist_uri);
                        result?;
                    }
                    PlaylistChange::Removed(track) => {
                        data.remove_playlist_track(&playlist_uri, &track);
                    }
                    PlaylistChange::Reordered { from, to, length } => {
                        data.reorder_playlist(&playlist_uri, from, to, length);
                    }
                }
            }
            Client(Response::AddedToLibrary(item)) => {
                if matches!(*item, Item::Track(_)) {
                    self.invalidate_liked_tracks();
                }
                state.data.write().user_data.add(*item);
            }
            Client(Response::DeletedFromLibrary(item)) => {
                if matches!(item, ItemId::Track(_)) {
                    self.invalidate_liked_tracks();
                }
                state.data.write().user_data.remove(&item);
            }
        }
        tracing::info!(
            "Successfully handled the client request, took: {}ms",
            completed.started.elapsed().as_millis()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::{expect_request, local_playback, mock_app, playlist_response};
    use crate::client::PlayerRequest;
    use crate::state::{PlaylistId, TrackId};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    async fn app_with_middleware(server: &MockServer) -> (AppClient, SharedState) {
        let (mut client, state) = mock_app(server).await;
        client.api_client = client.api_client.with_ncspot_middleware(1).unwrap();
        (client, state)
    }

    async fn playlist_server(loads: u64) -> MockServer {
        let server = MockServer::start().await;
        let playlist = playlist_response();
        for (url, body) in [
            ("/v1/playlists/mix", &playlist),
            ("/v1/playlists/mix/items", &playlist["items"]),
        ] {
            Mock::given(method("GET"))
                .and(path(url))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(loads)
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn old_read_cannot_undo_a_pause_or_publish_a_new_track() {
        let server = MockServer::start().await;
        let mut old = local_playback();
        old.device.id = Some("old".into());
        if let Some(rspotify::model::PlayableItem::Track(track)) = &mut old.item {
            track.name = "Obsolete track".into();
        }
        Mock::given(method("GET"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(200).set_body_json(old))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player/pause"))
            .and(wiremock::matchers::query_param("device_id", "local"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        for during_write in [true, false] {
            state.player.write().apply_playback(Some(local_playback()));
            let mut dispatcher = RequestDispatcher::new(&client, &state);
            dispatcher.dispatch(ClientRequest::GetCurrentPlayback);
            let (id, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
            dispatcher.dispatch(ClientRequest::Player(PlayerRequest::ResumePause));
            if !during_write {
                dispatcher.complete_next().await.unwrap();
            }
            let updated = state.player.read().playback_last_updated_time;
            dispatcher.finish(id, result).unwrap();
            assert_eq!(state.player.read().playback_last_updated_time, updated);
            assert_eq!(
                dispatcher.tasks.len(),
                usize::from(during_write),
                "stale track spawned metadata work"
            );
            if during_write {
                dispatcher.complete_next().await.unwrap();
            }
            let current = state.player.read().current_playback().unwrap();
            assert!(!current.is_playing);
            assert_eq!(current.device.id.as_deref(), Some("local"));
        }
    }

    #[tokio::test]
    async fn queued_volume_and_seek_commands_accumulate_before_refresh() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(204))
            .expect(6)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let mut playback = local_playback();
        playback.is_playing = false;
        playback.progress = Some(chrono::Duration::seconds(2));
        state.player.write().apply_playback(Some(playback));
        for action in [
            PlayerRequest::ChangeVolume(5),
            PlayerRequest::ChangeVolume(5),
            PlayerRequest::SeekBy(chrono::Duration::seconds(5)),
            PlayerRequest::SeekBy(chrono::Duration::seconds(5)),
            PlayerRequest::ChangeVolume(60),
            PlayerRequest::SeekBy(chrono::Duration::seconds(-30)),
        ] {
            dispatcher.dispatch(ClientRequest::Player(action));
        }
        for (volume, seconds) in [(55, 2), (60, 2), (60, 7), (60, 12), (100, 12), (100, 0)] {
            assert_eq!(dispatcher.tasks.len(), 1);
            dispatcher.complete_next().await.unwrap();
            let current = state.player.read().current_playback().unwrap();
            assert_eq!(current.device.volume_percent, Some(volume));
            assert_eq!(current.progress, Some(chrono::Duration::seconds(seconds)));
        }
    }

    #[tokio::test]
    async fn track_and_device_changes_require_a_fresh_snapshot_before_relative_controls() {
        for (command, verb, endpoint, follow_up, key, expected) in [
            (
                PlayerRequest::NextTrack,
                "POST",
                "/v1/me/player/next",
                PlayerRequest::SeekBy(chrono::Duration::seconds(5)),
                "position_ms",
                "5000",
            ),
            (
                PlayerRequest::TransferPlayback("phone".into()),
                "PUT",
                "/v1/me/player",
                PlayerRequest::ChangeVolume(5),
                "volume_percent",
                "25",
            ),
        ] {
            let server = MockServer::start().await;
            let (client, state) = mock_app(&server).await;
            let mut playback = local_playback();
            playback.is_playing = false;
            playback.progress = Some(chrono::Duration::seconds(40));
            state.player.write().apply_playback(Some(playback.clone()));
            let target = if matches!(command, PlayerRequest::NextTrack) {
                "/v1/me/player/seek"
            } else {
                playback.device.id = Some("phone".into());
                "/v1/me/player/volume"
            };
            playback.progress = Some(chrono::Duration::zero());
            playback.device.volume_percent = Some(20);
            expect_request(&server, verb, endpoint, ResponseTemplate::new(204)).await;
            expect_request(
                &server,
                "GET",
                "/v1/me/player",
                ResponseTemplate::new(200).set_body_json(&playback),
            )
            .await;
            Mock::given(method("PUT"))
                .and(path(target))
                .and(wiremock::matchers::query_param(key, expected))
                .and(wiremock::matchers::query_param(
                    "device_id",
                    playback.device.id.unwrap(),
                ))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let (tx, rx) = flume::unbounded();
            tx.send(ClientRequest::Player(command)).unwrap();
            tx.send(ClientRequest::Player(follow_up)).unwrap();
            drop(tx);
            RequestDispatcher::new(&client, &state).run(rx).await;
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 3, "{endpoint}: {requests:?}");
            assert_eq!(requests[1].method, "GET");
        }
    }

    #[tokio::test]
    async fn failed_starts_keep_local_playback_until_the_required_refresh() {
        for (play_status, shuffle_status) in [(403, None), (204, Some(500))] {
            let server = MockServer::start().await;
            let (client, state) = mock_app(&server).await;
            let mut dispatcher = RequestDispatcher::new(&client, &state);
            state.player.write().apply_playback(Some(local_playback()));
            state
                .player
                .write()
                .apply_player_update(crate::state::PlaybackUpdate::Mute(50));
            let before = state.player.read().playback_metadata();
            let updated = state.player.read().playback_last_updated_time;

            expect_request(
                &server,
                "PUT",
                "/v1/me/player/play",
                ResponseTemplate::new(play_status),
            )
            .await;
            if let Some(status) = shuffle_status {
                expect_request(
                    &server,
                    "PUT",
                    "/v1/me/player/shuffle",
                    ResponseTemplate::new(status),
                )
                .await;
            }
            expect_request(&server, "GET", "/v1/me/player", ResponseTemplate::new(204)).await;

            let track = TrackId::from_id("next").unwrap();
            dispatcher.dispatch(ClientRequest::Player(PlayerRequest::StartPlayback(
                crate::state::Playback::URIs(vec![track.into()], None),
                None,
            )));
            let error = dispatcher.complete_next().await.unwrap_err();
            assert!(error.is::<rspotify::ClientError>());
            assert_eq!(state.player.read().playback_metadata(), before);
            assert_eq!(state.player.read().playback_last_updated_time, updated);
            assert!(matches!(
                dispatcher.playback,
                PlaybackTask::Pending(_, Refresh::Required)
            ));

            dispatcher.refresh_playback(Refresh::Required);
            dispatcher.complete_next().await.unwrap();
            assert!(state.player.read().playback.is_none());
            assert!(state.player.read().mute_state.is_none());
        }
    }

    #[tokio::test]
    async fn mute_is_only_preserved_on_the_same_device_with_zero_volume() {
        let server = MockServer::start().await;
        let (_, state) = mock_app(&server).await;
        let mut player = state.player.write();
        for (device, volume, muted) in [
            ("local", Some(0), true),
            ("local", None, false),
            ("other", None, false),
            ("other", Some(0), false),
        ] {
            let mut playback = local_playback();
            player.apply_playback(Some(playback.clone()));
            player.apply_player_update(crate::state::PlaybackUpdate::Mute(50));
            playback.device.id = Some(device.into());
            playback.device.volume_percent = volume;
            player.apply_playback(Some(playback));
            assert_eq!(player.mute_state, muted.then_some(50));
            assert_eq!(
                player.current_playback().unwrap().device.volume_percent,
                volume
            );
        }
    }

    #[tokio::test]
    async fn failed_commands_and_pending_catalog_loads_do_not_block_queued_toggles() {
        let server = playlist_server(1).await;
        for (endpoint, status) in [
            ("/v1/me/player/pause", 500),
            ("/v1/me/player/pause", 204),
            ("/v1/me/player/play", 204),
        ] {
            expect_request(&server, "PUT", endpoint, ResponseTemplate::new(status)).await;
        }
        let (client, state) = mock_app(&server).await;
        state.player.write().apply_playback(Some(local_playback()));
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let toggle = ClientRequest::Player(PlayerRequest::ResumePause);
        dispatcher.dispatch(toggle.clone());
        dispatcher.dispatch(toggle.clone());
        assert!(dispatcher.complete_next().await.is_err());
        assert!(state.player.read().current_playback().unwrap().is_playing);
        // Hold the pause result while a catalog request runs, then reverse the order.
        let (pause, paused) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        let id = ContextId::Playlist(PlaylistId::from_id("mix").unwrap());
        dispatcher.dispatch(ClientRequest::GetContext(id.clone()));
        let (load, loaded) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        dispatcher.finish(pause, paused).unwrap();
        assert!(!state.player.read().current_playback().unwrap().is_playing);
        dispatcher.dispatch(toggle);
        dispatcher.complete_next().await.unwrap();
        assert!(state.player.read().current_playback().unwrap().is_playing);
        dispatcher.finish(load, loaded).unwrap();
        assert!(state.data.read().caches.context.contains_key(&id.uri()));
    }

    #[tokio::test]
    async fn playback_query_leaves_state_untouched_until_the_dispatcher_applies_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(200).set_body_json(local_playback()))
            .expect(1)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        dispatcher.dispatch(ClientRequest::GetCurrentPlayback);
        let (id, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        assert!(state.player.read().playback.is_none());
        dispatcher.apply(id, result.unwrap()).unwrap();
        assert!(state.player.read().currently_playing().is_some());
        dispatcher.complete_next().await.unwrap();
    }

    #[tokio::test]
    async fn command_supersedes_a_slow_get_and_syncs_once_after_the_queue_drains() {
        let server = MockServer::start().await;
        let (client, state) = app_with_middleware(&server).await;
        let mut playback = local_playback();
        playback.progress = Some(chrono::Duration::seconds(4));
        state.player.write().apply_playback(Some(playback.clone()));
        expect_request(
            &server,
            "GET",
            "/v1/me/player",
            ResponseTemplate::new(200)
                .set_body_json(&playback)
                .set_delay(Duration::from_millis(800)),
        )
        .await;
        expect_request(
            &server,
            "PUT",
            "/v1/me/player/pause",
            ResponseTemplate::new(204),
        )
        .await;
        expect_request(
            &server,
            "PUT",
            "/v1/me/player/shuffle",
            ResponseTemplate::new(204).set_delay(Duration::from_millis(400)),
        )
        .await;
        playback.is_playing = false;
        playback.shuffle_state = true;
        playback.device.volume_percent = Some(37);
        expect_request(
            &server,
            "GET",
            "/v1/me/player",
            ResponseTemplate::new(200).set_body_json(playback),
        )
        .await;

        let (tx, rx) = flume::unbounded();
        let dispatcher = tokio::spawn({
            let state = state.clone();
            async move { RequestDispatcher::new(&client, &state).run(rx).await }
        });
        let wait_until = async |ready: &dyn Fn() -> bool| {
            let start = std::time::Instant::now();
            while !ready() {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "playback did not change"
                );
                tokio::task::yield_now().await;
            }
        };
        tokio::time::pause();
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        let start = std::time::Instant::now();
        while server.received_requests().await.unwrap().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(5));
            tokio::task::yield_now().await;
        }
        for command in [PlayerRequest::Pause, PlayerRequest::Shuffle] {
            tx.send(ClientRequest::Player(command)).unwrap();
        }
        let current = || state.player.read().current_playback().unwrap();
        wait_until(&|| !current().is_playing).await;
        let paused_at = current().progress;
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        while server.received_requests().await.unwrap().len() < 3 {
            assert!(start.elapsed() < Duration::from_secs(5));
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(401)).await;
        wait_until(&|| current().shuffle_state).await;
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        tokio::time::advance(Duration::from_millis(999)).await;
        tokio::task::yield_now().await;
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        assert!(!current().is_playing);
        assert_eq!(current().progress, paused_at);
        tokio::time::advance(Duration::from_millis(2)).await;
        wait_until(&|| current().device.volume_percent == Some(37)).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        drop(tx);
        dispatcher.await.unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn streaming_during_playback_delays_and_reads_retains_one_follow_up() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let events = state.clone();
        Mock::given(method("GET"))
            .and(path("/v1/me/player"))
            .respond_with(move |_: &wiremock::Request| {
                // A burst while the initialization or refresh GET is still in flight.
                events.playback_changed.notify_one();
                events.playback_changed.notify_one();
                ResponseTemplate::new(200)
                    .set_body_json(local_playback())
                    .set_delay(Duration::from_millis(25))
            })
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        // The scheduled GET can still see no playback just after streaming starts.
        expect_request(&server, "GET", "/v1/me/player", ResponseTemplate::new(204)).await;
        expect_request(
            &server,
            "GET",
            "/v1/me/player",
            ResponseTemplate::new(200).set_body_json(local_playback()),
        )
        .await;
        let (tx, rx) = flume::unbounded();
        let dispatcher = tokio::task::spawn({
            let state = state.clone();
            async move { RequestDispatcher::new(&client, &state).run(rx).await }
        });
        let last_update = || state.player.read().playback_last_updated_time;
        let wait_for_refresh = async |previous| {
            let started = std::time::Instant::now();
            while last_update() == previous {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "refresh did not complete"
                );
                tokio::task::yield_now().await;
            }
        };

        tokio::time::pause();
        tx.send(ClientRequest::InitializePlayback(
            crate::client::PlaybackInit {
                resume: false,
                retired_device_id: None,
                streaming: false,
            },
        ))
        .unwrap();
        wait_for_refresh(None).await;
        let immediate = last_update();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1001)).await;
        wait_for_refresh(immediate).await;
        let second = last_update();
        tokio::task::yield_now().await;
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        for _ in 0..9 {
            tokio::time::advance(Duration::from_millis(100)).await;
            state.playback_changed.notify_one();
            tokio::task::yield_now().await;
        }
        assert_eq!(last_update(), second);
        tokio::time::advance(Duration::from_millis(101)).await;
        wait_for_refresh(second).await;

        // No new event or manual refresh should be needed to recover.
        let empty = last_update();
        assert!(state.player.read().playback.is_none());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(999)).await;
        assert_eq!(last_update(), empty);
        tokio::time::advance(Duration::from_millis(2)).await;
        wait_for_refresh(empty).await;
        assert!(state.player.read().currently_playing().is_some());
        tokio::time::advance(Duration::from_secs(3)).await;
        drop(tx);
        dispatcher.await.unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn dispatcher_publishes_while_the_request_channel_is_idle() {
        let server = playlist_server(1).await;
        let (client, state) = mock_app(&server).await;
        let (tx, rx) = flume::unbounded();
        let id = ContextId::Playlist(PlaylistId::from_id("mix").unwrap());
        tx.send(ClientRequest::GetContext(id.clone())).unwrap();
        let observe = async {
            while !state.data.read().caches.context.contains_key(&id.uri()) {
                tokio::task::yield_now().await;
            }
            drop(tx);
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(RequestDispatcher::new(&client, &state).run(rx), observe);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn context_tasks_are_unique_per_uri_until_publication() {
        let server = playlist_server(1).await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let id = ContextId::Playlist(PlaylistId::from_id("mix").unwrap());
        let request = ClientRequest::GetContext(id.clone());
        dispatcher.dispatch(request.clone());
        dispatcher.dispatch(request.clone());
        assert_eq!(dispatcher.tasks.len(), 1);
        let (task, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        assert!(!state.data.read().caches.context.contains_key(&id.uri()));
        dispatcher.dispatch(request.clone());
        assert!(dispatcher.tasks.is_empty());
        dispatcher.apply(task, result.unwrap()).unwrap();
        assert!(state.data.read().caches.context.contains_key(&id.uri()));
        dispatcher.dispatch(request);
        assert!(dispatcher.tasks.is_empty());
    }

    #[tokio::test]
    async fn stale_completion_cannot_replace_a_new_load_after_playlist_edit_or_reset() {
        let server = playlist_server(3).await;
        Mock::given(method("DELETE"))
            .and(path("/v1/playlists/mix/items"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"snapshot_id": "new"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let playlist = PlaylistId::from_id("mix").unwrap();
        let request = ClientRequest::GetContext(ContextId::Playlist(playlist.clone()));
        dispatcher.dispatch(request.clone());
        let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        dispatcher
            .execute(ClientRequest::DeleteTrackFromPlaylist(
                playlist.clone(),
                TrackId::from_id("first").unwrap(),
            ))
            .await
            .unwrap();
        dispatcher.dispatch(request.clone());
        dispatcher.apply(old, result.unwrap()).unwrap();
        assert!(!state
            .data
            .read()
            .caches
            .context
            .contains_key(&playlist.uri()));
        dispatcher.reset_caches();
        dispatcher.dispatch(request);
        assert_eq!(dispatcher.tasks.len(), 2);
        dispatcher.complete_next().await.unwrap();
        dispatcher.complete_next().await.unwrap();
        assert!(state
            .data
            .read()
            .caches
            .context
            .contains_key(&playlist.uri()));
    }

    #[tokio::test]
    async fn reset_reloads_displayed_tracks_even_before_the_page_watcher_runs() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/me/top/tracks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&playlist_response()["items"]))
            .expect(3)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let id = ContextId::Tracks(crate::state::USER_TOP_TRACKS_ID.clone());
        dispatcher.dispatch(ClientRequest::GetContext(id.clone()));
        let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        for page_id in [None, Some(id.clone())] {
            state.ui.lock().new_page(PageState::Context {
                id: page_id,
                context_page_type: ContextPageType::Browsing(id.clone()),
                state: None,
            });
            dispatcher.reset_caches();
            dispatcher.complete_next().await.unwrap();
            assert!(state.data.read().caches.context.contains_key(&id.uri()));
        }
        state.data.write().caches.context.remove(&id.uri());
        dispatcher.apply(old, result.unwrap()).unwrap();
        assert!(!state.data.read().caches.context.contains_key(&id.uri()));
    }

    #[tokio::test]
    async fn liked_read_survives_a_failed_follow_up_but_not_an_intervening_edit() {
        let server = MockServer::start().await;
        let (client, state) = app_with_middleware(&server).await;
        let cache = &crate::config::get_config().cache_folder;
        std::fs::create_dir_all(cache).unwrap();
        let mut page = playlist_response()["items"].clone();
        let mut track = serde_json::to_value(local_playback()).unwrap()["item"].clone();
        track["id"] = "liked".into();
        page["items"] = serde_json::json!([{"track": track, "added_at": "2025-01-01T00:00:00Z"}]);
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let request = ClientRequest::GetContext(ContextId::Tracks(USER_LIKED_TRACKS_ID.clone()));
        let id = TrackId::from_id("liked").unwrap();
        expect_request(
            &server,
            "GET",
            "/v1/me/tracks",
            ResponseTemplate::new(200).set_body_json(&page),
        )
        .await;
        expect_request(&server, "GET", "/v1/me/tracks", ResponseTemplate::new(500)).await;
        dispatcher.dispatch(request.clone());
        dispatcher.dispatch(request.clone());
        dispatcher.complete_next().await.unwrap();
        assert!(dispatcher.complete_next().await.is_err());
        assert!(state
            .data
            .read()
            .user_data
            .saved_tracks
            .contains_key(&id.uri()));
        assert!(state
            .data
            .read()
            .caches
            .context
            .contains_key(USER_LIKED_TRACKS_URI));
        let on_disk = || crate::state::UserData::new_from_file_caches(cache).saved_tracks;
        assert!(on_disk().contains_key(&id.uri()));

        page["items"][0]["track"]["id"] = "stale".into();
        expect_request(
            &server,
            "GET",
            "/v1/me/tracks",
            ResponseTemplate::new(200).set_body_json(&page),
        )
        .await;
        dispatcher.dispatch(request.clone());
        let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        expect_request(
            &server,
            "DELETE",
            "/v1/me/library",
            ResponseTemplate::new(204),
        )
        .await;
        expect_request(
            &server,
            "GET",
            "/v1/me/tracks",
            ResponseTemplate::new(200).set_body_json(&playlist_response()["items"]),
        )
        .await;
        dispatcher
            .execute(ClientRequest::DeleteFromLibrary(ItemId::Track(id.clone())))
            .await
            .unwrap();
        dispatcher.finish(old, result).unwrap();
        assert!(state.data.read().user_data.saved_tracks.is_empty());
        // The follow-up must read Spotify again rather than reuse the pre-edit page.
        dispatcher.complete_next().await.unwrap();
        assert!(state.data.read().user_data.saved_tracks.is_empty());
        assert!(on_disk().is_empty());
    }

    #[tokio::test]
    async fn shutdown_drains_the_active_liked_read_without_starting_a_follow_up() {
        let server = MockServer::start().await;
        expect_request(&server, "GET", "/v1/me/tracks", ResponseTemplate::new(500)).await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let request = ClientRequest::GetContext(ContextId::Tracks(USER_LIKED_TRACKS_ID.clone()));
        dispatcher.dispatch(request.clone());
        dispatcher.dispatch(request);
        dispatcher.closed = true;
        assert!(dispatcher.complete_next().await.is_err());
        assert!(dispatcher.tasks.is_empty());
    }

    #[tokio::test]
    async fn liked_track_requests_retain_one_follow_up_even_after_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/me/tracks"))
            .respond_with(ResponseTemplate::new(500))
            .expect(2)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        for _ in 0..4 {
            dispatcher.dispatch(ClientRequest::GetContext(ContextId::Tracks(
                USER_LIKED_TRACKS_ID.clone(),
            )));
        }
        assert_eq!(dispatcher.tasks.len(), 1);
        assert!(dispatcher.complete_next().await.is_err());
        assert_eq!(dispatcher.tasks.len(), 1);
        assert!(dispatcher.complete_next().await.is_err());
        assert!(dispatcher.tasks.is_empty());
    }

    #[tokio::test]
    async fn cancellation_and_failure_release_context_for_retry() {
        let server = playlist_server(1).await;
        Mock::given(method("GET"))
            .and(path("/v1/playlists/mix"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let id = ContextId::Playlist(PlaylistId::from_id("mix").unwrap());
        let request = ClientRequest::GetContext(id.clone());
        dispatcher.dispatch(request.clone());
        dispatcher.tasks.abort_all();
        assert!(dispatcher.complete_next().await.is_err());
        assert!(dispatcher.execute(request.clone()).await.is_err());
        dispatcher.execute(request).await.unwrap();
        assert!(state.data.read().caches.context.contains_key(&id.uri()));
    }
}
