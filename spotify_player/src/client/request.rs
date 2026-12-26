use anyhow::{Context as _, Result};

use crate::state::{
    AlbumId, Category, ContextId, Item, ItemId, PlayableId, Playback, PlaylistId, State, TrackId,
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

#[derive(Clone, Debug)]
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

impl ClientRequest {
    /// Check availability now, but leave relative values for FIFO execution.
    pub fn player(state: &State, command: PlayerRequest) -> Result<Self> {
        match command {
            PlayerRequest::ChangeVolume(_) | PlayerRequest::Volume(_) => {
                state
                    .player
                    .read()
                    .playback
                    .as_ref()
                    .and_then(|p| p.device.volume_percent)
                    .context("playback has no volume")?;
            }
            PlayerRequest::SeekBy(_) => {
                state
                    .player
                    .read()
                    .playback
                    .as_ref()
                    .and_then(|p| p.progress)
                    .context("playback has no progress")?;
            }
            _ => {}
        }
        Ok(Self::Player(command))
    }
}
