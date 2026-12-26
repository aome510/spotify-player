mod keymap;
mod theme;

const DEFAULT_CONFIG_FOLDER: &str = ".config/spotify-player";
const DEFAULT_CACHE_FOLDER: &str = ".cache/spotify-player";
const APP_CONFIG_FILE: &str = "app.toml";
const THEME_CONFIG_FILE: &str = "theme.toml";
const KEYMAP_CONFIG_FILE: &str = "keymap.toml";
pub(crate) const DEFAULT_NCSPOT_ONLY_GET_ENDPOINTS: &[&str] = &["me/playlists", "playlists/"];

use anyhow::{anyhow, Result};
use config_parser2::{config_parser_impl, ConfigParse, ConfigParser};
use librespot_core::config::SessionConfig;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::Context;
use keymap::KeymapConfig;
use theme::ThemeConfig;

pub use theme::Theme;

use crate::auth::{NCSPOT_CLIENT_ID, SPOTIFY_CLIENT_ID};

static CONFIGS: OnceLock<Configs> = OnceLock::new();

#[derive(Debug)]
pub struct Configs {
    pub app_config: AppConfig,
    pub keymap_config: KeymapConfig,
    pub theme_config: ThemeConfig,
    pub cache_folder: std::path::PathBuf,
}

impl Configs {
    pub fn new(config_folder: &std::path::Path, cache_folder: &std::path::Path) -> Result<Self> {
        Ok(Self {
            app_config: AppConfig::new(config_folder)?,
            keymap_config: KeymapConfig::new(config_folder)?,
            theme_config: ThemeConfig::new(config_folder)?,
            cache_folder: cache_folder.to_path_buf(),
        })
    }

    /// Validates the effective application and keymap configuration after all
    /// sources and overrides have been applied.
    pub fn validate(&self) -> Result<()> {
        self.app_config.validate()?;
        self.keymap_config.validate()?;
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize, ConfigParse)]
#[allow(clippy::struct_excessive_bools)]
/// Application configurations
pub struct AppConfig {
    pub theme: String,
    pub client_id: String,
    pub client_id_command: Option<Command>,
    pub ncspot_only_get_endpoints: Vec<String>,

    pub client_port: u16,

    pub login_redirect_uri: String,

    pub log_folder: Option<PathBuf>,

    pub player_event_hook_command: Option<Command>,

    pub playback_format: String,
    pub playback_metadata_fields: Vec<String>,
    #[cfg(feature = "notify")]
    pub notify_format: NotifyFormat,
    #[cfg(feature = "notify")]
    pub notify_timeout_in_secs: u64,
    #[cfg(feature = "notify")]
    #[cfg(all(unix, not(target_os = "macos")))]
    pub notify_transient: bool,

    pub tracks_playback_limit: usize,
    pub top_tracks_limit: usize,

    // session configs
    pub proxy: Option<String>,
    pub ap_port: Option<u16>,

    // duration configs
    pub app_refresh_duration_in_ms: u64,
    pub playback_refresh_duration_in_ms: u64,

    // Spotify Web API rate-limit retries
    pub api_rate_limit_retries: usize,

    pub page_size_in_rows: usize,

    // icon configs
    pub play_icon: String,
    pub pause_icon: String,
    pub liked_icon: String,
    pub explicit_icon: String,

    // layout configs
    pub border_type: BorderType,
    pub progress_bar_type: ProgressBarType,
    pub progress_bar_position: ProgressBarPosition,

    pub layout: LayoutConfig,

    pub genre_num: u8,

    #[cfg(feature = "image")]
    pub cover_img_length: usize,
    #[cfg(feature = "image")]
    pub cover_img_width: usize,
    #[cfg(feature = "pixelate")]
    pub cover_img_pixels: u32,

    #[cfg(feature = "media-control")]
    pub enable_media_control: bool,

    pub enable_streaming: StreamingType,

    pub load_liked_tracks_on_startup: bool,

    #[cfg(feature = "streaming")]
    pub enable_audio_visualization: bool,

    #[cfg(feature = "notify")]
    pub enable_notify: bool,

    pub enable_cover_image_cache: bool,

    pub device: DeviceConfig,

    #[cfg(all(feature = "streaming", feature = "notify"))]
    pub notify_streaming_only: bool,

    pub seek_duration_secs: u16,

    pub sort_artist_albums_by_type: bool,

    pub volume_scroll_step: u8,
    pub enable_mouse_scroll_volume: bool,

