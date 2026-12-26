use anyhow::{Context as _, Result};

use crate::state::{
    AlbumId, Category, ContextId, Item, ItemId, PlayableId, Playback, PlaybackMetadata,
    PlayerState, PlaylistId, State, TrackId, UserId,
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
    Repeat,
    Shuffle,
    Volume(u8),
    ToggleMute,
    TransferPlayback(String, bool),
    StartPlayback(Playback, Option<bool>),
}

#[derive(Clone, Debug)]
/// Relative controls stay unresolved until the previous command finishes.
pub enum PlayerAction {
    Command(PlayerRequest),
    ChangeVolume(i32),
    SetVolume(u8),
    SeekBy(chrono::Duration),
    SeekAt { column: u16, width: u16 },
    TransferTo(String),
}

impl From<PlayerRequest> for PlayerAction {
    fn from(command: PlayerRequest) -> Self {
        Self::Command(command)
    }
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
    Player(PlayerAction),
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
    pub fn player(state: &State, action: impl Into<PlayerAction>) -> Result<Self> {
        let action = action.into();
        // Report unavailable controls to the caller without freezing their values.
        if !matches!(action, PlayerAction::Command(_)) {
            let (command, _) = action.clone().resolve(&state.player.read())?;
            if matches!(action, PlayerAction::SeekAt { .. }) {
                return Ok(Self::Player(command.into()));
            }
        }
        Ok(Self::Player(action))
    }
}

impl PlayerAction {
    pub fn resolve(
        self,
        player: &PlayerState,
    ) -> Result<(PlayerRequest, Option<PlaybackMetadata>)> {
        let playback = player.playback_metadata();
        let duration = || match player.currently_playing() {
            Some(rspotify::model::PlayableItem::Track(track)) => Some(track.duration),
            Some(rspotify::model::PlayableItem::Episode(episode)) => Some(episode.duration),
            _ => None,
        };
        let volume = || {
            playback
                .as_ref()
                .and_then(|p| p.volume)
                .context("playback has no volume")
        };
        let command = match self {
            Self::Command(command) => command,
            Self::ChangeVolume(offset) => {
                PlayerRequest::Volume(volume()?.saturating_add_signed(offset).min(100) as u8)
            }
            Self::SetVolume(percent) => {
                volume()?;
                PlayerRequest::Volume(percent)
            }
            Self::SeekBy(delta) => {
                let position = player
                    .playback_progress()
                    .context("playback has no progress")?
                    .checked_add(&delta)
                    .context("invalid seek position")?;
                let position = position.max(chrono::Duration::zero());
                PlayerRequest::SeekTrack(duration().map_or(position, |end| position.min(end)))
            }
            Self::SeekAt { column, width } => {
                let duration = duration().context("playback has no duration")?;
                anyhow::ensure!(column < width, "seek position outside progress bar");
                let ms = duration
                    .num_milliseconds()
                    .checked_mul(i64::from(column))
                    .context("invalid track duration")?
                    / i64::from(width);
                PlayerRequest::SeekTrack(chrono::Duration::milliseconds(ms))
            }
            Self::TransferTo(device_id) => {
                let playing = player.playback.as_ref().is_some_and(|p| p.is_playing);
                PlayerRequest::TransferPlayback(device_id, playing)
            }
        };
        Ok((command, playback))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::local_playback;

    #[test]
    fn relative_controls_resolve_against_the_latest_playback() {
        crate::config::init_test_config();
        let state = State::new(false, std::sync::Arc::default());
        let mut playback = local_playback();
        playback.is_playing = false;
        playback.progress = Some(chrono::Duration::seconds(12));
        state.player.write().apply_playback(Some(playback.clone()));

        let volume = ClientRequest::player(&state, PlayerAction::ChangeVolume(60)).unwrap();
        let seek =
            ClientRequest::player(&state, PlayerAction::SeekBy(chrono::Duration::seconds(-5)))
                .unwrap();
        playback.device.volume_percent = Some(45);
        playback.progress = Some(chrono::Duration::seconds(3));
        state.player.write().apply_playback(Some(playback));
        let (ClientRequest::Player(volume), ClientRequest::Player(seek)) = (volume, seek) else {
            panic!("expected player actions");
        };
        assert!(matches!(
            volume.resolve(&state.player.read()).unwrap().0,
            PlayerRequest::Volume(100)
        ));
        assert!(matches!(seek.resolve(&state.player.read()).unwrap().0,
            PlayerRequest::SeekTrack(position) if position.is_zero()));
        state.player.write().apply_playback(None);
        assert!(ClientRequest::player(&state, PlayerAction::ChangeVolume(1)).is_err());
    }
}
