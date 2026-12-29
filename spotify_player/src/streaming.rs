use crate::{client::AppClient, config, state::SharedState, ui::streaming::SharedVisBands};
use anyhow::Context;
use librespot_connect::{ConnectConfig, Spirc};
use librespot_core::authentication::Credentials;
use librespot_core::config::DeviceType;
use librespot_core::{spotify_uri, Session, SpotifyUri};
use librespot_playback::audio_backend::Sink;
use librespot_playback::mixer::MixerConfig;
use librespot_playback::{
    audio_backend,
    config::{AudioFormat, Bitrate, PlayerConfig},
    mixer::{self, Mixer},
    player,
};
use rspotify::model::{EpisodeId, Id, PlayableId, TrackId};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Whether the next streaming connection is the first one of the process.
///
/// Used to scope `pause_on_startup` to application startup only, so that
/// reconnecting mid-session (e.g. via `RestartIntegratedClient`) does not
/// pause an intentionally playing track.
static IS_FIRST_CONNECTION: AtomicBool = AtomicBool::new(true);

#[cfg(not(any(
    feature = "rodio-backend",
    feature = "alsa-backend",
    feature = "pulseaudio-backend",
    feature = "portaudio-backend",
    feature = "jackaudio-backend",
    feature = "rodiojack-backend",
    feature = "sdl-backend",
    feature = "gstreamer-backend"
)))]
compile_error!("Streaming feature is enabled but no audio backend has been selected. Consider adding one of the following features:
    rodio-backend,
    alsa-backend,
    pulseaudio-backend,
    portaudio-backend,
    jackaudio-backend,
    rodiojack-backend,
    sdl-backend,
    gstreamer-backend
For more information, visit https://github.com/aome510/spotify-player?tab=readme-ov-file#streaming
");

#[derive(Debug, Serialize)]
enum PlayerEvent {
    Changed {
        playable_id: PlayableId<'static>,
    },
    Playing {
        playable_id: PlayableId<'static>,
        position_ms: u32,
    },
    Paused {
        playable_id: PlayableId<'static>,
        position_ms: u32,
    },
    EndOfTrack {
        playable_id: PlayableId<'static>,
    },
    VolumeChanged {
        volume_percent: u8,
    },
}

impl PlayerEvent {
    /// gets the event's arguments
    pub fn args(&self) -> Vec<String> {
        match self {
            PlayerEvent::Changed { playable_id } => {
                vec!["Changed".to_string(), playable_id.uri()]
            }
            PlayerEvent::Playing {
                playable_id,
                position_ms,
            } => vec![
                "Playing".to_string(),
                playable_id.uri(),
                position_ms.to_string(),
            ],
            PlayerEvent::Paused {
                playable_id,
                position_ms,
            } => vec![
                "Paused".to_string(),
                playable_id.uri(),
                position_ms.to_string(),
            ],
            PlayerEvent::EndOfTrack { playable_id } => {
                vec!["EndOfTrack".to_string(), playable_id.uri()]
            }
            PlayerEvent::VolumeChanged { volume_percent } => {
                vec!["VolumeChanged".to_string(), volume_percent.to_string()]
            }
        }
    }
}

fn spotify_id_to_playable_id(uri: &spotify_uri::SpotifyUri) -> anyhow::Result<PlayableId<'static>> {
    match uri {
        SpotifyUri::Track { .. } => {
            let uri = uri.to_uri();
            Ok(TrackId::from_uri(&uri)?.into_static().into())
        }
        SpotifyUri::Episode { .. } => {
            let uri = uri.to_uri();
            Ok(EpisodeId::from_uri(&uri)?.into_static().into())
        }
        _ => anyhow::bail!("unexpected spotify_id {uri:?}"),
    }
}

