//! Audio engine: owns the dedicated control thread that talks to the PulseAudio/PipeWire server
//! and the capture thread that records the null sink's monitor.

pub mod pulse;

use crate::config::{Channels, OutputMode, RuntimeState};
use crate::core::Event;
use crate::shared::{CHUNK_FRAMES, SAMPLE_RATE};
use anyhow::{Result, anyhow, bail};
use libpulse_binding as libpulse;
use libpulse::context::{Context, FlagSet as ContextFlagSet, State as ContextState};
use libpulse::def::BufferAttr;
use libpulse::mainloop::standard::{IterateResult, Mainloop as StdMainloop};
use libpulse::sample::{Format, Spec};
use libpulse::stream::{
    Direction, FlagSet as StreamFlagSet, PeekResult, State as StreamState, Stream,
};
use libpulse_simple_binding::Simple;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::{mpsc, oneshot};

/// 10 ms of 48 kHz stereo s16le: 480 frames × 2 ch × 2 bytes = 1920 bytes.
pub const FRAME_BYTES_STEREO: usize = CHUNK_FRAMES as usize * 2 * 2;
/// 10 ms of 48 kHz mono s16le: 960 bytes.
pub const FRAME_BYTES_MONO: usize = CHUNK_FRAMES as usize * 2;
const FRAME_BYTES: usize = FRAME_BYTES_STEREO;
/// Local PC playback queue; at 10 ms per frame this is about 80 ms of headroom.
const TEE_QUEUE_FRAMES: usize = 8;
const TEE_RETRY: StdDuration = StdDuration::from_secs(2);

pub enum AudioCmd {
    Start {
        cap_tx: mpsc::UnboundedSender<Event>,
        mode: OutputMode,
        channels: Channels,
        reply: oneshot::Sender<Result<StartInfo>>,
    },
    Stop {
        reply: oneshot::Sender<Result<StopInfo>>,
    },
    SetMode {
        mode: OutputMode,
    },
    Cleanup {
        state: Option<RuntimeState>,
        reply: oneshot::Sender<Result<String>>,
    },
}

#[derive(Debug)]
pub struct StartInfo {
    pub previous_sink: Option<String>,
    pub module_index: u32,
}

#[derive(Debug)]
pub struct StopInfo {
    pub warning: Option<String>,
}