    /// Enable app-managed queue for full playlist playback.
    /// Requires streaming. When disabled, playback uses Spotify-native queue
    /// management.
    pub custom_queue: bool,

    pub enable_relative_line_number: bool,

    /// Seconds after the last lyrics scroll before the lyrics page follows the playing line again.
    /// `0` disables it: following resumes only with `FollowLyrics` or on a new track.
    pub lyrics_auto_follow_timeout_in_secs: u64,

    /// Start the application with playback paused instead of resuming the
    /// previous session. Requires streaming. When the integrated client
    /// connects on startup, Spotify may restore and auto-resume the last
    /// playing track; enabling this pauses that auto-started playback once.
    #[cfg(feature = "streaming")]
    pub pause_on_startup: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum Position {
    Top,
    Bottom,
}
config_parser_impl!(Position);

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub enum BorderType {
    Hidden,
    Plain,
    Rounded,
    Double,
    Thick,
}
config_parser_impl!(BorderType);

#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum ProgressBarType {
    Line,
    Rectangle,
}
config_parser_impl!(ProgressBarType);

#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum ProgressBarPosition {
    Bottom,
    Right,
}
config_parser_impl!(ProgressBarPosition);

#[derive(Debug, Deserialize, Serialize, ConfigParse, Clone)]
pub struct Command {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl Command {
    /// Execute a command, returning stdout if succeeded or stderr if failed
    pub fn execute(&self, extra_args: Option<Vec<String>>) -> anyhow::Result<String> {
        let mut args = self.args.clone();
        args.extend(extra_args.unwrap_or_default());

        let output = std::process::Command::new(&self.command)
            .args(&args)
            .output()?;

        if !output.status.success() {
            let stderr = std::str::from_utf8(&output.stderr)?.to_string();
            anyhow::bail!(stderr);
        }

        let stdout = std::str::from_utf8(&output.stdout)?.to_string();
        Ok(stdout)
    }
}

#[derive(Debug, Deserialize, Serialize, ConfigParse, Clone)]
/// Application device configurations
pub struct DeviceConfig {
    pub name: String,
    pub device_type: String,
    pub volume: u8,
    pub bitrate: u16,
    pub audio_cache: bool,
    pub normalization: bool,
    pub autoplay: bool,
}

#[derive(Debug, Deserialize, Serialize, ConfigParse, Clone)]
#[cfg(feature = "notify")]
pub struct NotifyFormat {
    pub summary: String,
    pub body: String,
}

#[derive(Debug, Deserialize, Serialize, ConfigParse, Clone)]
// Application layout configurations
pub struct LayoutConfig {
    pub library: LibraryLayoutConfig,
    pub playback_window_position: Position,
    pub playback_window_height: usize,
}

#[derive(Debug, Deserialize, Serialize, ConfigParse, Clone)]
pub struct LibraryLayoutConfig {
    pub playlist_percent: u16,
    pub album_percent: u16,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(from = "StreamingTypeOrBool")]
pub enum StreamingType {
    Always,
    DaemonOnly,
    Never,
}
config_parser_impl!(StreamingType);

// For backward compatibility, to accept booleans for enable_streaming
#[derive(Deserialize)]
enum RawStreamingType {
    Always,
    DaemonOnly,
    Never,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(untagged)]
enum StreamingTypeOrBool {
    Bool(bool),
    Type(RawStreamingType),
}

impl From<StreamingTypeOrBool> for StreamingType {
    fn from(v: StreamingTypeOrBool) -> Self {
        match v {
            StreamingTypeOrBool::Bool(true)
            | StreamingTypeOrBool::Type(RawStreamingType::Always) => StreamingType::Always,
            StreamingTypeOrBool::Bool(false)
            | StreamingTypeOrBool::Type(RawStreamingType::Never) => StreamingType::Never,
            StreamingTypeOrBool::Type(RawStreamingType::DaemonOnly) => StreamingType::DaemonOnly,
        }
    }
}

impl Command {
    pub fn new<C, A>(command: C, args: &[A]) -> Self
    where
        C: std::fmt::Display,
        A: std::fmt::Display,
    {
        Self {
            command: command.to_string(),
            args: args.iter().map(std::string::ToString::to_string).collect(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: "dracula".to_owned(),
            // Use ncspot's client ID as a fallback for user-provided client ID
            //
            // Most of the time, using ncspot's client ID is better than user-provided one
            // because it is registered with [extended quota mode] and predates [spotify API changes]
            //
            // [extended quota mode]: https://developer.spotify.com/documentation/web-api/concepts/quota-modes
            // [spotify API changes]: https://developer.spotify.com/blog/2024-11-27-changes-to-the-web-api
            client_id: NCSPOT_CLIENT_ID.to_string(),
            client_id_command: None,
            ncspot_only_get_endpoints: DEFAULT_NCSPOT_ONLY_GET_ENDPOINTS
                .iter()
                .map(ToString::to_string)
                .collect(),

            client_port: 8080,

            login_redirect_uri: "http://127.0.0.1:8989/login".to_string(),

            log_folder: None,

            tracks_playback_limit: 50,
            top_tracks_limit: 100,

            playback_format: String::from(
                "{status} {track} • {artists} {liked}\n{album} • {genres}\n{metadata}",
            ),
            playback_metadata_fields: vec![
                "repeat".to_string(),
                "shuffle".to_string(),
                "volume".to_string(),
                "device".to_string(),
            ],
            #[cfg(feature = "notify")]
            notify_format: NotifyFormat {
                summary: String::from("{track} • {artists}"),
                body: String::from("{album}"),
            },
            #[cfg(feature = "notify")]
            notify_timeout_in_secs: 0,
            #[cfg(feature = "notify")]
            #[cfg(all(unix, not(target_os = "macos")))]
            notify_transient: false,

            player_event_hook_command: None,

            proxy: None,
            ap_port: None,
            app_refresh_duration_in_ms: 32,
            playback_refresh_duration_in_ms: 0,
            api_rate_limit_retries: 2,

            page_size_in_rows: 20,

            pause_icon: "▌▌".to_string(),
            play_icon: "▶".to_string(),
            liked_icon: "♥".to_string(),
            explicit_icon: "(E)".to_string(),

            border_type: BorderType::Plain,
            progress_bar_type: ProgressBarType::Rectangle,
            progress_bar_position: ProgressBarPosition::Bottom,

            layout: LayoutConfig::default(),

            genre_num: 2,

            // `0` means "auto": derive the cover's column count from the terminal's cell aspect ratio
            #[cfg(feature = "image")]
            cover_img_length: 0,
            #[cfg(feature = "image")]
            cover_img_width: 5,
            #[cfg(feature = "pixelate")]
            cover_img_pixels: 16,

            // Because of the "creating new window and stealing focus" behaviour
            // when running the media control event loop on startup,
            // media control support is disabled by default for Windows and MacOS.
            // Users will need to explicitly enable this option in their configuration files.
            #[cfg(feature = "media-control")]
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            enable_media_control: false,
            #[cfg(feature = "media-control")]
            #[cfg(all(unix, not(target_os = "macos")))]
            enable_media_control: true,

            enable_streaming: StreamingType::Always,

            load_liked_tracks_on_startup: true,

            #[cfg(feature = "streaming")]
            enable_audio_visualization: false,

            #[cfg(feature = "notify")]
            enable_notify: true,

            enable_cover_image_cache: true,

            device: DeviceConfig::default(),

            #[cfg(all(feature = "streaming", feature = "notify"))]
            notify_streaming_only: false,

            seek_duration_secs: 5,

            sort_artist_albums_by_type: false,

            volume_scroll_step: 5,
            enable_mouse_scroll_volume: false,

            custom_queue: true,

            enable_relative_line_number: false,

            lyrics_auto_follow_timeout_in_secs: 0,

            #[cfg(feature = "streaming")]
            pause_on_startup: false,
        }
    }
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            name: "spotify-player".to_string(),
            device_type: "speaker".to_string(),
            volume: 70,
            bitrate: 320,
            audio_cache: false,
            normalization: false,
            autoplay: false,
        }
    }
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            library: LibraryLayoutConfig {
                playlist_percent: 40,
                album_percent: 40,
            },
            playback_window_position: Position::Top,
            playback_window_height: 6,
        }
    }
}

