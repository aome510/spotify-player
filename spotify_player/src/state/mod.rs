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

pub use parking_lot::{Mutex, RwLock};

/// Application's shared state
pub type SharedState = Arc<State>;

/// Application's state
pub struct State {
    pub ui: Mutex<UIState>,
    pub player: RwLock<PlayerState>,
    pub data: RwLock<AppData>,

    pub is_daemon: bool,

    pub playback_changed: tokio::sync::Notify,

    #[cfg(feature = "streaming")]
    pub restart_integrated_client: tokio::sync::Notify,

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
            player: RwLock::new(PlayerState::default()),
            data: RwLock::new(app_data),
            is_daemon,
            playback_changed: tokio::sync::Notify::new(),
            #[cfg(feature = "streaming")]
            restart_integrated_client: tokio::sync::Notify::new(),
            #[cfg(feature = "streaming")]
            vis_bands: Mutex::new(None),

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
}