struct Capture {
    stop: Arc<AtomicBool>,
    tee_enabled: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Capture {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Dedicated blocking thread that owns `PulseControl` (it is not `Send`).
pub fn audio_thread_main(mut rx: mpsc::UnboundedReceiver<AudioCmd>) {
    let mut ctrl: Option<pulse::PulseControl> = None;
    let mut capture: Option<Capture> = None;
    let mut current_state: Option<RuntimeState> = None;

    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            AudioCmd::Start { cap_tx, mode, channels, reply } => {
                let mut rollback: Option<u32> = None;
                let result = (|| -> Result<StartInfo> {
                    if capture.is_some() {
                        bail!("already streaming");
                    }
                    let c = ensure_ctrl(&mut ctrl)?;

                    // Best-effort recovery of a sink left behind by a previous crash or killed
                    // instance, even when the state file is missing or belongs to another
                    // installation (native vs Flatpak keep separate config/cache dirs).
                    let stale = RuntimeState::load();
                    match cleanup_stale(c, stale.as_ref()) {
                        Ok(note) if note != "nothing to clean up" => {
                            tracing::info!("stale cleanup: {note}")
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("stale cleanup failed: {e:#}"),
                    }

                    let previous = c.default_sink()?;
                    let module_index =
                        c.load_null_sink(pulse::NULL_SINK_NAME, pulse::SINK_DESCRIPTION)?;
                    rollback = Some(module_index);

                    let ok = c.set_default_sink(pulse::NULL_SINK_NAME)?;
                    if !ok {
                        bail!(
                            "the audio server refused to make {} the default sink",
                            pulse::NULL_SINK_NAME
                        );
                    }

                    let state = RuntimeState {
                        module_index,
                        previous_sink: previous.clone().unwrap_or_default(),
                        pid: std::process::id(),
                    };
                    if let Err(e) = state.save() {
                        tracing::warn!("could not write crash-recovery state: {e:#}");
                    }

                    let stop = Arc::new(AtomicBool::new(false));
                    let tee_enabled = Arc::new(AtomicBool::new(mode == OutputMode::Both));
                    let join = spawn_capture(
                        cap_tx,
                        stop.clone(),
                        tee_enabled.clone(),
                        previous.clone(),
                        channels,
                    );
                    capture = Some(Capture { stop, tee_enabled, join: Some(join) });
                    current_state = Some(state);

                    Ok(StartInfo { previous_sink: previous, module_index })
                })();

                if result.is_err() {
                    // Roll back partial setup.
                    if let Some(idx) = rollback {
                        if let Some(c) = ctrl.as_ref() {
                            let _ = c.unload_module(idx);
                        }
                    }
                }
                let _ = reply.send(result);
            }

            AudioCmd::Stop { reply } => {
                let info = stop_everything(&mut ctrl, &mut capture, &mut current_state);
                let _ = reply.send(info);
            }

            AudioCmd::SetMode { mode } => {
                if let Some(cap) = capture.as_ref() {
                    cap.tee_enabled.store(mode == OutputMode::Both, Ordering::Release);
                }
            }

            AudioCmd::Cleanup { state, reply } => {
                let result = (|| -> Result<String> {
                    let c = ensure_ctrl(&mut ctrl)?;
                    cleanup_stale(c, state.as_ref())
                })();
                if result.is_ok() {
                    RuntimeState::clear();
                }
                let _ = reply.send(result);
            }
        }
    }

    // Channel closed without an explicit Stop: make sure audio is restored.
    if capture.is_some() || current_state.is_some() {
        let _ = stop_everything(&mut ctrl, &mut capture, &mut current_state);
    }
}

fn ensure_ctrl(ctrl: &mut Option<pulse::PulseControl>) -> Result<&pulse::PulseControl> {
    if ctrl.is_none() {
        match pulse::PulseControl::connect() {
            Ok(c) => *ctrl = Some(c),
            Err(e) => {
                *ctrl = None;
                return Err(e);
            }
        }
    }
    Ok(ctrl.as_ref().expect("just connected"))
}

/// Stop capture, restore the default sink, unload our module and clear the state file.
fn stop_everything(
    ctrl: &mut Option<pulse::PulseControl>,
    capture: &mut Option<Capture>,
    current_state: &mut Option<RuntimeState>,
) -> Result<StopInfo> {
    if let Some(cap) = capture.take() {
        cap.stop();
    }

    let mut warning = None;
    let st = current_state.take().or_else(RuntimeState::load);

    match ensure_ctrl(ctrl) {
        Ok(c) => {
            let prev = st.as_ref().map(|s| s.previous_sink.as_str()).filter(|s| !s.is_empty());
            let target = match c.replacement_sink(prev) {
                Ok(t) => t,
                Err(e) => {
                    warning = Some(format!("could not pick a replacement sink: {e:#}"));
                    None
                }
            };
            if let Some(t) = target.as_deref() {
                match c.restore_default(Some(t)) {
                    Ok(r) => {
                        if r.as_deref().is_some_and(pulse::is_our_sink) {
                            warning = Some("could not restore the default sink".into());
                        }
                        let _ = r;
                    }
                    Err(e) => warning = Some(format!("could not restore default sink: {e:#}")),
                }
            }
            if let Err(e) = unload_ours(c) {
                let msg = format!("could not unload the null sink module: {e:#}");
                warning = Some(match warning {
                    Some(w) => format!("{w}; {msg}"),
                    None => msg,
                });
            }
        }
        Err(e) => {
            warning = Some(format!("audio server unavailable: {e:#}"));
        }
    }

    RuntimeState::clear();
    Ok(StopInfo { warning })
}

/// Unload every `module-null-sink` whose argument names one of our sinks (current or legacy).
/// Returns how many were unloaded.
fn unload_ours(c: &pulse::PulseControl) -> Result<u32> {
    let modules = c.list_modules()?;
    let needles: Vec<String> = pulse::OUR_SINK_NAMES
        .iter()
        .map(|name| format!("sink_name={name}"))
        .collect();
    let mut count = 0;
    for m in modules {
        if m.name == "module-null-sink"
            && needles.iter().any(|n| m.argument.contains(n))
            && c.unload_module(m.index)?
        {
            count += 1;
        }
    }
    Ok(count)
}

/// Undo a sink left behind by a crashed run: restore the default sink if it is still ours and
/// unload our null-sink modules.
fn cleanup_stale(c: &pulse::PulseControl, state: Option<&RuntimeState>) -> Result<String> {
    let mut notes: Vec<String> = Vec::new();

    let current = c.default_sink()?;
    if current.as_deref().is_some_and(pulse::is_our_sink) {
        let prev = state.map(|s| s.previous_sink.as_str()).filter(|s| !s.is_empty());
        let target = c.replacement_sink(prev)?;
        if let Some(t) = target.as_deref() {
            c.restore_default(Some(t))?;
            notes.push(format!("default sink restored to {t}"));
        } else {
            notes.push("no replacement sink available".into());
        }
    }

    let unloaded = unload_ours(c)?;
    if unloaded > 0 {
        notes.push(format!("unloaded {unloaded} stale null-sink module(s)"));
    }

    if notes.is_empty() { Ok("nothing to clean up".into()) } else { Ok(notes.join("; ")) }
}

fn spawn_capture(
    cap_tx: mpsc::UnboundedSender<Event>,
    stop: Arc<AtomicBool>,
    tee_enabled: Arc<AtomicBool>,
    prev_sink: Option<String>,
    channels: Channels,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            // Host playback gets its own writer thread. A slow local sink (for example
            // Bluetooth) must never block capture or phone delivery.
            let tee = prev_sink.and_then(|sink| {
                match TeeWriter::spawn(tee_enabled.clone(), sink, channels) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        tracing::warn!("could not start local playback tee: {e}");
                        None
                    }
                }
            });
            if let Err(e) = capture_loop(&cap_tx, &stop, &tee_enabled, tee.as_ref(), channels) {
                let _ = cap_tx.send(Event::CaptureFailed(format!("{e:#}")));
            }
        })
        .expect("spawn capture thread")
}

