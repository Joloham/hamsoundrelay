//! Core actor: owns the lifecycle state machine (Idle → Starting → Streaming → Stopping), talks to
//! the audio thread, runs the HTTP server and fans audio chunks out to the WebSocket clients.

use crate::audio::{AudioCmd, StopInfo};
use crate::config::{Channels, OutputMode, RuntimeState, Settings};
use crate::discovery;
use crate::server::{self, ServerControl};
use crate::shared::{Chunk, RunState, Shared, CHUNK_FRAMES, FRAME_MS, SAMPLE_RATE};
use anyhow::{Context as _, Result};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

#[allow(dead_code)]
pub enum Command {
    Start,
    Stop,
    SetChannels(Channels),
    SetMode(OutputMode),
    SetPort(u16),
    Shutdown(oneshot::Sender<()>),
}

pub enum Event {
    Cmd(Command),
    Pcm(Vec<u8>),
    CaptureFailed(String),
}

/// Cheap cloneable handle used by the UI / headless loop to send commands.
#[derive(Clone)]
pub struct CoreHandle {
    evt_tx: mpsc::UnboundedSender<Event>,
}

impl CoreHandle {
    pub fn send(&self, cmd: Command) {
        let _ = self.evt_tx.send(Event::Cmd(cmd));
    }
}

struct ServerHandle {
    task: JoinHandle<()>,
    shutdown: Option<oneshot::Sender<()>>,
    control: ServerControl,
}

struct BoundServer {
    handle: ServerHandle,
    url: Option<String>,
}

struct Actor {
    shared: Arc<Shared>,
    settings: Settings,
    evt_tx: mpsc::UnboundedSender<Event>,
    audio_tx: mpsc::UnboundedSender<AudioCmd>,
    state: RunState,
    previous_sink: Option<String>,
    url: Option<String>,
    last_error: Option<String>,
    server: Option<ServerHandle>,
    chunk_rate: u32,
    chunks_this_sec: u32,
    next_index: u64,
    save_settings_enabled: bool,
}

pub fn spawn(rt: &tokio::runtime::Handle, shared: Arc<Shared>, settings: Settings) -> CoreHandle {
    let (evt_tx, evt_rx) = mpsc::unbounded_channel();
    let (audio_tx, audio_rx) = mpsc::unbounded_channel::<AudioCmd>();

    std::thread::Builder::new()
        .name("audio-ctl".into())
        .spawn(move || crate::audio::audio_thread_main(audio_rx))
        .expect("spawn audio control thread");

    let actor = Actor {
        shared,
        settings,
        evt_tx: evt_tx.clone(),
        audio_tx,
        state: RunState::Idle,
        previous_sink: None,
        url: None,
        last_error: None,
        server: None,
        chunk_rate: 0,
        chunks_this_sec: 0,
        next_index: 0,
        save_settings_enabled: true,
    };
    rt.spawn(actor.run(evt_rx));
    CoreHandle { evt_tx }
}

