mod constant;
mod data;
mod model;
mod player;
mod queue;
mod ui;

use std::{collections::VecDeque, sync::Arc};

pub use constant::*;
pub use data::*;
pub use model::*;
pub use player::*;
#[allow(unused_imports)]
pub use queue::*;
pub use ui::*;

use crate::config;

pub use parking_lot::{Mutex, RwLock};

/// Application's shared state
pub type SharedState = Arc<State>;

/// Tracks the integrated librespot device ID and whether its Connect session is currently active.
#[cfg(feature = "streaming")]
#[derive(Debug)]
struct LocalDeviceState {
    id: String,
    #[cfg_attr(not(feature = "media-control"), allow(dead_code))]
    is_active: bool,
}

/// Application's state
pub struct State {
    pub ui: Mutex<UIState>,
    pub player: RwLock<PlayerState>,
    pub data: RwLock<AppData>,

    pub is_daemon: bool,

    pub playback_changed: tokio::sync::Notify,

    #[cfg(feature = "streaming")]
    pub restart_integrated_client: tokio::sync::Notify,

    #[cfg(feature = "streaming")]
    local_device: Mutex<Option<LocalDeviceState>>,

    /// Shared FFT frequency-band data written by the audio sink and read by the UI.
    /// `Some` only when `enable_audio_visualization` is `true`; avoids allocating
    /// the mutex/state entirely when the feature is not in use.
    #[cfg(feature = "streaming")]
    pub vis_bands: Option<Arc<Mutex<crate::ui::streaming::VisBands>>>,

    pub logs: Arc<Mutex<VecDeque<String>>>,
}

impl State {
    pub fn new(is_daemon: bool, log_buffer: Arc<Mutex<VecDeque<String>>>) -> Self {
        let mut ui = UIState::default();
        let configs = config::get_config();

        if let Some(theme) = configs.theme_config.find_theme(&configs.app_config.theme) {
            // update the UI's theme based on the `theme` config option
            ui.theme = theme;
        }

        let app_data = AppData::new(&configs.cache_folder);

        Self {
            ui: Mutex::new(ui),
            player: RwLock::new(PlayerState::default()),
            data: RwLock::new(app_data),
            is_daemon,
            playback_changed: tokio::sync::Notify::new(),
            #[cfg(feature = "streaming")]
            restart_integrated_client: tokio::sync::Notify::new(),
            #[cfg(feature = "streaming")]
            local_device: Mutex::new(None),
            #[cfg(feature = "streaming")]
            vis_bands: if configs.app_config.enable_audio_visualization {
                Some(Arc::new(Mutex::new(
                    crate::ui::streaming::VisBands::default(),
                )))
            } else {
                None
            },

            logs: log_buffer,
        }
    }

    #[cfg(feature = "streaming")]
    pub fn is_streaming_enabled(&self) -> bool {
        let configs = config::get_config();
        configs.app_config.enable_streaming == config::StreamingType::Always
            || (configs.app_config.enable_streaming == config::StreamingType::DaemonOnly
                && self.is_daemon)
    }

    /// Returns `true` when the custom queue system should be used for new playback.
    ///
    /// Requires streaming to be enabled and the `custom_queue` config option
    /// to be `true`.
    #[cfg(feature = "streaming")]
    #[allow(dead_code)]
    pub fn should_use_custom_queue(&self) -> bool {
        self.is_streaming_enabled() && config::get_config().app_config.custom_queue
    }

    /// Returns `true` when the local librespot player is actively streaming
    /// audio (i.e. a `Playing` event has been received and no `Paused` / `stop`
    /// has occurred since).  Used by the UI to decide whether to allocate and
    /// render the audio-visualization area.
    #[cfg(feature = "streaming")]
    pub fn is_local_streaming_active(&self) -> bool {
        self.vis_bands.as_ref().is_some_and(|b| b.lock().is_active)
    }

