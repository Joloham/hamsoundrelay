'use strict';

const $ = (id) => document.getElementById(id);
const WIRE_RATE = 48000;
const WIRE_CHUNK_FRAMES = 480; // 10 ms
const TARGET_DEFAULT = 50;
const TARGET_MIN = 30;
const TARGET_MAX = 200;
const ADAPT_STEP_UP_MS = 20;
const ADAPT_STEP_DOWN_MS = 5;
const ADAPT_MAX_HEADROOM_MS = 60;
const ADAPT_RAISE_COOLDOWN_MS = 1000;
const ADAPT_HOLD_MS = 10000;
const ADAPT_DECAY_INTERVAL_MS = 5000;
const LS = { gain: 'ps.gainDb', target: 'ps.targetMs.v2', muted: 'ps.muted' };

function clampTarget(value) {
  const n = Number(value);
  if (!Number.isFinite(n)) return TARGET_DEFAULT;
  return Math.min(TARGET_MAX, Math.max(TARGET_MIN, Math.round(n / 10) * 10));
}

const savedTarget = localStorage.getItem(LS.target);
const initialTarget = savedTarget === null ? TARGET_DEFAULT : clampTarget(savedTarget);

const state = {
  ctx: null,
  // Uniform player facade: push(interleavedF32, channels), flush(), setConfig(...).
  // Backed by an AudioWorklet when available, else by a ScriptProcessorNode.
  player: null,
  ws: null,
  started: false,
  channels: 1,
  streaming: false,
  lastIndex: -1,
  reconnectDelay: 500,
  reconnectTimer: null,
  stats: { bufferMs: 0, underruns: 0, playing: false },
  // The slider sets the base target; playout may adapt upward from it.
  activeTargetMs: initialTarget,
  adapt: { underruns: null, lastUnderrunAt: 0, lastRaiseAt: -Infinity, lastDecayAt: 0 },
  cfg: {
    gainDb: Number(localStorage.getItem(LS.gain) ?? 0),
    targetMs: initialTarget,
    muted: localStorage.getItem(LS.muted) === '1',
  },
};

// ---------------------------------------------------------------- UI helpers

function setStatus(text, cls) {
  const el = $('status');
  el.textContent = text;
  el.className = 'pill' + (cls ? ' ' + cls : '');
}

function updateStreamInfo() {
  $('streamText').textContent = `${state.channels === 2 ? 'Stereo' : 'Mono'} · 48 kHz`;
}

// Browser-reported audio output plus the player's processing block. This is not
// end-to-end PC-to-phone latency: PC capture, network, and hardware buffering
// are excluded.
function updateLatencyInfo() {
  if (!state.ctx) return;
  const base = state.ctx.baseLatency || 0;
  const out = state.ctx.outputLatency || 0;
  const block = (state.player && state.player.blockLatencyMs) || 0;
  $('latencyText').textContent = `${Math.round((base + out) * 1000 + block)} ms`;
}

function updateTargetLabel() {
  const base = state.cfg.targetMs;
  const active = state.activeTargetMs;
  $('targetText').textContent = active === base ? `${base} ms` : `${base} ms (using ${active} ms)`;
}

function refreshLabels() {
  $('gain').value = state.cfg.gainDb;
  $('gainText').textContent = `+${state.cfg.gainDb} dB`;
  $('target').value = state.cfg.targetMs;
  updateTargetLabel();
  const b = $('mute');
  b.textContent = state.cfg.muted ? 'Muted' : 'Mute';
  b.classList.toggle('active', state.cfg.muted);
  b.setAttribute('aria-pressed', state.cfg.muted ? 'true' : 'false');
}

function gainLinear() {
  return Math.pow(10, state.cfg.gainDb / 20);
}

function pushConfig() {
  if (!state.player) return;
  state.player.setConfig({
    gain: gainLinear(),
    targetMs: state.activeTargetMs,
    muted: state.cfg.muted,
  });
}

function resetAdaptation() {
  const now = performance.now();
  state.activeTargetMs = state.cfg.targetMs;
  state.adapt = { underruns: null, lastUnderrunAt: now, lastRaiseAt: -Infinity, lastDecayAt: now };
  updateTargetLabel();
}

