// AudioWorklet that plays incoming PCM (interleaved Float32, already resampled to the context rate)
// from a ring buffer with a target prebuffer, gentle drift trim, gain and a soft limiter.

class PcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    // 4 seconds of headroom so a stalled main thread never overflows the ring.
    this.cap = 4 * sampleRate;
    this.L = new Float32Array(this.cap);
    this.R = new Float32Array(this.cap);
    this.w = 0; // absolute frame indices (not modulo)
    this.r = 0;
    this.playing = false;
    this.gain = 1;
    this.targetMs = 70;
    this.muted = false;
    this.underruns = 0;
    this.trim = 0; // remaining single-frame trims for gentle drift correction
    this.reportCountdown = 0;
    this.lastReportedPlaying = false;

    this.port.onmessage = (ev) => {
      const m = ev.data;
      switch (m.type) {
        case 'pcm':
          this.push(m.data, m.channels);
          break;
        case 'flush':
          this.w = this.r = 0;
          this.playing = false;
          this.trim = 0;
          break;
        case 'config':
          if (typeof m.gain === 'number') this.gain = m.gain;
          if (typeof m.targetMs === 'number') this.targetMs = m.targetMs;
          if (typeof m.muted === 'boolean') this.muted = m.muted;
          break;
        case 'channels':
          // Channel count arrives with every pcm message; nothing to do here.
          break;
      }
    };
  }

  targetSamples() {
    return Math.round((sampleRate * this.targetMs) / 1000);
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
    if (!force && --this.reportCountdown > 0) return;
    this.reportCountdown = 20; // ~20 blocks ≈ 50 ms at 48 kHz / 128
    const bufferMs = ((this.w - this.r) / sampleRate) * 1000;
    this.port.postMessage({
      type: 'stats',
      bufferMs,
      underruns: this.underruns,
      playing: this.playing,
    });
  }

  process(inputs, outputs) {
    const out = outputs[0];
    const L = out[0];
    const R = out[1] || out[0];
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
        return true;
      }
    }

    // Gentle drift correction: when the buffer runs well above target, consume one extra frame
    // every block for a while (≈0.8 % faster) instead of dropping a whole chunk.
    if (this.w - this.r > target + sampleRate * 0.05 && this.trim <= 0) {
      this.trim = 2000;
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
      this.trim = 0;
      this.report(true);
      return true;
    }

    if (this.trim > 0 && this.r < this.w) {
      this.r++;
      this.trim--;
    }
    if (this.playing !== this.lastReportedPlaying) {
      this.lastReportedPlaying = this.playing;
      this.report(true);
    } else {
      this.report(false);
    }
    return true;
  }
}

registerProcessor('pcm-player', PcmPlayer);
