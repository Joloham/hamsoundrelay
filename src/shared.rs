//! State shared between the core actor, the HTTP/WS server and the UI.

use crate::config::{Channels, OutputMode};
use bytes::Bytes;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{broadcast, watch};

/// One 10 ms audio chunk ready for the wire: `[u64 LE sample_index][PCM s16le]`.
#[derive(Clone, Debug)]
pub struct Chunk {
    /// Frames per channel since the stream started.
    pub sample_index: u64,
    pub pcm: Bytes,
}

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_MS: u32 = 10;
pub const CHUNK_FRAMES: u32 = SAMPLE_RATE / 1000 * FRAME_MS; // 480
/// Maximum number of simultaneous phones / WebSocket listeners.
pub const MAX_LISTENERS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunState {
    Idle,
    Starting,
    Streaming,
    Stopping,
    Error(String),
}

impl RunState {
    pub fn label(&self) -> String {
        match self {
            RunState::Idle => "Idle".into(),
            RunState::Starting => "Starting…".into(),
            RunState::Streaming => "Streaming".into(),
            RunState::Stopping => "Stopping…".into(),
            RunState::Error(e) => format!("Error: {e}"),
        }
    }

    #[allow(dead_code)]
    pub fn is_busy(&self) -> bool {
        matches!(self, RunState::Starting | RunState::Stopping)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Listener {
    pub id: u64,
    pub label: String,
    pub ip: String,
    pub buffer_ms: Option<u32>,
    pub underruns: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: RunState,
    pub channels: Channels,
    pub mode: OutputMode,
    pub port: u16,
    pub previous_sink: Option<String>,
    pub url: Option<String>,
    pub listeners: Vec<Listener>,
    pub chunk_rate: u32,
    pub last_error: Option<String>,
}

impl Snapshot {
    pub fn initial(settings: &crate::config::Settings) -> Self {
        Self {
            state: RunState::Idle,
            channels: settings.channels,
            mode: settings.mode,
            port: settings.port,
            previous_sink: None,
            url: None,
            listeners: Vec::new(),
            chunk_rate: 0,
            last_error: None,
        }
    }
}

pub struct Shared {
    /// Audio chunks fan-out (capacity 32 = 640 ms; slow clients skip ahead).
    pub audio_tx: broadcast::Sender<Arc<Chunk>>,
    /// JSON control messages broadcast to every connected page.
    pub ctrl_tx: broadcast::Sender<String>,
    snapshot_tx: watch::Sender<Snapshot>,
    snapshot: RwLock<Snapshot>,
    listeners: Mutex<BTreeMap<u64, Listener>>,
    next_listener: AtomicU64,
}

impl Shared {
    pub fn new(settings: &crate::config::Settings) -> Arc<Self> {
        let (audio_tx, _) = broadcast::channel(32);
        let (ctrl_tx, _) = broadcast::channel(16);
        let snapshot = Snapshot::initial(settings);
        let (snapshot_tx, _) = watch::channel(snapshot.clone());
        Arc::new(Self {
            audio_tx,
            ctrl_tx,
            snapshot_tx,
            snapshot: RwLock::new(snapshot),
            listeners: Mutex::new(BTreeMap::new()),
            next_listener: AtomicU64::new(1),
        })
    }

    pub fn snapshot_rx(&self) -> watch::Receiver<Snapshot> {
        self.snapshot_tx.subscribe()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.read().unwrap().clone()
    }

    /// Mutate the snapshot and notify watchers; `listeners` is refreshed from the map.
    pub fn publish(&self, f: impl FnOnce(&mut Snapshot)) {
        let mut s = self.snapshot.write().unwrap();
        f(&mut s);
        s.listeners = self.listeners.lock().unwrap().values().cloned().collect();
        let _ = self.snapshot_tx.send(s.clone());
    }

    pub fn broadcast_ctrl(&self, msg: &serde_json::Value) {
        let _ = self.ctrl_tx.send(msg.to_string());
    }

    pub fn channels(&self) -> Channels {
        self.snapshot.read().unwrap().channels
    }

    pub fn listener_count(&self) -> usize {
        self.listeners.lock().unwrap().len()
    }

    /// Add a listener unless the cap is already reached.
    pub fn try_add_listener(&self, label: String, ip: String) -> Option<u64> {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self.listeners.lock().unwrap();
            if map.len() >= MAX_LISTENERS {
                return None;
            }
            map.insert(id, Listener { id, label, ip, buffer_ms: None, underruns: None });
        }
        self.publish(|_| {});
        Some(id)
    }

    pub fn update_listener(&self, id: u64, buffer_ms: u32, underruns: u32) {
        let changed = {
            let mut map = self.listeners.lock().unwrap();
            match map.get_mut(&id) {
                Some(l) if l.buffer_ms != Some(buffer_ms) || l.underruns != Some(underruns) => {
                    l.buffer_ms = Some(buffer_ms);
                    l.underruns = Some(underruns);
                    true
                }
                Some(l) => {
                    // Keep the latest numbers even if the snapshot did not change.
                    l.buffer_ms = Some(buffer_ms);
                    l.underruns = Some(underruns);
                    false
                }
                None => false,
            }
        };
        if changed {
            self.publish(|_| {});
        }
    }

    pub fn remove_listener(&self, id: u64) {
        if self.listeners.lock().unwrap().remove(&id).is_some() {
            self.publish(|_| {});
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;

    #[test]
    fn listener_cap_is_enforced_and_slots_are_reusable() {
        let shared = Shared::new(&Settings::default());
        let mut ids = Vec::new();
        for i in 0..MAX_LISTENERS {
            ids.push(
                shared
                    .try_add_listener(format!("phone {i}"), "127.0.0.1".into())
                    .expect("under cap"),
            );
        }
        assert_eq!(shared.listener_count(), MAX_LISTENERS);
        assert_eq!(shared.snapshot().listeners.len(), MAX_LISTENERS);

        assert!(shared.try_add_listener("overflow".into(), "127.0.0.1".into()).is_none());
        assert_eq!(shared.listener_count(), MAX_LISTENERS);

        shared.remove_listener(ids.remove(0));
        assert_eq!(shared.listener_count(), MAX_LISTENERS - 1);
        assert!(shared.try_add_listener("replacement".into(), "127.0.0.1".into()).is_some());
        assert_eq!(shared.listener_count(), MAX_LISTENERS);
    }
}
