use anyhow::Result;
use rspotify::model::LibraryId;

use crate::state::{
    AlbumId, Category, ContextId, Item, ItemId, PlayableId, Playback, PlaylistId, Track, TrackId,
    UserId,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryCollection {
    Playlists,
    SavedAlbums,
    SavedShows,
    FollowedArtists,
}

#[derive(Clone, derive_more::Debug)]
/// A request to the client
pub enum ClientRequest {
    GetCurrentUser,
    GetDevices,
    GetBrowseCategories,
    GetBrowseCategoryPlaylists(Category),
    GetLibrary(LibraryCollection),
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
    ToggleLiked(Track),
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
    CreatePlaylist {
        user_id: Option<UserId<'static>>,
        playlist_name: String,
        public: bool,
        collab: bool,
        desc: String,
    },
}

#[derive(PartialEq, Eq)]
pub(super) enum MutationKey {
    Membership(LibraryId<'static>),
    PlaylistContents(PlaylistId<'static>),
}

impl ClientRequest {
    pub(super) fn mutation_key(&self) -> Option<MutationKey> {
        Some(match self {
            Self::AddToLibrary(item) => MutationKey::Membership(item.library_id().into_static()),
            Self::DeleteFromLibrary(id) => MutationKey::Membership(id.library_id().into_static()),
            Self::ToggleLiked(track) => MutationKey::Membership(LibraryId::Track(track.id.clone())),
            Self::AddPlayableToPlaylist(id, _)
            | Self::DeleteTrackFromPlaylist(id, _)
            | Self::ReorderPlaylistItems {
                playlist_id: id, ..
            } => MutationKey::PlaylistContents(id.clone()),
            _ => return None,
        })
    }
}
