use super::model::{
    AlbumId, ArtistId, ContextId, Device, PlaybackMetadata, PlaylistId, ShowId, TracksId,
};
use super::queue::CustomQueue;

/// Player state
#[derive(Default, Debug)]
pub struct PlayerState {
    pub devices: Vec<Device>,

    pub playback: Option<rspotify::model::CurrentPlaybackContext>,
    pub playback_last_updated_time: Option<std::time::Instant>,
    /// A buffered state to speedup the feedback of playback metadata update to user
    // Related issue: https://github.com/aome510/spotify-player/issues/109
    pub buffered_playback: Option<PlaybackMetadata>,

    pub queue: Option<rspotify::model::CurrentUserQueue>,

    /// The currently playing Tracks context (for contexts not tracked by Spotify's playback, e.g. liked/top tracks)
    pub currently_playing_tracks_id: Option<TracksId>,

    /// App-managed custom queue for full playlist/album playback.
    /// Active when the integrated librespot player is streaming and the user
    /// started playback from a track-table context.
    pub custom_queue: Option<CustomQueue>,
}

impl PlayerState {
    /// Merge a completed command and report whether a conflicting write needs reconciliation.
    pub fn apply_player_update(
        &mut self,
        before: Option<PlaybackMetadata>,
        after: Option<PlaybackMetadata>,
        wrote_volume: bool,
    ) -> bool {
        let (Some(current), Some(before)) = (&mut self.buffered_playback, before) else {
            return false;
        };
        if current.device_id != before.device_id
            || (current.device_id.is_none() && current.device_name != before.device_name)
        {
            return false;
        }
        let Some(after) = after else {
            // A successful start or transfer invalidates the old device's buffer.
            self.buffered_playback = None;
            return false;
        };
        if current.is_playing == before.is_playing {
            current.is_playing = after.is_playing;
        }
        if current.shuffle_state == before.shuffle_state {
            current.shuffle_state = after.shuffle_state;
        }
        if before.repeat_state != after.repeat_state {
            if current.repeat_state == before.repeat_state {
                current.repeat_state = after.repeat_state;
            }
            return current.repeat_state != after.repeat_state;
        }
        if wrote_volume {
            let volume = (after.volume, after.mute_state);
            if (current.volume, current.mute_state) == (before.volume, before.mute_state) {
                (current.volume, current.mute_state) = volume;
            }
            return (current.volume, current.mute_state) != volume;
        }
        false
    }

    /// Apply a server snapshot and report whether to load metadata for a new item.
    pub fn apply_playback(
        &mut self,
        playback: Option<rspotify::model::CurrentPlaybackContext>,
        reset_buffer: bool,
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
        let device_changed = match (&self.buffered_playback, &playback) {
            (Some(buffer), Some(snapshot)) => {
                buffer.device_id != snapshot.device.id
                    || (buffer.device_id.is_none() && buffer.device_name != snapshot.device.name)
            }
            (None, None) => false,
            _ => true,
        };
        if reset_buffer || changed || device_changed {
            self.buffered_playback = playback.as_ref().map(|snapshot| {
                let mut buffer = PlaybackMetadata::from_playback(snapshot);
                // Spotify doesn't expose the volume to restore when unmuting.
                if let Some(previous) = self
                    .buffered_playback
                    .as_ref()
                    .filter(|_| !device_changed && buffer.volume == Some(0))
                {
                    buffer.mute_state = previous.mute_state;
                    buffer.volume = previous.mute_state.or(buffer.volume);
                }
                buffer
            });
        }
        self.playback = playback;
        self.playback_last_updated_time = Some(std::time::Instant::now());
        changed
    }

    /// Get the current playback
    ///
    /// # Note
    /// Because playback metadata stored inside the player state is buffered,
    /// the returned playback is estimated based on the available data.
    pub fn current_playback(&self) -> Option<rspotify::model::CurrentPlaybackContext> {
        let mut playback = self.playback.clone()?;

        // update the playback's progress based on the `playback_last_updated_time`
        playback.progress = playback.progress.map(|d| {
            d + if playback.is_playing {
                chrono::Duration::from_std(self.playback_last_updated_time.unwrap().elapsed())
                    .unwrap()
            } else {
                chrono::Duration::zero()
            }
        });

        // update the playback's metadata based on the `buffered_playback` metadata
        if let Some(ref p) = self.buffered_playback {
            playback.device.name.clone_from(&p.device_name);
            playback.device.id.clone_from(&p.device_id);
            playback.is_playing = p.is_playing;
            playback.device.volume_percent = p.volume;
            playback.repeat_state = p.repeat_state;
            playback.shuffle_state = p.shuffle_state;
        }

        Some(playback)
    }

    pub fn currently_playing(&self) -> Option<&rspotify::model::PlayableItem> {
        self.playback.as_ref().and_then(|p| p.item.as_ref())
    }

    pub fn playback_progress(&self) -> Option<chrono::Duration> {
        match self.playback {
            None => None,
            Some(ref playback) => {
                let progress = playback.progress?
                    + if playback.is_playing {
                        chrono::Duration::from_std(
                            self.playback_last_updated_time.unwrap().elapsed(),
                        )
                        .ok()?
                    } else {
                        chrono::Duration::zero()
                    };
                Some(progress)
            }
        }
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