impl PlayerEvent {
    pub fn from_librespot_player_event(e: &player::PlayerEvent) -> anyhow::Result<Option<Self>> {
        Ok(match e {
            player::PlayerEvent::TrackChanged { audio_item } => Some(PlayerEvent::Changed {
                playable_id: spotify_id_to_playable_id(&audio_item.track_id)?,
            }),
            player::PlayerEvent::Playing {
                track_id,
                position_ms,
                ..
            } => Some(PlayerEvent::Playing {
                playable_id: spotify_id_to_playable_id(track_id)?,
                position_ms: *position_ms,
            }),
            player::PlayerEvent::Paused {
                track_id,
                position_ms,
                ..
            } => Some(PlayerEvent::Paused {
                playable_id: spotify_id_to_playable_id(track_id)?,
                position_ms: *position_ms,
            }),
            player::PlayerEvent::EndOfTrack { track_id, .. } => Some(PlayerEvent::EndOfTrack {
                playable_id: spotify_id_to_playable_id(track_id)?,
            }),
            player::PlayerEvent::VolumeChanged { volume } => Some(PlayerEvent::VolumeChanged {
                volume_percent: (f64::from(*volume) * 100.0 / f64::from(u16::MAX)).round() as u8,
            }),
            _ => None,
        })
    }
}

fn execute_player_event_hook_command(
    cmd: &config::Command,
    event: &PlayerEvent,
) -> anyhow::Result<()> {
    cmd.execute(Some(event.args()))?;

    Ok(())
}

