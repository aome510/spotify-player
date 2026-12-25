use std::{collections::HashMap, time::Duration};

use anyhow::{Context as _, Result};
use rspotify::model::Id as _;
use tokio::{
    task::{Id, JoinSet},
    time::Instant,
};
use tracing::{Instrument, Span};

use super::{handlers, AppClient, ClientRequest, ClientResponse, PlaylistChange};
use crate::state::{
    store_data_into_file_cache, ContextId, FileCacheKey, Item, ItemId, MemoryCaches,
    PlaylistFolderItem, SharedState, TTL_CACHE_DURATION, USER_LIKED_TRACKS_ID,
    USER_LIKED_TRACKS_URI,
};

struct CompletedRequest {
    response: ClientResponse,
    started: Instant,
    span: Span,
}

pub struct RequestDispatcher<'a> {
    client: &'a AppClient,
    state: &'a SharedState,
    tasks: JoinSet<Result<CompletedRequest>>,
    // A URI can be reused after invalidation while its old task is still running.
    contexts: HashMap<String, Id>,
    refresh_liked: bool,
    scheduled_playback: Option<Id>,
}

impl<'a> RequestDispatcher<'a> {
    pub fn new(client: &'a AppClient, state: &'a SharedState) -> Self {
        Self {
            client,
            state,
            tasks: JoinSet::new(),
            contexts: HashMap::new(),
            refresh_liked: false,
            scheduled_playback: None,
        }
    }

    pub async fn run(mut self, requests: flume::Receiver<ClientRequest>) {
        let mut reconnect = std::pin::pin!(handlers::wait_for_reconnect(self.state, self.client));
        let mut delay = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
        let mut pending = false;
        let mut closed = false;
        while !closed || !self.tasks.is_empty() {
            tokio::select! {
                request = requests.recv_async(), if !closed => match request {
                    Ok(request) => self.dispatch(request),
                    Err(_) => closed = true,
                },
                () = self.state.playback_changed.notified(), if !closed => {
                    // Give Spotify time to apply the change without postponing a pending refresh.
                    if !pending {
                        delay.as_mut().reset(Instant::now() + Duration::from_secs(1));
                        pending = true;
                    }
                }
                () = &mut delay, if pending && self.scheduled_playback.is_none() => {
                    pending = false;
                    self.scheduled_playback = Some(self.spawn_request(ClientRequest::GetCurrentPlayback));
                }
                result = self.complete_next(), if !self.tasks.is_empty() => {
                    if let Err(err) = result {
                        tracing::error!("Failed to handle client request: {err:#}");
                    }
                }
                () = &mut reconnect, if !closed => {
                    self.reset_caches();
                    reconnect.set(handlers::wait_for_reconnect(self.state, self.client));
                }
            }
        }
    }

    fn reset_caches(&mut self) {
        self.contexts.clear();
        self.refresh_liked = false;
        self.state.data.write().caches = MemoryCaches::new();
    }

    fn dispatch(&mut self, request: ClientRequest) {
        let key = match &request {
            ClientRequest::GetContext(id) => {
                let uri = id.uri();
                if self.contexts.contains_key(&uri) {
                    self.refresh_liked |= uri == USER_LIKED_TRACKS_URI;
                    return;
                }
                if uri != USER_LIKED_TRACKS_URI
                    && self.state.data.read().caches.context.contains_key(&uri)
                {
                    return;
                }
                Some(uri)
            }
            ClientRequest::GetLyrics { track_id }
                if self
                    .state
                    .data
                    .read()
                    .caches
                    .lyrics
                    .contains_key(&track_id.uri()) =>
            {
                return
            }
            _ => None,
        };

        let id = self.spawn_request(request);
        if let Some(uri) = key {
            self.contexts.insert(uri, id);
        }
    }

