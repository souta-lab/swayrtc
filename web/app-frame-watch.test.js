// Tests for the viewer frame-progress watchdog and the WebCodecs frame
// lifecycle (audit A-1/A-2). app.js is a browser IIFE, so it is evaluated
// with stubbed DOM/WebRTC globals; the watchdog decision function and the
// transform arm path are driven through the window.__swayrtcFrameWatch
// test hook. Run with: bun test web/app-frame-watch.test.js
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

const source = readFileSync(new URL("./app.js", import.meta.url), "utf8");

class El {
  constructor(tag = "div") {
    this.tagName = tag;
    this.textContent = "";
    this.className = "";
    this.dataset = {};
    this.style = { setProperty() {} };
    this.children = [];
    this.parentElement = null;
    this.checked = false;
    this.paused = false;
    this.readyState = 4;
    this.videoWidth = 1920;
    this.videoHeight = 1080;
    this.width = 0;
    this.height = 0;
    this.error = null;
    this._ctx = { drawImage() {} };
  }
  addEventListener() {}
  removeEventListener() {}
  setAttribute() {}
  getAttribute() { return null; }
  focus() {}
  appendChild(child) { this.children.push(child); return child; }
  remove() {}
  play() { return Promise.resolve(); }
  getContext() { return this._ctx; }
  getBoundingClientRect() { return { left: 0, top: 0, width: 100, height: 100 }; }
  querySelectorAll() { return []; }
  get classList() {
    return { toggle() {}, add() {}, remove() {}, contains: () => false };
  }
}

class MockWebSocket {
  static OPEN = 1;
  constructor() { this.readyState = 0; }
  send() {}
  close() { this.readyState = 3; }
}

class MockWorker {
  static instances = [];
  constructor() { MockWorker.instances.push(this); this.messages = []; }
  postMessage(msg) { this.messages.push(msg); }
  terminate() {}
}

class MockMessageChannel {
  constructor() {
    this.port1 = { onmessage: null, close() {} };
    this.port2 = { marker: "port2" };
  }
}

class MockTransform {
  constructor(worker, options) { this.worker = worker; this.options = options; }
}

function loadApp() {
  MockWorker.instances = [];
  const byId = new Map();
  const created = [];
  const stage = new El("div");
  const documentStub = {
    hidden: false,
    visibilityState: "visible",
    documentElement: new El("html"),
    body: new El("body"),
    getElementById(id) {
      if (!byId.has(id)) {
        const el = new El("div");
        el.parentElement = stage;
        byId.set(id, el);
      }
      return byId.get(id);
    },
    createElement(tag) { const el = new El(tag); created.push(el); return el; },
    querySelectorAll() { return []; },
    addEventListener() {},
  };
  const windowStub = {
    addEventListener() {},
    matchMedia: () => ({ matches: false }),
    innerWidth: 1920,
    innerHeight: 1080,
  };
  const storage = {
    _m: new Map(),
    getItem(k) { return this._m.has(k) ? this._m.get(k) : null; },
    setItem(k, v) { this._m.set(k, String(v)); },
    removeItem(k) { this._m.delete(k); },
  };
  const fetchStub = () => Promise.resolve({
    ok: true,
    status: 200,
    json: async () => ({ iceServers: [{ urls: ["stun:stun.example"] }], turn: false, ttl: 3600 }),
  });
  const fn = new Function(
    "document", "window", "sessionStorage", "WebSocket", "fetch", "location",
    "navigator", "Worker", "MessageChannel", "RTCRtpScriptTransform",
    "requestAnimationFrame", "setInterval", "clearInterval", "setTimeout", "clearTimeout",
    source
  );
  fn(
    documentStub, windowStub, storage, MockWebSocket, fetchStub,
    { href: "http://localhost/", protocol: "http:" },
    {}, MockWorker, MockMessageChannel, MockTransform,
    () => 0, () => 0, () => {}, () => 0, () => {}
  );
  return { hook: windowStub.__swayrtcFrameWatch, windowStub, documentStub, created };
}

const NOW = 1_000_000;
function connectedPc() {
  return { iceConnectionState: "connected", connectionState: "connected" };
}

// Baseline: connected 60 s ago, every signal fresh at `at`.
function prime(hook, { renderMode = "element", at = NOW - 1000, wc = null } = {}) {
  hook.poke({
    pc: connectedPc(),
    connectedAt: NOW - 60000,
    renderMode,
    wc,
    frameWatch: {
      decoded: 100, decodedAt: at,
      packets: 500, packetsAt: at,
      presentedAt: at,
      recoveries: 0, lastRecoveryAt: 0, gaveUp: false,
    },
  });
}

