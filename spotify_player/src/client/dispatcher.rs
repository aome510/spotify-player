use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use anyhow::{Context as _, Result};
use rspotify::model::Id as _;
use tokio::{
    task::{AbortHandle, Id, JoinError, JoinSet},
    time::Instant,
};
use tracing::{Instrument, Span};

use super::{
    handlers, AppClient, ClientRequest, ClientResponse, LibraryCollection, MutationKey,
    PlaylistChange,
};
use crate::state::{
    store_data_into_file_cache, Context, ContextId, ContextPageType, FileCacheKey, Item, ItemId,
    MemoryCaches, PageState, PlaylistFolderItem, SharedState, UserData, TTL_CACHE_DURATION,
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

#[derive(Clone)]
enum PlaybackTask {
    Idle,
    Pending(Instant, Refresh),
    Reading(AbortHandle, Refresh),
    Writing(Id),
}

impl PlaybackTask {
    fn blocks_commands(&self) -> bool {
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
    response: ClientResponse,
    started: Instant,
    span: Span,
}

struct MutationQueue {
    key: MutationKey,
    pending: VecDeque<ClientRequest>,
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
    library_reads: HashMap<LibraryCollection, AbortHandle>,
    // Key by the active task so even a failed or cancelled write identifies its queue.
    mutations: HashMap<Id, MutationQueue>,
    queue_refresh: Option<Id>,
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
            library_reads: HashMap::new(),
            mutations: HashMap::new(),
            queue_refresh: None,
            playback: PlaybackTask::Idle,
            commands: VecDeque::new(),
            closed: false,
        }
    }

    pub async fn run(mut self, requests: flume::Receiver<ClientRequest>) {
        let mut reconnect = std::pin::pin!(handlers::wait_for_reconnect(self.state, self.client));
        while !self.closed || !self.tasks.is_empty() || !self.commands.is_empty() {
            let playback = self.playback.clone();
            tokio::select! {
                request = requests.recv_async(), if !self.closed => match request {
                    Ok(request) => self.dispatch(request),
                    Err(_) => self.closed = true,
                },
                // Notify retains one follow-up for events during the delay or fetch.
                // A transfer's first GET can still be empty after streaming starts.
                () = self.state.playback_changed.notified(), if !self.closed && matches!(playback, PlaybackTask::Idle) => {
                    self.schedule_refresh(Refresh::Background);
                }
                refresh = playback.wait_for_refresh(), if !self.closed || !self.commands.is_empty() => {
                    self.refresh_playback(refresh);
                }
                result = self.complete_next(), if !self.tasks.is_empty() => {
                    if let Err(err) = result {
                        if err.downcast_ref::<JoinError>().is_some_and(JoinError::is_cancelled) {
                            tracing::debug!("Cancelled client request: {err:#}");
                        } else {
                            tracing::error!("Failed to handle client request: {err:#}");
                        }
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
        // Don't let superseded reads pile up behind a Retry-After cooldown.
        if let PlaybackTask::Reading(task, Refresh::Background) = &self.playback {
            task.abort();
        }
        self.playback = if matches!(request, ClientRequest::InitializePlayback(_)) {
            PlaybackTask::Reading(self.spawn_request(request), Refresh::Required)
        } else {
            PlaybackTask::Writing(self.spawn_request(request).id())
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

    fn restart_library_read(&mut self, collection: LibraryCollection) {
        if let Some(task) = self.library_reads.remove(&collection) {
            task.abort();
            // An interrupted startup read may be the only source of the other entries.
            if !self.closed {
                self.dispatch(ClientRequest::GetLibrary(collection));
            }
        }
    }

    fn finish_library_read(&mut self, collection: LibraryCollection, id: Id) -> bool {
        if self.library_reads.get(&collection).map(AbortHandle::id) != Some(id) {
            return false;
        }
        self.library_reads.remove(&collection);
        true
    }

    fn start_mutation(&mut self, request: ClientRequest, queue: MutationQueue) {
        let request = match request {
            ClientRequest::ToggleLiked(track) => {
                if self.state.data.read().user_data.is_liked_track(&track) {
                    ClientRequest::DeleteFromLibrary(ItemId::Track(track.id))
                } else {
                    ClientRequest::AddToLibrary(Item::Track(track))
                }
            }
            other => other,
        };
        let task = self.spawn_request(request);
        self.mutations.insert(task.id(), queue);
    }

    fn dispatch(&mut self, request: ClientRequest) {
        if let Some(key) = request.mutation_key() {
            if let Some(queue) = self.mutations.values_mut().find(|q| q.key == key) {
                queue.pending.push_back(request);
            } else {
                self.start_mutation(
                    request,
                    MutationQueue {
                        key,
                        pending: VecDeque::new(),
                    },
                );
            }
            return;
        }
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
                if matches!(self.playback, PlaybackTask::Idle) {
                    self.refresh_playback(Refresh::Background);
                }
                return;
            }
            ClientRequest::GetCurrentUserQueue => {
                if self.queue_refresh.is_none() {
                    self.queue_refresh = Some(self.spawn_request(request).id());
                }
                return;
            }
            ClientRequest::GetLibrary(collection) => {
                if !self.library_reads.contains_key(collection) {
                    let collection = *collection;
                    let task = self.spawn_request(request);
                    self.library_reads.insert(collection, task);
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
                self.contexts.insert(uri, task.id());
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

    fn spawn_request(&mut self, request: ClientRequest) -> AbortHandle {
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
    ) -> AbortHandle {
        self.tasks.spawn(async move {
            let response = operation.instrument(span.clone()).await?;
            Ok(CompletedRequest {
                response,
                started,
                span,
            })
        })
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
        if self.queue_refresh == Some(id) {
            self.queue_refresh = None;
        }
        let result = response.and_then(|response| self.apply(id, response));
        // Publish before resolving the next toggle. Drain accepted edits even on error or shutdown.
        if let Some(mut queue) = self.mutations.remove(&id) {
            if let Some(next) = queue.pending.pop_front() {
                self.start_mutation(next, queue);
            }
        }
        match self.playback {
            PlaybackTask::Writing(owner) if owner == id => {
                self.schedule_refresh(Refresh::Background);
            }
            PlaybackTask::Reading(ref owner, refresh) if owner.id() == id => {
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
            self.library_reads.retain(|_, task| task.id() != id);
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

    fn cache_library<T: Clone + serde::Serialize + 'static>(
        &self,
        key: FileCacheKey,
        select: fn(&UserData) -> &T,
    ) {
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            // Serialize writers and snapshot the latest data without holding the state lock during I/O.
            static WRITER: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
            let _writer = WRITER.lock();
            let items = select(&state.data.read().user_data).clone();
            let folder = &crate::config::get_config().cache_folder;
            if let Err(err) = store_data_into_file_cache(key, folder, &items) {
                tracing::warn!("Failed to cache {key:?}: {err:#}");
            }
        });
    }

    fn apply(&mut self, id: Id, completed: CompletedRequest) -> Result<()> {
        use ClientResponse as Response;
        let _entered = completed.span.enter();
        let state = self.state;
        match completed.response {
            Response::Done => {}
            Response::CurrentPlayback(playback) => {
                // A background read may have completed just before it was cancelled.
                if !matches!(&self.playback, PlaybackTask::Reading(owner, _) if owner.id() == id) {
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
            Response::PlayerUpdated(update) => {
                state.player.write().apply_player_update(update);
            }
            Response::PlaybackInvalidated(result) => {
                // A failed start or follow-up shuffle doesn't mean playback stopped.
                self.schedule_refresh(Refresh::Required);
                result?;
            }
            Response::PlaybackNotFound(error) => {
                state.player.write().apply_playback(None);
                self.schedule_refresh(Refresh::Required);
                return Err(error);
            }
            Response::CurrentUser(user) => state.data.write().user_data.user = Some(*user),
            Response::Devices(devices) => state.player.write().devices = devices,
            Response::CurrentUserQueue(queue) => state.player.write().queue = Some(*queue),
            Response::BrowseCategories(categories) => {
                state.data.write().browse.categories = Some(categories);
            }
            Response::BrowseCategoryPlaylists {
                category_id,
                playlists,
            } => {
                state
                    .data
                    .write()
                    .browse
                    .category_playlists
                    .insert(category_id, playlists);
            }
            Response::UserPlaylists(playlists) => {
                if !self.finish_library_read(LibraryCollection::Playlists, id) {
                    return Ok(());
                }
                let node = state.data.read().user_data.playlist_folder_node.clone();
                let playlists = if let Some(node) = node.filter(|n| !n.children.is_empty()) {
                    crate::playlist_folders::structurize(playlists, &node.children)
                } else {
                    playlists
                        .into_iter()
                        .map(PlaylistFolderItem::Playlist)
                        .collect()
                };
                state.data.write().user_data.playlists = playlists;
                self.cache_library(FileCacheKey::Playlists, |user| &user.playlists);
            }
            Response::UserSavedAlbums(albums) => {
                if !self.finish_library_read(LibraryCollection::SavedAlbums, id) {
                    return Ok(());
                }
                state.data.write().user_data.saved_albums = albums;
                self.cache_library(FileCacheKey::SavedAlbums, |user| &user.saved_albums);
            }
            Response::UserSavedShows(shows) => {
                if !self.finish_library_read(LibraryCollection::SavedShows, id) {
                    return Ok(());
                }
                state.data.write().user_data.saved_shows = shows;
                self.cache_library(FileCacheKey::SavedShows, |user| &user.saved_shows);
            }
            Response::UserFollowedArtists(artists) => {
                if !self.finish_library_read(LibraryCollection::FollowedArtists, id) {
                    return Ok(());
                }
                state.data.write().user_data.followed_artists = artists;
                self.cache_library(FileCacheKey::FollowedArtists, |user| &user.followed_artists);
            }
            Response::Lyrics { track_uri, lyrics } => {
                state
                    .data
                    .write()
                    .caches
                    .lyrics
                    .insert(track_uri, lyrics, *TTL_CACHE_DURATION);
            }
            Response::Search { query, result } => match result {
                Ok(results) => state.data.write().caches.complete_search(query, results),
                Err(err) => {
                    state.data.write().caches.fail_search(query);
                    return Err(err);
                }
            },
            Response::Context { uri, context } => {
                if !self.finish_context_task(&uri, id) {
                    return Ok(());
                }
                let saved_tracks = if uri == USER_LIKED_TRACKS_URI {
                    let Context::Tracks { tracks, .. } = context.as_ref() else {
                        anyhow::bail!("expected a tracks context for liked tracks");
                    };
                    Some(tracks.iter().map(|t| (t.id.uri(), t.clone())).collect())
                } else {
                    None
                };
                let mut data = state.data.write();
                data.caches
                    .context
                    .insert(uri, *context, *TTL_CACHE_DURATION);
                if let Some(tracks) = saved_tracks {
                    data.user_data.saved_tracks = tracks;
                    drop(data);
                    self.cache_library(FileCacheKey::SavedTracks, |user| &user.saved_tracks);
                }
            }
            Response::PlaylistUpdated {
                playlist_uri,
                change,
            } => {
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
            Response::AddedToLibrary(item) => {
                match *item {
                    Item::Track(_) => self.invalidate_liked_tracks(),
                    Item::Album(_) => self.restart_library_read(LibraryCollection::SavedAlbums),
                    Item::Show(_) => self.restart_library_read(LibraryCollection::SavedShows),
                    Item::Artist(_) => {
                        self.restart_library_read(LibraryCollection::FollowedArtists);
                    }
                    Item::Playlist(_) => self.restart_library_read(LibraryCollection::Playlists),
                }
                state.data.write().user_data.add(*item);
            }
            Response::DeletedFromLibrary(item) => {
                match item {
                    ItemId::Track(_) => self.invalidate_liked_tracks(),
                    ItemId::Album(_) => self.restart_library_read(LibraryCollection::SavedAlbums),
                    ItemId::Show(_) => self.restart_library_read(LibraryCollection::SavedShows),
                    ItemId::Artist(_) => {
                        self.restart_library_read(LibraryCollection::FollowedArtists);
                    }
                    ItemId::Playlist(_) => self.restart_library_read(LibraryCollection::Playlists),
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
    use crate::client::tests::{
        expect_get, expect_request, expect_status, local_playback, mock_app, playlist_response,
        sample_track,
    };
    use crate::client::PlayerRequest;
    use crate::state::{AlbumId, PlayableId, PlaylistId, TrackId};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    async fn app_with_middleware(server: &MockServer) -> (AppClient, SharedState) {
        let (mut client, state) = mock_app(server).await;
        client.api_client = client.api_client.with_ncspot_middleware(1).unwrap();
        (client, state)
    }

    fn start_dispatcher(
        client: AppClient,
        state: &SharedState,
    ) -> (flume::Sender<ClientRequest>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = flume::unbounded();
        let state = state.clone();
        let task =
            tokio::spawn(async move { RequestDispatcher::new(&client, &state).run(rx).await });
        (tx, task)
    }

    async fn wait_until(ready: impl Fn() -> bool) {
        // The refresh tests pause Tokio time, so bound the wait with wall time.
        let start = std::time::Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "dispatcher timed out"
            );
            tokio::task::yield_now().await;
        }
    }

    async fn playlist_server(loads: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/playlists/mix"))
            .respond_with(ResponseTemplate::new(200).set_body_json(playlist_response()))
            .expect(loads)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn stale_read_cannot_publish_before_or_after_a_pause() {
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
            let toggle = ClientRequest::Player(PlayerRequest::ResumePause);
            let mut playback = local_playback();
            playback.device.volume_percent = Some(30);
            state.player.write().apply_playback(Some(playback));
            let mut dispatcher = RequestDispatcher::new(&client, &state);
            let before = state.player.read().playback_metadata();
            dispatcher.dispatch(ClientRequest::GetCurrentPlayback);
            let (id, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
            assert_eq!(state.player.read().playback_metadata(), before);
            dispatcher.dispatch(toggle);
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
            assert_eq!(current.device.volume_percent, Some(30));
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
            expect_status(&server, verb, endpoint, 204).await;
            expect_get(&server, "/v1/me/player", &playback).await;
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

            expect_status(&server, "PUT", "/v1/me/player/play", play_status).await;
            if let Some(status) = shuffle_status {
                expect_status(&server, "PUT", "/v1/me/player/shuffle", status).await;
            }
            expect_status(&server, "GET", "/v1/me/player", 204).await;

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
    async fn failed_commands_and_pending_catalog_loads_do_not_block_queued_toggles() {
        let server = playlist_server(1).await;
        for (endpoint, status) in [
            ("/v1/me/player/pause", 500),
            ("/v1/me/player/pause", 204),
            ("/v1/me/player/play", 204),
        ] {
            expect_status(&server, "PUT", endpoint, status).await;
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

    async fn rate_limited_app(server: &MockServer) -> (AppClient, SharedState) {
        let (client, state) = app_with_middleware(server).await;
        state.player.write().apply_playback(Some(local_playback()));
        expect_request(
            server,
            "PUT",
            "/v1/me/player/pause",
            ResponseTemplate::new(429).insert_header("retry-after", "60"),
        )
        .await;
        let pause = ClientRequest::Player(PlayerRequest::Pause);
        assert!(RequestDispatcher::new(&client, &state)
            .execute(pause)
            .await
            .is_err());
        (client, state)
    }

    #[tokio::test]
    async fn queue_polls_share_one_read_during_cooldown_and_can_retry_after_failure() {
        let server = MockServer::start().await;
        let (client, state) = rate_limited_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let endpoint = "/v1/me/player/queue";
        let queue = serde_json::json!({"currently_playing": null, "queue": []});
        expect_get(&server, endpoint, &queue).await;

        tokio::time::pause();
        for _ in 0..12 {
            dispatcher.dispatch(ClientRequest::GetCurrentUserQueue);
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        // Don't let virtual time advance to the HTTP timeout while waiting for the mock server.
        tokio::time::resume();
        dispatcher.complete_next().await.unwrap();
        assert!(state.player.read().queue.is_some());
        assert!(dispatcher.tasks.is_empty());

        expect_status(&server, "GET", endpoint, 500).await;
        expect_get(&server, endpoint, queue).await;
        let request = ClientRequest::GetCurrentUserQueue;
        assert!(dispatcher.execute(request.clone()).await.is_err());
        dispatcher.execute(request).await.unwrap();
    }

    #[tokio::test]
    async fn only_the_latest_background_refresh_runs_after_a_cooldown() {
        let server = MockServer::start().await;
        let (client, state) = rate_limited_app(&server).await;
        Mock::given(method("PUT"))
            .and(path("/v1/me/player/volume"))
            .respond_with(ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/me/player"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        tokio::time::pause();
        let (tx, dispatcher) = start_dispatcher(client, &state);
        for expected in [51, 52, 53] {
            tx.send(ClientRequest::Player(PlayerRequest::ChangeVolume(1)))
                .unwrap();
            wait_until(|| {
                state
                    .player
                    .read()
                    .playback
                    .as_ref()
                    .unwrap()
                    .device
                    .volume_percent
                    == Some(expected)
            })
            .await;
            tokio::time::advance(Duration::from_millis(1100)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
        tokio::time::advance(Duration::from_secs(62)).await;
        wait_until(|| state.player.read().playback.is_none()).await;
        drop(tx);
        dispatcher.await.unwrap();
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
        expect_status(&server, "PUT", "/v1/me/player/pause", 204).await;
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
        expect_get(&server, "/v1/me/player", playback).await;

        let (tx, dispatcher) = start_dispatcher(client, &state);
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
        wait_until(|| !current().is_playing).await;
        let paused_at = current().progress;
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        while server.received_requests().await.unwrap().len() < 3 {
            assert!(start.elapsed() < Duration::from_secs(5));
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(401)).await;
        wait_until(|| current().shuffle_state).await;
        tx.send(ClientRequest::GetCurrentPlayback).unwrap();
        tokio::time::advance(Duration::from_millis(999)).await;
        tokio::task::yield_now().await;
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        assert!(!current().is_playing);
        assert_eq!(current().progress, paused_at);
        tokio::time::advance(Duration::from_millis(2)).await;
        wait_until(|| current().device.volume_percent == Some(37)).await;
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
        expect_status(&server, "GET", "/v1/me/player", 204).await;
        expect_get(&server, "/v1/me/player", local_playback()).await;
        let (tx, dispatcher) = start_dispatcher(client, &state);
        let last_update = || state.player.read().playback_last_updated_time;

        tokio::time::pause();
        tx.send(ClientRequest::InitializePlayback(
            crate::client::PlaybackInit {
                resume: false,
                retired_device_id: None,
                streaming: false,
            },
        ))
        .unwrap();
        wait_until(|| last_update().is_some()).await;
        let immediate = last_update();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1001)).await;
        wait_until(|| last_update() != immediate).await;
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
        wait_until(|| last_update() != second).await;

        // No new event or manual refresh should be needed to recover.
        let empty = last_update();
        assert!(state.player.read().playback.is_none());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(999)).await;
        assert_eq!(last_update(), empty);
        tokio::time::advance(Duration::from_millis(2)).await;
        wait_until(|| last_update() != empty).await;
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
        let (tx, dispatcher) = start_dispatcher(client, &state);
        let id = ContextId::Playlist(PlaylistId::from_id("mix").unwrap());
        tx.send(ClientRequest::GetContext(id.clone())).unwrap();
        wait_until(|| state.data.read().caches.context.contains_key(&id.uri())).await;
        drop(tx);
        dispatcher.await.unwrap();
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
    async fn stalled_save_blocks_only_the_same_item_until_cancelled() {
        let server = playlist_server(1).await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        state.player.write().apply_playback(Some(local_playback()));
        let track = sample_track("same");
        let stalled = Mock::given(method("GET"))
            .and(path("/v1/me/library/contains"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        expect_status(&server, "PUT", "/v1/me/player/pause", 204).await;
        expect_status(&server, "DELETE", "/v1/me/library", 204).await;
        dispatcher.dispatch(ClientRequest::AddToLibrary(Item::Track(track.clone())));
        tokio::time::timeout(Duration::from_secs(5), async {
            stalled.wait_until_satisfied().await;
            dispatcher.dispatch(ClientRequest::DeleteFromLibrary(ItemId::Track(track.id)));
            dispatcher.dispatch(ClientRequest::DeleteFromLibrary(ItemId::Album(
                AlbumId::from_id("same").unwrap(),
            )));
            dispatcher.dispatch(ClientRequest::GetContext(ContextId::Playlist(
                PlaylistId::from_id("mix").unwrap(),
            )));
            dispatcher.dispatch(ClientRequest::Player(PlayerRequest::ResumePause));
            for _ in 0..3 {
                dispatcher.complete_next().await.unwrap();
            }
        })
        .await
        .expect("unrelated requests should not wait for the save");
        assert_eq!(dispatcher.tasks.len(), 1);
        let requests = server.received_requests().await.unwrap();
        let delete = requests.iter().find(|r| r.method == "DELETE").unwrap();
        assert_eq!(
            delete.url.query_pairs().next().unwrap().1,
            "spotify:album:same"
        );

        expect_status(&server, "DELETE", "/v1/me/library", 204).await;
        dispatcher.tasks.abort_all();
        assert!(dispatcher.complete_next().await.is_err());
        dispatcher.complete_next().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.last().unwrap().url.query_pairs().next().unwrap().1,
            "spotify:track:same"
        );
    }

    #[tokio::test]
    async fn queued_toggles_use_only_successfully_published_edits() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let track = sample_track("toggle");
        let liked = || state.data.read().user_data.is_liked_track(&track);
        for status in [403, 204] {
            expect_get(&server, "/v1/me/library/contains", [false]).await;
            expect_status(&server, "PUT", "/v1/me/library", status).await;
        }
        expect_status(&server, "DELETE", "/v1/me/library", 204).await;
        for _ in 0..3 {
            dispatcher.dispatch(ClientRequest::ToggleLiked(track.clone()));
        }
        assert!(dispatcher.complete_next().await.is_err());
        assert!(!liked());
        dispatcher.complete_next().await.unwrap();
        assert!(liked());
        dispatcher.complete_next().await.unwrap();
        assert!(!liked());
    }

    #[tokio::test]
    async fn playlist_edit_waits_only_for_its_own_contents() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let mix = PlaylistId::from_id("mix").unwrap();
        let remove =
            |id| ClientRequest::DeleteTrackFromPlaylist(id, TrackId::from_id("t").unwrap());
        let success =
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"snapshot_id": "new"}));
        for playlist in ["mix", "other", "mix", "mix"] {
            expect_request(
                &server,
                "DELETE",
                &format!("/v1/playlists/{playlist}/items"),
                success.clone(),
            )
            .await;
        }
        expect_status(&server, "DELETE", "/v1/me/library", 204).await;
        dispatcher.dispatch(remove(mix.clone()));
        let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        dispatcher.dispatch(remove(mix.clone()));
        dispatcher.dispatch(remove(mix.clone()));
        dispatcher.dispatch(remove(PlaylistId::from_id("other").unwrap()));
        dispatcher.dispatch(ClientRequest::DeleteFromLibrary(ItemId::Playlist(mix)));
        dispatcher.complete_next().await.unwrap();
        dispatcher.complete_next().await.unwrap();
        assert!(dispatcher.tasks.is_empty());
        dispatcher.finish(old, result).unwrap();
        assert!(dispatcher
            .finish(old, Err(anyhow::anyhow!("late failure")))
            .is_err());
        assert_eq!(dispatcher.tasks.len(), 1);
        dispatcher.complete_next().await.unwrap();
        dispatcher.complete_next().await.unwrap();
    }

    #[tokio::test]
    async fn playlist_adds_stay_together_and_drain_after_partial_failure() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let items = "/v1/playlists/mix/items";
        let success =
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"snapshot_id": "new"}));
        expect_request(
            &server,
            "DELETE",
            items,
            success.clone().set_delay(Duration::from_millis(50)),
        )
        .await;
        expect_status(&server, "POST", items, 429).await;
        expect_request(&server, "DELETE", items, success.clone()).await;
        expect_request(&server, "POST", items, success.clone()).await;
        expect_request(&server, "PUT", items, success).await;
        let playlist = PlaylistId::from_id("mix").unwrap();
        let add = ClientRequest::AddPlayableToPlaylist(
            playlist.clone(),
            PlayableId::Track(TrackId::from_id("track").unwrap()),
        );
        dispatcher.dispatch(add.clone());
        dispatcher.dispatch(add);
        dispatcher.dispatch(ClientRequest::ReorderPlaylistItems {
            playlist_id: playlist,
            insert_index: 1,
            range_start: 0,
            range_length: None,
            snapshot_id: None,
        });
        let (tx, rx) = flume::unbounded();
        drop(tx);
        dispatcher.run(rx).await;
        let requests = server.received_requests().await.unwrap();
        let methods: Vec<_> = requests.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(methods, ["DELETE", "POST", "DELETE", "POST", "PUT"]);
    }

    #[tokio::test]
    async fn saved_albums_read_cannot_undo_removal_or_replace_a_newer_read() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let page = |ids: &[&str]| {
            let items: Vec<_> = ids
                .iter()
                .map(|id| {
                    serde_json::json!({
                        "added_at": "2025-01-01T00:00:00Z",
                        "album": {
                            "id": id, "name": id, "album_type": "album", "artists": [],
                            "copyrights": [], "external_ids": {}, "external_urls": {},
                            "href": "", "images": [], "release_date": "2025",
                            "release_date_precision": "year", "tracks": playlist_response()["items"]
                        }
                    })
                })
                .collect();
            serde_json::json!({"href": "", "items": items, "limit": 50, "offset": 0, "total": ids.len()})
        };
        let read = ClientRequest::GetLibrary(LibraryCollection::SavedAlbums);
        let remove =
            ClientRequest::DeleteFromLibrary(ItemId::Album(AlbumId::from_id("A").unwrap()));
        let albums = || {
            state
                .data
                .read()
                .user_data
                .saved_albums
                .iter()
                .map(|album| album.id.id().to_owned())
                .collect::<Vec<_>>()
        };
        for old_finishes_last in [false, true] {
            expect_get(&server, "/v1/me/albums", page(&["A"])).await;
            dispatcher.dispatch(read.clone());
            let (valid, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
            expect_status(&server, "DELETE", "/v1/me/library", 403).await;
            assert!(dispatcher.execute(remove.clone()).await.is_err());
            dispatcher.finish(valid, result).unwrap();
            assert_eq!(albums(), ["A"]);

            // Hold the pre-edit snapshot at the publication boundary, even if cancellation races it.
            expect_get(&server, "/v1/me/albums", page(&["A", "B"])).await;
            dispatcher.dispatch(read.clone());
            let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
            expect_status(&server, "DELETE", "/v1/me/library", 204).await;
            expect_get(&server, "/v1/me/albums", page(&["B"])).await;
            dispatcher.dispatch(remove.clone());
            dispatcher.complete_next().await.unwrap();
            assert!(albums().is_empty());
            if old_finishes_last {
                dispatcher.complete_next().await.unwrap();
            }
            dispatcher.finish(old, result).unwrap();
            if !old_finishes_last {
                assert!(albums().is_empty());
                dispatcher.complete_next().await.unwrap();
            }
            assert_eq!(albums(), ["B"]);
            assert!(dispatcher.tasks.is_empty());
        }
    }

    #[tokio::test]
    async fn failed_playlist_reload_keeps_the_new_playlist_and_allows_retry() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        let read = ClientRequest::GetLibrary(LibraryCollection::Playlists);
        let playlist = playlist_response();
        let mut page = playlist["items"].clone();
        expect_get(&server, "/v1/me/playlists", &page).await;
        dispatcher.dispatch(read.clone());
        let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();

        expect_request(
            &server,
            "POST",
            "/v1/me/playlists",
            ResponseTemplate::new(201).set_body_json(&playlist),
        )
        .await;
        expect_status(&server, "GET", "/v1/me/playlists", 500).await;
        dispatcher.dispatch(ClientRequest::CreatePlaylist {
            user_id: Some(crate::state::UserId::from_id("user").unwrap()),
            playlist_name: "mix".into(),
            public: false,
            collab: false,
            desc: String::new(),
        });
        dispatcher.complete_next().await.unwrap();
        assert!(dispatcher.complete_next().await.is_err());
        dispatcher.finish(old, result).unwrap();
        assert!(matches!(
            state.data.read().user_data.playlists.as_slice(),
            [PlaylistFolderItem::Playlist(p)] if p.id.id() == "mix"
        ));

        page["items"] = serde_json::json!([playlist]);
        page["total"] = 1.into();
        expect_get(&server, "/v1/me/playlists", page).await;
        dispatcher.execute(read).await.unwrap();
    }

    #[tokio::test]
    async fn stalled_album_reads_coalesce_without_blocking_playback_or_other_collections() {
        let server = MockServer::start().await;
        let (client, state) = mock_app(&server).await;
        let mut dispatcher = RequestDispatcher::new(&client, &state);
        state.player.write().apply_playback(Some(local_playback()));
        let read = ClientRequest::GetLibrary(LibraryCollection::SavedAlbums);
        let stalled = Mock::given(method("GET"))
            .and(path("/v1/me/albums"))
            .respond_with(ResponseTemplate::new(500).set_delay(Duration::from_secs(60)))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        expect_status(&server, "PUT", "/v1/me/player/pause", 204).await;
        expect_get(&server, "/v1/me/shows", &playlist_response()["items"]).await;
        dispatcher.dispatch(read.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            stalled.wait_until_satisfied().await;
            dispatcher.dispatch(read.clone());
            dispatcher.dispatch(ClientRequest::GetLibrary(LibraryCollection::SavedShows));
            dispatcher.dispatch(ClientRequest::Player(PlayerRequest::ResumePause));
            dispatcher.complete_next().await.unwrap();
            dispatcher.complete_next().await.unwrap();
        })
        .await
        .expect("playback and shows should finish before albums");
        assert!(!state.player.read().current_playback().unwrap().is_playing);
        assert_eq!(dispatcher.tasks.len(), 1);

        dispatcher.tasks.abort_all();
        assert!(dispatcher.complete_next().await.is_err());
        drop(stalled);
        expect_get(&server, "/v1/me/albums", &playlist_response()["items"]).await;
        dispatcher.execute(read).await.unwrap();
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
        expect_get(&server, "/v1/me/tracks", &page).await;
        expect_status(&server, "GET", "/v1/me/tracks", 500).await;
        dispatcher.dispatch(request.clone());
        dispatcher.dispatch(request.clone());
        dispatcher.complete_next().await.unwrap();
        assert!(dispatcher.complete_next().await.is_err());
        {
            let data = state.data.read();
            assert!(data.user_data.saved_tracks.contains_key(&id.uri()));
            assert!(data.caches.context.contains_key(USER_LIKED_TRACKS_URI));
        }
        let on_disk = || {
            crate::state::load_data_from_file_cache::<HashMap<String, crate::state::Track>>(
                FileCacheKey::SavedTracks,
                cache,
            )
        };
        wait_until(|| on_disk().is_some_and(|tracks| tracks.contains_key(&id.uri()))).await;

        page["items"][0]["track"]["id"] = "stale".into();
        expect_get(&server, "/v1/me/tracks", page).await;
        dispatcher.dispatch(request);
        let (old, result) = dispatcher.tasks.join_next_with_id().await.unwrap().unwrap();
        expect_status(&server, "DELETE", "/v1/me/library", 204).await;
        expect_get(&server, "/v1/me/tracks", &playlist_response()["items"]).await;
        dispatcher
            .execute(ClientRequest::DeleteFromLibrary(ItemId::Track(id)))
            .await
            .unwrap();
        dispatcher.finish(old, result).unwrap();
        assert!(state.data.read().user_data.saved_tracks.is_empty());
        // The follow-up must read Spotify again rather than reuse the pre-edit page.
        dispatcher.complete_next().await.unwrap();
        assert!(state.data.read().user_data.saved_tracks.is_empty());
        wait_until(|| on_disk().is_some_and(|tracks| tracks.is_empty())).await;
    }

    #[tokio::test]
    async fn failed_liked_read_runs_one_queued_follow_up_unless_shutting_down() {
        let request = ClientRequest::GetContext(ContextId::Tracks(USER_LIKED_TRACKS_ID.clone()));
        for closed in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/me/tracks"))
                .respond_with(ResponseTemplate::new(500))
                .expect(if closed { 1 } else { 2 })
                .mount(&server)
                .await;
            let (client, state) = mock_app(&server).await;
            let mut dispatcher = RequestDispatcher::new(&client, &state);
            for _ in 0..4 {
                dispatcher.dispatch(request.clone());
            }
            dispatcher.closed = closed;
            assert_eq!(dispatcher.tasks.len(), 1);
            assert!(dispatcher.complete_next().await.is_err());
            if !closed {
                assert_eq!(dispatcher.tasks.len(), 1);
                assert!(dispatcher.complete_next().await.is_err());
            }
            assert!(dispatcher.tasks.is_empty());
        }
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