type TeeQueueState = Arc<(Mutex<TeeQueue>, Condvar)>;

struct TeeQueue {
    frames: VecDeque<Vec<u8>>,
    closed: bool,
}

/// Bounded hand-off from the capture thread to the local PC playback writer.
struct TeeWriter {
    queue: TeeQueueState,
    join: Option<JoinHandle<()>>,
}

impl TeeWriter {
    fn spawn(enabled: Arc<AtomicBool>, sink: String, channels: Channels) -> std::io::Result<Self> {
        let queue: TeeQueueState = Arc::new((
            Mutex::new(TeeQueue { frames: VecDeque::new(), closed: false }),
            Condvar::new(),
        ));
        let writer_queue = queue.clone();
        let join = std::thread::Builder::new()
            .name("tee".into())
            .spawn(move || tee_writer_loop(&writer_queue, &enabled, &sink, channels))?;
        Ok(Self { queue, join: Some(join) })
    }

    /// Never blocks: when the sink is behind, drop the oldest queued audio so the
    /// writer catches up with live sound instead of accumulating latency.
    fn push(&self, frame: Vec<u8>) {
        let (lock, ready) = &*self.queue;
        let mut q = lock.lock().unwrap();
        while q.frames.len() >= TEE_QUEUE_FRAMES {
            q.frames.pop_front();
        }
        q.frames.push_back(frame);
        ready.notify_one();
    }
}

