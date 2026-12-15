// @ts-nocheck -- AudioWorklet globals (AudioWorkletProcessor, sampleRate,
// registerProcessor) are not part of lib.dom for tsc; this file is loaded
// by audioCtx.audioWorklet.addModule, not imported as an ES module.
        class Pcm16Downsampler extends AudioWorkletProcessor {
          constructor() { super(); this._buf = []; }
          process(inputs) {
            const inp = inputs[0]?.[0];
            if (!inp) return true;
            const ratio = sampleRate / 16000;
            for (let i = 0; i < inp.length; i += ratio) {
              const s = Math.max(-1, Math.min(1, inp[Math.floor(i)] || 0));
              this._buf.push(s < 0 ? s * 0x8000 : s * 0x7fff);
            }
            if (this._buf.length >= 1600) {
              const pcm = new Int16Array(this._buf.splice(0, 1600));
              this.port.postMessage(pcm.buffer, [pcm.buffer]);
            }
            return true;
          }
        }
        registerProcessor("pcm16-downsampler", Pcm16Downsampler);