impl DeviceConfig {
    fn validate(&self) -> Result<()> {
        if self.volume > 100 {
            anyhow::bail!(
                "Invalid device.volume ({}): must be between 0 and 100",
                self.volume
            );
        }
        if !matches!(self.bitrate, 96 | 160 | 320) {
            anyhow::bail!(
                "Invalid device.bitrate ({}): must be one of 96, 160, or 320",
                self.bitrate
            );
        }
        Ok(())
    }
}

// Reserve room for the visualization bar chart (8 rows) and bottom border lines (2 rows)
// so `split_rect_for_playback_window` never wraps `u16`.
const MAX_PLAYBACK_WINDOW_HEIGHT: usize = u16::MAX as usize - 10;

impl LayoutConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if self
            .library
            .album_percent
            .checked_add(self.library.playlist_percent)
            .is_none_or(|sum| sum > 99)
        {
            anyhow::bail!(
                "Invalid layout.library: album_percent ({}) + playlist_percent ({}) cannot be greater than 99",
                self.library.album_percent,
                self.library.playlist_percent
            );
        }
        if self.playback_window_height == 0
            || self.playback_window_height > MAX_PLAYBACK_WINDOW_HEIGHT
        {
            anyhow::bail!(
                "Invalid layout.playback_window_height ({}): must be between 1 and {MAX_PLAYBACK_WINDOW_HEIGHT}",
                self.playback_window_height
            );
        }
        Ok(())
    }
}

