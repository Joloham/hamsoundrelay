'use strict';

const $ = (id) => document.getElementById(id);
const WIRE_RATE = 48000;
const WIRE_CHUNK_FRAMES = 960; // 20 ms
const LS = { gain: 'ps.gainDb', target: 'ps.targetMs', muted: 'ps.muted' };

const state = {
  ctx: null,
  node: null,
  ws: null,
  started: false,
  channels: 1,
  streaming: false,
  lastIndex: -1,
  reconnectDelay: 500,
  reconnectTimer: null,
  stats: { bufferMs: 0, underruns: 0, playing: false },
  cfg: {
    gainDb: Number(localStorage.getItem(LS.gain) ?? 0),
    targetMs: Number(localStorage.getItem(LS.target) ?? 70),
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

function updateLatencyInfo() {
  if (!state.ctx) return;
  const base = state.ctx.baseLatency || 0;
  const out = state.ctx.outputLatency || 0;
  $('latencyText').textContent = `${Math.round((base + out) * 1000)} ms`;
}

function refreshLabels() {
  $('gain').value = state.cfg.gainDb;
  $('gainText').textContent = `+${state.cfg.gainDb} dB`;
  $('target').value = state.cfg.targetMs;
  $('targetText').textContent = `${state.cfg.targetMs} ms`;
  const b = $('mute');
  b.textContent = state.cfg.muted ? 'Muted' : 'Mute';
  b.classList.toggle('active', state.cfg.muted);
}

function gainLinear() {
  return Math.pow(10, state.cfg.gainDb / 20);
}

function pushConfig() {
  if (!state.node) return;
  state.node.port.postMessage({
    type: 'config',
    gain: gainLinear(),
    targetMs: state.cfg.targetMs,
    muted: state.cfg.muted,
  });
}

function onStats(m) {
  state.stats = m;
  const target = state.cfg.targetMs;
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
  if (m.underruns > 0 && m.playing) {
    // keep "Live" but no extra badge needed; buffer row shows jitter
  }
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
  if (!state.node || buf.byteLength < 8) return;
  const dv = new DataView(buf);
  const index = Number(dv.getBigUint64(0, true));
  const sampleCount = (buf.byteLength - 8) >> 1;
  if (sampleCount <= 0) return;

  // The server resets the sample index whenever the stream (re)starts or changes layout.
  if (state.lastIndex >= 0 && index !== state.lastIndex + WIRE_CHUNK_FRAMES) {
    state.node.port.postMessage({ type: 'flush' });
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
  state.node.port.postMessage({ type: 'pcm', data: f32, channels: ch }, [f32.buffer]);
}

function onControl(msg) {
  if (!msg || typeof msg !== 'object') return;
  if (msg.type === 'hello' || msg.type === 'stream') {
    state.channels = msg.channels === 'stereo' ? 2 : 1;
    state.streaming = !!msg.streaming;
    if (msg.type === 'stream') {
      // Layout may have changed and the index restarts; drop stale buffered audio.
      state.lastIndex = -1;
      if (state.node) state.node.port.postMessage({ type: 'flush' });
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
  try {
    let ctx;
    try {
      ctx = new AudioContext({ sampleRate: WIRE_RATE, latencyHint: 'interactive' });
    } catch (e) {
      ctx = new AudioContext({ latencyHint: 'interactive' });
    }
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
    state.ctx = ctx;
    state.node = node;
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
    $('startBtn').disabled = false;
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
    if (state.node) state.node.port.postMessage({ type: 'flush' });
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
    state.cfg.targetMs = Number(e.target.value);
    localStorage.setItem(LS.target, String(state.cfg.targetMs));
    $('targetText').textContent = `${state.cfg.targetMs} ms`;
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