    #[cfg(feature = "streaming")]
    fn update_local_device(
        &self,
        device_id: &str,
        update: impl FnOnce(&mut LocalDeviceState),
    ) -> bool {
        let mut local = self.local_device.lock();
        let Some(device) = local.as_mut().filter(|d| d.id == device_id) else {
            return false;
        };
        update(device);
        true
    }

    #[cfg(feature = "streaming")]
    pub fn set_local_device(&self, device_id: String) {
        let mut local = self.local_device.lock();
        *local = Some(LocalDeviceState {
            id: device_id,
            is_active: false,
        });
        if let Some(ref bands) = self.vis_bands {
            bands.lock().is_active = false;
        }
    }

    /// Updates whether the current integrated device's Connect session is active.
    /// Returns `true` if `device_id` matches the current integrated device.
    #[cfg(feature = "streaming")]
    pub fn set_local_device_active(&self, device_id: &str, active: bool) -> bool {
        self.update_local_device(device_id, |device| {
            device.is_active = active;
            if !active {
                if let Some(ref bands) = self.vis_bands {
                    bands.lock().is_active = false;
                }
            }
        })
    }

    /// Updates local audio-streaming activity for the current integrated device.
    /// Returns `true` if `device_id` matches the current integrated device.
    #[cfg(feature = "streaming")]
    pub fn set_local_streaming_active(&self, device_id: &str, streaming: bool) -> bool {
        self.update_local_device(device_id, |device| {
            if streaming {
                device.is_active = true;
            }
            if let Some(ref bands) = self.vis_bands {
                bands.lock().is_active = streaming;
            }
        })
    }

    #[cfg(all(feature = "streaming", feature = "media-control"))]
    pub fn is_local_device_active(&self, device_id: Option<&str>) -> bool {
        if !self.is_streaming_enabled() {
            return false;
        }
        self.local_device
            .lock()
            .as_ref()
            .is_some_and(|d| d.is_active && device_id == Some(d.id.as_str()))
    }
}

#[cfg(all(test, feature = "streaming"))]
mod tests {
    use super::*;
    use crate::ui::streaming::VisBands;

    #[test]
    fn local_device_lifecycle_syncs_visualizer_and_ignores_retired_devices() {
        config::init_test_config();
        let mut state = State::new(false, Arc::default());
        let bands = Arc::new(Mutex::new(VisBands::default()));
        state.vis_bands = Some(Arc::clone(&bands));

        state.set_local_device("dev-1".to_string());
        assert!(!state.is_local_streaming_active());
        #[cfg(feature = "media-control")]
        assert!(!state.is_local_device_active(Some("dev-1")));

        assert!(state.set_local_streaming_active("dev-1", true));
        assert!(state.is_local_streaming_active());
        #[cfg(feature = "media-control")]
        assert!(state.is_local_device_active(Some("dev-1")));

        // Replacing the local device during reconnect clears active and visualizer state immediately.
        state.set_local_device("dev-2".to_string());
        assert!(!state.is_local_streaming_active());
        #[cfg(feature = "media-control")]
        assert!(!state.is_local_device_active(Some("dev-1")));

        // Events from the retired device are ignored even after the new device starts playing.
        assert!(state.set_local_streaming_active("dev-2", true));
        assert!(!state.set_local_streaming_active("dev-1", false));
        assert!(!state.set_local_device_active("dev-1", false));
        assert!(state.is_local_streaming_active());
        #[cfg(feature = "media-control")]
        {
            assert!(state.is_local_device_active(Some("dev-2")));
            assert!(!state.is_local_device_active(Some("dev-1")));
        }

        // Deactivating the current device clears both active and visualizer state immediately.
        assert!(state.set_local_device_active("dev-2", false));
        assert!(!state.is_local_streaming_active());
        #[cfg(feature = "media-control")]
        assert!(!state.is_local_device_active(Some("dev-2")));
    }
}