function setActiveTarget(targetMs) {
  state.activeTargetMs = targetMs;
  updateTargetLabel();
  pushConfig();
}

function adaptOnStats(m, now) {
  const a = state.adapt;
  const previous = a.underruns;
  a.underruns = m.underruns;
  if (previous !== null && m.underruns > previous) {
    a.lastUnderrunAt = now;
    a.lastDecayAt = now;
    const limit = Math.min(TARGET_MAX, state.cfg.targetMs + ADAPT_MAX_HEADROOM_MS);
    if (state.activeTargetMs < limit && now - a.lastRaiseAt >= ADAPT_RAISE_COOLDOWN_MS) {
      setActiveTarget(Math.min(limit, state.activeTargetMs + ADAPT_STEP_UP_MS));
      a.lastRaiseAt = now;
    }
  }
  if (
    state.activeTargetMs > state.cfg.targetMs &&
    m.playing &&
    state.streaming &&
    now - a.lastUnderrunAt >= ADAPT_HOLD_MS &&
    now - a.lastDecayAt >= ADAPT_DECAY_INTERVAL_MS
  ) {
    setActiveTarget(Math.max(state.cfg.targetMs, state.activeTargetMs - ADAPT_STEP_DOWN_MS));
    a.lastDecayAt = now;
  }
}

function flushPlayer() {
  if (state.player) state.player.flush();
}

function onStats(m) {
  state.stats = m;
  adaptOnStats(m, performance.now());
  const target = state.activeTargetMs;
  const span = Math.max(1, target * 2);
  const pct = Math.min(100, Math.max(0, (m.bufferMs / span) * 100));
  $('fill').style.width = pct + '%';
  $('bufferText').textContent = `${Math.round(m.bufferMs)} ms`;
  if (!state.streaming) {
    setStatus('Waiting for PC…', '');
  } else if (!m.playing) {
    setStatus('Buffering…', 'warn');
  } else {
    setStatus('Live', 'live');
  }
}

// ---------------------------------------------------------------- audio players

// AudioWorklet-backed player (best latency; only available in secure contexts, i.e. https://
// or localhost). The DSP lives in /worklet.js.
function makeWorkletPlayer(ctx, node) {
  return {
    kind: 'worklet',
    blockLatencyMs: 128 / ctx.sampleRate * 1000,
    push(data, ch) {
      node.port.postMessage({ type: 'pcm', data, channels: ch }, [data.buffer]);
    },
    flush() {
      node.port.postMessage({ type: 'flush' });
    },
    setConfig(cfg) {
      node.port.postMessage({ type: 'config', gain: cfg.gain, targetMs: cfg.targetMs, muted: cfg.muted });
    },
  };
}

// ScriptProcessorNode-backed player, used when AudioWorklet is unavailable.
// Browsers only expose `AudioContext.audioWorklet` in secure contexts (HTTPS or localhost), and
// this app is normally opened as http://<lan-ip>:8765/ on the phone, so the fallback is the
// common path there. It implements the same ring buffer / prebuffer / soft-limiter logic as
// worklet.js, on the main thread, with a larger block (1024 frames ≈ 21 ms at 48 kHz).
class ScriptPlayer {
  constructor(ctx, bufferSize) {
    this.kind = 'script';
    this.ctx = ctx;
    this.rate = ctx.sampleRate;
    this.bufferSize = bufferSize;
    this.blockLatencyMs = (bufferSize / this.rate) * 1000;
    this.cap = 4 * this.rate;
    this.L = new Float32Array(this.cap);
    this.R = new Float32Array(this.cap);
    this.w = 0; // absolute frame indices (not modulo)
    this.r = 0;
    this.playing = false;
    this.gain = 1;
    this.targetMs = TARGET_DEFAULT;
    this.muted = false;
    this.underruns = 0;
    this.trimBlocks = 0;
    this.lastReport = 0;
    this.lastReportedPlaying = false;

    this.node = ctx.createScriptProcessor(bufferSize, 0, 2);
    this.node.onaudioprocess = (ev) => this.process(ev);
    this.node.connect(ctx.destination);
  }

