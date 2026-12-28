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
    this._attrs = new Map();
    this._ctx = { drawImage() {} };
  }
  addEventListener() {}
  removeEventListener() {}
  setAttribute(k, v) { this._attrs.set(k, String(v)); }
  getAttribute(k) { return this._attrs.has(k) ? this._attrs.get(k) : null; }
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
    expect(html).toContain('id="latency-graph"');
    expect(html).toContain('id="latency-spark"');
    expect(html).toContain('id="latency-line"');
    expect(html).toContain('id="latency-range"');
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

describe("latency history graph", () => {
  test("records recent N samples, ignores invalid inputs, and caps at historyMax", () => {
    const { hook } = loadApp();
    expect(hook.latencyHistory()).toEqual([]);

    hook.pushLatency(null);
    hook.pushLatency(undefined);
    hook.pushLatency(NaN);
    hook.pushLatency(Infinity);
    hook.pushLatency(-5);
    expect(hook.latencyHistory()).toEqual([]);

    const cap = hook.historyMax;
    expect(cap).toBeGreaterThanOrEqual(20);
    for (let i = 1; i <= cap + 10; i++) {
      hook.pushLatency(i);
    }
    const hist = hook.latencyHistory();
    expect(hist.length).toBe(cap);
    expect(hist[0]).toBe(11);
    expect(hist[hist.length - 1]).toBe(cap + 10);
  });

  test("buildLatencySparkPoints handles empty, single, and multiple samples", () => {
    const { hook } = loadApp();
    expect(hook.sparkPoints([])).toBe("");

    // Single sample draws a flat horizontal line across the full width.
    const single = hook.sparkPoints([50]);
    const singlePts = single.split(" ");
    expect(singlePts.length).toBe(2);
    expect(singlePts[0].startsWith("0,")).toBe(true);
    expect(singlePts[1].startsWith("240,")).toBe(true);
    expect(singlePts[0].split(",")[1]).toBe(singlePts[1].split(",")[1]);

    // Multiple samples span x=[0..240] and higher latency has smaller y (higher on chart).
    const multi = hook.sparkPoints([20, 100, 40]);
    const pts = multi.split(" ").map((p) => p.split(",").map(Number));
    expect(pts.length).toBe(3);
    expect(pts[0][0]).toBe(0);
    expect(pts[1][0]).toBe(120);
    expect(pts[2][0]).toBe(240);
    expect(pts[1][1]).toBeLessThan(pts[2][1]);
    expect(pts[2][1]).toBeLessThan(pts[0][1]);
  });

  test("updates SVG polyline, range label, severity level, and clears on reset", () => {
    const { hook, documentStub } = loadApp();
    const line = documentStub.getElementById("latency-line");
    const range = documentStub.getElementById("latency-range");
    const spark = documentStub.getElementById("latency-spark");

    hook.pushLatency(22);
    hook.pushLatency(48);
    expect(line.getAttribute("points")).not.toBe("");
    expect(range.textContent).toBe("22–48 ms");
    expect(range.title).toContain("samples: 2");
    expect(spark.dataset.level).toBeUndefined();

    hook.pushLatency(95);
    expect(spark.dataset.level).toBe("warn");
    expect(range.textContent).toBe("22–95 ms");

    hook.pushLatency(160);
    expect(spark.dataset.level).toBe("bad");

    hook.resetLatency();
    expect(hook.latencyHistory()).toEqual([]);
    expect(line.getAttribute("points")).toBe("");
    expect(range.textContent).toBe("—");
    expect(spark.dataset.level).toBeUndefined();
  });
});
