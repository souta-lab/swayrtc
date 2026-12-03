// Tests for the encoded-transform worker's decoder recovery (audit W-1/W-2).
// The worker source is evaluated with mocked WebCodecs globals so each test
// gets a fresh module state. Run with: bun test web/transform-worker.test.js
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

const source = readFileSync(new URL("./transform-worker.js", import.meta.url), "utf8");

class MockEncodedVideoChunk {
  constructor(init) { Object.assign(this, init); }
}

function makeDecoderClass(behavior = {}) {
  const instances = [];
  class MockDecoder {
    constructor(callbacks) {
      this.callbacks = callbacks;
      this.state = "unconfigured";
      this.decodedChunks = [];
      instances.push(this);
    }
    configure() {
      if (behavior.configureThrows && behavior.configureThrows(instances.length)) {
        throw new Error("configure boom");
      }
      this.state = "configured";
    }
    decode(chunk) {
      if (this.state === "closed") throw new Error("decode on closed");
      if (behavior.onDecode) behavior.onDecode(this, chunk);
      this.decodedChunks.push(chunk);
    }
    close() { this.state = "closed"; }
  }
  return { MockDecoder, instances };
}

function loadWorker(MockDecoder) {
  const self = {};
  const fn = new Function("self", "VideoDecoder", "EncodedVideoChunk", source);
  fn(self, MockDecoder, MockEncodedVideoChunk);
  return self;
}

function makePort() {
  return {
    messages: [],
    postMessage(msg) { this.messages.push(msg); },
    ofType(type) { return this.messages.filter((m) => m.type === type); },
  };
}

function makeTransformer() {
  const queue = [];
  let waiter = null;
  const push = (item) => {
    if (waiter) { const w = waiter; waiter = null; w(item); }
    else queue.push(item);
  };
  const reader = {
    read() {
      if (queue.length) {
        const item = queue.shift();
        if (item.error) return Promise.reject(item.error);
        return Promise.resolve(item);
      }
      return new Promise((resolve, reject) => {
        waiter = (item) => { if (item.error) reject(item.error); else resolve(item); };
      });
    },
  };
  const written = [];
  const transformer = {
    readable: { getReader: () => reader },
    writable: { getWriter: () => ({ write: async (v) => { written.push(v); } }) },
  };
  return {
    transformer,
    written,
    chunk(type, ts) {
      push({ value: { type, timestamp: ts, data: new Uint8Array([1, 2, 3]).buffer }, done: false });
    },
    end() { push({ value: undefined, done: true }); },
    fail(err) { push({ error: err }); },
  };
}

async function until(cond, label) {
  for (let i = 0; i < 200; i++) {
    if (cond()) return;
    await new Promise((r) => setTimeout(r, 5));
  }
  throw new Error("timeout waiting for: " + label);
}

function start(self, port, t) {
  self.onmessage({ data: { port } });
  self.onrtctransform({ transformer: t.transformer });
}

describe("transform-worker decoder recovery", () => {
  test("configure() throw is reported, does not escape, and retries at the next key chunk", async () => {
    const { MockDecoder, instances } = makeDecoderClass({
      configureThrows: (n) => n === 1, // first decoder only
    });
    const self = loadWorker(MockDecoder);
    const port = makePort();
    const t = makeTransformer();
    start(self, port, t);
    await until(() => port.ofType("error").length === 1, "configure error notified");
    expect(port.ofType("error")[0].message).toContain("configure boom");
    // The pump is still alive: chunks are forwarded downstream even with no
    // live decoder, and the key chunk retries setup.
    t.chunk("key", 1000);
    await until(() => instances.length === 2, "decoder recreated at key chunk");
    await until(() => instances[1].decodedChunks.length === 1, "key chunk decoded after retry");
    expect(t.written.length).toBe(1);
    t.end();
  });

  test("decoder error notifies without a cap, tears down, and recreates at the next key chunk", async () => {
    const { MockDecoder, instances } = makeDecoderClass();
    const self = loadWorker(MockDecoder);
    const port = makePort();
    const t = makeTransformer();
    start(self, port, t);
    t.chunk("key", 1000);
    await until(() => instances[0] && instances[0].decodedChunks.length === 1, "initial decode");
    // Five errors in a row: the old code stopped notifying after three.
    for (let i = 0; i < 5; i++) instances[0].callbacks.error(new Error("decoder died " + i));
    expect(port.ofType("error").length).toBe(5);
    // Delta chunks are not fed to a dead decoder; the next key recreates it.
    t.chunk("delta", 2000);
    t.chunk("key", 3000);
    await until(() => instances.length === 2, "decoder recreated");
    await until(() => instances[1].decodedChunks.length === 1, "key decoded on new decoder");
    expect(instances[0].decodedChunks.length).toBe(1);
    expect(t.written.length).toBe(3); // everything still forwarded downstream
    t.end();
  });

  test("decode() throw is notified and recovered at the next key chunk", async () => {
    let throwOnce = true;
    const { MockDecoder, instances } = makeDecoderClass({
      onDecode: () => {
        if (throwOnce) { throwOnce = false; throw new Error("decode boom"); }
      },
    });
    const self = loadWorker(MockDecoder);
    const port = makePort();
    const t = makeTransformer();
    start(self, port, t);
    t.chunk("key", 1000);
    await until(() => port.ofType("error").length === 1, "decode error notified");
    expect(port.ofType("error")[0].message).toContain("decode boom");
    t.chunk("key", 2000);
    await until(() => instances.length === 2, "decoder recreated after decode throw");
    await until(() => instances[1].decodedChunks.length === 1, "decoded after recovery");
    t.end();
  });

  test("pump end notifies the page; an explicit stop suppresses the notice", async () => {
    const { MockDecoder } = makeDecoderClass();
    const self = loadWorker(MockDecoder);
    const port = makePort();
    const t = makeTransformer();
    start(self, port, t);
    t.chunk("key", 1000);
    t.end();
    await until(() => port.ofType("ended").length === 1, "ended notified");
    expect(port.ofType("ended")[0].reason).toBe("done");

    const self2 = loadWorker(MockDecoder);
    const port2 = makePort();
    const t2 = makeTransformer();
    start(self2, port2, t2);
    self2.onmessage({ data: { stop: true } });
    t2.end();
    await new Promise((r) => setTimeout(r, 50));
    expect(port2.ofType("ended").length).toBe(0);
  });

  test("reader failure notifies error and ended", async () => {
    const { MockDecoder } = makeDecoderClass();
    const self = loadWorker(MockDecoder);
    const port = makePort();
    const t = makeTransformer();
    start(self, port, t);
    t.fail(new Error("read boom"));
    await until(() => port.ofType("error").length === 1, "read error notified");
    await until(() => port.ofType("ended").length === 1, "ended notified after failure");
    expect(port.ofType("ended")[0].reason).toBe("error");
  });
});