/// Create a new streaming connection
pub async fn new_connection(
    client: AppClient,
    state: SharedState,
    session: Session,
    creds: Credentials,
) -> anyhow::Result<(Spirc, Option<SharedVisBands>)> {
    let configs = config::get_config();
    let device = &configs.app_config.device;

    // `librespot` volume is a u16 number ranging from 0 to 65535,
    // while a percentage volume value (from 0 to 100) is used for the device configuration.
    // So we need to convert from one format to another
    let volume = (f64::from(std::cmp::min(device.volume, 100_u8)) / 100.0 * 65535.0).round() as u16;

    let connect_config = ConnectConfig {
        name: device.name.clone(),
        device_type: device.device_type.parse::<DeviceType>().unwrap_or_default(),
        initial_volume: volume,

        // non-configurable fields, use default values.
        // We may allow users to configure these fields in a future release
        is_group: false,
        disable_volume: false,
        volume_steps: 64,
        emit_set_queue_events: false,
    };

    tracing::info!("Application's connect configurations: {:?}", connect_config);

    let mixer = Arc::new(
        mixer::softmixer::SoftMixer::open(MixerConfig::default()).context("opening softmixer")?,
    );
    mixer.set_volume(volume);

    let backend = audio_backend::find(None).expect("should be able to find an audio backend");
    let player_config = PlayerConfig {
        bitrate: device
            .bitrate
            .to_string()
            .parse::<Bitrate>()
            .unwrap_or_default(),
        normalisation: device.normalization,
        ..Default::default()
    };

    tracing::info!(
        "Initializing a new integrated player with device_id={}",
        session.device_id()
    );

    let vis_bands = state.new_vis_bands(&configs.app_config);
    let player = {
        let vis_bands = vis_bands.clone();
        let vis_delay =
            std::time::Duration::from_millis(configs.app_config.audio_visualization_delay_ms);
        player::Player::new(
            player_config,
            session.clone(),
            mixer.get_soft_volume(),
            move || -> Box<dyn Sink> {
                let real = backend(None, AudioFormat::default());
                if let Some(bands) = vis_bands {
                    Box::new(crate::ui::streaming::VisualizationSink::new(
                        real, bands, vis_delay,
                    ))
                } else {
                    real
                }
            },
        )
    };

    // When `pause_on_startup` is enabled, suppress Spotify's auto-resume of the
    // previous session by pausing the first auto-started playback. Scoped to the
    // first connection of the process so mid-session reconnects are unaffected.
    let pause_on_startup =
        configs.app_config.pause_on_startup && IS_FIRST_CONNECTION.swap(false, Ordering::SeqCst);

    let device_id = session.device_id().to_string();
    let player_event_task = tokio::task::spawn({
        let vis_bands = vis_bands.clone();
        let mut channel = player.get_player_event_channel();
        let state = Arc::clone(&state);
        let device_id = device_id.clone();
        async move {
            let mut pause_armed = pause_on_startup;
            while let Some(event) = channel.recv().await {
                // Suppress Spotify's auto-resume of the previous session on
                // startup. The `librespot` connect transfer finalizes the
                // play state asynchronously, so a single reactive pause is not
                // reliable on its own:
                if pause_armed {
                    match &event {
                        // Best-effort: pause as the track starts loading, before
                        // the audio sink starts, so no audible blip occurs. This
                        // is a no-op if the transfer has not set the play state
                        // yet, so we do NOT disarm here.
                        player::PlayerEvent::Loading { .. } => {
                            client.pause_streaming_on_startup();
                        }
                        // Authoritative: playback actually started (the transfer
                        // finalized into "playing"). Pause and stop interfering.
                        player::PlayerEvent::Playing { .. } => {
                            if client.pause_streaming_on_startup() {
                                pause_armed = false;
                            }
                        }
                        // The track finished loading already paused, i.e. the
                        // `Loading` pause above took effect and no audio played.
                        player::PlayerEvent::Paused { .. } => {
                            pause_armed = false;
                        }
                        _ => {}
                    }
                }

                match PlayerEvent::from_librespot_player_event(&event) {
                    Err(err) => {
                        tracing::warn!("Failed to convert a `librespot` player event into `spotify_player` player event: {err:#}");
                    }
                    Ok(Some(event)) => {
                        tracing::info!("Got a new player event: {event:?}");
                        if matches!(event, PlayerEvent::Playing { .. }) {
                            state.set_local_device_active(&device_id, true);
                        }
                        if let Some(bands) = &vis_bands {
                            match event {
                                PlayerEvent::Playing { .. } => bands.lock().is_active = true,
                                PlayerEvent::Paused { .. } => bands.lock().is_active = false,
                                _ => {}
                            }
                        }
                        state.playback_changed.notify_one();

                        // execute a player event hook command
                        if let Some(ref cmd) = configs.app_config.player_event_hook_command {
                            if let Err(err) = execute_player_event_hook_command(cmd, &event) {
                                tracing::warn!(
                                    "Failed to execute player event hook command: {err:#}"
                                );
                            }
                        }
                    }
                    Ok(None) => match event {
                        player::PlayerEvent::SessionConnected { .. } => {
                            state.set_local_device_active(&device_id, true);
                        }
                        player::PlayerEvent::SessionDisconnected { .. }
                        | player::PlayerEvent::Stopped { .. }
                            if state.is_current_local_device(&device_id) =>
                        {
                            if matches!(event, player::PlayerEvent::SessionDisconnected { .. }) {
                                state.set_local_device_active(&device_id, false);
                            }
                            if let Some(bands) = &vis_bands {
                                bands.lock().is_active = false;
                            }
                            state.playback_changed.notify_one();
                        }
                        _ => {}
                    },
                }
            }
        }
    });

    tracing::info!("Starting an integrated Spotify player using librespot's spirc protocol");

    let (spirc, spirc_task) = Spirc::new(connect_config, session, creds, player, mixer)
        .await
        .context("initialize spirc")?;
    state.set_local_device(device_id.clone());

    let task_bands = vis_bands.clone();
    tokio::task::spawn(async move {
        wait_for_connection_shutdown(std::pin::pin!(spirc_task), player_event_task).await;
        state.set_local_device_active(&device_id, false);
        if let Some(bands) = task_bands {
            bands.lock().is_active = false;
        }
    });

    tracing::info!("New streaming connection has been established!");

    Ok((spirc, vis_bands))
}

async fn wait_for_connection_shutdown(
    spirc_task: impl std::future::Future<Output = ()>,
    mut player_event_task: tokio::task::JoinHandle<()>,
) {
    let result = tokio::select! {
        () = spirc_task => {
            // Dropping the handle would let late events reactivate playback after cleanup.
            player_event_task.abort();
            player_event_task.await
        }
        result = &mut player_event_task => result,
    };
    if let Err(err) = result {
        if !err.is_cancelled() {
            tracing::error!("Player event task failed: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spirc_shutdown_stops_player_events_before_cleanup() {
        let (playing, event) = tokio::sync::oneshot::channel::<()>();
        let player_event_task = tokio::spawn(async move {
            event.await.unwrap();
        });

        wait_for_connection_shutdown(std::future::ready(()), player_event_task).await;

        assert!(playing.send(()).is_err(), "late Playing event was accepted");
    }
}
