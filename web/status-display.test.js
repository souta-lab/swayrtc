// Tests for the status display: connection-state transition log and the
// estimated-latency readout. app.js is a browser IIFE, so it is evaluated
// with stubbed DOM/WebRTC globals; the status surface is driven through
// the window.__swayrtcStatus test hook.
// Run with: bun test web/status-display.test.js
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
  return { hook: windowStub.__swayrtcStatus, windowStub, documentStub, created };
}

describe("status transitions", () => {
  test("boot records the initial Connecting transition", () => {
    const { hook } = loadApp();
    const log = hook.log();
    expect(log.length).toBeGreaterThanOrEqual(1);
    expect(log[0].from).toBeNull();
    expect(log[0].to).toBe("Connecting");
  });

  test("rail rows for the new readouts exist in index.html", () => {
    const html = readFileSync(new URL("./index.html", import.meta.url), "utf8");
    expect(html).toContain('id="est-latency"');
    expect(html).toContain('id="state-changed"');
  });
});

describe("estimateLatencyMs via hook", () => {
  test("rtt/2 + jitter buffer", () => {
    const { hook } = loadApp();
    expect(hook.estimateFrom(80, 12)).toBe(52);
  });
  test("partial inputs degrade, empty inputs give null", () => {
    const { hook } = loadApp();
    expect(hook.estimateFrom(80, null)).toBe(40);
    expect(hook.estimateFrom(null, 12)).toBe(12);
    expect(hook.estimateFrom(null, null)).toBeNull();
    expect(hook.estimate()).toBeNull();
  });
});