impl Drop for TeeWriter {
    fn drop(&mut self) {
        let (lock, ready) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.closed = true;
            q.frames.clear();
            ready.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn tee_writer_loop(
    queue: &TeeQueueState,
    enabled: &AtomicBool,
    sink: &str,
    channels: Channels,
) {
    let tee_chunk_bytes = channels_chunk_bytes(channels);
    let tee_channels = channels.pcm_channels();
    let spec = Spec { format: Format::S16le, rate: SAMPLE_RATE, channels: tee_channels };
    // Keep the local PC playback buffer in milliseconds (about 160 ms max,
    // 80 ms target) even though the wire chunk size changed.
    let attr = BufferAttr {
        maxlength: (tee_chunk_bytes * 16) as u32,
        tlength: (tee_chunk_bytes * 8) as u32,
        prebuf: u32::MAX,
        minreq: tee_chunk_bytes as u32,
        fragsize: u32::MAX,
    };

    let (lock, ready) = &**queue;
    let mut stream: Option<Simple> = None;
    let mut warned = false;
    let mut retry_at: Option<Instant> = None;

    loop {
        let frame = {
            let mut q = lock.lock().unwrap();
            loop {
                if !enabled.load(Ordering::Acquire) {
                    q.frames.clear();
                    stream = None;
                    warned = false;
                    retry_at = None;
                }
                if let Some(frame) = q.frames.pop_front() {
                    break Some(frame);
                }
                if q.closed {
                    break None;
                }
                let (guard, _) = ready.wait_timeout(q, StdDuration::from_millis(100)).unwrap();
                q = guard;
            }
        };
        let Some(frame) = frame else { return };
        if !enabled.load(Ordering::Acquire) {
            continue;
        }

        if stream.is_none() {
            if retry_at.is_some_and(|t| Instant::now() < t) {
                continue;
            }
            match Simple::new(
                None,
                pulse::APP_NAME,
                Direction::Playback,
                Some(sink),
                "Ham Sound Relay local playback",
                &spec,
                None,
                Some(&attr),
            ) {
                Ok(s) => {
                    tracing::info!("local playback tee -> {sink}");
                    stream = Some(s);
                    warned = false;
                    retry_at = None;
                }
                Err(e) => {
                    if !warned {
                        tracing::warn!("could not open local playback stream on {sink}: {e:?}");
                        warned = true;
                    }
                    retry_at = Some(Instant::now() + TEE_RETRY);
                    continue;
                }
            }
        }

        if let Some(s) = stream.as_ref()
            && s.write(&frame).is_err()
        {
            tracing::warn!("local playback stream failed; retrying in 2 s");
            stream = None;
            let mut q = lock.lock().unwrap();
            q.frames.clear();
            retry_at = Some(Instant::now() + TEE_RETRY);
        }
    }
}

/// Capture thread: a private standard main loop records the monitor via `Stream::peek` (no
/// callbacks, no fixed fragment alignment assumptions), re-frames into 10 ms chunks, hands them
/// to the actor for phone delivery, and offers them to the local playback tee without waiting.
fn capture_loop(
    cap_tx: &mpsc::UnboundedSender<Event>,
    stop: &AtomicBool,
    tee_enabled: &AtomicBool,
    tee: Option<&TeeWriter>,
    channels: Channels,
) -> Result<()> {
    let mut mainloop = StdMainloop::new()
        .ok_or_else(|| anyhow!("could not allocate PulseAudio mainloop"))?;
    let mut context = Context::new(&mainloop, pulse::APP_NAME)
        .ok_or_else(|| anyhow!("could not create PulseAudio context"))?;
    context
        .connect(None, ContextFlagSet::NOAUTOSPAWN | ContextFlagSet::NOFAIL, None)
        .map_err(|e| anyhow!("cannot connect to audio server: {e:?}"))?;

    loop {
        match context.get_state() {
            ContextState::Ready => break,
            ContextState::Failed | ContextState::Terminated => {
                bail!("audio server connection failed while starting capture")
            }
            _ => {}
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            bail!("audio mainloop error");
        }
        std::thread::sleep(StdDuration::from_millis(1));
    }

    // Always capture stereo s16le; mono is downmixed below.
    let spec = Spec { format: Format::S16le, rate: SAMPLE_RATE, channels: 2 };
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        // Ask the server for 10 ms fragments (not relied upon: peek handles any size).
        fragsize: FRAME_BYTES as u32,
    };
    let monitor = format!("{}.monitor", pulse::NULL_SINK_NAME);
    let mut stream = Stream::new(&mut context, "Ham Sound Relay capture", &spec, None)
        .ok_or_else(|| anyhow!("could not create capture stream"))?;
    stream
        .connect_record(Some(&monitor), Some(&attr), StreamFlagSet::ADJUST_LATENCY)
        .map_err(|e| anyhow!("cannot open monitor stream {monitor}: {e:?}"))?;

    loop {
        match stream.get_state() {
            StreamState::Ready => break,
            StreamState::Failed | StreamState::Terminated => {
                bail!("capture stream failed to connect")
            }
            _ => {}
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            bail!("audio mainloop error");
        }
        std::thread::sleep(StdDuration::from_millis(1));
    }
    tracing::debug!("capture stream ready");

    let mut acc: Vec<u8> = Vec::with_capacity(FRAME_BYTES * 8);

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            bail!("audio mainloop error");
        }
        let state = stream.get_state();
        if matches!(state, StreamState::Failed | StreamState::Terminated) {
            bail!("capture stream stopped unexpectedly");
        }