impl Actor {
    async fn run(mut self, mut evt_rx: mpsc::UnboundedReceiver<Event>) {
        if let Err(e) = self.start_initial_server().await {
            self.last_error = Some(format!("server: {e:#}"));
        }

        // Crash recovery: if a previous run left our null sink behind, undo it before anything else.
        if let Some(stale) = RuntimeState::load() {
            let (tx, rx) = oneshot::channel();
            if self.audio_tx.send(AudioCmd::Cleanup { state: Some(stale), reply: tx }).is_ok() {
                tokio::spawn(async move {
                    match rx.await {
                        Ok(Ok(note)) => tracing::info!("stale cleanup: {note}"),
                        Ok(Err(e)) => tracing::warn!("stale cleanup failed: {e:#}"),
                        Err(_) => {}
                    }
                });
            }
        }

        self.push_snapshot();

        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                ev = evt_rx.recv() => match ev {
                    None => break,
                    Some(Event::Cmd(cmd)) => self.handle(cmd).await,
                    Some(Event::Pcm(pcm)) => self.handle_pcm(pcm),
                    Some(Event::CaptureFailed(msg)) => self.handle_capture_failed(msg).await,
                },
                _ = tick.tick() => {
                    self.chunk_rate = self.chunks_this_sec;
                    self.chunks_this_sec = 0;
                    self.push_snapshot();
                }
            }
        }
        self.stop_server().await;
    }

    fn push_snapshot(&self) {
        let state = self.state.clone();
        let channels = self.settings.channels;
        let mode = self.settings.mode;
        let port = self.settings.port;
        let previous_sink = self.previous_sink.clone();
        let url = self.url.clone();
        let last_error = self.last_error.clone();
        let chunk_rate = self.chunk_rate;
        let _ = state;
        self.shared.publish(|s| {
            s.state = state.clone();
            s.channels = channels;
            s.mode = mode;
            s.port = port;
            s.previous_sink = previous_sink;
            s.url = url;
            s.last_error = last_error;
            s.chunk_rate = chunk_rate;
        });
    }

    fn save_settings(&self) {
        if !self.save_settings_enabled {
            return;
        }
        if let Err(e) = self.settings.save() {
            tracing::warn!("could not save settings: {e:#}");
        }
    }

    async fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Start => self.start().await,
            Command::Stop => self.stop().await,
            Command::SetChannels(ch) => {
                if self.settings.channels == ch {
                    return;
                }
                self.settings.channels = ch;
                self.save_settings();
                if self.state == RunState::Streaming {
                    // Channel layout changes restart the capture stream (brief gap).
                    self.stop_audio().await;
                    self.start().await;
                } else {
                    self.push_snapshot();
                }
            }
            Command::SetMode(mode) => {
                if self.settings.mode == mode {
                    return;
                }
                self.settings.mode = mode;
                self.save_settings();
                if self.state == RunState::Streaming {
                    let _ = self.audio_tx.send(AudioCmd::SetMode { mode });
                }
                self.push_snapshot();
            }
            Command::SetPort(port) => {
                self.set_port(port).await;
            }
            Command::Shutdown(ack) => {
                if matches!(self.state, RunState::Streaming | RunState::Starting) {
                    self.stop_audio().await;
                }
                self.stop_server().await;
                let _ = ack.send(());
                self.push_snapshot();
            }
        }
    }

    async fn start(&mut self) {
        if matches!(self.state, RunState::Streaming | RunState::Starting) {
            return;
        }
        self.state = RunState::Starting;
        self.last_error = None;
        self.previous_sink = None;
        self.chunk_rate = 0;
        self.chunks_this_sec = 0;
        self.push_snapshot();

        let (tx, rx) = oneshot::channel();
        let sent = self.audio_tx.send(AudioCmd::Start {
            cap_tx: self.evt_tx.clone(),
            mode: self.settings.mode,
            channels: self.settings.channels,
            reply: tx,
        });
        if sent.is_err() {
            self.fail("audio control thread is not running".into());
            return;
        }

        match rx.await {
            Ok(Ok(info)) => {
                self.next_index = 0;
                self.previous_sink = info.previous_sink.clone();
                self.state = RunState::Streaming;
                tracing::info!(
                    "streaming: sink module {} (previous sink: {:?})",
                    info.module_index,
                    info.previous_sink
                );
                self.broadcast_stream(true);
                self.push_snapshot();
            }
            Ok(Err(e)) => {
                let msg = format!("{e:#}");
                tracing::error!("start failed: {msg}");
                self.fail(msg);
            }
            Err(_) => self.fail("audio control thread did not answer".into()),
        }
    }

    fn fail(&mut self, msg: String) {
        self.state = RunState::Error(msg.clone());
        self.last_error = Some(msg);
        self.push_snapshot();
    }

    async fn stop(&mut self) {
        if matches!(self.state, RunState::Idle | RunState::Stopping) {
            return;
        }
        self.stop_audio().await;
    }

    /// Ask the audio thread to stop everything; returns to Idle and tells the pages we are idle.
    async fn stop_audio(&mut self) {
        let was_streaming = matches!(self.state, RunState::Streaming | RunState::Starting);
        self.state = RunState::Stopping;
        self.push_snapshot();

        let (tx, rx) = oneshot::channel();
        if self.audio_tx.send(AudioCmd::Stop { reply: tx }).is_ok() {
            match rx.await {
                Ok(Ok(StopInfo { warning, .. })) => {
                    if let Some(w) = warning {
                        tracing::warn!("{w}");
                        self.last_error = Some(w);
                    }
                }
                Ok(Err(e)) => {
                    let msg = format!("stop failed: {e:#}");
                    tracing::error!("{msg}");
                    self.last_error = Some(msg);
                }
                Err(_) => {}
            }
        }

        self.state = RunState::Idle;
        self.previous_sink = None;
        self.chunk_rate = 0;
        self.chunks_this_sec = 0;
        self.next_index = 0;
        if was_streaming {
            self.broadcast_stream(false);
        }
        self.push_snapshot();
    }

    async fn handle_capture_failed(&mut self, msg: String) {
        tracing::error!("capture failed: {msg}");
        self.stop_audio().await;
        self.fail(format!("capture stopped: {msg}"));
    }

    fn broadcast_stream(&self, streaming: bool) {
        self.shared.broadcast_ctrl(&serde_json::json!({
            "type": "stream",
            "streaming": streaming,
            "channels": self.settings.channels.as_str(),
            "sampleRate": SAMPLE_RATE,
            "frameMs": FRAME_MS,
        }));
    }

    fn handle_pcm(&mut self, pcm: Vec<u8>) {
        if self.state != RunState::Streaming {
            return;
        }
        let idx = self.next_index;
        self.next_index += CHUNK_FRAMES as u64;
        self.chunks_this_sec += 1;
        let chunk = Arc::new(Chunk {
            sample_index: idx,
            pcm: Bytes::from(pcm),
        });
        // No receivers means no phones connected; that is fine, capture continues.
        let _ = self.shared.audio_tx.send(chunk);
    }

    /// Stop the current HTTP server, explicitly closing its WebSocket and `/pcm` streams.
    async fn stop_server(&mut self) {
        if let Some(mut h) = self.server.take() {
            h.control.close();
            if let Some(tx) = h.shutdown.take() {
                let _ = tx.send(());
            }
            if tokio::time::timeout(Duration::from_secs(2), &mut h.task).await.is_err() {
                h.task.abort();
                let _ = h.task.await;
            }
        }
    }

    async fn bind_server(&self, port: u16) -> Result<BoundServer> {
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("cannot listen on port {port}"))?;
        let url = discovery::lan_ip().map(|ip| format!("http://{ip}:{port}/"));
        let control = ServerControl::new();
        let (tx, rx) = oneshot::channel::<()>();
        let shared = self.shared.clone();
        let serve_control = control.clone();
        let task = tokio::spawn(server::serve(listener, shared, serve_control, async move {
            let _ = rx.await;
        }));
        Ok(BoundServer {
            handle: ServerHandle { task, shutdown: Some(tx), control },
            url,
        })
    }

    async fn start_initial_server(&mut self) -> Result<()> {
        let port = self.settings.port;
        let bound = self.bind_server(port).await?;
        self.server = Some(bound.handle);
        self.url = bound.url;
        Ok(())
    }

    /// Transactional port change: bind the new port first, keep the old server on failure.
    async fn set_port(&mut self, port: u16) {
        if port < 1024 {
            return;
        }
        let had_server = self.server.is_some();
        if self.settings.port == port && had_server {
            if self.last_error.as_deref().is_some_and(|e| e.starts_with("server:")) {
                self.last_error = None;
                self.push_snapshot();
            }
            return;
        }

        let bound = match self.bind_server(port).await {
            Ok(bound) => bound,
            Err(e) => {
                self.last_error = Some(format!("server: {e:#}"));
                self.push_snapshot();
                return;
            }
        };

        // The new listener is already bound; now close old streams and swap.
        self.stop_server().await;
        self.server = Some(bound.handle);
        self.url = bound.url;
        self.settings.port = port;
        self.save_settings();
        if self.last_error.as_deref().is_some_and(|e| e.starts_with("server:")) {
            self.last_error = None;
        }
        self.push_snapshot();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn free_port() -> u16 {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    }

    fn test_actor(port: u16) -> Actor {
        let settings = Settings { channels: Channels::Mono, mode: OutputMode::Both, port };
        let shared = Shared::new(&settings);
        let (evt_tx, _evt_rx) = mpsc::unbounded_channel();
        let (audio_tx, _audio_rx) = mpsc::unbounded_channel();
        Actor {
            shared,
            settings,
            evt_tx,
            audio_tx,
            state: RunState::Idle,
            previous_sink: None,
            url: None,
            last_error: None,
            server: None,
            chunk_rate: 0,
            chunks_this_sec: 0,
            next_index: 0,
            save_settings_enabled: false,
        }
    }

    async fn http_get(port: u16) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn failed_port_change_keeps_old_server_settings_and_url() {
        let old_port = free_port();
        let blocker = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let blocked_port = blocker.local_addr().unwrap().port();

        let mut actor = test_actor(old_port);
        actor.start_initial_server().await.unwrap();
        let old_url = actor.url.clone();
        assert!(old_url.as_deref().unwrap().contains(&format!(":{old_port}/")));

        actor.set_port(blocked_port).await;

        assert_eq!(actor.settings.port, old_port, "port setting must roll back");
        assert_eq!(actor.url, old_url, "URL must stay on the old server");
        assert!(actor.server.is_some(), "old listener must remain active");
        let err = actor.last_error.clone().expect("error should be recorded");
        assert!(err.starts_with("server:"), "{err}");
        assert!(err.contains(&blocked_port.to_string()), "{err}");

        let snap = actor.shared.snapshot();
        assert_eq!(snap.port, old_port);
        assert_eq!(snap.url, old_url);
        assert!(snap.last_error.unwrap().starts_with("server:"));

        let resp = http_get(old_port).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "old server should still answer: {resp}");
        drop(blocker);
        actor.stop_server().await;
    }

    #[tokio::test]
    async fn successful_port_change_swaps_server_and_closes_old_websocket() {
        let old_port = free_port();
        let new_port = free_port();
        let mut actor = test_actor(old_port);
        actor.start_initial_server().await.unwrap();

        // Open a WebSocket on the old server.
        let mut ws = TcpStream::connect(("127.0.0.1", old_port)).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{old_port}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nOrigin: http://127.0.0.1:{old_port}\r\n\
             User-Agent: test\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(2), ws.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.starts_with("HTTP/1.1 101"), "upgrade failed: {head}");

        actor.set_port(new_port).await;

        assert_eq!(actor.settings.port, new_port);
        assert!(actor.url.as_deref().unwrap().contains(&format!(":{new_port}/")));
        assert!(actor.last_error.is_none());
        let snap = actor.shared.snapshot();
        assert_eq!(snap.port, new_port);
        assert!(snap.url.unwrap().contains(&format!(":{new_port}/")));

        let resp = http_get(new_port).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "new server should answer: {resp}");

        // Old listener must stop accepting.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match TcpStream::connect(("127.0.0.1", old_port)).await {
                Err(_) => break,
                Ok(_) if Instant::now() >= deadline => panic!("old listener still accepting"),
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }

        // Old WebSocket must be closed explicitly, not left attached to the old server.
        let mut closed = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), ws.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    closed = true;
                    break;
                }
                Ok(Ok(_)) => {}
                Err(_) => {}
            }
        }
        assert!(closed, "old WebSocket did not close after port change");
        actor.stop_server().await;
    }
}
