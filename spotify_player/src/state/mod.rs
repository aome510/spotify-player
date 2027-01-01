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
#[cfg(feature = "streaming")]
use crate::ui::streaming::SharedVisBands;

use parking_lot::Condvar;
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
    /// Wakes the idle UI thread after a terminal event, used with the `ui` lock
    pub terminal_event: Condvar,
    pub player: RwLock<PlayerState>,
    pub data: RwLock<AppData>,

    pub is_daemon: bool,

    pub playback_changed: tokio::sync::Notify,

    #[cfg(feature = "streaming")]
    pub restart_integrated_client: tokio::sync::Notify,

    #[cfg(feature = "streaming")]
    local_device: Mutex<Option<LocalDeviceState>>,

    /// The current connection's visualization, if enabled.
    #[cfg(feature = "streaming")]
    pub vis_bands: Mutex<Option<SharedVisBands>>,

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
            terminal_event: Condvar::new(),
            player: RwLock::new(PlayerState::default()),
            data: RwLock::new(app_data),
            is_daemon,
            playback_changed: tokio::sync::Notify::new(),
            #[cfg(feature = "streaming")]
            restart_integrated_client: tokio::sync::Notify::new(),
            #[cfg(feature = "streaming")]
            local_device: Mutex::new(None),
            #[cfg(feature = "streaming")]
            vis_bands: Mutex::new(None),

            logs: log_buffer,
        }
    }

    /// Bring the UI back to its configured refresh rate after handling a terminal event.
    pub fn on_terminal_event(&self) {
        self.ui.lock().last_terminal_event_at = std::time::Instant::now();
        self.terminal_event.notify_one();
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

    /// A replacement connection needs its own bands while the old sink drains.
    #[cfg(feature = "streaming")]
    pub fn new_vis_bands(&self, app: &config::AppConfig) -> Option<SharedVisBands> {
        (!self.is_daemon && app.enable_audio_visualization).then(SharedVisBands::default)
    }

    /// Whether the UI should reserve space for the current connection's chart.
    #[cfg(feature = "streaming")]
    pub fn is_local_streaming_active(&self) -> bool {
        let bands = self.vis_bands.lock().clone();
        bands.is_some_and(|b| b.lock().is_active)
    }

    #[cfg(feature = "streaming")]
    pub fn set_local_device(&self, device_id: String) {
        *self.local_device.lock() = Some(LocalDeviceState {
            id: device_id,
            is_active: false,
        });
    }

    #[cfg(feature = "streaming")]
    pub fn is_current_local_device(&self, device_id: &str) -> bool {
        self.local_device
            .lock()
            .as_ref()
            .is_some_and(|d| d.id == device_id)
    }

    /// Updates whether the current integrated device's Connect session is active.
    /// Returns `true` if `device_id` matches the current integrated device.
    #[cfg(feature = "streaming")]
    pub fn set_local_device_active(&self, device_id: &str, active: bool) -> bool {
        let mut local = self.local_device.lock();
        let Some(device) = local.as_mut().filter(|d| d.id == device_id) else {
            return false;
        };
        device.is_active = active;
        true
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

    #[test]
    fn local_device_lifecycle_ignores_retired_devices_without_visualization() {
        config::init_test_config();
        let state = State::new(false, Arc::default());

        state.set_local_device("dev-1".to_string());
        #[cfg(feature = "media-control")]
        assert!(!state.is_local_device_active(Some("dev-1")));

        assert!(state.set_local_device_active("dev-1", true));
        #[cfg(feature = "media-control")]
        assert!(state.is_local_device_active(Some("dev-1")));

        state.set_local_device("dev-2".to_string());
        assert!(!state.is_current_local_device("dev-1"));
        #[cfg(feature = "media-control")]
        assert!(!state.is_local_device_active(Some("dev-2")));

        assert!(state.set_local_device_active("dev-2", true));
        assert!(!state.set_local_device_active("dev-1", false));
        #[cfg(feature = "media-control")]
        {
            assert!(state.is_local_device_active(Some("dev-2")));
            assert!(!state.is_local_device_active(Some("dev-1")));
        }

        assert!(state.set_local_device_active("dev-2", false));
        #[cfg(feature = "media-control")]
        assert!(!state.is_local_device_active(Some("dev-2")));
    }
}
