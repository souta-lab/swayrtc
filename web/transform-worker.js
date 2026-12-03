// SwayRTC encoded-transform worker.
//
// The viewer installs this worker as an RTCRtpScriptTransform on the video
// receiver. Chrome hands the encoded RTP stream to the worker (this is the only
// place where the encoded frames can be taken over - createEncodedStreams()
// throws "Too late" once the receiver has started), the worker decodes with
// WebCodecs and posts the decoded VideoFrame back to the page, which paints it
// on a canvas. The element still receives the same frames because the worker
// forwards them downstream.
//
// Decoder recovery (audit W-1/W-2): a VideoDecoder that has reported an error
// is unusable - decoding into it only throws - so the worker tears it down and
// recreates it at the next key chunk. Every decoder error and every pump exit
// is reported to the page; there is no notification cap, because a silent cap
// is exactly how a frozen canvas used to look "connected and healthy".

let decoder = null;
let port = null;
let decodeErrors = 0;
// True after the decoder died (error callback, decode throw, configure
// failure): delta chunks cannot be decoded by a fresh decoder, so they are
// dropped (still forwarded downstream) until the next key chunk recreates it.
let needsKeyFrame = true;
// Set by the page's stop message: the pump ending afterwards is expected, so
// it must not be reported as an unexpected end.
let stopped = false;
const stats = { chunks: 0, decoded: 0, transforms: 0, hasPort: false, hasPending: false, started: 0, err: null, state: "init", recreations: 0, droppedDelta: 0 };

function errText(err) {
  return String(err && err.message || err).slice(0, 120);
}

// Every error reaches the page, however many there have been. The page is the
// only place that can act on a dead decoder (surface a note, fall back, or
// reconnect); stats alone are invisible unless someone actively queries them.
function notifyError(err) {
  const message = errText(err);
  stats.err = message;
  if (port) {
    try { port.postMessage({ type: "error", message }); } catch { /* port gone */ }
  }
}

function teardownDecoder() {
  if (decoder) {
    try { decoder.close(); } catch { /* already closed */ }
    decoder = null;
  }
  needsKeyFrame = true;
  stats.state = "awaiting-key";
}

// Returns true when a configured decoder is ready. A configure() throw used
// to escape startIfReady and leave the transform readable unread forever;
// now it is reported and retried at the next key chunk instead.
function setupDecoder() {
  teardownDecoder();
  let created = null;
  try {
    created = new VideoDecoder({
      output: (frame) => {
        stats.decoded += 1;
        if (!port) {
          frame.close();
          return;
        }
        // The frame is transferable, so the page can draw it without a copy.
        try {
          port.postMessage({ type: "frame", frame, timestamp: frame.timestamp }, [frame]);
        } catch {
          frame.close();
        }
      },
      error: (err) => {
        decodeErrors += 1;
        notifyError(err);
        // The decoder is dead from here on; the pump recreates it at the
        // next key chunk. Closing/nulling here (not just flagging) keeps a
        // decode() later in the same pump iteration from hitting it again.
        teardownDecoder();
      },
    });
    // Constrained baseline, level 4.2 covers 1080p60. The stream is Annex-B,
    // which is what WebRTC delivers and what the decoder must be told to
    // expect.
    created.configure({ codec: "avc1.42E02A", optimizeForLatency: true, avc: { format: "annexb" } });
  } catch (err) {
    if (created) {
      try { created.close(); } catch { /* already closed */ }
    }
    decoder = null;
    needsKeyFrame = true;
    stats.state = "configure-failed";
    notifyError(err);
    return false;
  }
  decoder = created;
  needsKeyFrame = false;
  stats.state = decoder.state;
  return true;
}

// The transform event and the port from the page race each other: hold the
// streams until the port is here so no decoded frame is thrown away.
let pending = null;

function startIfReady() {
  stats.hasPending = !!pending;
  stats.hasPort = !!port;
  if (!pending || !port) return;
  stats.started += 1;
  stopped = false;
  const transformer = pending;
  pending = null;
  const writer = transformer.writable.getWriter();
  const reader = transformer.readable.getReader();
  setupDecoder();
  (async () => {
    let endReason = "done";
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        if (!value) continue;
        stats.chunks += 1;
        try {
          // Copy the payload first: writing the frame downstream detaches its data.
          const payload = new Uint8Array(value.data);
          if (stats.chunks === 1) {
            stats.firstType = value.type;
            stats.firstTs = value.timestamp;
          }
          stats.lastTs = value.timestamp;
          const isKey = value.type === "key";
          if (isKey && needsKeyFrame) {
            // First chunk ever, or recovery after a decoder death: (re)create
            // here, where a decodable chunk is actually in hand.
            if (stats.started > 0 && (decodeErrors > 0 || stats.recreations > 0 || decoder)) {
              stats.recreations += 1;
            }
            setupDecoder();
          }
          if (decoder && decoder.state === "closed") teardownDecoder();
          if (decoder && !needsKeyFrame) {
            try {
              decoder.decode(new EncodedVideoChunk({
                type: isKey ? "key" : "delta",
                timestamp: value.timestamp,
                data: payload,
              }));
              stats.state = decoder.state;
            } catch (err) {
              decodeErrors += 1;
              notifyError(err);
              teardownDecoder();
            }
          } else if (!isKey) {
            // No live decoder and this chunk depends on earlier frames:
            // decoding it would only error. It is still forwarded below.
            stats.droppedDelta += 1;
          }
          // Forward so the media element keeps decoding and stays the surface
          // that owns size, focus and pointer lock.
          try { await writer.write(value); } catch { /* downstream gone */ }
        } catch (err) {
          notifyError(err);
        }
      }
    } catch (err) {
      endReason = "error";
      notifyError(err);
    } finally {
      // The page must hear that the pump ended: without this, a finished or
      // thrown reader loop left the canvas frozen on its last frame while
      // the rest of the UI kept reporting a healthy connection.
      if (!stopped && port) {
        try { port.postMessage({ type: "ended", reason: endReason }); } catch { /* port gone */ }
      }
    }
  })();
}

self.onmessage = (event) => {
  const data = event.data || {};
  if (data.query) {
    stats.hasPending = !!pending;
    stats.hasPort = !!port;
    if (port) port.postMessage({ type: "stats", stats });
    else if (event.ports && event.ports[0]) event.ports[0].postMessage({ type: "stats", stats });
    return;
  }
  if (data.port) {
    port = data.port;
    stats.hasPort = true;
    startIfReady();
  }
  if (data.stop) {
    stopped = true;
    teardownDecoder();
    needsKeyFrame = true;
  }
};

self.onrtctransform = (event) => {
  stats.transforms += 1;
  pending = event.transformer;
  stats.hasPending = !!pending;
  if (port) port.postMessage({ type: "diag", what: "transform" });
  startIfReady();
};
