//! Persistent settings (config dir) and crash-recovery state (cache dir).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channels {
    Mono,
    Stereo,
}

impl Channels {
    pub fn pcm_channels(self) -> u8 {
        match self {
            Channels::Mono => 1,
            Channels::Stereo => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Channels::Mono => "mono",
            Channels::Stereo => "stereo",
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Channels::Mono => "Mono",
            Channels::Stereo => "Stereo",
        }
    }

}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    /// Phone + the previous default sink (PC speakers / headset).
    Both,
    /// Only the phone; PC speakers stay silent.
    #[serde(alias = "phone_only")]
    PhoneOnly,
}

impl OutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Both => "both",
            OutputMode::PhoneOnly => "phone_only",
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            OutputMode::Both => "Phone + PC speakers",
            OutputMode::PhoneOnly => "Phone only",
        }
    }

}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub channels: Channels,
    pub mode: OutputMode,
    pub port: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self { channels: Channels::Mono, mode: OutputMode::Both, port: 8765 }
    }
}

const APP_DIR: &str = "ham-sound-relay";
/// Pre-rename config/cache directory, checked once so existing settings carry over.
const LEGACY_APP_DIR: &str = "phonespeaker";

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    env::var_os(var).map(PathBuf::from).unwrap_or_else(|| home().join(fallback))
}

fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join(APP_DIR)
}

fn legacy_config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join(LEGACY_APP_DIR)
}

fn cache_dir() -> PathBuf {
    xdg_dir("XDG_CACHE_HOME", ".cache").join(APP_DIR)
}

fn legacy_cache_dir() -> PathBuf {
    xdg_dir("XDG_CACHE_HOME", ".cache").join(LEGACY_APP_DIR)
}

fn read_settings(path: &std::path::Path) -> Option<Settings> {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str::<Settings>(&s).ok())
}

impl Settings {
    pub fn load() -> Settings {
        let (mut s, from_legacy) = match read_settings(&config_dir().join("config.json")) {
            Some(s) => (s, false),
            None => match read_settings(&legacy_config_dir().join("config.json")) {
                Some(s) => (s, true),
                None => (Settings::default(), false),
            },
        };
        // Sanity-bound the port.
        if s.port < 1024 {
            s.port = Settings::default().port;
        }
        if from_legacy {
            // Migrate: write the settings to the new location.
            let _ = s.save();
        }
        s
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join("config.json");
        let json = serde_json::to_string_pretty(self)?;
        fs::write(&path, json).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

/// Written while streaming so a crash can be undone on the next launch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeState {
    pub module_index: u32,
    pub previous_sink: String,
    pub pid: u32,
}

fn state_path() -> PathBuf {
    cache_dir().join("state.json")
}

fn legacy_state_path() -> PathBuf {
    legacy_cache_dir().join("state.json")
}

impl RuntimeState {
    pub fn load() -> Option<RuntimeState> {
        let raw = fs::read_to_string(state_path())
            .or_else(|_| fs::read_to_string(legacy_state_path()))
            .ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self) -> Result<()> {
        let dir = cache_dir();
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        fs::write(state_path(), serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", state_path().display()))?;
        // The new state supersedes any pre-rename file.
        let _ = fs::remove_file(legacy_state_path());
        Ok(())
    }

    pub fn clear() {
        let _ = fs::remove_file(state_path());
        let _ = fs::remove_file(legacy_state_path());
    }
}