        // Drain every available fragment; the server's fragment size is arbitrary.
        let mut got_data = false;
        loop {
            let peeked = match stream.peek() {
                Ok(PeekResult::Data(data)) => {
                    acc.extend_from_slice(data);
                    2
                }
                Ok(PeekResult::Hole(_)) => 1,
                Ok(PeekResult::Empty) => 0,
                Err(e) => bail!("capture peek failed: {e:?}"),
            };
            if peeked == 0 {
                break;
            }
            got_data = true;
            if let Err(e) = stream.discard() {
                bail!("capture discard failed: {e:?}");
            }
        }

        if !got_data && acc.len() < FRAME_BYTES {
            std::thread::sleep(StdDuration::from_millis(1));
            continue;
        }

        while acc.len() >= FRAME_BYTES {
            let frame: Vec<u8> = acc.drain(..FRAME_BYTES).collect();
            let out = match channels {
                Channels::Mono => downmix(&frame),
                Channels::Stereo => frame,
            };

            // Forward to phones first; local PC playback is best-effort and must
            // not hold up the websocket fan-out.
            let tee_frame = if tee_enabled.load(Ordering::Acquire) {
                tee.map(|t| (t, out.clone()))
            } else {
                None
            };
            if cap_tx.send(Event::Pcm(out)).is_err() {
                return Ok(());
            }
            if let Some((tee, frame)) = tee_frame {
                tee.push(frame);
            }
        }
    }
    Ok(())
}

fn channels_chunk_bytes(channels: Channels) -> usize {
    match channels {
        Channels::Mono => FRAME_BYTES_MONO,
        Channels::Stereo => FRAME_BYTES_STEREO,
    }
}

/// Average stereo s16le pairs into mono s16le.
pub fn downmix(stereo: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(stereo.len() / 2);
    for pair in stereo.chunks_exact(4) {
        let l = i16::from_le_bytes([pair[0], pair[1]]) as i32;
        let r = i16::from_le_bytes([pair[2], pair[3]]) as i32;
        let m = ((l + r) / 2) as i16;
        out.extend_from_slice(&m.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_averages_pairs() {
        let stereo: Vec<u8> = [1000i16, -1000, 0, 2000, i16::MAX, i16::MAX]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let mono = downmix(&stereo);
        let vals: Vec<i16> =
            mono.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(vals, vec![0, 1000, i16::MAX]);
        assert_eq!(mono.len(), 6);
    }

    #[test]
    fn chunk_sizes_match_10ms() {
        assert_eq!(crate::shared::FRAME_MS, 10);
        assert_eq!(CHUNK_FRAMES, 480);
        assert_eq!(FRAME_BYTES_STEREO, 1920);
        assert_eq!(FRAME_BYTES_MONO, 960);
    }
}