  targetSamples() {
    return Math.round((this.rate * this.targetMs) / 1000);
  }

  setConfig(cfg) {
    if (typeof cfg.gain === 'number') this.gain = cfg.gain;
    if (typeof cfg.targetMs === 'number') this.targetMs = cfg.targetMs;
    if (typeof cfg.muted === 'boolean') this.muted = cfg.muted;
  }

  flush() {
    this.w = this.r = 0;
    this.playing = false;
    this.trimBlocks = 0;
  }

  push(data, ch) {
    const n = Math.floor(data.length / ch);
    if (n <= 0) return;
    if (this.w - this.r + n > this.cap) {
      // Overrun: drop the oldest frames.
      this.r = this.w + n - this.cap;
    }
    const cap = this.cap;
    const L = this.L;
    const R = this.R;
    if (ch === 2) {
      for (let i = 0; i < n; i++) {
        const idx = (this.w + i) % cap;
        L[idx] = data[i * 2];
        R[idx] = data[i * 2 + 1];
      }
    } else {
      for (let i = 0; i < n; i++) {
        const idx = (this.w + i) % cap;
        const v = data[i];
        L[idx] = v;
        R[idx] = v;
      }
    }
    this.w += n;
  }

  soft(x) {
    const a = Math.abs(x);
    if (a <= 0.85) return x;
    const s = x < 0 ? -1 : 1;
    return s * (0.85 + 0.15 * Math.tanh((a - 0.85) / 0.15));
  }

  report(force) {
    const now = performance.now();
    if (!force && now - this.lastReport < 50) return;
    this.lastReport = now;
    // Reports happen at the end of a block, after consuming `bufferSize` frames. Add the block
    // back so the meter shows the buffer level at the start of the block (what the listener
    // actually has queued) instead of the trough.
    const extra = this.playing ? this.bufferSize : 0;
    onStats({
      bufferMs: ((this.w - this.r + extra) / this.rate) * 1000,
      underruns: this.underruns,
      playing: this.playing,
    });
  }

  process(ev) {
    const out = ev.outputBuffer;
    const L = out.getChannelData(0);
    const R = out.numberOfChannels > 1 ? out.getChannelData(1) : L;
    const frames = L.length;
    const target = this.targetSamples();

    if (!this.playing) {
      if (this.w - this.r >= target) {
        this.playing = true;
        this.report(true);
      } else {
        L.fill(0);
        if (R !== L) R.fill(0);
        this.report(false);
        return;
      }
    }

    // Gentle drift correction: when the buffer runs well above target, consume a few extra
    // frames per block for a while (≈0.8 % faster) instead of dropping a whole chunk.
    const trimPerBlock = Math.max(1, Math.round(frames / 128));
    if (this.w - this.r > target + this.rate * 0.05 && this.trimBlocks <= 0) {
      this.trimBlocks = Math.max(1, Math.round((2000 * 128) / frames));
    }

    let under = false;
    const cap = this.cap;
    const gain = this.gain;
    const muted = this.muted;
    const useGain = !muted && gain !== 1;
    let i = 0;
    for (; i < frames; i++) {
      if (this.r >= this.w) {
        under = true;
        break;
      }
      const idx = this.r % cap;
      let l = this.L[idx];
      let r = this.R[idx];
      this.r++;
      if (muted) {
        l = 0;
        r = 0;
      } else if (useGain) {
        l = this.soft(l * gain);
        r = this.soft(r * gain);
      }
      L[i] = l;
      R[i] = r;
    }
    if (under) {
      for (; i < frames; i++) {
        L[i] = 0;
        if (R !== L) R[i] = 0;
      }
      this.playing = false;
      this.underruns++;
      this.trimBlocks = 0;
      this.lastReportedPlaying = false;
      this.report(true);
      return;
    }

    if (this.trimBlocks > 0) {
      this.r = Math.min(this.w, this.r + trimPerBlock);
      this.trimBlocks--;
    }
    if (this.playing !== this.lastReportedPlaying) {
      this.lastReportedPlaying = this.playing;
      this.report(true);
    } else {
      this.report(false);
    }
  }
}