impl AppConfig {
    pub fn new(path: &Path) -> Result<Self> {
        let mut config = Self::default();
        if !config.parse_config_file(path)? {
            config.write_config_file(path)?;
        }

        Ok(config)
    }

    /// Validates bounded and interrelated application configuration options.
    pub fn validate(&self) -> Result<()> {
        self.layout.validate()?;
        self.device.validate()?;
        if self.app_refresh_duration_in_ms == 0 {
            anyhow::bail!("Invalid app_refresh_duration_in_ms (0): must be greater than 0");
        }
        if self.volume_scroll_step == 0 || self.volume_scroll_step > 100 {
            anyhow::bail!(
                "Invalid volume_scroll_step ({}): must be between 1 and 100",
                self.volume_scroll_step
            );
        }
        Ok(())
    }

    // parses configurations from an application config file in `path` folder,
    // then updates the current configurations accordingly.
    // returns false if no config file found and true otherwise
    fn parse_config_file(&mut self, path: &Path) -> Result<bool> {
        let file_path = path.join(APP_CONFIG_FILE);
        match std::fs::read_to_string(file_path) {
            Ok(content) => self
                .parse(toml::from_str::<toml::Value>(&content)?)
                .map(|()| true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn write_config_file(&self, path: &Path) -> Result<()> {
        toml::to_string_pretty(&self)
            .map_err(From::from)
            .and_then(|content| {
                std::fs::write(path.join(APP_CONFIG_FILE), content).map_err(From::from)
            })
    }

    pub fn session_config(&self) -> SessionConfig {
        let proxy = self
            .proxy
            .as_ref()
            .and_then(|proxy| match Url::parse(proxy) {
                Err(err) => {
                    tracing::warn!("failed to parse proxy url {proxy}: {err:#}");
                    None
                }
                Ok(url) => Some(url),
            });
        SessionConfig {
            proxy,
            ap_port: self.ap_port,
            client_id: SPOTIFY_CLIENT_ID.to_string(),
            autoplay: Some(self.device.autoplay),
            ..Default::default()
        }
    }

    /// Returns stdout of `client_id_command` if set, otherwise the value of `client_id`.
    pub fn get_client_id(&self) -> Result<String> {
        match self.client_id_command {
            Some(ref cmd) => cmd.execute(None).map(|out| out.trim().to_string()),
            None => Ok(self.client_id.clone()),
        }
    }
}

/// gets the application's configuration folder path
pub fn get_config_folder_path() -> Result<PathBuf> {
    match dirs_next::home_dir() {
        Some(home) => Ok(home.join(DEFAULT_CONFIG_FOLDER)),
        None => Err(anyhow!("cannot find the $HOME folder")),
    }
}

/// gets the application's cache folder path
pub fn get_cache_folder_path() -> Result<PathBuf> {
    match dirs_next::home_dir() {
        Some(home) => Ok(home.join(DEFAULT_CACHE_FOLDER)),
        None => Err(anyhow!("cannot find the $HOME folder")),
    }
}

pub fn get_config() -> &'static Configs {
    CONFIGS.get().expect("configs is already initialized")
}
pub fn set_config(configs: Configs) {
    CONFIGS
        .set(configs)
        .expect("configs should be initialized only once");
}

#[cfg(test)]
pub fn init_test_config() {
    CONFIGS.get_or_init(|| Configs {
        app_config: AppConfig {
            #[cfg(feature = "notify")]
            enable_notify: false,
            ..AppConfig::default()
        },
        keymap_config: KeymapConfig::default(),
        theme_config: ThemeConfig::default(),
        cache_folder: std::env::temp_dir().join(format!("spotify-player-{}", std::process::id())),
    });
}

// Apply a CLI config override to the application config.
// Serializes the config to TOML, navigates to the key via dot-notation,
// overrides the value, and deserializes back into AppConfig.
// Returns an error if the key path is invalid or the value type mismatches.
pub fn apply_config_override(config: &mut AppConfig, key: &str, value: &str) -> anyhow::Result<()> {
    let mut config_value = toml::Value::try_from(&*config)?;

    let parts: Vec<&str> = key.split('.').collect();
    let mut current = &mut config_value;

    for (i, part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            let table = current
                .as_table_mut()
                .context(format!("'{key}' is not a valid config path"))?;

            let parsed_value: toml::Value = value
                .parse()
                .unwrap_or_else(|_| toml::Value::String(value.to_string()));

            table.insert(part.to_string(), parsed_value);
        } else {
            current = current
                .get_mut(part)
                .context(format!("Config key '{part}' not found in path '{key}'"))?;
        }
    }

    *config = config_value.try_into()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_load_liked_tracks_on_startup_option() {
        let mut config = AppConfig::default();
        assert!(config.load_liked_tracks_on_startup);

        apply_config_override(&mut config, "load_liked_tracks_on_startup", "false").unwrap();
        assert!(!config.load_liked_tracks_on_startup);
    }

    #[test]
    fn test_invalid_typed_override_rejected() {
        let mut config = AppConfig::default();
        assert!(apply_config_override(&mut config, "device.volume", "-1").is_err());
        assert!(apply_config_override(&mut config, "device.bitrate", "invalid").is_err());
    }

    #[test]
    fn test_validate_app_config_table() {
        let cases: &[(&str, &[(&str, &str)], Option<&str>)] = &[
            ("defaults", &[], None),
            (
                "layout_sum_99",
                &[
                    ("layout.library.album_percent", "49"),
                    ("layout.library.playlist_percent", "50"),
                ],
                None,
            ),
            (
                "layout_sum_100",
                &[
                    ("layout.library.album_percent", "50"),
                    ("layout.library.playlist_percent", "50"),
                ],
                Some("layout.library"),
            ),
            (
                "layout_sum_overflow_u16",
                &[
                    ("layout.library.album_percent", "65535"),
                    ("layout.library.playlist_percent", "1"),
                ],
                Some("layout.library"),
            ),
            (
                "playback_window_height_zero",
                &[("layout.playback_window_height", "0")],
                Some("layout.playback_window_height"),
            ),
            (
                "playback_window_height_max",
                &[("layout.playback_window_height", "65525")],
                None,
            ),
            (
                "playback_window_height_vis_wrap",
                &[("layout.playback_window_height", "65526")],
                Some("layout.playback_window_height"),
            ),
            (
                "playback_window_height_u16_wrap_zero",
                &[("layout.playback_window_height", "65534")],
                Some("layout.playback_window_height"),
            ),
            (
                "playback_window_height_u16_overflow",
                &[("layout.playback_window_height", "65536")],
                Some("layout.playback_window_height"),
            ),
            ("device_volume_zero", &[("device.volume", "0")], None),
            ("device_volume_100", &[("device.volume", "100")], None),
            (
                "device_volume_101",
                &[("device.volume", "101")],
                Some("device.volume"),
            ),
            ("device_bitrate_96", &[("device.bitrate", "96")], None),
            ("device_bitrate_160", &[("device.bitrate", "160")], None),
            ("device_bitrate_320", &[("device.bitrate", "320")], None),
            (
                "device_bitrate_invalid",
                &[("device.bitrate", "128")],
                Some("device.bitrate"),
            ),
            (
                "app_refresh_zero",
                &[("app_refresh_duration_in_ms", "0")],
                Some("app_refresh_duration_in_ms"),
            ),
            (
                "playback_refresh_zero_disables_polling",
                &[("playback_refresh_duration_in_ms", "0")],
                None,
            ),
            (
                "volume_scroll_step_zero",
                &[("volume_scroll_step", "0")],
                Some("volume_scroll_step"),
            ),
            ("volume_scroll_step_1", &[("volume_scroll_step", "1")], None),
            (
                "volume_scroll_step_100",
                &[("volume_scroll_step", "100")],
                None,
            ),
            (
                "volume_scroll_step_101",
                &[("volume_scroll_step", "101")],
                Some("volume_scroll_step"),
            ),
        ];

        for &(name, overrides, expected_err) in cases {
            let mut config = AppConfig::default();
            for &(key, value) in overrides {
                apply_config_override(&mut config, key, value)
                    .unwrap_or_else(|err| panic!("{name}: override {key}={value} failed: {err:#}"));
            }
            let res = config.validate();
            match expected_err {
                None => assert!(res.is_ok(), "{name}: expected ok, got {res:?}"),
                Some(needle) => {
                    let err = res
                        .expect_err(&format!("{name}: expected error containing {needle}"))
                        .to_string();
                    assert!(
                        err.contains(needle),
                        "{name}: error {err:?} missing {needle:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_configs_validate_file_and_override_table() {
        let cases: &[(&str, &str, &str, &[(&str, &str)], Option<&str>)] = &[
            (
                "valid_file_broken_by_override",
                "[layout.library]\nalbum_percent = 40\nplaylist_percent = 40\n",
                "",
                &[("layout.library.album_percent", "70")],
                Some("layout.library"),
            ),
            (
                "invalid_file_fixed_by_override",
                "[layout.library]\nalbum_percent = 60\nplaylist_percent = 60\n",
                "",
                &[("layout.library.album_percent", "30")],
                None,
            ),
            (
                "invalid_file_volume",
                "[device]\nvolume = 120\n",
                "",
                &[],
                Some("device.volume"),
            ),
            (
                "invalid_file_bitrate",
                "[device]\nbitrate = 256\n",
                "",
                &[],
                Some("device.bitrate"),
            ),
            (
                "invalid_file_refresh",
                "app_refresh_duration_in_ms = 0\n",
                "",
                &[],
                Some("app_refresh_duration_in_ms"),
            ),
            (
                "invalid_file_playback_height",
                "[layout]\nplayback_window_height = 0\n",
                "",
                &[],
                Some("layout.playback_window_height"),
            ),
            (
                "invalid_file_scroll_step",
                "volume_scroll_step = 150\n",
                "",
                &[],
                Some("volume_scroll_step"),
            ),
            (
                "keymap_action_collision_in_file",
                "",
                "[[actions]]\naction = \"GoToArtist\"\nkey_sequence = \"n\"\n",
                &[],
                Some("Conflicting keymap for 'n'"),
            ),
            (
                "keymap_action_allowed_when_command_unbound",
                "",
                "[[keymaps]]\ncommand = \"None\"\nkey_sequence = \"n\"\n[[actions]]\naction = \"GoToArtist\"\nkey_sequence = \"n\"\n",
                &[],
                None,
            ),
            (
                "duplicate_keymap_in_file",
                "",
                "[[keymaps]]\ncommand = \"NextTrack\"\nkey_sequence = \"x\"\n[[keymaps]]\ncommand = \"PreviousTrack\"\nkey_sequence = \"x\"\n",
                &[],
                Some("Duplicate keymap for 'x'"),
            ),
            (
                "duplicate_action_in_file",
                "",
                "[[actions]]\naction = \"GoToArtist\"\nkey_sequence = \"g A\"\n[[actions]]\naction = \"GoToAlbum\"\nkey_sequence = \"g A\"\n",
                &[],
                Some("Duplicate action keymap for 'g A'"),
            ),
        ];

        for &(name, app_toml, keymap_toml, overrides, expected_err) in cases {
            let config_dir = tempdir().expect("create config tempdir");
            let cache_dir = tempdir().expect("create cache tempdir");
            std::fs::write(config_dir.path().join(APP_CONFIG_FILE), app_toml)
                .expect("write app.toml");
            if !keymap_toml.is_empty() {
                std::fs::write(config_dir.path().join(KEYMAP_CONFIG_FILE), keymap_toml)
                    .expect("write keymap.toml");
            }

            let mut configs =
                Configs::new(config_dir.path(), cache_dir.path()).expect("load configs");
            for &(key, value) in overrides {
                apply_config_override(&mut configs.app_config, key, value)
                    .unwrap_or_else(|err| panic!("{name}: override {key}={value} failed: {err:#}"));
            }
            let res = configs.validate();
            match expected_err {
                None => assert!(res.is_ok(), "{name}: expected ok, got {res:?}"),
                Some(needle) => {
                    let err = res
                        .expect_err(&format!("{name}: expected error containing {needle}"))
                        .to_string();
                    assert!(
                        err.contains(needle),
                        "{name}: error {err:?} missing {needle:?}"
                    );
                }
            }
        }
    }
}
