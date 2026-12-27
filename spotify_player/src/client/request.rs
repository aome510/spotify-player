use anyhow::Result;

use crate::state::{
    AlbumId, Category, ContextId, Item, ItemId, PlayableId, Playback, PlaylistId, TrackId, UserId,
};

#[derive(Clone, Debug)]
/// A request that modifies the player's playback
pub enum PlayerRequest {
    NextTrack,
    PreviousTrack,
    Resume,
    Pause,
    ResumePause,
    SeekTrack(chrono::Duration),
    SeekBy(chrono::Duration),
    Repeat,
    Shuffle,
    Volume(u8),
    ChangeVolume(i32),
    ToggleMute,
    TransferPlayback(String),
    StartPlayback(Playback, Option<bool>),
}

#[derive(Clone, derive_more::Debug)]
/// A request to the client
pub enum ClientRequest {
    GetCurrentUser,
    GetDevices,
    GetBrowseCategories,
    GetBrowseCategoryPlaylists(Category),
    GetUserPlaylists,
    GetUserSavedAlbums,
    GetUserSavedShows,
    GetUserFollowedArtists,
    GetContext(ContextId),
    GetCurrentPlayback,
    Search(String),
    AddPlayableToQueue(PlayableId<'static>),
    AddAlbumToQueue(AlbumId<'static>),
    AddPlayableToPlaylist(PlaylistId<'static>, PlayableId<'static>),
    DeleteTrackFromPlaylist(PlaylistId<'static>, TrackId<'static>),
    ReorderPlaylistItems {
        playlist_id: PlaylistId<'static>,
        insert_index: usize,
        range_start: usize,
        range_length: Option<usize>,
        snapshot_id: Option<String>,
    },
    AddToLibrary(Item),
    DeleteFromLibrary(ItemId),
    Player(PlayerRequest),
    Connect {
        device_id: String,
        #[debug(skip)]
        reply: flume::Sender<Result<()>>,
    },
    InitializePlayback(super::PlaybackInit),
    GetCurrentUserQueue,
    GetLyrics {
        track_id: TrackId<'static>,
    },
    /// Load a library item's image into `caches.thumbnails`.
    #[cfg(feature = "image")]
    LoadThumbnail(String),
    CreatePlaylist {
        user_id: Option<UserId<'static>>,
        playlist_name: String,
        public: bool,
        collab: bool,
        desc: String,
    },
}