describe("frameStallState", () => {
  test("no peer / not connected -> no stall", () => {
    const { hook } = loadApp();
    expect(hook.state(NOW)).toBeNull();
    prime(hook);
    hook.poke({ pc: { iceConnectionState: "checking" } });
    expect(hook.state(NOW)).toBeNull();
  });

  test("grace period after connect suppresses detection", () => {
    const { hook } = loadApp();
    prime(hook, { at: NOW - 30000 });
    hook.poke({ connectedAt: NOW - 2000 });
    expect(hook.state(NOW)).toBeNull();
  });

  test("element mode: frames frozen while packets flow -> stall", () => {
    const { hook } = loadApp();
    prime(hook, { at: NOW - 10000 });
    hook.poke({ frameWatch: { packetsAt: NOW - 500 } });
    const stall = hook.state(NOW);
    expect(stall).not.toBeNull();
    expect(stall.signal).toBe("element-frames");
    expect(stall.packetsFlowing).toBe(true);
  });

  test("element mode: fresh presentation progress -> no stall", () => {
    const { hook } = loadApp();
    prime(hook, { at: NOW - 10000 });
    hook.poke({ frameWatch: { presentedAt: NOW - 500, packetsAt: NOW - 500 } });
    expect(hook.state(NOW)).toBeNull();
  });

  test("quiet flow: 10 s of nothing is not yet a stall, 20 s is", () => {
    const { hook } = loadApp();
    prime(hook, { at: NOW - 10000 });
    expect(hook.state(NOW)).toBeNull();
    prime(hook, { at: NOW - 20000 });
    const stall = hook.state(NOW);
    expect(stall).not.toBeNull();
    expect(stall.packetsFlowing).toBe(false);
  });

  test("webcodecs mode: element stats advancing do not mask a frozen canvas", () => {
    const { hook } = loadApp();
    const wc = { drawn: 5, drawnAt: NOW - 10000, dead: false };
    prime(hook, { renderMode: "webcodecs", at: NOW - 500, wc });
    const stall = hook.state(NOW);
    expect(stall).not.toBeNull();
    expect(stall.signal).toBe("webcodecs-drawn");
  });

  test("webcodecs mode: dead worker is an immediate stall after grace", () => {
    const { hook } = loadApp();
    const wc = { drawn: 5, drawnAt: NOW - 500, dead: true };
    prime(hook, { renderMode: "webcodecs", at: NOW - 500, wc });
    const stall = hook.state(NOW);
    expect(stall).not.toBeNull();
    expect(stall.signal).toBe("webcodecs-dead");
  });

  test("hidden tab -> no stall (background pause owns that path)", () => {
    const { hook, documentStub } = loadApp();
    prime(hook, { at: NOW - 30000 });
    documentStub.hidden = true;
    expect(hook.state(NOW)).toBeNull();
  });

  test("gaveUp latches off further detection", () => {
    const { hook } = loadApp();
    prime(hook, { at: NOW - 30000 });
    hook.poke({ frameWatch: { gaveUp: true } });
    expect(hook.state(NOW)).toBeNull();
  });
});

describe("WebCodecs frame lifecycle (A-2)", () => {
  function arm(hook) {
    const receiver = { track: { kind: "video" }, transform: null };
    const pc = { getReceivers: () => [receiver] };
    hook.arm(pc);
    const wc = hook.wc();
    expect(wc).not.toBeNull();
    return { wc, receiver, worker: MockWorker.instances[MockWorker.instances.length - 1] };
  }
  function makeFrame() {
    return {
      displayWidth: 640, displayHeight: 360, closes: 0,
      close() { this.closes += 1; },
    };
  }

  test("frame arriving before the canvas exists is closed, not leaked", () => {
    const { hook } = loadApp();
    const { wc } = arm(hook);
    const frame = makeFrame();
    wc.channel.port1.onmessage({ data: { type: "frame", frame } });
    expect(frame.closes).toBe(1);
    expect(wc.drawn).toBe(0);
  });

  test("painted frame is closed exactly once and counted", () => {
    const { hook } = loadApp();
    const { wc } = arm(hook);
    hook.attachCanvas();
    const frame = makeFrame();
    wc.channel.port1.onmessage({ data: { type: "frame", frame } });
    expect(frame.closes).toBe(1);
    expect(wc.drawn).toBe(1);
    expect(wc.drawnAt).toBeGreaterThan(0);
  });

  test("a throwing drawImage still closes the frame", () => {
    const { hook, created } = loadApp();
    const { wc } = arm(hook);
    hook.attachCanvas();
    const canvas = created[created.length - 1];
    canvas._ctx.drawImage = () => { throw new Error("paint boom"); };
    const frame = makeFrame();
    wc.channel.port1.onmessage({ data: { type: "frame", frame } });
    expect(frame.closes).toBe(1);
    expect(wc.drawn).toBe(0);
  });

  test("worker.onerror marks the transform dead for the watchdog", () => {
    const { hook } = loadApp();
    const { wc, worker } = arm(hook);
    expect(wc.dead).toBe(false);
    worker.onerror({ message: "boom" });
    expect(wc.dead).toBe(true);
  });

  test("worker 'ended' message marks the transform dead", () => {
    const { hook } = loadApp();
    const { wc } = arm(hook);
    wc.channel.port1.onmessage({ data: { type: "ended", reason: "error" } });
    expect(wc.dead).toBe(true);
  });
});
