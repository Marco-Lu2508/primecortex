// Stand-in for the Gemini Live server: a minimal WebSocket server that
// records what the app sends and lets the test issue tool calls.
import { createHash } from "node:crypto";
import { createServer } from "node:http";

export class FakeGemini {
  constructor() {
    this.frames = [];
    this.texts = [];
    this.setup = null;
    this.waiting = new Map();
    this.server = createServer();
    this.server.on("upgrade", (req, socket) => this.#accept(req, socket));
  }
  listen() {
    return new Promise((ok) => this.server.listen(0, "127.0.0.1", () => ok(this.server.address().port)));
  }
  #accept(req, socket) {
    const key = createHash("sha1").update(req.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${key}\r\n\r\n`);
    this.socket = socket;
    let buf = Buffer.alloc(0), message = [];
    socket.on("error", () => {});
    socket.on("data", (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      for (;;) {
        if (buf.length < 2) return;
        const fin = buf[0] & 0x80, op = buf[0] & 15;
        let len = buf[1] & 127, at = 2;
        if (len === 126) { if (buf.length < 4) return; len = buf.readUInt16BE(2); at = 4; }
        else if (len === 127) { if (buf.length < 10) return; len = Number(buf.readBigUInt64BE(2)); at = 10; }
        if (buf.length < at + 4 + len) return;
        const mask = buf.subarray(at, at + 4);
        const data = Buffer.from(buf.subarray(at + 4, at + 4 + len));
        for (let i = 0; i < len; i++) data[i] ^= mask[i & 3];
        buf = buf.subarray(at + 4 + len);
        if (op === 8) { socket.end(); return; }
        if (op > 2) continue;
        message.push(data);
        if (fin) { this.#message(JSON.parse(Buffer.concat(message).toString())); message = []; }
      }
    });
  }
  #message(m) {
    if (m.setup) { this.setup = m.setup; this.send({ setupComplete: {} }); }
    if (m.realtimeInput?.video) this.frames.push({ at: Date.now(), jpeg: Buffer.from(m.realtimeInput.video.data, "base64") });
    for (const turn of m.clientContent?.turns || []) this.texts.push(turn.parts.map((p) => p.text).join(""));
    for (const r of m.toolResponse?.functionResponses || []) this.waiting.get(r.id)?.(r.response);
  }
  send(obj) {
    const data = Buffer.from(JSON.stringify(obj));
    const head = data.length < 126 ? Buffer.from([0x81, data.length]) : Buffer.from([0x81, 126, data.length >> 8, data.length & 255]);
    this.socket.write(Buffer.concat([head, data]));
  }
  /** Call a tool; resolves with the app's answer and the time it took. */
  call(name, args, timeoutMs = 15000) {
    const id = `call-${Math.random().toString(36).slice(2)}`;
    const start = Date.now();
    return new Promise((ok, bad) => {
      const timer = setTimeout(() => bad(new Error(`${name}: no answer`)), timeoutMs);
      this.waiting.set(id, (response) => { clearTimeout(timer); ok({ response, ms: Date.now() - start }); });
      this.send({ toolCall: { functionCalls: [{ id, name, args }] } });
    });
  }
}
