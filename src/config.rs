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
    PhoneOnly,
}

impl OutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Both => "both",
            OutputMode::PhoneOnly => "phone_only",
        }
    }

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

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn config_dir() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("phonespeaker")
}

fn cache_dir() -> PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cache"))
        .join("phonespeaker")
}

impl Settings {
    pub fn load() -> Settings {
        let path = config_dir().join("config.json");
        match fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str::<Settings>(&s).ok()) {
            Some(mut s) => {
                // Sanity-bound the port.
                if s.port < 1024 {
                    s.port = Settings::default().port;
                }
                s
            }
            None => Settings::default(),
        }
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

impl RuntimeState {
    pub fn load() -> Option<RuntimeState> {
        let raw = fs::read_to_string(state_path()).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self) -> Result<()> {
        let dir = cache_dir();
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        fs::write(state_path(), serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", state_path().display()))?;
        Ok(())
    }

    pub fn clear() {
        let _ = fs::remove_file(state_path());
    }
}