    fn spawn_request(&mut self, request: ClientRequest) -> Id {
        let client = self.client.clone();
        let span = tracing::info_span!("client_request", ?request);
        #[cfg(feature = "streaming")]
        let include_integrated =
            matches!(request, ClientRequest::GetDevices) && self.state.is_streaming_enabled();
        self.spawn(
            async move {
                let response = client.handle_request(request).await?;
                #[cfg(feature = "streaming")]
                if let ClientResponse::Devices(mut devices) = response {
                    if include_integrated {
                        client.ensure_integrated_device(&mut devices).await;
                    }
                    return Ok(ClientResponse::Devices(devices));
                }
                Ok(response)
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
                    response,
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
        let result = response.and_then(|response| self.apply(id, response));
        if self.scheduled_playback == Some(id) {
            self.scheduled_playback = None;
        }
        if result.is_err() {
            self.contexts.retain(|_, owner| *owner != id);
        }
        if self.refresh_liked && !self.contexts.contains_key(USER_LIKED_TRACKS_URI) {
            self.refresh_liked = false;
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
        let _entered = completed.span.enter();
        let state = self.state;
        match completed.response {
            Response::Done => {}
            Response::CurrentPlayback(playback) => {
                let changed = state
                    .player
                    .write()
                    .apply_playback(playback.map(|p| *p), self.scheduled_playback != Some(id));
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
            Response::PlayerUpdated(playback) => {
                state.player.write().buffered_playback = playback;
                state.playback_changed.notify_one();
            }
            Response::RefreshPlayback(result) => {
                state.playback_changed.notify_one();
                result?;
            }
            Response::PlaybackNotFound {
                stale,
                error,
                #[cfg(feature = "streaming")]
                action,
            } => {
                // A newer command may have changed the device while the request was in flight.
                {
                    let mut player = state.player.write();
                    if player.buffered_playback.as_ref() != Some(&stale) {
                        return Err(error);
                    }
                    player.buffered_playback = None;
                }
                #[cfg(feature = "streaming")]
                if let Some(action) = action {
                    let client = self.client.clone();
                    self.spawn(
                        async move {
                            let result = match client.recover_playback(action, Some(&stale)).await {
                                Ok(super::RecoveryOutcome::Transferred(result)) => result,
                                Ok(_) => Err(error),
                                Err(err) => Err(err),
                            };
                            Ok(Response::RefreshPlayback(result))
                        },
                        completed.span.clone(),
                        completed.started,
                    );
                    return Ok(());
                }
                state.playback_changed.notify_one();
                return Err(error);
            }
            Response::CurrentUser(user) => state.data.write().user_data.user = Some(*user),
            Response::Devices(devices) => state.player.write().devices = devices,
            Response::CurrentUserQueue(queue) => state.player.write().queue = Some(*queue),
            Response::BrowseCategories(categories) => {
                state.data.write().browse.categories = Some(categories);
            }
            Response::BrowseCategoryPlaylists(id, playlists) => {
                state
                    .data
                    .write()
                    .browse
                    .category_playlists
                    .insert(id, playlists);
            }
            Response::UserPlaylists(playlists) => {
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
                    store_data_into_file_cache(
                        FileCacheKey::Playlists,
                        &crate::config::get_config().cache_folder,
                        &playlists,
                    )
                    .context("store user's playlists into the cache folder")?;
                    Ok(CompletedRequest {
                        response: Response::CachedPlaylists(playlists),
                        started: completed.started,
                        span,
                    })
                });
                return Ok(());
            }
            Response::CachedPlaylists(playlists) => {
                state.data.write().user_data.playlists = playlists;
            }
            Response::UserSavedAlbums(albums) => state.data.write().user_data.saved_albums = albums,
            Response::UserSavedShows(shows) => state.data.write().user_data.saved_shows = shows,
            Response::UserFollowedArtists(artists) => {
                state.data.write().user_data.followed_artists = artists;
            }
            Response::Lyrics(uri, lyrics) => {
                state
                    .data
                    .write()
                    .caches
                    .lyrics
                    .insert(uri, lyrics, *TTL_CACHE_DURATION);
            }
            Response::Search(query, result) => match result {
                Ok(results) => state.data.write().caches.complete_search(query, results),
                Err(err) => {
                    state.data.write().caches.fail_search(query);
                    return Err(err);
                }
            },
            Response::Context {
                uri,
                context,
                saved_tracks,
            } => {
                if self.contexts.get(&uri) != Some(&id) {
                    return Ok(());
                }
                self.contexts.remove(&uri);
                let mut data = state.data.write();
                if let Some((tracks, file)) = saved_tracks {
                    if self.refresh_liked {
                        return Ok(());
                    }
                    file.persist(
                        FileCacheKey::SavedTracks.path(&crate::config::get_config().cache_folder),
                    )
                    .context("store user's saved tracks into the cache folder")?;
                    data.user_data.saved_tracks = tracks;
                }
                data.caches
                    .context
                    .insert(uri, *context, *TTL_CACHE_DURATION);
            }
            Response::PlaylistUpdated(uri, change) => {
                self.contexts.remove(&uri);
                let mut data = state.data.write();
                match change {
                    PlaylistChange::Invalidate(result) => {
                        data.caches.context.remove(&uri);
                        result?;
                    }
                    PlaylistChange::Removed(track) => data.remove_playlist_track(&uri, &track),
                    PlaylistChange::Reordered { from, to, length } => {
                        data.reorder_playlist(&uri, from, to, length);
                    }
                }
            }
            Response::AddedToLibrary(item) => {
                if matches!(*item, Item::Track(_))
                    && self.contexts.contains_key(USER_LIKED_TRACKS_URI)
                {
                    self.refresh_liked = true;
                }
                state.data.write().user_data.add(*item);
            }
            Response::DeletedFromLibrary(item) => {
                if matches!(item, ItemId::Track(_))
                    && self.contexts.contains_key(USER_LIKED_TRACKS_URI)
                {
                    self.refresh_liked = true;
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
    use crate::client::tests::{local_playback, mock_app, playlist_response};
    use crate::client::PlayerRequest;
    use crate::state::{PlaylistId, TrackId};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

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
    async fn player_command_uses_its_snapshot_and_publishes_only_on_completion() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player/pause"))
            .and(wiremock::matchers::query_param("device_id", "local"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        state
            .player
            .write()
            .apply_playback(Some(local_playback()), true);
        let request = ClientRequest::player(&state, PlayerRequest::ResumePause).unwrap();
        state.player.write().buffered_playback = None;

        let mut dispatcher = RequestDispatcher::new(&client, &state);
        dispatcher.dispatch(request);
        let (id, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        assert!(state.player.read().buffered_playback.is_none());
        dispatcher.apply(id, result.unwrap()).unwrap();
        assert!(
            !state
                .player
                .read()
                .buffered_playback
                .as_ref()
                .unwrap()
                .is_playing
        );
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
    async fn scheduled_playback_refreshes_share_a_deadline_but_manual_refresh_is_immediate() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;
        let (client, state) = mock_app(&server).await;
        client
            .spotify
            .set_session(client.auth_config.session())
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
        state.playback_changed.notify_one();
        tokio::task::yield_now().await;
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        wait_for_refresh(None).await;
        let immediate = last_update();
        for _ in 0..9 {
            tokio::time::advance(Duration::from_millis(100)).await;
            state.playback_changed.notify_one();
            tokio::task::yield_now().await;
        }
        assert_eq!(last_update(), immediate);
        tokio::time::advance(Duration::from_millis(101)).await;
        wait_for_refresh(immediate).await;

        let first = last_update();
        state.playback_changed.notify_one();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1001)).await;
        wait_for_refresh(first).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        drop(tx);
        dispatcher.await.unwrap();
    }

    #[tokio::test]
    async fn dispatcher_publishes_while_the_request_channel_is_idle() {
        let server = playlist_server(1).await;
        let (client, state) = mock_app(&server).await;
        client
            .spotify
            .set_session(client.auth_config.session())
            .await;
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
