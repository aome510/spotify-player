use super::model::{
    AlbumId, ArtistId, ContextId, Device, PlaybackMetadata, PlaylistId, ShowId, TracksId,
};
use super::queue::CustomQueue;

#[derive(Clone, Copy)]
pub enum PlaybackUpdate {
    Playing(bool),
    Seek(chrono::Duration),
    Volume(u32),
    Mute(u32),
    Repeat(rspotify::model::RepeatState),
    Shuffle(bool),
    Clear,
    Refresh,
}

/// Player state
#[derive(Default, Debug)]
pub struct PlayerState {
    pub devices: Vec<Device>,

    pub playback: Option<rspotify::model::CurrentPlaybackContext>,
    pub playback_last_updated_time: Option<std::time::Instant>,
    /// Spotify reports zero volume but doesn't remember the volume to restore.
    pub mute_state: Option<u32>,

    pub queue: Option<rspotify::model::CurrentUserQueue>,

    /// The currently playing Tracks context (for contexts not tracked by Spotify's playback, e.g. liked/top tracks)
    pub currently_playing_tracks_id: Option<TracksId>,

    /// App-managed custom queue for full playlist/album playback.
    /// Active when the integrated librespot player is streaming and the user
    /// started playback from a track-table context.
    pub custom_queue: Option<CustomQueue>,
}

impl PlayerState {
    pub fn playback_metadata(&self) -> Option<PlaybackMetadata> {
        let mut metadata = PlaybackMetadata::from_playback(self.playback.as_ref()?);
        metadata.mute_state = self.mute_state;
        metadata.volume = self.mute_state.or(metadata.volume);
        Some(metadata)
    }

    pub fn apply_player_update(&mut self, update: PlaybackUpdate) {
        let progress = self.playback_progress();
        let Some(playback) = self.playback.as_mut() else {
            return;
        };
        match update {
            PlaybackUpdate::Playing(playing) => {
                playback.progress = progress;
                playback.is_playing = playing;
                self.playback_last_updated_time = Some(std::time::Instant::now());
            }
            PlaybackUpdate::Seek(position) => {
                playback.progress = Some(position);
                self.playback_last_updated_time = Some(std::time::Instant::now());
            }
            PlaybackUpdate::Volume(volume) => {
                playback.device.volume_percent = Some(volume);
                self.mute_state = None;
            }
            PlaybackUpdate::Mute(volume) => {
                playback.device.volume_percent = Some(0);
                self.mute_state = Some(volume);
            }
            PlaybackUpdate::Repeat(repeat) => playback.repeat_state = repeat,
            PlaybackUpdate::Shuffle(shuffle) => playback.shuffle_state = shuffle,
            PlaybackUpdate::Clear => {
                self.apply_playback(None);
            }
            PlaybackUpdate::Refresh => {}
        }
    }

    /// Apply a server snapshot and report whether to load metadata for a new item.
    pub fn apply_playback(
        &mut self,
        playback: Option<rspotify::model::CurrentPlaybackContext>,
    ) -> bool {
        fn name(playback: Option<&rspotify::model::CurrentPlaybackContext>) -> &str {
            use rspotify::model::PlayableItem;
            match playback.and_then(|p| p.item.as_ref()) {
                Some(PlayableItem::Track(track)) => &track.name,
                Some(PlayableItem::Episode(episode)) => &episode.name,
                Some(PlayableItem::Unknown(_)) | None => "",
            }
        }

        let current = name(playback.as_ref());
        let changed = !current.is_empty() && current != name(self.playback.as_ref());
        let still_muted =
            self.playback
                .as_ref()
                .zip(playback.as_ref())
                .is_some_and(|(old, new)| {
                    new.device.volume_percent == Some(0)
                        && old.device.id == new.device.id
                        && (old.device.id.is_some() || old.device.name == new.device.name)
                });
        if !still_muted {
            self.mute_state = None;
        }
        self.playback = playback;
        self.playback_last_updated_time = Some(std::time::Instant::now());
        changed
    }

    pub fn current_playback(&self) -> Option<rspotify::model::CurrentPlaybackContext> {
        let mut playback = self.playback.clone()?;
        playback.progress = self.playback_progress();
        Some(playback)
    }

    pub fn currently_playing(&self) -> Option<&rspotify::model::PlayableItem> {
        self.playback.as_ref().and_then(|p| p.item.as_ref())
    }

    pub fn playback_progress(&self) -> Option<chrono::Duration> {
        let playback = self.playback.as_ref()?;
        if !playback.is_playing {
            return playback.progress;
        }
        let elapsed =
            chrono::Duration::from_std(self.playback_last_updated_time?.elapsed()).ok()?;
        playback.progress?.checked_add(&elapsed)
    }

    pub fn playing_context_id(&self) -> Option<ContextId> {
        match self.playback {
            Some(ref playback) => match playback.context {
                Some(ref context) => {
                    let uri = crate::utils::parse_uri(&context.uri);
                    match context._type {
                        rspotify::model::Type::Playlist => Some(ContextId::Playlist(
                            PlaylistId::from_uri(&uri).ok()?.into_static(),
                        )),
                        rspotify::model::Type::Album => Some(ContextId::Album(
                            AlbumId::from_uri(&uri).ok()?.into_static(),
                        )),
                        rspotify::model::Type::Artist => Some(ContextId::Artist(
                            ArtistId::from_uri(&uri).ok()?.into_static(),
                        )),
                        rspotify::model::Type::Show => {
                            Some(ContextId::Show(ShowId::from_uri(&uri).ok()?.into_static()))
                        }
                        _ => None,
                    }
                }
                None => self
                    .custom_queue
                    .as_ref()
                    .and_then(|q| q.source_context().cloned())
                    .or_else(|| {
                        self.currently_playing_tracks_id
                            .clone()
                            .map(ContextId::Tracks)
                    }),
            },
            None => None,
        }
    }
}
