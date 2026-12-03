// Integration tests for the TURN cache freshness contract (audit S-1).
// The server must report the cached credential's *real remaining* ttl and
// a `degraded` flag while its refresh is failing, and the viewer must
// consume that flag as a visible "stale" state without dropping usable
// credentials or conflating it with a failed /api/ice lookup (which is the
// separate client-side `degraded` flag). Run with: bun test.
import { afterAll, describe, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const appSource = readFileSync(new URL("./app.js", import.meta.url), "utf8");
const repoRoot = new URL("../", import.meta.url).pathname;

/* ------------------------------------------------------------ app.js harness */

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

function loadApp(fetchStub) {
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
  return { hook: windowStub.__swayrtcIce, byId };
}

const jsonFetch = (payload) => () => Promise.resolve({
  ok: true,
  status: 200,
  json: async () => payload,
});

const TURN_ENTRY = { urls: ["turn:turn.example:3478"], username: "u", credential: "c" };
const STUN_ENTRY = { urls: ["stun:stun.example"] };

describe("viewer consumes the S-1 degraded flag as stale", () => {
  test("aging credential (turn + degraded) stays usable and shows stale", async () => {
    const { hook, byId } = loadApp(jsonFetch({
      iceServers: [STUN_ENTRY, TURN_ENTRY], turn: true, ttl: 7200, degraded: true,
    }));
    const servers = await hook.load();
    // The credential is NOT dropped: both entries are offered to the peer.
    expect(servers).toEqual([STUN_ENTRY, TURN_ENTRY]);
    const state = hook.state();
    expect(state.turn).toBe(true);
    expect(state.stale).toBe(true);
    // `stale` (server refresh failing) is distinct from the client-side
    // fetch-failure flag, which must stay false on a successful lookup.
    expect(state.degraded).toBe(false);
    // The TURN row surfaces the stale state visibly.
    expect(byId.get("turn").textContent).toBe("stale");
    // Refresh is scheduled at half of the *remaining* ttl the server
    // reported (7200 s), not at half of a fresh 6 h grant.
    expect(state.expiresAt - state.at).toBe(7200 * 1000 * 0.5);
  });

  test("expired credential (no turn + degraded) is stale, not 'not configured'", async () => {
    const { hook } = loadApp(jsonFetch({
      iceServers: [STUN_ENTRY], turn: false, ttl: 0, degraded: true,
    }));
    const servers = await hook.load();
    expect(servers).toEqual([STUN_ENTRY]);
    const state = hook.state();
    expect(state.turn).toBe(false);
    expect(state.stale).toBe(true);
    expect(state.degraded).toBe(false);
    // ttl:0 keeps the short fallback re-check cadence.
    expect(state.expiresAt - state.at).toBe(90000);
  });

  test("healthy payload (turn, not degraded) is not flagged stale", async () => {
    const { hook, byId } = loadApp(jsonFetch({
      iceServers: [STUN_ENTRY, TURN_ENTRY], turn: true, ttl: 21600, degraded: false,
    }));
    await hook.load();
    const state = hook.state();
    expect(state.stale).toBe(false);
    expect(byId.get("turn").textContent).toBe("available");
    expect(state.expiresAt - state.at).toBe(21600 * 1000 * 0.5);
  });
});

/* ------------------------------------------------------------ server integration */

describe("server /api/ice payload contract (S-1)", () => {
  const dir = mkdtempSync(join(tmpdir(), "swayrtc-ice-"));
  const port = 18900 + Math.floor(Math.random() * 500);
  const token = "integration-test-token";
  let proc = null;

  const startServer = async () => {
    cpSync(join(repoRoot, "server.ts"), join(dir, "server.ts"));
    mkdirSync(join(dir, "web"), { recursive: true });
    mkdirSync(join(dir, ".secrets"), { recursive: true });
    writeFileSync(join(dir, ".secrets", "host-token"), token + "\n");
    // No .secrets/turn-key: TURN is not configured on this instance.
    proc = Bun.spawn(["bun", "server.ts"], {
      cwd: dir,
      env: { ...process.env, PORT: String(port), BIND: "127.0.0.1" },
      stdout: "ignore",
      stderr: "ignore",
    });
    const deadline = Date.now() + 10000;
    for (;;) {
      try {
        const res = await fetch(`http://127.0.0.1:${port}/api/ice`);
        if (res.status === 401) return; // up and enforcing auth
      } catch { /* not up yet */ }
      if (Date.now() > deadline) throw new Error("server did not come up");
      await new Promise((r) => setTimeout(r, 100));
    }
  };

  afterAll(() => {
    if (proc) proc.kill();
    rmSync(dir, { recursive: true, force: true });
  });

  test("unconfigured TURN reports turn:false, ttl:0, degraded:false", async () => {
    await startServer();
    const res = await fetch(`http://127.0.0.1:${port}/api/ice`, {
      headers: { authorization: "Bearer " + token },
    });
    expect(res.status).toBe(200);
    const body = await res.json();
    expect(body.turn).toBe(false);
    expect(body.ttl).toBe(0);
    // Not configured is not degradation: the flag separates the two.
    expect(body.degraded).toBe(false);
    expect(Array.isArray(body.iceServers)).toBe(true);
    expect(body.iceServers.length).toBe(1); // STUN only
  });

  test("/api/ice still requires auth", async () => {
    const res = await fetch(`http://127.0.0.1:${port}/api/ice`);
    expect(res.status).toBe(401);
  });
});