function createScriptPlayer(ctx) {
  if (typeof ctx.createScriptProcessor !== 'function') {
    throw new Error(
      'this browser exposes neither AudioWorklet nor ScriptProcessor on an insecure (http://) page'
    );
  }
  // 1024 frames ≈ 21 ms at 48 kHz. Smaller blocks wake the main thread more
  // often and can glitch on slow phones, but cut playout scheduling delay in half.
  const size = 1024;
  const player = new ScriptPlayer(ctx, size);
  return player;
}

// ---------------------------------------------------------------- audio pipeline

function resampleInterleaved(f32, ch, ratio) {
  const inFrames = Math.floor(f32.length / ch);
  if (inFrames < 1) return new Float32Array(0);
  const outFrames = Math.max(1, Math.floor(inFrames * ratio));
  const out = new Float32Array(outFrames * ch);
  for (let i = 0; i < outFrames; i++) {
    const pos = i / ratio;
    const i0 = Math.min(Math.floor(pos), inFrames - 1);
    const i1 = Math.min(i0 + 1, inFrames - 1);
    const t = pos - i0;
    for (let c = 0; c < ch; c++) {
      out[i * ch + c] = f32[i0 * ch + c] * (1 - t) + f32[i1 * ch + c] * t;
    }
  }
  return out;
}

function onAudio(buf) {
  if (!state.player || buf.byteLength < 8) return;
  const dv = new DataView(buf);
  const index = Number(dv.getBigUint64(0, true));
  const sampleCount = (buf.byteLength - 8) >> 1;
  if (sampleCount <= 0) return;

  // The server resets the sample index whenever the stream (re)starts or changes layout.
  if (state.lastIndex >= 0 && index !== state.lastIndex + WIRE_CHUNK_FRAMES) {
    flushPlayer();
  }
  state.lastIndex = index;

  let f32;
  if ((buf.byteOffset + 8) % 2 === 0) {
    const i16 = new Int16Array(buf, 8, sampleCount);
    f32 = new Float32Array(sampleCount);
    for (let i = 0; i < sampleCount; i++) f32[i] = i16[i] / 32768;
  } else {
    f32 = new Float32Array(sampleCount);
    for (let i = 0; i < sampleCount; i++) f32[i] = dv.getInt16(8 + i * 2, true) / 32768;
  }

  const ch = state.channels;
  if (state.ctx.sampleRate !== WIRE_RATE) {
    f32 = resampleInterleaved(f32, ch, state.ctx.sampleRate / WIRE_RATE);
  }
  if (f32.length === 0) return;
  state.player.push(f32, ch);
}

function onControl(msg) {
  if (!msg || typeof msg !== 'object') return;
  if (msg.type === 'hello' || msg.type === 'stream') {
    state.channels = msg.channels === 'stereo' ? 2 : 1;
    state.streaming = !!msg.streaming;
    if (msg.type === 'stream') {
      // Layout may have changed and the index restarts; drop stale buffered audio
      // and give the new stream a fresh start at the base target.
      state.lastIndex = -1;
      flushPlayer();
      resetAdaptation();
      pushConfig();
    }
    updateStreamInfo();
    if (state.streaming) {
      setStatus('Buffering…', 'warn');
    } else {
      setStatus('Waiting for PC…', '');
    }
  }
}

