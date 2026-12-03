// Tests for the fetch timeouts on /api/ice and /api/login (audit A-3/L-1).
// A hung endpoint must not wedge the viewer in "Negotiating" or the login
// form in "Connecting…": both fetches carry an AbortSignal.timeout, the
// ICE lookup degrades visibly to STUN-only, and the login form unlocks
// with a timeout-specific message. Run with: bun test web/fetch-timeout.test.js
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

const appSource = readFileSync(new URL("./app.js", import.meta.url), "utf8");
const loginSource = readFileSync(new URL("./login.js", import.meta.url), "utf8");

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// A fetch that never answers on its own; it only rejects when the caller
// aborts it, exactly like a real hung request under AbortSignal.timeout.
function hangingFetch(calls) {
  return (url, options = {}) => {
    calls.push({ url, options });
    return new Promise((_, reject) => {
      const signal = options.signal;
      if (!signal) return; // would hang forever; the assertions catch this
      const onAbort = () => reject(signal.reason || new Error("aborted"));
      if (signal.aborted) onAbort();
      else signal.addEventListener("abort", onAbort, { once: true });
    });
  };
}

/* ------------------------------------------------------------ app.js */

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
  constructor() { this.messages = []; }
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

function loadApp(fetchStub, iceTimeoutMs) {
  const byId = new Map();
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
    createElement(tag) { return new El(tag); },
    querySelectorAll() { return []; },
    addEventListener() {},
  };
  const windowStub = {
    addEventListener() {},
    matchMedia: () => ({ matches: false }),
    innerWidth: 1920,
    innerHeight: 1080,
  };
  if (iceTimeoutMs) windowStub.__swayrtcIceTimeoutMs = iceTimeoutMs;
  const storage = {
    _m: new Map(),
    getItem(k) { return this._m.has(k) ? this._m.get(k) : null; },
    setItem(k, v) { this._m.set(k, String(v)); },
    removeItem(k) { this._m.delete(k); },
  };
  const fn = new Function(
    "document", "window", "sessionStorage", "WebSocket", "fetch", "location",
    "navigator", "Worker", "MessageChannel", "RTCRtpScriptTransform",
    "requestAnimationFrame", "setInterval", "clearInterval", "setTimeout", "clearTimeout",
    appSource
  );
  fn(
    documentStub, windowStub, storage, MockWebSocket, fetchStub,
    { href: "http://localhost/", protocol: "http:" },
    {}, MockWorker, MockMessageChannel, MockTransform,
    () => 0, () => 0, () => {}, () => 0, () => {}
  );
  return { hook: windowStub.__swayrtcIce, windowStub };
}

describe("/api/ice fetch timeout (A-3)", () => {
  test("both /api/ice fetches in the source carry a timeout signal", () => {
    const matches = appSource.match(/fetch\("\/api\/ice"[^)]*\)/g) || [];
    expect(matches.length).toBe(2);
    for (const call of matches) expect(call).toContain("signal:");
    expect(appSource).toContain("AbortSignal.timeout");
  });

  test("hung /api/ice resolves as a visible STUN-only degradation, not a hang", async () => {
    const calls = [];
    const { hook } = loadApp(hangingFetch(calls), 60);
    expect(hook).toBeTruthy();
    expect(hook.timeoutMs).toBe(60);
    // The preload lookup started at script load and must carry a signal.
    expect(calls.length).toBeGreaterThan(0);
    expect(calls[0].url).toBe("/api/ice");
    expect(calls[0].options.signal).toBeInstanceOf(AbortSignal);

    await sleep(300);
    const state = hook.state();
    expect(state.degraded).toBe(true);
    expect(state.timedOut).toBe(true);
    expect(state.turn).toBe(false);

    // startPeer's await resolves (fallback servers) instead of hanging.
    const servers = await Promise.race([
      hook.load(),
      sleep(500).then(() => null),
    ]);
    expect(Array.isArray(servers)).toBe(true);
    expect(servers.length).toBeGreaterThan(0);

    // The degraded cooldown serves the fallback without another fetch,
    // so a sick server is not hammered on every reconnect attempt.
    const callsAfterDegrade = calls.length;
    await hook.load();
    expect(calls.length).toBe(callsAfterDegrade);
  });

  test("fast /api/ice still loads normally and is not flagged timed out", async () => {
    const fastFetch = () => Promise.resolve({
      ok: true,
      status: 200,
      json: async () => ({ iceServers: [{ urls: ["stun:stun.example"] }], turn: false, ttl: 3600 }),
    });
    const { hook } = loadApp(fastFetch, 1000);
    const servers = await hook.load();
    expect(servers).toEqual([{ urls: ["stun:stun.example"] }]);
    const state = hook.state();
    expect(state.degraded).toBe(false);
    expect(state.timedOut).toBe(false);
  });
});

/* ------------------------------------------------------------ login.js */

function loadLogin(fetchStub, loginTimeoutMs) {
  const label = { textContent: "" };
  const submit = {
    disabled: false,
    querySelector: () => label,
  };
  const form = {
    attrs: {},
    handler: null,
    setAttribute(name, value) { this.attrs[name] = value; },
    addEventListener(type, handler) { if (type === "submit") this.handler = handler; },
  };
  const username = { value: "alice", addEventListener() {}, focus() {} };
  const password = { value: "secret", addEventListener() {}, focus() {}, select() {} };
  const output = { textContent: "" };
  const byId = { login: form, username, pass: password, submit, error: output };
  const documentStub = { getElementById: (id) => byId[id] || null };
  const windowStub = {};
  if (loginTimeoutMs) windowStub.__swayrtcLoginTimeoutMs = loginTimeoutMs;
  const fn = new Function("document", "window", "fetch", "location", loginSource);
  fn(documentStub, windowStub, fetchStub, { replace() {} });
  return { form, submit, label, output };
}

describe("/api/login fetch timeout (L-1)", () => {
  test("the /api/login fetch in the source carries a timeout signal", () => {
    const match = loginSource.match(/fetch\("\/api\/login"[\s\S]*?\)/);
    expect(match).not.toBeNull();
    expect(match[0]).toContain("signal:");
    expect(loginSource).toContain("AbortSignal.timeout");
  });

  test("hung /api/login unlocks the form with a timeout message", async () => {
    const calls = [];
    const { form, submit, label, output } = loadLogin(hangingFetch(calls), 60);
    expect(typeof form.handler).toBe("function");

    const pending = form.handler({ preventDefault() {} });
    // While in flight the form is busy, as before.
    expect(submit.disabled).toBe(true);
    expect(label.textContent).toBe("Connecting…");
    expect(calls.length).toBe(1);
    expect(calls[0].options.signal).toBeInstanceOf(AbortSignal);

    await pending;
    // The finally path ran: the form is usable again and the failure is
    // visible as a timeout, not a silent permanent "Connecting…".
    expect(submit.disabled).toBe(false);
    expect(label.textContent).toBe("Connect to desktop");
    expect(output.textContent).toContain("timed out");
  });

  test("a plain network failure keeps the generic reachability message", async () => {
    const failingFetch = () => Promise.reject(new TypeError("fetch failed"));
    const { form, submit, output } = loadLogin(failingFetch, 1000);
    await form.handler({ preventDefault() {} });
    expect(submit.disabled).toBe(false);
    expect(output.textContent).toContain("Cannot reach the SwayRTC server");
  });
});
