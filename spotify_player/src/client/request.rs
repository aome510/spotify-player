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

/// Input resolved against the same snapshot as the target device.
pub enum PlayerAction {
    Command(PlayerRequest),
    ChangeVolume(i32),
    SetVolume(u8),
    SeekBy(chrono::Duration),
    SeekFrom {
        progress: chrono::Duration,
        delta: chrono::Duration,
        playback: PlaybackMetadata,
    },
    SeekAt {
        column: u16,
        width: u16,
    },
    TransferTo(usize),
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
    Player {
        command: PlayerRequest,
        playback: Option<PlaybackMetadata>,
        #[cfg(feature = "streaming")]
        streaming: bool,
    },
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
        let (command, playback) = action.into().resolve(&state.player.read())?;
        Ok(Self::Player {
            command,
            playback,
            #[cfg(feature = "streaming")]
            streaming: state.is_streaming_enabled(),
        })
    }
}

impl PlayerAction {
    pub fn resolve(
        self,
        player: &PlayerState,
    ) -> Result<(PlayerRequest, Option<PlaybackMetadata>)> {
        let volume = || {
            player
                .buffered_playback
                .as_ref()
                .and_then(|p| p.volume)
                .context("playback has no volume")
        };
        let seek = |progress: chrono::Duration, delta: chrono::Duration| -> Result<_> {
            let position = progress
                .checked_add(&delta)
                .context("invalid seek position")?;
            Ok(PlayerRequest::SeekTrack(
                position.max(chrono::Duration::zero()),
            ))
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
            Self::SeekBy(delta) => seek(
                player
                    .playback_progress()
                    .context("playback has no progress")?,
                delta,
            )?,
            Self::SeekFrom {
                progress,
                delta,
                playback,
            } => {
                return Ok((seek(progress, delta)?, Some(playback)));
            }
            Self::SeekAt { column, width } => {
                use rspotify::model::PlayableItem;
                let duration = match player.currently_playing() {
                    Some(PlayableItem::Track(track)) => track.duration,
                    Some(PlayableItem::Episode(episode)) => episode.duration,
                    _ => anyhow::bail!("playback has no duration"),
                };
                anyhow::ensure!(column < width, "seek position outside progress bar");
                let ms = duration
                    .num_milliseconds()
                    .checked_mul(i64::from(column))
                    .context("invalid track duration")?
                    / i64::from(width);
                PlayerRequest::SeekTrack(chrono::Duration::milliseconds(ms))
            }
            Self::TransferTo(index) => {
                let device = player
                    .devices
                    .get(index)
                    .context("device is no longer available")?;
                let playing = player.playback.as_ref().is_some_and(|p| p.is_playing);
                PlayerRequest::TransferPlayback(device.id.clone(), playing)
            }
        };
        Ok((command, player.buffered_playback.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::local_playback;

    #[test]
    fn relative_controls_capture_the_command_and_target_together() {
        crate::config::init_test_config();
        let state = State::new(false, std::sync::Arc::default());
        let mut playback = local_playback();
        playback.is_playing = false;
        playback.progress = Some(chrono::Duration::seconds(12));
        state.player.write().apply_playback(Some(playback), true);

        let volume = ClientRequest::player(&state, PlayerAction::ChangeVolume(60)).unwrap();
        let seek =
            ClientRequest::player(&state, PlayerAction::SeekBy(chrono::Duration::seconds(-5)))
                .unwrap();
        state.player.write().apply_playback(None, true);

        let ClientRequest::Player {
            command: PlayerRequest::Volume(100),
            playback: Some(target),
            ..
        } = volume
        else {
            panic!("expected a bounded volume change");
        };
        assert_eq!(target.volume, Some(50));
        assert_eq!(target.device_id.as_deref(), Some("local"));
        assert!(matches!(seek, ClientRequest::Player {
            command: PlayerRequest::SeekTrack(position), playback: Some(original), ..
        } if position == chrono::Duration::seconds(7) && original == target));
        assert!(ClientRequest::player(&state, PlayerAction::ChangeVolume(1)).is_err());
    }
}
