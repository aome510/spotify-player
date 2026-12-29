#![allow(unused_imports)]
use chrono::TimeDelta;
use rspotify::model::{
    AlbumId, EpisodeId, Offset, PlayContextId, PlayableId, PlaylistId, ShowId, TrackId,
};
use souvlaki::MediaPosition;
use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, PlatformConfig};

use crate::state::{ContextId, Playback};
use crate::utils;
use crate::{
    client::{ClientRequest, PlayerRequest},
    state::SharedState,
    utils::map_join,
};

#[derive(Debug, Clone, Copy)]
enum SyncScope {
    AllDevices,
    LocalOnly,
}

#[derive(Debug, Clone, Copy)]
enum PlaybackLocation {
    None,
    Remote { is_playing: bool },
    Local { is_playing: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackSyncAction {
    Update { is_playing: bool },
    StopAndClear,
    Skip,
}

const SYNC_SCOPE: SyncScope = if cfg!(target_os = "macos") {
    SyncScope::LocalOnly
} else {
    SyncScope::AllDevices
};

fn decide_playback_sync(
    scope: SyncScope,
    location: PlaybackLocation,
    was_local: bool,
) -> PlaybackSyncAction {
    match (scope, location) {
        (SyncScope::LocalOnly, PlaybackLocation::None | PlaybackLocation::Remote { .. }) => {
            if was_local {
                PlaybackSyncAction::StopAndClear
            } else {
                PlaybackSyncAction::Skip
            }
        }
        (_, PlaybackLocation::None) => PlaybackSyncAction::Skip,
        (_, PlaybackLocation::Local { is_playing })
        | (SyncScope::AllDevices, PlaybackLocation::Remote { is_playing }) => {
            PlaybackSyncAction::Update { is_playing }
        }
    }
}

fn is_playback_on_local_device(
    state: &SharedState,
    playback: Option<&rspotify::model::CurrentPlaybackContext>,
) -> bool {
    #[cfg(feature = "streaming")]
    {
        let device_id = playback.and_then(|p| p.device.id.as_deref());
        state.is_local_device_active(device_id)
    }
    #[cfg(not(feature = "streaming"))]
    {
        let _ = (state, playback);
        false
    }
}

fn update_control_metadata(
    state: &SharedState,
    controls: &mut MediaControls,
    prev_info: &mut String,
    was_local: &mut bool,
) -> Result<(), souvlaki::Error> {
    let player = state.player.read();
    let current_item = player.currently_playing();
    let playback = player.playback.as_ref();
    let is_local_device = is_playback_on_local_device(state, playback);
    let is_playing = playback.is_some_and(|p| p.is_playing);

    let location = match (current_item.is_some(), is_local_device) {
        (false, _) => PlaybackLocation::None,
        (true, true) => PlaybackLocation::Local { is_playing },
        (true, false) => PlaybackLocation::Remote { is_playing },
    };

    match decide_playback_sync(SYNC_SCOPE, location, *was_local) {
        PlaybackSyncAction::Skip => {}
        PlaybackSyncAction::StopAndClear => {
            controls.set_playback(MediaPlayback::Stopped)?;
            controls.set_metadata(MediaMetadata::default())?;
            prev_info.clear();
            *was_local = false;
        }
        PlaybackSyncAction::Update { is_playing } => {
            let item = current_item.expect("current_item is Some when updating playback");
            *was_local = is_local_device;

            let progress = player
                .playback_progress()
                .and_then(|p| Some(MediaPosition(p.to_std().ok()?)));

            if is_playing {
                controls.set_playback(MediaPlayback::Playing { progress })?;
            } else {
                controls.set_playback(MediaPlayback::Paused { progress })?;
            }

            match item {
                rspotify::model::PlayableItem::Unknown(_) => {}
                rspotify::model::PlayableItem::Track(track) => {
                    // only update metadata when the track information is changed
                    let track_info = format!("{}/{}", track.name, track.album.name);
                    if track_info != *prev_info {
                        controls.set_metadata(MediaMetadata {
                            title: Some(&track.name),
                            album: Some(&track.album.name),
                            artist: Some(&map_join(&track.artists, |a| &a.name, ", ")),
                            duration: track.duration.to_std().ok(),
                            cover_url: utils::get_track_album_image_url(track),
                        })?;

                        *prev_info = track_info;
                    }
                }
                rspotify::model::PlayableItem::Episode(episode) => {
                    // only update metadata when the episode information is changed
                    let episode_info = format!("{}/{}", episode.name, episode.show.name);
                    if episode_info != *prev_info {
                        controls.set_metadata(MediaMetadata {
                            title: Some(&episode.name),
                            album: Some(&episode.show.name),
                            #[allow(deprecated)]
                            artist: Some(&episode.show.publisher),
                            duration: episode.duration.to_std().ok(),
                            cover_url: utils::get_episode_show_image_url(episode),
                        })?;

                        *prev_info = episode_info;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Report the playback volume, `set_volume` is only available on MPRIS
#[cfg(all(unix, not(target_os = "macos")))]
fn update_control_volume(
    state: &SharedState,
    controls: &mut MediaControls,
    prev_volume: &mut Option<u32>,
) -> Result<(), souvlaki::Error> {
    let volume = state
        .player
        .read()
        .current_playback()
        .and_then(|p| p.device.volume_percent);

    if volume != *prev_volume {
        if let Some(volume) = volume {
            controls.set_volume(f64::from(volume) / 100.0)?;
        }
        *prev_volume = volume;
    }

    Ok(())
}

/// Start the application's media control event watcher
pub fn start_event_watcher(
    state: &SharedState,
    client_pub: flume::Sender<ClientRequest>,
) -> Result<(), souvlaki::Error> {
    tracing::info!("Initializing application's media control event watcher...");

    #[cfg(not(target_os = "windows"))]
    let hwnd = None;

    #[cfg(target_os = "windows")]
    let (hwnd, _dummy_window) = {
        let dummy_window = windows::DummyWindow::new().unwrap();
        let handle = Some(dummy_window.handle.0.cast());
        (handle, dummy_window)
    };

    let config = PlatformConfig {
        dbus_name: "spotify_player",
        display_name: "Spotify Player",
        hwnd,
    };
    let mut controls = MediaControls::new(config)?;

    controls.attach(move |e| {
        tracing::info!("Got a media control event: {e:?}");
        let command = match e {
            MediaControlEvent::Play => PlayerRequest::Resume,
            MediaControlEvent::Pause => PlayerRequest::Pause,
            MediaControlEvent::Toggle => PlayerRequest::ResumePause,
            MediaControlEvent::SetPosition(MediaPosition(dur)) => {
                let Ok(position) = chrono::Duration::from_std(dur) else {
                    tracing::warn!("Invalid media control seek position: {dur:?}");
                    return;
                };
                PlayerRequest::SeekTrack(position)
            }
            MediaControlEvent::Next => PlayerRequest::NextTrack,
            MediaControlEvent::Previous => PlayerRequest::PreviousTrack,
            MediaControlEvent::SetVolume(volume) => {
                PlayerRequest::Volume((volume * 100.0).round() as u8)
            }
            MediaControlEvent::OpenUri(uri) => {
                let mut split = uri.split(':');
                let (Some("spotify"), Some(uri_type), Some(id)) =
                    (split.next(), split.next(), split.next())
                else {
                    return;
                };
                let id = id.to_string();
                let playback = match uri_type {
                    "album" => AlbumId::from_id(id)
                        .ok()
                        .map(|album_id| Playback::Context(ContextId::Album(album_id), None)),
                    "track" => TrackId::from_id(id)
                        .ok()
                        .map(|track_id| Playback::URIs(vec![PlayableId::Track(track_id)], None)),
                    "playlist" => PlaylistId::from_id(id).ok().map(|playlist_id| {
                        Playback::Context(ContextId::Playlist(playlist_id), None)
                    }),
                    "show" => ShowId::from_id(id)
                        .ok()
                        .map(|show_id| Playback::Context(ContextId::Show(show_id), None)),
                    "episode" => EpisodeId::from_id(id).ok().map(|episode_id| {
                        Playback::URIs(vec![PlayableId::Episode(episode_id)], None)
                    }),
                    _ => None,
                };
                let Some(playback) = playback else { return };
                PlayerRequest::StartPlayback(playback, None)
            }
            _ => return,
        };
        if let Err(err) = client_pub.send(ClientRequest::Player(command)) {
            tracing::error!("Failed to send media control request: {err:#}");
        }
    })?;
    // Start stopped so launching idle does not claim active OS playback before a track starts.
    controls.set_playback(MediaPlayback::Stopped)?;

    // The below refresh duration should be no less than 1s to avoid **overloading** linux dbus
    // handler provided by the souvlaki library, which only handles an event every 1s.
    // [1]: https://github.com/Sinono3/souvlaki/blob/b4d47bb2797ffdd625c17192df640510466762e1/src/platform/linux/mod.rs#L450
    let refresh_duration = std::time::Duration::from_secs(1);
    let mut info = String::new();
    let mut was_local = false;
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut volume = None;
    loop {
        update_control_metadata(state, &mut controls, &mut info, &mut was_local)?;
        #[cfg(all(unix, not(target_os = "macos")))]
        update_control_volume(state, &mut controls, &mut volume)?;
        std::thread::sleep(refresh_duration);

        // this must be run repeatedly to ensure that
        // the Windows event queue is processed by the app
        #[cfg(target_os = "windows")]
        windows::pump_event_queue();
    }
}

// demonstrates how to make a minimal window to allow use of media keys on the command line
// ref: https://github.com/Sinono3/souvlaki/blob/master/examples/print_events.rs
#[cfg(target_os = "windows")]
#[allow(unsafe_code)] // used to interact with the Windows API
mod windows {
    use std::io::Error;
    use std::mem;

    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetAncestor,
        IsDialogMessageW, PeekMessageW, RegisterClassExW, TranslateMessage, GA_ROOT, MSG,
        PM_REMOVE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT, WNDCLASSEXW,
    };

    pub struct DummyWindow {
        pub handle: HWND,
    }

    impl DummyWindow {
        pub fn new() -> Result<DummyWindow, String> {
            let class_name = w!("SimpleTray");

            unsafe {
                let instance = GetModuleHandleW(None)
                    .map_err(|e| format!("Getting module handle failed: {e}"))?;

                let wnd_class = WNDCLASSEXW {
                    cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                    hInstance: instance.into(),
                    lpszClassName: class_name,
                    lpfnWndProc: Some(Self::wnd_proc),
                    ..Default::default()
                };

                if RegisterClassExW(&raw const wnd_class) == 0 {
                    return Err(format!(
                        "Registering class failed: {}",
                        Error::last_os_error()
                    ));
                }

                let handle = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class_name,
                    w!(""),
                    WINDOW_STYLE::default(),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .map_err(|e| format!("Failed to create window: {e}"))?;

                if handle.0.is_null() {
                    Err(format!(
                        "Message only window creation failed: {}",
                        Error::last_os_error()
                    ))
                } else {
                    Ok(DummyWindow { handle })
                }
            }
        }
        extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }

    impl Drop for DummyWindow {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.handle).unwrap();
            }
        }
    }

    pub fn pump_event_queue() -> bool {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            let mut has_message = PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool();
            while msg.message != WM_QUIT && has_message {
                if !IsDialogMessageW(GetAncestor(msg.hwnd, GA_ROOT), &raw const msg).as_bool() {
                    let _ = TranslateMessage(&raw const msg);
                    let _ = DispatchMessageW(&raw const msg);
                }

                has_message = PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool();
            }

            msg.message == WM_QUIT
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{decide_playback_sync, PlaybackLocation, PlaybackSyncAction, SyncScope};

    #[test]
    fn remote_playback_is_ignored_when_local_only() {
        assert_eq!(
            decide_playback_sync(
                SyncScope::LocalOnly,
                PlaybackLocation::Remote { is_playing: true },
                false
            ),
            PlaybackSyncAction::Skip
        );
    }

    #[test]
    fn local_playback_updates_state_when_local_only() {
        assert_eq!(
            decide_playback_sync(
                SyncScope::LocalOnly,
                PlaybackLocation::Local { is_playing: true },
                false
            ),
            PlaybackSyncAction::Update { is_playing: true }
        );
        assert_eq!(
            decide_playback_sync(
                SyncScope::LocalOnly,
                PlaybackLocation::Local { is_playing: false },
                true
            ),
            PlaybackSyncAction::Update { is_playing: false }
        );
    }

    #[test]
    fn leaving_local_device_stops_once_then_skips() {
        assert_eq!(
            decide_playback_sync(
                SyncScope::LocalOnly,
                PlaybackLocation::Remote { is_playing: true },
                true
            ),
            PlaybackSyncAction::StopAndClear
        );
        assert_eq!(
            decide_playback_sync(SyncScope::LocalOnly, PlaybackLocation::None, true),
            PlaybackSyncAction::StopAndClear
        );
        assert_eq!(
            decide_playback_sync(SyncScope::LocalOnly, PlaybackLocation::None, false),
            PlaybackSyncAction::Skip
        );
    }

    #[test]
    fn all_devices_updates_when_item_present_and_skips_when_empty() {
        assert_eq!(
            decide_playback_sync(
                SyncScope::AllDevices,
                PlaybackLocation::Remote { is_playing: true },
                false
            ),
            PlaybackSyncAction::Update { is_playing: true }
        );
        assert_eq!(
            decide_playback_sync(SyncScope::AllDevices, PlaybackLocation::None, false),
            PlaybackSyncAction::Skip
        );
    }

    #[cfg(feature = "streaming")]
    #[test]
    fn local_device_tracking_ignores_inactive_and_retired_sessions() {
        use super::is_playback_on_local_device;
        use crate::{config, state::State};
        use std::sync::Arc;

        config::init_test_config();
        let state = Arc::new(State::new(false, Arc::default()));
        let playback = crate::client::tests::local_playback();

        state.set_local_device("local".to_string());
        assert!(!is_playback_on_local_device(&state, Some(&playback)));

        state.set_local_device_active("local", true);
        assert!(is_playback_on_local_device(&state, Some(&playback)));

        // Disconnecting immediately treats a stale local playback snapshot as non-local.
        state.set_local_device_active("local", false);
        assert!(!is_playback_on_local_device(&state, Some(&playback)));

        // Reconnecting replaces the device ID; late events from the retired session are ignored.
        let mut new_playback = playback.clone();
        new_playback.device.id = Some("local-2".to_string());
        state.set_local_device("local-2".to_string());
        state.set_local_device_active("local-2", true);
        state.set_local_device_active("local", false);
        assert!(is_playback_on_local_device(&state, Some(&new_playback)));
        assert!(!is_playback_on_local_device(&state, Some(&playback)));
    }
}