async function start() {
  if (state.started) return;
  state.started = true;
  $('startBtn').disabled = true;
  $('startBtn').textContent = 'Starting…';
  try {
    let ctx;
    try {
      ctx = new AudioContext({ sampleRate: WIRE_RATE, latencyHint: 'interactive' });
    } catch (e) {
      ctx = new AudioContext({ latencyHint: 'interactive' });
    }
    state.ctx = ctx;

    // AudioWorklet is only exposed in secure contexts (https:// or localhost). The phone page
    // is normally served over plain http://<lan-ip>, where `ctx.audioWorklet` is undefined, so
    // fall back to a ScriptProcessorNode player.
    let player = null;
    if (ctx.audioWorklet && typeof AudioWorkletNode !== 'undefined') {
      try {
        await ctx.audioWorklet.addModule('/worklet.js');
        const node = new AudioWorkletNode(ctx, 'pcm-player', {
          numberOfInputs: 0,
          numberOfOutputs: 1,
          outputChannelCount: [2],
        });
        node.connect(ctx.destination);
        node.port.onmessage = (ev) => {
          if (ev.data && ev.data.type === 'stats') onStats(ev.data);
        };
        player = makeWorkletPlayer(ctx, node);
      } catch (err) {
        console.warn('AudioWorklet failed, falling back to ScriptProcessor:', err);
        player = null;
      }
    }
    if (!player) {
      player = createScriptPlayer(ctx);
    }

    state.player = player;
    resetAdaptation();
    await ctx.resume();
    pushConfig();

    $('start').hidden = true;
    $('app').hidden = false;
    updateStreamInfo();
    refreshLabels();
    updateLatencyInfo();
    setInterval(updateLatencyInfo, 2000);

    connectWS();
    setInterval(sendStatus, 1000);
  } catch (err) {
    console.error(err);
    state.started = false;
    state.player = null;
    $('startBtn').disabled = false;
    $('startBtn').textContent = 'Tap to start audio';
    alert('Could not start audio: ' + (err && err.message ? err.message : err));
  }
}

// ---------------------------------------------------------------- websocket

function connectWS() {
  clearTimeout(state.reconnectTimer);
  const proto = location.protocol === 'https:' ? 'wss://' : 'ws://';
  let ws;
  try {
    ws = new WebSocket(proto + location.host + '/ws');
  } catch (e) {
    scheduleReconnect();
    return;
  }
  ws.binaryType = 'arraybuffer';
  state.ws = ws;

  ws.onopen = () => {
    state.reconnectDelay = 500;
    setStatus(state.streaming ? 'Buffering…' : 'Waiting for PC…', state.streaming ? 'warn' : '');
  };
  ws.onmessage = (ev) => {
    if (typeof ev.data === 'string') {
      try {
        onControl(JSON.parse(ev.data));
      } catch (e) {
        console.warn('bad control message', e);
      }
    } else {
      onAudio(ev.data);
    }
  };
  ws.onclose = () => {
    if (state.ws !== ws) return;
    state.ws = null;
    state.streaming = false;
    state.lastIndex = -1;
    flushPlayer();
    setStatus('Reconnecting…', 'bad');
    scheduleReconnect();
  };
  ws.onerror = () => {
    try {
      ws.close();
    } catch (e) {}
  };
}

function scheduleReconnect() {
  clearTimeout(state.reconnectTimer);
  state.reconnectTimer = setTimeout(connectWS, state.reconnectDelay);
  state.reconnectDelay = Math.min(state.reconnectDelay * 2, 5000);
}

function sendStatus() {
  const ws = state.ws;
  if (!ws || ws.readyState !== 1) return;
  try {
    ws.send(
      JSON.stringify({
        type: 'status',
        bufferMs: Math.round(state.stats.bufferMs || 0),
        underruns: state.stats.underruns || 0,
      })
    );
  } catch (e) {}
}

// ---------------------------------------------------------------- controls

function initControls() {
  refreshLabels();

  $('startBtn').addEventListener('click', start);

  $('gain').addEventListener('input', (e) => {
    state.cfg.gainDb = Number(e.target.value);
    localStorage.setItem(LS.gain, String(state.cfg.gainDb));
    $('gainText').textContent = `+${state.cfg.gainDb} dB`;
    pushConfig();
  });

  $('target').addEventListener('input', (e) => {
    state.cfg.targetMs = clampTarget(e.target.value);
    localStorage.setItem(LS.target, String(state.cfg.targetMs));
    resetAdaptation();
    pushConfig();
  });

  $('mute').addEventListener('click', () => {
    state.cfg.muted = !state.cfg.muted;
    localStorage.setItem(LS.muted, state.cfg.muted ? '1' : '0');
    refreshLabels();
    pushConfig();
  });
}

initControls();
