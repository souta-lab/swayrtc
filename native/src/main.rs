mod input;
/// SwayRTC host: WebRTC P2P transport with GPU-encoded Annex-B H.264 capture.
///
/// Lifecycle overview:
///   signaling WS (exponential-backoff reconnect, never exits on drop)
///     -> one RTCPeerConnection at a time (generation tagged, stale events ignored)
///     -> one global capture process group, started ahead of negotiation,
///        killed (process group + /proc sweep) when the viewer is gone
///     -> encoded access units are broadcast to the active peer; the last GOP is
///        cached so a reconnecting viewer decodes video immediately.
use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, watch, Notify};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
// webrtc 0.21: async PeerConnection trait + event-handler trait over the
// sans-I/O `rtc` core. Types the async layer does not re-export (Sample,
// codec/encoding parameters, stats entries) come from `rtc` directly, the
// same split upstream's own examples use; both crates are version-locked.
use rtc::media::Sample;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::statistics::report::RTCStatsReportEntry;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::MediaStreamTrack;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceConnectionState, RTCIceGatheringState, RTCIceServer,
    RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription, Registry,
    SettingEngine, SrtpProtectionProfile, StatsSelector,
};
use webrtc::rtp_transceiver::RtpSender;

// ---------------------------------------------------------------------------
// Logging.  Always-on lines are structured `key=value` on stderr (journald);
// SWAYRTC_DEBUG=1 adds SDP/candidate/ICE detail.
// ---------------------------------------------------------------------------
fn debug_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("SWAYRTC_DEBUG").as_deref() == Ok("1"))
}
fn uptime_ms() -> u128 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis()
}
macro_rules! log_info {
    ($($arg:tt)*) => {{ eprintln!("[swayrtc-host] +{:>7}ms {}", uptime_ms(), format!($($arg)*)); }};
}
macro_rules! log_debug {
    ($($arg:tt)*) => {{ if debug_enabled() { eprintln!("[swayrtc-host][debug] +{:>7}ms {}", uptime_ms(), format!($($arg)*)); } }};
}

// ---------------------------------------------------------------------------
// Panic isolation (SWAYRTC-DTLS-DIAG-2026-12-03 sec.5-1, second half).
//
// The SRTP profile restriction in Host::new keeps the known trigger
// (webrtc-srtp 0.14.0 Aes128Gcm-only cipher vs a 32-byte 256-GCM key) from
// being negotiated, but it is not isolation: any future panic inside the
// WebRTC stack must not be able to take the host down with it.  Two layers:
//
// 1. Panics inside webrtc's own spawned tasks (e.g. the per-PeerConnection
//    operations loop that runs DTLS start -> SRTP session creation) are
//    already task-contained by tokio: the task dies, the runtime and this
//    process survive, and the peer becomes a zombie that never reaches
//    Connected.  The zombie is reaped by the existing NEGOTIATION_TIMEOUT
//    path in Host::handle_event, which closes the peer and returns the
//    host to Idle.  install_panic_hook() makes those panics visible in
//    the structured log (event=panic) instead of a bare stderr dump.
// 2. Panics in futures polled by THIS process's main task (the signaling
//    session loop) would unwind through main() and kill the whole host.
//    Every message/event dispatch in run_session therefore goes through
//    isolated(), which catches the unwind, and the host then fails the
//    peer closed (close_peer + Idle + capture stop + reconnect) instead
//    of dying.  PeerSession::discard applies the same wrapper to
//    pc.close(), which libraries may drive into arbitrary transport code.
// ---------------------------------------------------------------------------
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        log_info!(
            "event=panic thread={} location={} message={}",
            thread.name().unwrap_or("<unnamed>"),
            location,
            panic_message(info.payload())
        );
    }));
}

/// Runs `fut`, converting a panic during polling into `Err(message)`
/// instead of letting it unwind through the caller.  The caller is
/// responsible for restoring a known state afterwards (a panicked future
/// may have been left half-completed).
async fn isolated<T>(
    scope: &'static str,
    fut: impl std::future::Future<Output = T>,
) -> std::result::Result<T, String> {
    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(value) => Ok(value),
        Err(payload) => {
            let message = panic_message(&*payload);
            log_info!("event=panic.isolated scope={scope} message={message}");
            Err(message)
        }
    }
}

/// Synchronous counterpart of isolated() for panic-prone parsing code that
/// runs inside a spawned task (where a panic would silently kill the task
/// instead of unwinding the host).  Returns false when a panic was caught;
/// the caller is responsible for discarding any half-updated state.
fn isolated_sync(scope: &'static str, f: impl FnOnce()) -> bool {
    isolated_sync_result(scope, f).is_ok()
}

/// Value-returning form of `isolated_sync`: runs `f` under `catch_unwind`
/// and converts a panic into `Err(message)` instead of letting it unwind
/// through the caller.  For synchronous initialization on the main task
/// (e.g. `Host::new`) that `isolated()` cannot wrap because there is no
/// future to poll.  The caller is responsible for discarding any
/// half-completed work on the error path.
fn isolated_sync_result<T>(
    scope: &'static str,
    f: impl FnOnce() -> T,
) -> std::result::Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let message = panic_message(&*payload);
            log_info!("event=panic.isolated_sync scope={scope} message={message}");
            Err(message)
        }
    }
}

// ---------------------------------------------------------------------------
// Poison-tolerant locking (residual audit C-11/C-12).
//
// A std Mutex/RwLock is poisoned when a thread panics while holding it.
// The locks in this file guard plain data (a Vec of public IPs, a HashMap
// of button sequences) whose invariants survive such a panic: the worst
// case is one partially-updated entry, never structural corruption.
// Calling .unwrap() on the lock result inside WebRTC callbacks turned a
// single poisoned lock into a permanently wedged peer: every subsequent
// callback panicked at the same unwrap and the peer silently stopped
// advertising candidates / forwarding input.  Recover the guard from the
// poison error instead, log it once per acquisition, and keep serving.
// ---------------------------------------------------------------------------
fn lock_or_recover<'a, T>(
    scope: &'static str,
    result: std::result::Result<
        std::sync::MutexGuard<'a, T>,
        std::sync::PoisonError<std::sync::MutexGuard<'a, T>>,
    >,
) -> std::sync::MutexGuard<'a, T> {
    match result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log_info!("event=lock.poison_recovered scope={scope} kind=mutex");
            poisoned.into_inner()
        }
    }
}

fn read_or_recover<'a, T>(
    scope: &'static str,
    result: std::result::Result<
        std::sync::RwLockReadGuard<'a, T>,
        std::sync::PoisonError<std::sync::RwLockReadGuard<'a, T>>,
    >,
) -> std::sync::RwLockReadGuard<'a, T> {
    match result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log_info!("event=lock.poison_recovered scope={scope} kind=rwlock_read");
            poisoned.into_inner()
        }
    }
}

fn write_or_recover<'a, T>(
    scope: &'static str,
    result: std::result::Result<
        std::sync::RwLockWriteGuard<'a, T>,
        std::sync::PoisonError<std::sync::RwLockWriteGuard<'a, T>>,
    >,
) -> std::sync::RwLockWriteGuard<'a, T> {
    match result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log_info!("event=lock.poison_recovered scope={scope} kind=rwlock_write");
            poisoned.into_inner()
        }
    }
}

/// Supervisor for a long-lived spawned task (residual audit C-9): run
/// `make()`, await its JoinHandle, and respawn it whenever it finishes —
/// normally or by panic — unless shutdown was requested.  Without this,
/// a panic in capture_supervisor ended capture for the rest of the
/// process lifetime: the handle was only ever used for abort() at exit.
async fn supervise_task(
    scope: &'static str,
    mut shutdown: watch::Receiver<bool>,
    mut make: impl FnMut() -> tokio::task::JoinHandle<()>,
) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        let mut handle = make();
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                handle.abort();
                return;
            }
            joined = &mut handle => {
                match joined {
                    Ok(()) => log_info!("event=supervisor.task_exited scope={scope} action=respawn"),
                    Err(e) if e.is_panic() => log_info!("event=supervisor.task_panicked scope={scope} action=respawn error={e}"),
                    Err(e) => log_info!("event=supervisor.task_failed scope={scope} action=respawn error={e}"),
                }
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Tunables
// ---------------------------------------------------------------------------
// Frames buffered between the capture sink and the live pump. Small on
// purpose: if the pump falls behind, the broadcast channel drops the oldest
// frames and the receiver jumps to the newest one ("latest frame wins") instead
// of converging slowly while the user sees stale pixels.
// Newest wins: a deeper queue only adds latency when the sender falls behind.
// One slot means a stale frame is dropped instead of being sent late.
const FRAME_CHANNEL_CAPACITY: usize = 1;
const GOP_CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;
const GOP_CACHE_MAX_FRAMES: usize = 240;
const H264_MAX_BUFFER_BYTES: usize = 12 * 1024 * 1024;
const SIGNAL_BACKOFF_MIN: Duration = Duration::from_millis(500);
const SIGNAL_BACKOFF_MAX: Duration = Duration::from_secs(8);
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const MAX_CAPTURE_RESTARTS: u32 = 5;
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(15);

fn env_ms(name: &str, default_ms: u64) -> Duration {
    match std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(ms) if ms > 0 && ms <= 600_000 => Duration::from_millis(ms),
        _ => Duration::from_millis(default_ms),
    }
}

// ---------------------------------------------------------------------------
// Process-tree helpers.  The capture backend is a shell pipeline
// (capture-sway.sh -> wl-screenrec | ffmpeg), so killing the direct child is
// not enough: the whole process group plus any reparented descendants must die.
// ---------------------------------------------------------------------------
mod procs {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;

    pub const SIGTERM: i32 = 15;
    pub const SIGKILL: i32 = 9;
    const PR_SET_PDEATHSIG: i32 = 1;

    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
        fn getuid() -> u32;
        fn prctl(option: i32, ...) -> i32;
    }

    pub fn uid() -> u32 {
        unsafe { getuid() }
    }

    /// Ask the kernel to SIGKILL the capture backend if this host process dies
    /// without a chance to clean up (SIGKILL, panic, OOM).  Must be async-signal
    /// safe: prctl only.
    pub fn die_with_parent() {
        unsafe {
            prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0);
        }
    }

    fn signal_pid(pid: i32, signal: i32) {
        if pid > 1 {
            unsafe {
                kill(pid, signal);
            }
        }
    }

    /// (ppid, pgid) from /proc/<pid>/stat.
    fn stat(pid: i32) -> Option<(i32, i32)> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &raw[raw.rfind(')')? + 1..];
        let mut fields = rest.split_whitespace();
        let _state = fields.next()?; // field 3
        let ppid: i32 = fields.next()?.parse().ok()?; // field 4
        let pgid: i32 = fields.next()?.parse().ok()?; // field 5
        Some((ppid, pgid))
    }

    fn owned_by_us(pid: i32) -> bool {
        std::fs::metadata(format!("/proc/{pid}"))
            .map(|m| m.uid() == uid())
            .unwrap_or(false)
    }

    /// Every live process owned by this uid as (pid, ppid, pgid).
    fn snapshot() -> Vec<(i32, i32, i32)> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let me = std::process::id() as i32;
        entries
            .flatten()
            .filter_map(|entry| {
                let pid: i32 = entry.file_name().into_string().ok()?.parse().ok()?;
                if pid == me || !owned_by_us(pid) {
                    return None;
                }
                let (ppid, pgid) = stat(pid)?;
                Some((pid, ppid, pgid))
            })
            .collect()
    }

    /// Every process in `pgid` plus all of their descendants, with each
    /// process' own process group id.  Never includes the host itself, so a
    /// stray pgid collision cannot make us kill ourselves.
    pub fn tree_with_groups(pgid: i32) -> Vec<(i32, i32)> {
        if pgid <= 1 {
            return Vec::new();
        }
        if let Some((_, own_group)) = stat(std::process::id() as i32) {
            if own_group == pgid {
                return Vec::new();
            }
        }
        let snap = snapshot();
        let mut set: HashSet<i32> = snap.iter().filter(|(_, _, g)| *g == pgid).map(|(p, _, _)| *p).collect();
        if set.is_empty() {
            return Vec::new();
        }
        loop {
            let mut added = false;
            for (pid, ppid, _) in &snap {
                if set.contains(ppid) && !set.contains(pid) {
                    set.insert(*pid);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        snap.iter()
            .filter(|(pid, _, _)| *pid > 1 && set.contains(pid))
            .map(|(pid, _, group)| (*pid, *group))
            .collect()
    }

    pub fn group_tree(pgid: i32) -> Vec<i32> {
        tree_with_groups(pgid).into_iter().map(|(pid, _)| pid).collect()
    }

    pub fn group_alive(pgid: i32) -> bool {
        !group_tree(pgid).is_empty()
    }

    /// SIGTERM/SIGKILL the process group AND every descendant that escaped it
    /// (re-parented / double-forked grandchildren).  Members of the group are
    /// signalled exactly once by killpg, so ffmpeg does not see a burst of
    /// duplicate signals.
    pub fn signal_group_tree(pgid: i32, signal: i32) {
        if pgid <= 1 {
            return;
        }
        unsafe {
            kill(-pgid, signal); // killpg: bash + wl-screenrec + ffmpeg
        }
        for (pid, pid_group) in tree_with_groups(pgid) {
            if pid_group != pgid {
                signal_pid(pid, signal);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Frame pipeline: capture -> broadcast -> per-peer RTP pump
// ---------------------------------------------------------------------------
struct Frame {
    data: Bytes,
    duration: Duration,
    is_idr: bool,
    /// Wall clock (ms since the unix epoch) when this access unit was read from
    /// the capture child. The viewer runs on the same machine in the reference
    /// setup, so it can be compared against viewer timestamps.
    read_at_ms: u64,
}

/// Rolling cache of the most recent IDR and everything after it, so a viewer
/// that connects mid-stream can start decoding from a keyframe immediately.
#[derive(Default)]
struct GopCache {
    frames: Vec<Arc<Frame>>,
    bytes: usize,
}

impl GopCache {
    fn push(&mut self, frame: Arc<Frame>) {
        if frame.is_idr {
            self.frames.clear();
            self.bytes = 0;
        } else if self.frames.is_empty() {
            return; // wait for a keyframe
        }
        self.bytes += frame.data.len();
        self.frames.push(frame);
        while self.frames.len() > GOP_CACHE_MAX_FRAMES || self.bytes > GOP_CACHE_MAX_BYTES {
            if self.frames.is_empty() {
                break;
            }
            let old = self.frames.remove(0);
            self.bytes = self.bytes.saturating_sub(old.data.len());
        }
    }

    fn snapshot(&self) -> Vec<Arc<Frame>> {
        self.frames.clone()
    }
}

#[derive(Default)]
struct CaptureStats {
    frames: AtomicU64,
    bytes: AtomicU64,
    write_errors: AtomicU64,
}

struct CaptureSink {
    frames: broadcast::Sender<Arc<Frame>>,
    gop: Arc<Mutex<GopCache>>,
    stats: Arc<CaptureStats>,
}

impl CaptureSink {
    fn emit(&self, data: Bytes, duration: Duration, is_idr: bool) {
        let frame = Arc::new(Frame {
            data,
            duration: duration.max(Duration::from_millis(1)),
            is_idr,
            read_at_ms: epoch_ms(),
        });
        self.stats.frames.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        if let Ok(mut gop) = self.gop.lock() {
            gop.push(frame.clone());
        }
        let _ = self.frames.send(frame); // Err simply means "no viewer attached"
    }
}

// --- Annex-B / H.264 access-unit reassembly -------------------------------
fn code_len(data: &[u8], offset: usize) -> usize {
    if data.get(offset..offset + 4) == Some(&[0, 0, 0, 1]) {
        4
    } else if data.get(offset..offset + 3) == Some(&[0, 0, 1]) {
        3
    } else {
        0
    }
}
fn start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    (from..data.len().saturating_sub(2)).find_map(|i| {
        let len = code_len(data, i);
        if len > 0 { Some((i, len)) } else { None }
    })
}
/// Read first_mb_in_slice Exp-Golomb code (0 means first slice of an access unit).
fn first_mb_zero(nal: &[u8]) -> bool {
    if nal.len() < 2 {
        return false;
    }
    let mut zeros = 0usize;
    for &byte in &nal[1..] {
        for shift in (0..8).rev() {
            if byte & (1 << shift) != 0 {
                return zeros == 0;
            }
            zeros += 1;
            if zeros > 23 {
                return false;
            }
        }
    }
    false
}

struct AnnexBParser {
    buf: Vec<u8>,
    au: Vec<u8>,
    vcl: bool,
    au_idr: bool,
    last: Instant,
}

impl AnnexBParser {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(1 << 20),
            au: Vec::with_capacity(200_000),
            vcl: false,
            au_idr: false,
            last: Instant::now(),
        }
    }

    fn flush(&mut self, sink: &CaptureSink) {
        if self.au.is_empty() {
            return;
        }
        let now = Instant::now();
        let duration = now.duration_since(self.last);
        self.last = now;
        let data = std::mem::take(&mut self.au);
        sink.emit(Bytes::from(data), duration, self.au_idr);
        self.vcl = false;
        self.au_idr = false;
    }

    fn feed(&mut self, chunk: &[u8], sink: &CaptureSink) {
        self.buf.extend_from_slice(chunk);
        while let Some((begin, header)) = start_code(&self.buf, 0) {
            let Some((end, _)) = start_code(&self.buf, begin + header) else {
                break;
            };
            if end <= begin + header {
                break;
            }
            let nal = self.buf[begin + header..end].to_vec();
            self.buf.drain(..end);
            if nal.is_empty() {
                continue;
            }
            let kind = nal[0] & 0x1f;
            if self.vcl && (kind == 9 || kind == 7 || ((kind == 1 || kind == 5) && first_mb_zero(&nal))) {
                self.flush(sink);
            }
            self.au.extend_from_slice(&[0, 0, 0, 1]);
            self.au.extend_from_slice(&nal);
            if kind == 1 || kind == 5 {
                self.vcl = true;
            }
            if kind == 5 {
                self.au_idr = true;
            }
        }
        if self.buf.len() > H264_MAX_BUFFER_BYTES {
            log_info!("event=capture.parser_overflow bytes={} action=reset", self.buf.len());
            self.buf.clear();
        }
    }
}

// ---------------------------------------------------------------------------
// Capture process manager: exactly one process group for the whole host, with
// start/stop requests serialised through a watch channel and a supervisor task.
// ---------------------------------------------------------------------------
#[derive(Default)]
struct CaptureInfo {
    pid: Option<i32>,
    gen: u64,
    started: Option<Instant>,
    wanted: bool,
}

#[derive(Clone)]
struct CaptureManager {
    desired: Arc<watch::Sender<bool>>,
    info: Arc<Mutex<CaptureInfo>>,
    frames: broadcast::Sender<Arc<Frame>>,
    gop: Arc<Mutex<GopCache>>,
    stats: Arc<CaptureStats>,
    generation: Arc<AtomicU64>,
}

impl CaptureManager {
    fn new(frames: broadcast::Sender<Arc<Frame>>, gop: Arc<Mutex<GopCache>>) -> (Self, watch::Receiver<bool>) {
        let (desired, rx) = watch::channel(false);
        (
            Self {
                desired: Arc::new(desired),
                info: Arc::new(Mutex::new(CaptureInfo::default())),
                frames,
                gop,
                stats: Arc::new(CaptureStats::default()),
                generation: Arc::new(AtomicU64::new(0)),
            },
            rx,
        )
    }

    /// Request that capture runs.  Idempotent, and returns immediately: the
    /// supervisor task owns the actual spawn so a dead process can be replaced
    /// without racing another start.  `wanted` and the watch send are updated
    /// under the same lock as stop() so the two can never interleave.
    fn start(&self) {
        let running = {
            let Ok(mut info) = self.info.lock() else {
                return;
            };
            if info.wanted {
                return;
            }
            info.wanted = true;
            let running = info.pid.is_some();
            self.desired.send_replace(true);
            running
        };
        log_info!("event=capture.request running={running}");
    }

    /// Kill the capture process group and wait until it is gone.  Safe to call
    /// concurrently with the supervisor: both only signal the same pgid.
    async fn stop(&self, reason: &str) {
        let pid = {
            let Ok(mut info) = self.info.lock() else {
                return;
            };
            if !info.wanted && info.pid.is_none() {
                return;
            }
            info.wanted = false;
            self.desired.send_replace(false);
            info.pid
        };
        match pid {
            Some(pid) => self.terminate_group(pid, reason).await,
            None => {
                // A spawn may still be in flight; give the supervisor a moment
                // and sweep whatever it produced.
                tokio::time::sleep(Duration::from_millis(120)).await;
                match self.info.lock().ok().and_then(|info| info.pid) {
                    Some(pid) => self.terminate_group(pid, reason).await,
                    None => log_info!("event=capture.stop reason={reason} pid=none"),
                }
            }
        }
    }

    async fn terminate_group(&self, pid: i32, reason: &str) {
        log_info!("event=capture.stop reason={reason} pid={pid}");
        procs::signal_group_tree(pid, procs::SIGTERM);
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline && procs::group_alive(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if procs::group_alive(pid) {
            log_info!("event=capture.stop_escalate pid={pid} reason=still_alive");
            procs::signal_group_tree(pid, procs::SIGKILL);
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let remaining = procs::group_tree(pid).len();
        if remaining > 0 {
            log_info!("event=capture.stop_incomplete pid={pid} remaining={remaining}");
        } else {
            log_info!("event=capture.stopped pid={pid} remaining=0");
        }
    }

    fn is_running(&self) -> bool {
        self.info.lock().map(|i| i.pid.is_some()).unwrap_or(false)
    }
}

/// Last-resort cleanup guard, created exactly once in main().  It is deliberately
/// not Clone: CaptureManager is cloned into callbacks and a Drop impl there would
/// kill the group whenever a transient clone goes away.  kill(2) is sync-safe, so
/// this also runs during panic unwinding.
struct CaptureKiller {
    capture: CaptureManager,
}

impl Drop for CaptureKiller {
    fn drop(&mut self) {
        if let Ok(info) = self.capture.info.lock() {
            if let Some(pid) = info.pid {
                log_info!("event=capture.guard_kill pid={pid}");
                procs::signal_group_tree(pid, procs::SIGKILL);
            }
        }
    }
}

fn spawn_capture() -> Result<(String, tokio::process::Child)> {
    let bin = std::env::var("SWAYRTC_CAPTURE_BIN").unwrap_or_else(|_| {
        match std::env::var("HOME") {
            Ok(home) => format!("{home}/.local/bin/wl-screenrec"),
            Err(_) => "wl-screenrec".into(),
        }
    });
    let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-1".into());
    let dri = std::env::var("SWAYRTC_VA_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
    let mut cmd = Command::new(&bin);
    cmd.env("XDG_RUNTIME_DIR", format!("/run/user/{}", procs::uid()))
        .env("WAYLAND_DISPLAY", wayland)
        .arg("-o")
        .arg("HEADLESS-1")
        .arg("-m")
        .arg("60")
        .arg("--codec")
        .arg("avc")
        .arg("--dri-device")
        .arg(dri)
        .arg("--ffmpeg-muxer")
        .arg("h264")
        .arg("-f")
        .arg("-")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        // Own process group: killpg() then reaches the ffmpeg grandchild too.
        .process_group(0)
        .kill_on_drop(true);
    // Even a SIGKILLed host takes the capture pipeline down with it.
    unsafe {
        cmd.pre_exec(|| {
            procs::die_with_parent();
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| format!("spawning capture backend {bin}"))?;
    Ok((bin, child))
}

async fn capture_supervisor(mut desired: watch::Receiver<bool>, capture: CaptureManager) {
    let mut restarts: u32 = 0;
    loop {
        if !*desired.borrow() {
            if desired.wait_for(|v| *v).await.is_err() {
                return; // manager gone
            }
        }
        let gen = capture.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (bin, mut child) = match spawn_capture() {
            Ok(value) => value,
            Err(e) => {
                log_info!("event=capture.spawn_failed gen={gen} error={e:#}");
                restarts += 1;
                if restarts > MAX_CAPTURE_RESTARTS {
                    log_info!("event=capture.give_up reason=spawn_failed attempts={restarts}");
                    restarts = 0;
                    if let Ok(mut info) = capture.info.lock() {
                        info.wanted = false;
                        capture.desired.send_replace(false);
                    }
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(500 * restarts as u64)).await;
                continue;
            }
        };
        let pid = child.id().map(|p| p as i32);
        let Some(mut stdout) = child.stdout.take() else {
            log_info!("event=capture.no_stdout gen={gen}");
            let _ = child.kill().await;
            let _ = child.wait().await;
            continue;
        };
        {
            if let Ok(mut info) = capture.info.lock() {
                info.pid = pid;
                info.gen = gen;
                info.started = Some(Instant::now());
                info.wanted = true;
            }
        }
        let sink = CaptureSink {
            frames: capture.frames.clone(),
            gop: capture.gop.clone(),
            stats: capture.stats.clone(),
        };
        let cached = capture.gop.lock().map(|g| g.frames.len()).unwrap_or(0);
        log_info!("event=capture.start gen={gen} pid={pid:?} bin={bin} gop_cache_frames={cached}");

        let started = Instant::now();
        let mut parser = AnnexBParser::new();
        let mut chunk = vec![0u8; 64 * 1024];
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.tick().await; // consume the immediate first tick
        let mut last_log = Instant::now();
        let mut last_frames = capture.stats.frames.load(Ordering::Relaxed);
        let mut last_bytes = capture.stats.bytes.load(Ordering::Relaxed);
        let stop_reason: &'static str;
        loop {
            // NOTE: no `biased` here.  The stdout read is ready at ~60fps, so a
            // biased select would starve the 5s stats ticker forever.
            tokio::select! {
                changed = desired.changed() => {
                    if changed.is_err() || !*desired.borrow() {
                        stop_reason = "requested";
                        if let Some(pid) = pid {
                            procs::signal_group_tree(pid, procs::SIGTERM);
                        }
                        break;
                    }
                }
                read = stdout.read(&mut chunk) => {
                    match read {
                        Ok(0) => { stop_reason = "eof"; break; }
                        Ok(n) => {
                            // The parser indexes capture-backend bytes; a
                            // panic here would silently kill this supervisor
                            // task and capture would never restart.  Isolate
                            // it and let the normal reap/restart path run.
                            if !isolated_sync("capture_parser", || parser.feed(&chunk[..n], &sink)) {
                                stop_reason = "parser_panic";
                                break;
                            }
                        }
                        Err(e) => {
                            log_info!("event=capture.read_error gen={gen} error={e}");
                            stop_reason = "read_error";
                            break;
                        }
                    }
                }
                _ = ticker.tick() => {
                    let now = Instant::now();
                    let total_frames = capture.stats.frames.load(Ordering::Relaxed);
                    let total_bytes = capture.stats.bytes.load(Ordering::Relaxed);
                    let dt = now.duration_since(last_log).as_secs_f64().max(0.001);
                    let fps = total_frames.saturating_sub(last_frames) as f64 / dt;
                    let kbps = total_bytes.saturating_sub(last_bytes) as f64 * 8.0 / dt / 1000.0;
                    log_info!(
                        "event=capture.stats gen={gen} fps={fps:.1} kbps={kbps:.0} frames_total={total_frames} write_errors={}",
                        capture.stats.write_errors.load(Ordering::Relaxed)
                    );
                    last_log = now;
                    last_frames = total_frames;
                    last_bytes = total_bytes;
                }
            }
        }

        // Stop requested: make sure the whole group is signalled, then reap.
        if !*desired.borrow() {
            if let Some(pid) = pid {
                procs::signal_group_tree(pid, procs::SIGTERM);
            }
        }
        let status = match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
            Ok(Ok(status)) => format!("{status}"),
            Ok(Err(e)) => format!("wait_error:{e}"),
            Err(_) => {
                log_info!("event=capture.wait_timeout gen={gen} pid={pid:?} action=kill");
                if let Some(pid) = pid {
                    procs::signal_group_tree(pid, procs::SIGKILL);
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                "timeout".to_string()
            }
        };
        // Sweep anything that escaped the process group (e.g. a re-parented
        // grandchild) and give the kernel a moment to release the pgid.
        if let Some(pid) = pid {
            if procs::group_alive(pid) {
                // Give a SIGTERM'd pipeline a moment to unwind before escalating.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if procs::group_alive(pid) {
                let remaining = procs::group_tree(pid).len();
                log_info!("event=capture.sweep gen={gen} pid={pid} remaining={remaining}");
                procs::signal_group_tree(pid, procs::SIGKILL);
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        {
            if let Ok(mut info) = capture.info.lock() {
                info.pid = None;
                info.started = None;
            }
        }
        log_info!(
            "event=capture.exit gen={gen} pid={pid:?} reason={stop_reason} status={status} uptime_ms={} frames={}",
            started.elapsed().as_millis(),
            capture.stats.frames.load(Ordering::Relaxed)
        );

        if !*desired.borrow() {
            restarts = 0;
            continue;
        }
        // Capture died on its own while still wanted: bounded restart.
        restarts += 1;
        if restarts > MAX_CAPTURE_RESTARTS {
            log_info!("event=capture.give_up attempts={restarts}");
            restarts = 0;
            if let Ok(mut info) = capture.info.lock() {
                info.wanted = false;
                capture.desired.send_replace(false);
            }
            continue;
        }
        let delay = Duration::from_millis(500u64 * (1 << (restarts - 1).min(3)));
        log_info!("event=capture.restart_in gen={gen} attempt={restarts} delay_ms={}", delay.as_millis());
        tokio::time::sleep(delay).await;
    }
}

// ---------------------------------------------------------------------------
// Signaling plumbing
// ---------------------------------------------------------------------------
#[derive(Clone, Default)]
struct Signal {
    inner: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
}

impl Signal {
    fn new() -> Self {
        Self::default()
    }
    fn set(&self, tx: Option<mpsc::UnboundedSender<String>>) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = tx;
        }
    }
    fn send(&self, value: Value) {
        if let Ok(slot) = self.inner.lock() {
            if let Some(tx) = slot.as_ref() {
                let _ = tx.send(value.to_string());
            }
        }
    }
}

#[derive(Clone, Default)]
struct Cancel {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Cancel {
    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    async fn cancelled(&self) {
        while !self.is_cancelled() {
            self.notify.notified().await;
        }
    }
}

struct PeerSession {
    gen: u64,
    pc: Arc<dyn PeerConnection>,
    video: Arc<TrackLocalStaticSample>,
    /// SSRC chosen for the video track at creation; 0.21's write_sample
    /// addresses samples by (ssrc, payload_type) explicitly.
    video_ssrc: u32,
    sender: Arc<dyn RtpSender>,
    cancel: Cancel,
    pump: Option<tokio::task::JoinHandle<()>>,
}

impl PeerSession {
    async fn discard(self, reason: &str) {
        log_info!("event=peer.discard gen={} reason={reason}", self.gen);
        self.cancel.cancel();
        if let Some(mut pump) = self.pump {
            // Let the pump observe cancellation and log its final frame counts.
            if tokio::time::timeout(Duration::from_millis(500), &mut pump).await.is_err() {
                pump.abort();
            }
        }
        // pc.close() drives library transport teardown; isolate it so a
        // panic there cannot unwind into whichever host task is discarding
        // this peer (often the main session loop).
        match tokio::time::timeout(
            Duration::from_secs(3),
            isolated("peer.close", self.pc.close()),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => log_info!("event=peer.close_panic gen={} reason={reason}", self.gen),
            Err(_) => log_info!("event=peer.close_timeout gen={} reason={reason}", self.gen),
        }
    }
}

// ---------------------------------------------------------------------------
// Frame pump: replays the cached GOP, then streams live frames into one peer.
// ---------------------------------------------------------------------------
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn write_frame(
    gen: u64,
    video: &TrackLocalStaticSample,
    ssrc: u32,
    payload_type: u8,
    frame: &Frame,
    stats: &CaptureStats,
) -> bool {
    let sample = Sample {
        data: frame.data.clone(),
        duration: frame.duration,
        ..Sample::new(Instant::now())
    };
    let started = std::time::Instant::now();
    let result = video.write_sample(ssrc, payload_type, &sample, &[]).await;
    if std::env::var("SWAYRTC_DEBUG").as_deref() == Ok("1") {
        // One line per frame: everything needed to split capture/encode from
        // host dispatch. `age_ms` is how long the encoded frame sat in our
        // pipeline before it hit the wire.
        let now = epoch_ms();
        log_info!(
            "event=frame.tx gen={gen} bytes={} idr={} read_age_ms={} send_us={} ts={now}",
            frame.data.len(),
            frame.is_idr,
            now.saturating_sub(frame.read_at_ms),
            started.elapsed().as_micros()
        );
    }
    match result {
        Ok(()) => true,
        Err(e) => {
            let count = stats.write_errors.fetch_add(1, Ordering::Relaxed) + 1;
            if count <= 5 || count % 200 == 0 {
                log_info!("event=frame.write_error gen={gen} count={count} error={e}");
            }
            false
        }
    }
}

async fn pump_frames(
    gen: u64,
    video: Arc<TrackLocalStaticSample>,
    video_ssrc: u32,
    sender: Arc<dyn RtpSender>,
    frames: broadcast::Sender<Arc<Frame>>,
    gop: Arc<Mutex<GopCache>>,
    cancel: Cancel,
    stats: Arc<CaptureStats>,
) {
    let mut rx = frames.subscribe();
    // Subscribe before snapshotting the cache: duplicated frames are harmless,
    // a gap would make the decoder wait for the next keyframe.
    let cached = gop.lock().map(|g| g.snapshot()).unwrap_or_default();
    // 0.21 stamps the caller-supplied payload type on every packet and the
    // core rejects types that do not match a negotiated sender codec, so
    // resolve the negotiated H264 payload type once here (the pump only
    // starts after Connected, when negotiation has settled).
    let mut payload_type = None;
    for _ in 0..20 {
        if let Ok(params) = sender.get_parameters().await {
            payload_type = params
                .rtp_parameters
                .codecs
                .iter()
                .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case("video/H264"))
                .map(|c| c.payload_type);
            if payload_type.is_some() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(payload_type) = payload_type else {
        log_info!("event=pump.no_payload_type gen={gen} action=exit");
        return;
    };
    log_info!("event=pump.start gen={gen} cached_frames={} payload_type={payload_type}", cached.len());
    let mut written = 0u64;
    let mut written_bytes = 0u64;
    let mut first = true;
    let mut ticker = tokio::time::interval(Duration::from_secs(5));
    ticker.tick().await;
    let mut last_stat = Instant::now();
    let mut last_written = 0u64;
    let mut last_bytes = 0u64;
    for frame in cached {
        if cancel.is_cancelled() {
            return;
        }
        if write_frame(gen, &video, video_ssrc, payload_type, &frame, &stats).await {
            written += 1;
            written_bytes += frame.data.len() as u64;
            if first {
                first = false;
                log_info!("event=pump.first_frame gen={gen} source=gop_cache frame_bytes={}", frame.data.len());
            }
        }
    }
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                let now = Instant::now();
                let dt = now.duration_since(last_stat).as_secs_f64().max(0.001);
                let frames_delta = written.saturating_sub(last_written);
                let bytes_delta = written_bytes.saturating_sub(last_bytes);
                log_info!(
                    "event=pump.stats gen={gen} sent_frames={frames_delta} fps={:.1} kbps={:.0} total_frames={written}",
                    frames_delta as f64 / dt,
                    bytes_delta as f64 * 8.0 / dt / 1000.0
                );
                last_stat = now;
                last_written = written;
                last_bytes = written_bytes;
            }
            received = rx.recv() => match received {
                Ok(frame) => {
                    if write_frame(gen, &video, video_ssrc, payload_type, &frame, &stats).await {
                        written += 1;
                        written_bytes += frame.data.len() as u64;
                        if first {
                            first = false;
                            log_info!("event=pump.first_frame gen={gen} source=live frame_bytes={}", frame.data.len());
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    log_debug!("event=pump.lagged gen={gen} skipped={skipped}");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    log_info!("event=pump.stop gen={gen} frames_written={written} bytes={written_bytes}");
}


// ---------------------------------------------------------------------------
// Public IPv4 discovery and candidate advertisement.
//
// This host sits behind a carrier CGNAT that only exposes a private address on
// the LAN interface, but the mapping itself is endpoint independent AND port
// preserving (observed: external port == local source port, stable over time).
// webrtc-ice gathers its server reflexive candidates from throw away sockets,
// so the ports it advertises can never be reached from the internet.
//
// We therefore keep the normal host candidates and additionally advertise the
// discovered public IPv4 carrying the *real* local port. That address/port
// pair is exactly what the NAT forwards inbound packets to.
// ---------------------------------------------------------------------------
fn parse_xor_mapped_ipv4(pkt: &[u8]) -> Option<Ipv4Addr> {
    if pkt.len() < 20 || u16::from_be_bytes([pkt[0], pkt[1]]) != 0x0101 {
        return None;
    }
    let mut i = 20;
    while i + 4 <= pkt.len() {
        let atyp = u16::from_be_bytes([pkt[i], pkt[i + 1]]);
        let alen = u16::from_be_bytes([pkt[i + 2], pkt[i + 3]]) as usize;
        if let Some(val) = pkt.get(i + 4..i + 4 + alen) {
            if atyp == 0x0020 && val.len() >= 8 && val[1] == 0x01 {
                let cookie = 0x2112_A442u32.to_be_bytes();
                return Some(Ipv4Addr::new(
                    val[4] ^ cookie[0],
                    val[5] ^ cookie[1],
                    val[6] ^ cookie[2],
                    val[7] ^ cookie[3],
                ));
            }
        }
        i += 4 + alen + ((4 - alen % 4) % 4);
    }
    None
}

async fn stun_public_ipv4_once(host: &str, port: u16) -> Option<Ipv4Addr> {
    use tokio::net::{lookup_host, UdpSocket};
    let addr = match lookup_host((host, port)).await {
        Ok(mut it) => it.find(|a| a.is_ipv4())?,
        Err(_) => return None,
    };
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u32)
        .unwrap_or(0x5EED);
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
    req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
    for (k, b) in req[8..20].iter_mut().enumerate() {
        *b = nanos.to_le_bytes()[k % 4];
    }
    sock.send_to(&req, addr).await.ok()?;
    let mut buf = [0u8; 1024];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut buf))
        .await
        .ok()?
        .ok()?;
    parse_xor_mapped_ipv4(&buf[..n])
}

/// Set of recently observed public IPv4 addresses, each valid until it expires.
///
/// The carrier hands out more than one egress address and switches between them
/// over time (observed alternating between two addresses over minutes), while
/// keeping the source port. Advertising every address seen recently lets the
/// viewer reach us whichever one is active right now.
pub type PublicIps = Arc<RwLock<Vec<(Ipv4Addr, Instant)>>>;

fn note_public_ip(store: &PublicIps, ip: Ipv4Addr) {
    let mut guard = write_or_recover("public_ips.note", store.write());
    if let Some(entry) = guard.iter_mut().find(|(a, _)| *a == ip) {
        entry.1 = Instant::now();
    } else {
        guard.push((ip, Instant::now()));
        while guard.len() > 4 {
            guard.remove(0);
        }
    }
}

async fn discover_public_ips(store: PublicIps) {
    const SERVERS: [(&str, u16); 3] = [
        ("stun.cloudflare.com", 3478),
        ("stun.l.google.com", 19302),
        ("stun.nextcloud.com", 443),
    ];
    let mut index = 0usize;
    loop {
        for _ in 0..2 {
            let (host, port) = SERVERS[index % SERVERS.len()];
            index = index.wrapping_add(1);
            if let Some(ip) = stun_public_ipv4_once(host, port).await {
                let known = read_or_recover("public_ips.discover_read", store.read())
                    .iter()
                    .any(|(a, _)| *a == ip);
                note_public_ip(&store, ip);
                if !known {
                    log_info!(
                        "event=public_ip.stun ip={ip} known_ips={}",
                        read_or_recover("public_ips.discover_len", store.read()).len()
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        {
            let mut guard = write_or_recover("public_ips.retain", store.write());
            guard.retain(|(_, at)| at.elapsed() < Duration::from_secs(900));
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

/// Spawn `discover_public_ips` under `supervise_task` (audit C-12, extending
/// the C-9 supervision from 56c3b3c).  The lock helpers inside the loop
/// already recover from poisoning, but any other panic (STUN socket / parse
/// path) used to kill the bare spawned task silently: the JoinHandle was
/// discarded, so public-IP refresh stopped for the process lifetime while
/// the host kept advertising a stale set.  Supervision respawns it; the
/// store is shared, so a respawn resumes refreshing the same set.
fn spawn_public_ip_discovery(
    store: PublicIps,
    shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(supervise_task("public_ip_discovery", shutdown, move || {
        let store = store.clone();
        tokio::spawn(discover_public_ips(store))
    }))
}

fn is_non_routable_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast()
}

/// Build an additional candidate line that points at the public IPv4 while
/// keeping the real local port (the NAT preserves source ports 1:1).
fn public_variant(candidate: &str, public: Ipv4Addr) -> Option<String> {
    let mut parts: Vec<String> = candidate.split(' ').map(str::to_owned).collect();
    if parts.len() < 8 {
        return None;
    }
    let foundation = parts[0].strip_prefix("candidate:")?.to_owned();
    if !candidate.contains(" typ host") {
        return None;
    }
    let addr: Ipv4Addr = parts[4].parse().ok()?;
    if !is_non_routable_v4(addr) {
        return None;
    }
    // Use a distinct foundation: receivers prune same-foundation candidates as
    // redundant, and these two differ by base address.
    parts[0] = format!("candidate:{}", foundation.parse::<u64>().ok()?.wrapping_add(1));
    parts[4] = public.to_string();
    Some(parts.join(" "))
}

// ---------------------------------------------------------------------------
// ICE server configuration.
//
// Direct UDP is always preferred; Cloudflare TURN (credentials issued by the
// local Bun server at /api/ice) is only a fallback for symmetric-NAT pairs that
// STUN cannot connect.  The config is cached for 30 minutes because the TURN
// credentials expire after six hours; failures never become fatal: the host
// keeps running with STUN-only, and the public-IPv4 candidate advertisement is
// unaffected.
// ---------------------------------------------------------------------------
const ICE_CONFIG_TTL: Duration = Duration::from_secs(30 * 60);
const ICE_CONFIG_REFRESH: Duration = Duration::from_secs(20 * 60);
const ICE_HTTP_TIMEOUT: Duration = Duration::from_secs(4);

fn default_stun_servers() -> Vec<RTCIceServer> {
    vec![RTCIceServer {
        urls: vec![
            "stun:stun.cloudflare.com:3478".into(),
            "stun:stun.l.google.com:19302".into(),
        ],
        ..Default::default()
    }]
}

/// http base for /api/ice: SWAYRTC_HTTP_BASE, else derived from the signaling
/// URL (ws://127.0.0.1:8777/ws/host -> http://127.0.0.1:8777).
fn http_base_from_env(signaling: &str) -> Option<String> {
    if let Ok(value) = std::env::var("SWAYRTC_HTTP_BASE") {
        let value = value.trim().to_string();
        if value.starts_with("https://") {
            log_info!("event=ice.config_skipped reason=https_base_unsupported");
            return None;
        }
        return Some(value.trim_end_matches('/').to_string());
    }
    let rest = signaling.strip_prefix("ws://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.is_empty() {
        return None;
    }
    Some(format!("http://{authority}"))
}

fn decode_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < body.len() {
        let Some(offset) = body[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = String::from_utf8_lossy(&body[i..i + offset]).to_string();
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        i += offset + 2;
        if size == 0 || i + size > body.len() {
            break;
        }
        out.extend_from_slice(&body[i..i + size]);
        i += size + 2;
    }
    out
}

fn servers_from_json(body: &[u8]) -> Result<(Vec<RTCIceServer>, bool, usize)> {
    let value: Value = serde_json::from_slice(body).context("parsing /api/ice json")?;
    let Some(list) = value.get("iceServers").and_then(Value::as_array) else {
        bail!("/api/ice response has no iceServers");
    };
    let mut servers = Vec::new();
    let mut turn = false;
    let mut dropped = 0usize;
    for entry in list {
        let urls: Vec<String> = match entry.get("urls") {
            Some(Value::String(url)) => vec![url.clone()],
            Some(Value::Array(items)) => items.iter().filter_map(|u| u.as_str().map(str::to_owned)).collect(),
            _ => Vec::new(),
        };
        let username = entry.get("username").and_then(Value::as_str).unwrap_or("").to_string();
        let credential = entry.get("credential").and_then(Value::as_str).unwrap_or("").to_string();
        let has_credentials = !username.is_empty() && !credential.is_empty();
        let mut kept = Vec::new();
        for url in urls {
            if url.starts_with("turn:") || url.starts_with("turns:") {
                // TURN over TCP/TLS variants are dropped instead of advertised:
                // UDP relay is the proven path for this host (kept from the
                // 0.12 era; revisit only with a real-device session).
                let udp = url.starts_with("turn:")
                    && (url.contains("transport=udp") || !url.contains("transport="));
                if !udp || !has_credentials {
                    dropped += 1;
                    continue;
                }
                turn = true;
                kept.push(url);
            } else if url.starts_with("stun:") {
                kept.push(url);
            } else {
                dropped += 1;
            }
        }
        if !kept.is_empty() {
            servers.push(RTCIceServer {
                urls: kept,
                username,
                credential,
            });
        }
    }
    if servers.is_empty() {
        bail!("/api/ice response had no usable ice servers");
    }
    Ok((servers, turn, dropped))
}

async fn fetch_ice_servers(base: &str, token: &str) -> Result<(Vec<RTCIceServer>, bool, usize)> {
    let authority = base.strip_prefix("http://").unwrap_or(base);
    let mut stream = TcpStream::connect(authority)
        .await
        .with_context(|| format!("connecting to {authority}"))?;
    let request = format!(
        "GET /api/ice HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.context("sending /api/ice request")?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = stream.read(&mut chunk).await.context("reading /api/ice response")?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        if raw.len() > 128 * 1024 {
            bail!("/api/ice response too large");
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("/api/ice response missing headers")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = &raw[split + 4..];
    let status = head.lines().next().unwrap_or("").to_string();
    if !status.contains(" 200") {
        bail!("/api/ice returned {status}");
    }
    let chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    let body = if chunked { decode_chunked(body) } else { body.to_vec() };
    servers_from_json(&body)
}

struct IceConfigCache {
    http_base: Option<String>,
    token: String,
    inner: tokio::sync::Mutex<IceConfigState>,
    /// Set while a short retry is scheduled after a failed /api/ice fetch.
    retry_pending: AtomicBool,
}

/// RAII backstop for `IceConfigCache::retry_pending` (residual follow-up
/// to audit C-12).  The one-shot retry task used to clear the flag with a
/// bare `store(false)` partway through its body: any exit that skipped
/// that store — a panic unwinding the task, or the task being aborted —
/// left `retry_pending` set for the rest of the process lifetime, and
/// `schedule_retry` early-returned forever after, so a transient TURN
/// fetch failure was never retried again.  The guard makes clearing the
/// flag a property of the task's lifetime instead of one statement:
/// `release()` clears it on the normal path (before the retry refresh
/// runs, so a failure inside that refresh can schedule the next retry),
/// and `Drop` clears it on every other exit path.
struct RetryPendingGuard {
    cache: Arc<IceConfigCache>,
    armed: bool,
}

impl RetryPendingGuard {
    fn new(cache: Arc<IceConfigCache>) -> Self {
        Self { cache, armed: true }
    }

    /// Clear the flag now and disarm the guard (normal path).
    fn release(mut self) {
        self.cache.retry_pending.store(false, Ordering::SeqCst);
        self.armed = false;
    }
}

impl Drop for RetryPendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cache.retry_pending.store(false, Ordering::SeqCst);
        }
    }
}

#[derive(Default)]
struct IceConfigState {
    servers: Vec<RTCIceServer>,
    fetched_at: Option<Instant>,
    turn: bool,
}

impl IceConfigCache {
    fn new(http_base: Option<String>, token: String) -> Self {
        Self {
            http_base,
            token,
            inner: tokio::sync::Mutex::new(IceConfigState::default()),
            retry_pending: AtomicBool::new(false),
        }
    }

    /// Returns the current ICE server list.  Fresh cache: instant.  Stale but
    /// non-empty: return at once and refresh in the background.  Empty: fetch
    /// now (bounded) and fall back to STUN on failure.
    async fn servers(self: &Arc<Self>) -> Vec<RTCIceServer> {
        let cached = {
            let guard = self.inner.lock().await;
            (guard.servers.clone(), guard.fetched_at.map(|at| at.elapsed()))
        };
        match cached {
            (servers, Some(age)) if !servers.is_empty() => {
                if age >= ICE_CONFIG_TTL {
                    self.spawn_refresh("stale");
                }
                servers
            }
            _ => self.refresh_now("initial").await,
        }
    }

    /// Panic-isolated variant of `servers()` for callers polled by the
    /// main task (residual audit B-6).  `servers()` drives the /api/ice
    /// HTTP + chunked + JSON parse path inline; a panic there used to
    /// unwind through `main()` at startup and kill the host before it
    /// ever served.  On a caught panic this degrades to STUN-only —
    /// the same fallback `refresh_now` installs on an ordinary fetch
    /// error — and records `fetched_at`, so the next caller does not
    /// immediately re-enter the panicking fetch on the same path; the
    /// supervised periodic maintenance retries the fetch later.
    async fn servers_isolated(self: &Arc<Self>) -> Vec<RTCIceServer> {
        self.servers_or_stun_on_panic(self.servers()).await
    }

    /// Core of `servers_isolated`, split out so tests can drive the
    /// panic branch with a panicking future through the production
    /// fallback path.
    async fn servers_or_stun_on_panic(
        self: &Arc<Self>,
        fut: impl std::future::Future<Output = Vec<RTCIceServer>>,
    ) -> Vec<RTCIceServer> {
        match isolated("ice.servers", fut).await {
            Ok(servers) => servers,
            Err(_) => self.stun_fallback().await,
        }
    }

    /// Installs (when empty) and returns the STUN-only fallback list,
    /// mirroring the error arms of `refresh_now`.
    async fn stun_fallback(self: &Arc<Self>) -> Vec<RTCIceServer> {
        let mut guard = self.inner.lock().await;
        if guard.servers.is_empty() {
            guard.servers = default_stun_servers();
            guard.fetched_at = Some(Instant::now());
        }
        log_info!(
            "event=ice.config_failed reason=panic_isolated fallback=stun_only servers={}",
            guard.servers.len()
        );
        guard.servers.clone()
    }

    fn spawn_refresh(self: &Arc<Self>, reason: &'static str) {
        let cache = self.clone();
        tokio::spawn(async move {
            // One-shot: a panic in refresh_now (fetch / parse path) must
            // not die silently with the task — isolated() logs it.  The
            // lost refresh itself is recovered by the supervised periodic
            // maintenance (see spawn_maintenance).
            let _ = isolated("ice.spawn_refresh", cache.refresh_now(reason)).await;
        });
    }

    async fn refresh_now(self: &Arc<Self>, reason: &'static str) -> Vec<RTCIceServer> {
        let Some(base) = self.http_base.clone() else {
            let mut guard = self.inner.lock().await;
            if guard.servers.is_empty() {
                guard.servers = default_stun_servers();
                guard.fetched_at = Some(Instant::now());
            }
            log_info!("event=ice.config_disabled reason=no_http_base fallback=stun");
            return guard.servers.clone();
        };
        let mut guard = self.inner.lock().await;
        match tokio::time::timeout(ICE_HTTP_TIMEOUT, fetch_ice_servers(&base, &self.token)).await {
            Ok(Ok((servers, turn, dropped))) => {
                log_info!(
                    "event=ice.config source={base}/api/ice reason={reason} turn={turn} servers={} dropped_urls={dropped}",
                    servers.len()
                );
                guard.servers = servers;
                guard.fetched_at = Some(Instant::now());
                guard.turn = turn;
            }
            Ok(Err(e)) => {
                log_info!("event=ice.config_failed reason={reason} error={e:#} fallback=stun_only retry_in_ms=60000");
                if guard.servers.is_empty() {
                    guard.servers = default_stun_servers();
                    guard.fetched_at = Some(Instant::now());
                }
                drop(guard);
                self.schedule_retry();
                return self.inner.lock().await.servers.clone();
            }
            Err(_) => {
                log_info!("event=ice.config_failed reason={reason} error=timeout fallback=stun_only retry_in_ms=60000");
                if guard.servers.is_empty() {
                    guard.servers = default_stun_servers();
                    guard.fetched_at = Some(Instant::now());
                }
                drop(guard);
                self.schedule_retry();
                return self.inner.lock().await.servers.clone();
            }
        }
        guard.servers.clone()
    }

    /// TURN credentials are worth retrying soon after a transient failure; the
    /// flag keeps a burst of peer creations from queueing several retries.
    fn schedule_retry(self: &Arc<Self>) {
        self.schedule_retry_with_delay(Duration::from_secs(60));
    }

    /// Body of `schedule_retry`, split out so tests can drive it with a
    /// short delay.  The spawned task holds a `RetryPendingGuard` for its
    /// whole lifetime: the flag is released just before the retry refresh
    /// on the normal path, and the guard's `Drop` releases it on any
    /// other exit (panic unwind, abort), so this one-shot can never wedge
    /// `retry_pending` and suppress every future retry.
    fn schedule_retry_with_delay(self: &Arc<Self>, delay: Duration) {
        if self.retry_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let cache = self.clone();
        tokio::spawn(async move {
            let guard = RetryPendingGuard::new(cache.clone());
            tokio::time::sleep(delay).await;
            guard.release();
            let _ = cache.refresh_now("retry").await;
        });
    }

    /// Warm the cache at startup (await) and refresh it periodically so the TURN
    /// credentials never expire under a long-lived peer.
    ///
    /// Supervised (audit C-12, extending the C-9 supervision from 56c3b3c):
    /// the bare spawn used to discard the JoinHandle, so a panic inside
    /// `refresh_now` (fetch / parse path) killed periodic refresh silently
    /// and the TURN credentials expired under a long-lived host.
    /// `supervise_task` respawns the loop on any exit; a respawn simply
    /// waits out the next refresh interval, so no duplicate fetch storm.
    /// One-shot spawns (`spawn_refresh` / `schedule_retry`) are deliberately
    /// NOT supervised: supervise_task respawns on normal exit too, which
    /// would turn a one-shot refresh into an infinite one — a lost one-shot
    /// is recovered by this supervised periodic loop instead.  The one
    /// piece of state a one-shot owns, `retry_pending`, is instead guarded
    /// by `RetryPendingGuard`, whose Drop releases the flag on any exit
    /// path so a panicking retry cannot suppress all future retries.
    fn spawn_maintenance(
        self: &Arc<Self>,
        shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let cache = self.clone();
        tokio::spawn(supervise_task("ice_maintenance", shutdown, move || {
            let cache = cache.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(ICE_CONFIG_REFRESH).await;
                    let _ = cache.refresh_now("periodic").await;
                }
            })
        }))
    }
}

// ---------------------------------------------------------------------------
// ICE path diagnostics: which candidate pair actually carried the media.
// ---------------------------------------------------------------------------
fn candidate_type_short(debug_name: &str) -> String {
    match debug_name {
        "Host" => "host",
        "ServerReflexive" => "srflx",
        "PeerReflexive" => "prflx",
        "Relay" => "relay",
        other => other,
    }
    .to_string()
}

async fn log_ice_path(pc: Arc<dyn PeerConnection>, gen: u64) {
    // Sample after media has actually flowed: right at Connected every pair has
    // zero bytes and the winner is not yet meaningful.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let report = pc.get_stats(Instant::now(), StatsSelector::None).await;
    let mut local_types: HashMap<String, String> = HashMap::new();
    let mut remote_types: HashMap<String, String> = HashMap::new();
    for item in report.iter() {
        match item {
            RTCStatsReportEntry::LocalCandidate(candidate) => {
                local_types.insert(item.id().to_string(), candidate_type_short(&format!("{:?}", candidate.candidate_type)));
            }
            RTCStatsReportEntry::RemoteCandidate(candidate) => {
                remote_types.insert(item.id().to_string(), candidate_type_short(&format!("{:?}", candidate.candidate_type)));
            }
            _ => {}
        }
    }
    let mut best: Option<(i64, bool, String, f64, u64, u64, String, String)> = None;
    for item in report.iter() {
        if let RTCStatsReportEntry::IceCandidatePair(pair) = item {
            // Prefer a nominated pair, then the one actually carrying media.
            let score = (pair.nominated as i64) * 1_000_000_000_000 + pair.bytes_sent as i64;
            if best.as_ref().map(|current| score > current.0).unwrap_or(true) {
                best = Some((
                    score,
                    pair.nominated,
                    format!("{:?}", pair.state),
                    pair.current_round_trip_time,
                    pair.bytes_sent,
                    pair.bytes_received,
                    pair.local_candidate_id.clone(),
                    pair.remote_candidate_id.clone(),
                ));
            }
        }
    }
    match best {
        Some((_, nominated, state, rtt, sent, received, local_id, remote_id)) => {
            let local = local_types.get(&local_id).cloned().unwrap_or_else(|| "unknown".to_string());
            let remote = remote_types.get(&remote_id).cloned().unwrap_or_else(|| "unknown".to_string());
            log_info!(
                "event=ice.path gen={gen} local={local} remote={remote} nominated={nominated} state={state} rtt_ms={:.1} bytes_sent={sent} bytes_recv={received}",
                rtt * 1000.0
            );
            if debug_enabled() {
                for item in report.iter() {
                    let id = item.id();
                    match item {
                        RTCStatsReportEntry::IceCandidatePair(pair) => log_debug!(
                            "event=ice.pair id={id} local={} remote={} nominated={} state={:?} rtt_ms={:.1} sent={} recv={}",
                            pair.local_candidate_id,
                            pair.remote_candidate_id,
                            pair.nominated,
                            pair.state,
                            pair.current_round_trip_time * 1000.0,
                            pair.bytes_sent,
                            pair.bytes_received
                        ),
                        RTCStatsReportEntry::LocalCandidate(candidate) => log_debug!(
                            "event=ice.candidate side=local id={id} type={:?} ip={} port={} proto={:?}",
                            candidate.candidate_type,
                            candidate.address.as_deref().unwrap_or(""),
                            candidate.port,
                            candidate.relay_protocol
                        ),
                        RTCStatsReportEntry::RemoteCandidate(candidate) => log_debug!(
                            "event=ice.candidate side=remote id={id} type={:?} ip={} port={} proto={:?}",
                            candidate.candidate_type,
                            candidate.address.as_deref().unwrap_or(""),
                            candidate.port,
                            candidate.relay_protocol
                        ),
                        _ => {}
                    }
                }
            }
        }
        None => log_debug!("event=ice.path gen={gen} no_candidate_pairs"),
    }
}


/// Fresh (media engine, interceptor registry, setting engine) for one
/// PeerConnection. 0.21's builder consumes all three and the registry is
/// not Clone, so this runs per peer; it is also run once at startup so
/// configuration failures surface before the first offer.
fn webrtc_config() -> Result<(MediaEngine, Registry, SettingEngine)> {
    let mut media = MediaEngine::default();
    media.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    // DTLS fix (SWAYRTC-DTLS-DIAG-2026-12-03 sec.5-1): the SRTP stack
    // panicked (generic-array 32 vs 16) when SRTP_AEAD_AES_256_GCM was
    // negotiated. Exclude the 256-GCM profile on the host so no client can
    // negotiate it; kept across the 0.21 migration until a real-device
    // session proves the new stack handles it.
    let setting_engine = SettingEngineBuilder::new()
        .with_srtp_protection_profiles(vec![
            SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
            SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_80,
            SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_32,
        ])
        .build();
    Ok((media, registry, setting_engine))
}

/// Per-peer event handler (0.21 replaces the on_* callback registrations
/// with this trait). Holds everything the old closures captured.
struct PeerHandler {
    gen: u64,
    signal: Signal,
    public_ips: PublicIps,
    advertised: AtomicU64,
    relay_only: bool,
    evt_tx: mpsc::UnboundedSender<Event>,
    input_tx: mpsc::Sender<Value>,
    last_button_seq: Arc<Mutex<HashMap<u64, u64>>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PeerHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        let gen = self.gen;
        let Ok(data) = event.candidate.to_json() else {
            return;
        };
        let text = data.candidate.clone();
        if text.is_empty() {
            return;
        }
        // Poison here must not wedge candidate advertisement for this peer:
        // recover the guard and advertise with the last known set (audit C-11).
        let seen: Vec<Ipv4Addr> =
            read_or_recover("public_ips.on_ice_candidate", self.public_ips.read())
                .iter()
                .map(|(ip, _)| *ip)
                .collect();
        if self.advertised.fetch_add(1, Ordering::Relaxed) == 0 {
            // Per-peer advertisement summary: proves a re-created peer
            // registers its own candidate handler and that the public IPv4
            // set is advertised again.
            log_info!(
                "event=ice.advertise gen={gen} public_ips={} {:?}",
                seen.len(),
                seen
            );
        }
        if text.contains(" typ relay") {
            // TURN fallback is actually available: relay candidate gathered.
            log_info!("event=ice.relay_candidate gen={gen} {text}");
        } else if self.relay_only {
            log_debug!("event=ice.local_skipped gen={gen} reason=relay_only");
            return;
        } else {
            log_debug!("event=ice.local gen={gen} {text}");
        }
        self.signal
            .send(json!({ "type": "candidate", "candidate": data.clone() }));
        for public in seen {
            if let Some(extra) = public_variant(&text, public) {
                let mut copy = data.clone();
                copy.candidate = extra.clone();
                log_debug!("event=ice.local_public gen={gen} {extra}");
                self.signal
                    .send(json!({ "type": "candidate", "candidate": copy }));
            }
        }
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        log_debug!("event=ice.state gen={} state={state:?}", self.gen);
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        log_debug!("event=ice.gathering gen={} state={state:?}", self.gen);
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        log_info!("event=pc.state gen={} state={state}", self.gen);
        let _ = self.evt_tx.send(Event::PeerStatus {
            gen: self.gen,
            state,
        });
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        // Three channels: "control" is reliable/ordered (keys, wheel,
        // text - losing a keyup leaves the key held down), "motion" is
        // unreliable/unordered (newest pointer position wins) and
        // "buttons" is reliable but unordered, so a retransmitted click
        // cannot hold up the next one.
        let label = match dc.label().await {
            Ok(label) => label,
            Err(_) => return,
        };
        if label != "control" && label != "motion" && label != "buttons" {
            let _ = dc.close().await;
            return;
        }
        log_info!("event=datachannel.open label={label}");
        let input_tx = self.input_tx.clone();
        let last_button_seq = self.last_button_seq.clone();
        // 0.21 delivers messages by polling the channel; one task per
        // channel replaces the old on_message callback.
        tokio::spawn(async move {
            let is_motion = label == "motion";
            while let Some(event) = dc.poll().await {
                let DataChannelEvent::OnMessage(msg) = event else {
                    continue;
                };
                if msg.data.len() > 512 {
                    continue;
                }
                let Ok(value) = serde_json::from_slice::<Value>(&msg.data) else {
                    continue;
                };
                let Some(kind) = value.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if kind == "ping" {
                    // Latency probe: echo the viewer's timestamp untouched.
                    let t = value.get("t").cloned().unwrap_or(json!(0));
                    let _ = dc
                        .send_text(&format!(r#"{{"type":"pong","t":{t}}}"#))
                        .await;
                    continue;
                }
                if is_motion && kind != "move" {
                    continue;
                }
                if label == "buttons" {
                    // Unordered delivery: a retransmitted click can land
                    // after a newer one. Keep the newest sequence per
                    // button so a stale event cannot leave it stuck.
                    if kind != "button" {
                        continue;
                    }
                    let seq = value.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    let button = value.get("button").and_then(|v| v.as_u64()).unwrap_or(0);
                    let mut last =
                        lock_or_recover("input.last_button_seq", last_button_seq.lock());
                    let entry = last.entry(button).or_insert(0);
                    if seq != 0 && seq <= *entry {
                        continue;
                    }
                    if seq != 0 {
                        *entry = seq;
                    }
                }
                if matches!(kind, "move" | "button" | "wheel" | "key" | "text") {
                    // The viewer stamps input with its Date.now(); both ends
                    // share this clock, so this is the real one way input
                    // latency of the data channel plus host dispatch.
                    if std::env::var("SWAYRTC_DEBUG").as_deref() == Ok("1") {
                        let now = epoch_ms() as i64;
                        match value.get("t").and_then(Value::as_i64) {
                            Some(t) => eprintln!(
                                "[swayrtc-host] event=input.recv kind={kind} age_ms={} ts={now}",
                                now - t
                            ),
                            None => eprintln!(
                                "[swayrtc-host] event=input.recv kind={kind} ts={now}"
                            ),
                        }
                    }
                    if is_motion {
                        // Stale motion is disposable; never stall the
                        // WebRTC callback waiting for mouse movements.
                        let _ = input_tx.try_send(value);
                    } else {
                        // Reliable control events must not be silently
                        // dropped when the input queue fills up.
                        let _ = input_tx.send(value).await;
                    }
                }
            }
            log_debug!("event=datachannel.closed label={label}");
        });
    }
}

// ---------------------------------------------------------------------------
// Host state machine
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq)]
enum HostState {
    Idle,
    Negotiating,
    Connected,
    Degraded,
}

impl std::fmt::Display for HostState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            HostState::Idle => "idle",
            HostState::Negotiating => "negotiating",
            HostState::Connected => "connected",
            HostState::Degraded => "degraded",
        })
    }
}

enum Event {
    PeerStatus {
        gen: u64,
        state: RTCPeerConnectionState,
    },
    NegotiationTimeout {
        epoch: u64,
    },
    DegradedExpired {
        epoch: u64,
    },
    /// The frame pump for `gen` finished (or panicked) while the peer was
    /// still Connected: video is frozen and no peer-state change will ever
    /// recover it, so the host must reap the peer itself (audit C-10).
    PumpDied {
        gen: u64,
    },
}

enum SessionEnd {
    Closed(&'static str),
    Reconnect,
    Shutdown,
}

impl SessionEnd {
    fn reason(&self) -> &'static str {
        match self {
            SessionEnd::Closed(reason) => reason,
            SessionEnd::Reconnect => "reconnect_requested",
            SessionEnd::Shutdown => "shutdown",
        }
    }
}

struct Host {
    /// Recently observed public IPv4 addresses used to advertise reachable
    /// host candidates through the carrier NAT (the LAN address alone is
    /// useless to a remote viewer, and the carrier alternates egress IPs).
    public_ips: PublicIps,
    /// STUN + Cloudflare TURN credential cache for RTCPeerConnection setup.
    ice: Arc<IceConfigCache>,
    signal: Signal,
    capture: CaptureManager,
    evt_tx: mpsc::UnboundedSender<Event>,
    peer: Option<PeerSession>,
    state: HostState,
    gen: u64,
    timer_epoch: u64,
    pending_candidates: Vec<RTCIceCandidateInit>,
    reconnect_wanted: bool,
    viewer_epoch: Arc<AtomicU64>,
    viewer_grace: Duration,
    disconnected_grace: Duration,
    failed_grace: Duration,
}

impl Host {
    fn new(
        capture: CaptureManager,
        evt_tx: mpsc::UnboundedSender<Event>,
        public_ips: PublicIps,
        ice: Arc<IceConfigCache>,
    ) -> Result<Self> {
        // 0.21 consumes the media/setting engines and the interceptor
        // registry per PeerConnection (the registry is not Clone), so they
        // are built fresh in create_peer. Build once here anyway so a
        // configuration panic/error still fails startup, as before.
        let _ = webrtc_config()?;
        Ok(Self {
            public_ips,
            ice,
            signal: Signal::new(),
            capture,
            evt_tx,
            peer: None,
            state: HostState::Idle,
            gen: 0,
            timer_epoch: 0,
            pending_candidates: Vec::new(),
            reconnect_wanted: false,
            viewer_epoch: Arc::new(AtomicU64::new(0)),
            // How long the current capture may outlive its viewer while waiting
            // for the reconnect offer.  Long enough to hand a still-warm encoder
            // to a reloading browser, short enough that nothing lingers.
            viewer_grace: env_ms("SWAYRTC_VIEWER_GRACE_MS", 800),
            disconnected_grace: env_ms("SWAYRTC_DISCONNECTED_GRACE_MS", 6_000),
            failed_grace: env_ms("SWAYRTC_FAILED_GRACE_MS", 2_000),
        })
    }

    /// Panic-isolated variant of `new` for the main-task startup path
    /// (residual audit B-7).  `new` is synchronous webrtc-rs
    /// initialization (codec registration, interceptor registry, API
    /// build), so the async `isolated()` cannot wrap it — there is no
    /// future to poll — but `catch_unwind` can.  A panic inside the
    /// library initialization used to unwind through `main()` as a raw
    /// panic; here it is converted into an ordinary startup error, so
    /// startup fails cleanly (non-zero exit with the panic message in
    /// the error chain) instead of unwinding.  Unlike the session-level
    /// isolations there is no degraded mode to fall back to: without a
    /// `Host` there is nothing to serve with, so failing startup is the
    /// correct outcome.
    fn new_isolated(
        capture: CaptureManager,
        evt_tx: mpsc::UnboundedSender<Event>,
        public_ips: PublicIps,
        ice: Arc<IceConfigCache>,
    ) -> Result<Self> {
        Self::from_caught_new(isolated_sync_result("host.new", move || {
            Self::new(capture, evt_tx, public_ips, ice)
        }))
    }

    /// Core of `new_isolated`, split out so tests can drive the panic
    /// branch through the production conversion path.
    fn from_caught_new(caught: std::result::Result<Result<Self>, String>) -> Result<Self> {
        match caught {
            Ok(result) => result,
            Err(message) => Err(anyhow::anyhow!(
                "host initialization panicked: {message}"
            )),
        }
    }

    fn set_state(&mut self, next: HostState) {
        if self.state != next {
            log_info!("event=state from={} to={} gen={}", self.state, next, self.gen);
            self.state = next;
        }
    }

    fn cancel_timers(&mut self) {
        self.timer_epoch += 1;
    }

    fn schedule(&mut self, delay: Duration, make: impl FnOnce(u64) -> Event) {
        self.timer_epoch += 1;
        let epoch = self.timer_epoch;
        let event = make(epoch);
        let evt_tx = self.evt_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = evt_tx.send(event);
        });
    }

    /// Keeps capture alive for `viewer_grace`; if the viewer has not come back
    /// with a new offer by then, the whole process group is killed.
    fn schedule_capture_stop(&mut self, reason: &'static str) {
        let epoch = self.viewer_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let viewer_epoch = self.viewer_epoch.clone();
        let capture = self.capture.clone();
        let grace = self.viewer_grace;
        log_info!("event=capture.idle_timer reason={reason} grace_ms={}", grace.as_millis());
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            if viewer_epoch.load(Ordering::SeqCst) == epoch {
                capture.stop(reason).await;
            } else {
                log_debug!("event=capture.idle_timer_cancelled reason={reason}");
            }
        });
    }

    async fn close_peer(&mut self, reason: &str) {
        if let Some(peer) = self.peer.take() {
            peer.discard(reason).await;
        }
    }

    async fn handle_message(&mut self, raw: &str) {
        let data: Value = match serde_json::from_str(raw) {
            Ok(value) => value,
            Err(_) => {
                log_debug!("event=signaling.invalid_json bytes={}", raw.len());
                return;
            }
        };
        match data["type"].as_str().unwrap_or("") {
            "offer" => self.handle_offer(&data).await,
            "candidate" => self.handle_candidate(&data).await,
            "reset" => {
                log_info!("event=signaling.reset");
                self.reset_viewer("server_reset").await;
            }
            "ping" => {}
            "pong" => log_debug!("event=signaling.pong"),
            "status" => log_debug!(
                "event=signaling.status host={} viewer={}",
                data["host"],
                data["viewer"]
            ),
            other => log_debug!("event=signaling.unknown type={other}"),
        }
    }

    async fn handle_offer(&mut self, data: &Value) {
        let Some(sdp) = data.get("sdp") else {
            log_info!("event=offer.invalid reason=missing_sdp");
            return;
        };
        let offer: RTCSessionDescription = match serde_json::from_value(sdp.clone()) {
            Ok(value) => value,
            Err(e) => {
                log_info!("event=offer.invalid error={e}");
                return;
            }
        };
        self.cancel_timers();
        self.gen += 1;
        let gen = self.gen;
        // Any pending idle-stop belongs to the previous viewer: cancel it and
        // hand the warm capture over to this offer instead of restarting it.
        self.viewer_epoch.fetch_add(1, Ordering::SeqCst);
        log_info!("event=offer.recv gen={gen} sdp_bytes={}", offer.sdp.len());
        self.close_peer("replaced").await;
        self.capture.start();
        let peer = match self.create_peer(gen).await {
            Ok(peer) => peer,
            Err(e) => {
                log_info!("event=peer.create_failed gen={gen} error={e:#}");
                self.signal.send(json!({ "type": "error", "message": format!("peer setup failed: {e:#}") }));
                self.set_state(HostState::Idle);
                self.schedule_capture_stop("peer_create_failed");
                return;
            }
        };
        let pc = peer.pc.clone();
        if let Err(e) = pc.set_remote_description(offer).await {
            log_info!("event=offer.remote_description_failed gen={gen} error={e}");
            peer.discard("remote_description").await;
            self.set_state(HostState::Idle);
            self.schedule_capture_stop("offer_failed");
            return;
        }
        for candidate in self.pending_candidates.drain(..) {
            if let Err(e) = pc.add_ice_candidate(candidate).await {
                log_info!("event=ice.add_failed gen={gen} source=buffered error={e}");
            }
        }
        let answer = match pc.create_answer(None).await {
            Ok(answer) => answer,
            Err(e) => {
                log_info!("event=answer.create_failed gen={gen} error={e}");
                peer.discard("create_answer").await;
                self.set_state(HostState::Idle);
                self.schedule_capture_stop("answer_failed");
                return;
            }
        };
        if let Err(e) = pc.set_local_description(answer).await {
            log_info!("event=answer.local_description_failed gen={gen} error={e}");
            peer.discard("local_description").await;
            self.set_state(HostState::Idle);
            self.schedule_capture_stop("answer_failed");
            return;
        }
        let Some(local) = pc.local_description().await else {
            log_info!("event=answer.missing gen={gen}");
            peer.discard("missing_answer").await;
            self.set_state(HostState::Idle);
            self.schedule_capture_stop("answer_failed");
            return;
        };
        log_info!("event=answer.sent gen={gen} sdp_bytes={}", local.sdp.len());
        self.signal.send(json!({ "type": "answer", "sdp": local }));
        self.peer = Some(peer);
        self.set_state(HostState::Negotiating);
        self.schedule(NEGOTIATION_TIMEOUT, |epoch| Event::NegotiationTimeout { epoch });
    }

    async fn handle_candidate(&mut self, data: &Value) {
        let Some(object) = data.get("candidate") else {
            return;
        };
        let candidate = match serde_json::from_value::<RTCIceCandidateInit>(object.clone()) {
            Ok(candidate) => candidate,
            Err(_) => {
                log_debug!("event=ice.invalid");
                return;
            }
        };
        match self.peer.as_ref() {
            Some(peer) => {
                log_debug!("event=ice.remote gen={} {}", peer.gen, candidate.candidate);
                if let Err(e) = peer.pc.add_ice_candidate(candidate).await {
                    log_info!("event=ice.add_failed gen={} error={e}", peer.gen);
                }
            }
            None => {
                // Candidates can race ahead of the offer; buffer them (bounded).
                if self.pending_candidates.len() < 64 {
                    self.pending_candidates.push(candidate);
                }
            }
        }
    }

    async fn handle_event(&mut self, event: Event) {
        match event {
            Event::PeerStatus { gen, state } => self.handle_peer_state(gen, state).await,
            Event::NegotiationTimeout { epoch } => {
                if epoch != self.timer_epoch || self.state == HostState::Connected {
                    return;
                }
                log_info!("event=negotiation.timeout gen={} state={}", self.gen, self.state);
                self.close_peer("negotiation_timeout").await;
                self.set_state(HostState::Idle);
                self.schedule_capture_stop("negotiation_timeout");
                self.reconnect_wanted = true;
            }
            Event::PumpDied { gen } => {
                if gen != self.gen || self.state != HostState::Connected {
                    return;
                }
                log_info!("event=pump.died gen={gen} action=reap_peer");
                self.close_peer("pump_died").await;
                self.set_state(HostState::Idle);
                self.schedule_capture_stop("pump_died");
                self.reconnect_wanted = true;
            }
            Event::DegradedExpired { epoch } => {
                if epoch != self.timer_epoch {
                    return;
                }
                log_info!("event=degraded.expired gen={} state={}", self.gen, self.state);
                // No recovery within the grace window: stop capture and return
                // to a clean idle state.  Forcing a signaling reconnect makes
                // the viewer issue a fresh offer (new peer + new ICE).
                self.close_peer("degraded_expired").await;
                self.set_state(HostState::Idle);
                self.schedule_capture_stop("degraded_expired");
                self.reconnect_wanted = true;
            }
        }
    }

    async fn handle_peer_state(&mut self, gen: u64, state: RTCPeerConnectionState) {
        if gen != self.gen || self.peer.as_ref().map(|p| p.gen) != Some(gen) {
            log_debug!("event=pc.state_stale gen={gen} state={state}");
            return;
        }
        match state {
            RTCPeerConnectionState::Connected => {
                self.set_state(HostState::Connected);
                self.cancel_timers();
                self.reconnect_wanted = false;
                if let Some(peer) = self.peer.as_ref() {
                    let pc = peer.pc.clone();
                    tokio::spawn(async move { log_ice_path(pc, gen).await });
                }
                let needs_pump = self.peer.as_ref().and_then(|p| p.pump.as_ref()).is_none();
                if needs_pump {
                    let (video, video_ssrc, sender, cancel) = match self.peer.as_ref() {
                        Some(peer) => (
                            peer.video.clone(),
                            peer.video_ssrc,
                            peer.sender.clone(),
                            peer.cancel.clone(),
                        ),
                        None => return,
                    };
                    // Watch the pump (audit C-10): a panic inside
                    // pump_frames used to freeze this peer's video
                    // forever — the task died silently and no peer-state
                    // change ever reaps a Connected peer.  The watchdog
                    // owns the pump handle and reports PumpDied; the
                    // watchdog handle is what PeerSession stores, so
                    // discard() still waits for the pump to observe
                    // cancellation (the watchdog returns right after).
                    let pump_cancel = cancel.clone();
                    let pump_handle = tokio::spawn(pump_frames(
                        gen,
                        video,
                        video_ssrc,
                        sender,
                        self.capture.frames.clone(),
                        self.capture.gop.clone(),
                        cancel,
                        self.capture.stats.clone(),
                    ));
                    let evt_tx = self.evt_tx.clone();
                    let handle = tokio::spawn(async move {
                        match pump_handle.await {
                            Ok(()) => {
                                if !pump_cancel.is_cancelled() {
                                    log_info!("event=pump.exited gen={gen} action=report");
                                    let _ = evt_tx.send(Event::PumpDied { gen });
                                }
                            }
                            Err(e) => {
                                if !pump_cancel.is_cancelled() {
                                    log_info!("event=pump.panicked gen={gen} action=report error={e}");
                                    let _ = evt_tx.send(Event::PumpDied { gen });
                                }
                            }
                        }
                    });
                    if let Some(peer) = self.peer.as_mut() {
                        peer.pump = Some(handle);
                    }
                }
            }
            RTCPeerConnectionState::Disconnected => {
                self.set_state(HostState::Degraded);
                let grace = self.disconnected_grace;
                self.schedule(grace, |epoch| Event::DegradedExpired { epoch });
                log_info!("event=peer.disconnected gen={gen} grace_ms={}", grace.as_millis());
            }
            RTCPeerConnectionState::Failed => {
                self.set_state(HostState::Degraded);
                let grace = self.failed_grace;
                self.schedule(grace, |epoch| Event::DegradedExpired { epoch });
                log_info!("event=peer.failed gen={gen} grace_ms={}", grace.as_millis());
            }
            RTCPeerConnectionState::Closed => {
                log_info!("event=peer.closed gen={gen}");
                self.close_peer("pc_closed").await;
                self.set_state(HostState::Idle);
                self.schedule_capture_stop("pc_closed");
            }
            other => log_debug!("event=peer.state gen={gen} state={other}"),
        }
    }

    async fn reset_viewer(&mut self, reason: &'static str) {
        self.cancel_timers();
        self.close_peer(reason).await;
        self.pending_candidates.clear();
        self.set_state(HostState::Idle);
        self.schedule_capture_stop(reason);
    }

    /// Fail-closed recovery after isolated() caught a panic in message or
    /// event handling: the peer that was being driven may be in any
    /// half-negotiated state, so drop it entirely, return to Idle, and ask
    /// for a signaling reconnect so the viewer issues a fresh offer.
    async fn on_panic_isolated(&mut self, scope: &'static str) {
        log_info!("event=panic.recover scope={scope} gen={}", self.gen);
        self.cancel_timers();
        self.close_peer("panic_isolated").await;
        self.pending_candidates.clear();
        self.set_state(HostState::Idle);
        self.schedule_capture_stop("panic_isolated");
        self.reconnect_wanted = true;
    }

    async fn on_signaling_down(&mut self, reason: &'static str) {
        log_info!("event=signaling.down reason={reason}");
        self.cancel_timers();
        self.close_peer("signaling_down").await;
        self.pending_candidates.clear();
        self.set_state(HostState::Idle);
        self.schedule_capture_stop("signaling_down");
    }

    async fn shutdown(&mut self) {
        log_info!("event=host.shutdown capture_running={}", self.capture.is_running());
        self.cancel_timers();
        self.close_peer("shutdown").await;
        self.capture.stop("shutdown").await;
    }

    async fn create_peer(&self, gen: u64) -> Result<PeerSession> {
        // TURN credentials are fetched (and cached) per peer so the fallback
        // works after credential rotation; on any failure this degrades to the
        // cached list or STUN-only, never to a fatal error.
        let ice_servers = self.ice.servers_isolated().await;
        let turn = ice_servers
            .iter()
            .any(|server| server.urls.iter().any(|url| url.starts_with("turn:") || url.starts_with("turns:")));
        // TURN is the supported transport for cross-CGNAT viewers, so when the
        // local server hands us TURN credentials the host goes relay-only: the
        // viewer then always gets relay↔relay pairs.  Without TURN (or with
        // SWAYRTC_RELAY_ONLY=0) it advertises every candidate as before.
        let relay_only = match std::env::var("SWAYRTC_RELAY_ONLY").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => turn,
        };
        log_info!(
            "event=ice.servers turn={turn} count={} relay_only={relay_only}",
            ice_servers.len()
        );
        // One input worker per peer, shared by both DataChannels. Splitting
        // them created two independent virtual pointers/keyboards: the motion
        // device could race the button device, causing intermittent misses.
        let (input_tx, input_rx) = mpsc::channel::<Value>(128);
        // The input worker owns the virtual Wayland keyboard and pointer.
        // Never rely on DataChannel callback destruction to release them: the
        // WebRTC stack may retain callbacks after a peer has been closed.
        // Explicit peer cancellation must drop the receiver and allow the
        // resident Wayland thread to release any held buttons and devices.
        let cancel = Cancel::default();
        let input_cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = input::input_worker(input_rx) => {},
                _ = input_cancel.cancelled() => {},
            }
            log_debug!("event=input.worker_stopped gen={gen}");
        });

        let (media, registry, setting_engine) = webrtc_config()?;
        let handler = Arc::new(PeerHandler {
            gen,
            signal: self.signal.clone(),
            public_ips: self.public_ips.clone(),
            advertised: AtomicU64::new(0),
            relay_only,
            evt_tx: self.evt_tx.clone(),
            input_tx,
            last_button_seq: Arc::new(Mutex::new(HashMap::new())),
        });
        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(ice_servers)
            .build();
        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(setting_engine)
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0"])
                .build()
                .await?,
        );
        // 0.21 tracks are described by a MediaStreamTrack with one encoding
        // per SSRC; the SSRC is ours to choose and write_sample addresses
        // samples by it. Derive it from time+gen (no rand dependency).
        let video_ssrc = {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x5EED);
            ((nanos ^ (gen << 32) ^ (nanos >> 32)) as u32) | 1
        };
        let video = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "swayrtc".to_string(),
                "desktop".to_string(),
                "desktop".to_string(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(video_ssrc),
                        ..Default::default()
                    },
                    codec: RTCRtpCodec {
                        mime_type: "video/H264".to_string(),
                        clock_rate: 90000,
                        channels: 0,
                        sdp_fmtp_line:
                            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                                .to_string(),
                        rtcp_feedback: vec![],
                    },
                    ..Default::default()
                }],
            ),
        )?);
        let sender = pc
            .add_track(video.clone() as Arc<dyn TrackLocal>)
            .await?;

        Ok(PeerSession {
            gen,
            pc,
            video,
            video_ssrc,
            sender,
            cancel,
            pump: None,
        })
    }

    async fn run_session(
        &mut self,
        ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
        evt_rx: &mut mpsc::UnboundedReceiver<Event>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> SessionEnd {
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        self.signal.set(Some(tx));
        let writer = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if sink.send(Message::Text(message.into())).await.is_err() {
                    break;
                }
            }
        });
        // Keepalive: the Bun side pings idle WebSockets; a quiet JSON ping within
        // the idle window also keeps the socket alive through Cloudflare.
        let pinger = {
            let signal = self.signal.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(WS_PING_INTERVAL);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    signal.send(json!({ "type": "ping" }));
                }
            })
        };
        log_info!("event=signaling.online");
        // A reconnect request is a one-shot: it exists to make the viewer issue a
        // fresh offer. Leaving it set makes every new session end immediately,
        // which turns into a permanent reconnect loop (observed overnight).
        self.reconnect_wanted = false;
        let end = loop {
            if *shutdown.borrow() {
                break SessionEnd::Shutdown;
            }
            if self.reconnect_wanted {
                break SessionEnd::Reconnect;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => break SessionEnd::Shutdown,
                message = isolated("signaling_read", stream.next()) => {
                    // The tungstenite read path parses untrusted signaling
                    // bytes (frame headers, fragmentation, UTF-8) on this
                    // task; a panic there is the same class as a panic in
                    // handle_message and must not unwind the host either.
                    let message = match message {
                        Ok(message) => message,
                        Err(_) => break SessionEnd::Closed("read_panic"),
                    };
                    match message {
                        Some(Ok(Message::Text(raw))) => {
                            // A panic anywhere in offer/candidate handling
                            // must not unwind the main task (that is the
                            // whole host).  Isolate and fail the peer closed.
                            if isolated("signaling_message", self.handle_message(raw.as_str())).await.is_err() {
                                self.on_panic_isolated("signaling_message").await;
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            log_info!("event=signaling.close_frame code={:?}", frame.map(|f| f.code));
                            break SessionEnd::Closed("close_frame");
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => {
                            log_info!("event=signaling.read_error error={e}");
                            break SessionEnd::Closed("read_error");
                        }
                        None => break SessionEnd::Closed("stream_ended"),
                    }
                }
                event = evt_rx.recv() => {
                    if let Some(event) = event {
                        if isolated("host_event", self.handle_event(event)).await.is_err() {
                            self.on_panic_isolated("host_event").await;
                        }
                    }
                }
            }
        };
        pinger.abort();
        writer.abort();
        self.signal.set(None);
        end
    }
}

async fn connect_signaling(url: &str, token: &str) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let mut request = url.into_client_request().context("building signaling request")?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().context("authorization header")?);
    let (ws, _response) = connect_async(request).await.context("connecting to Bun signaling")?;
    Ok(ws)
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(sig) => sig,
        Err(_) => return,
    };
    let mut interrupt = match signal(SignalKind::interrupt()) {
        Ok(sig) => sig,
        Err(_) => return,
    };
    tokio::select! {
        _ = terminate.recv() => log_info!("event=signal.term"),
        _ = interrupt.recv() => log_info!("event=signal.int"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    install_panic_hook();
    // Resolve the project root that holds .secrets/. Prefer SWAYRTC_ROOT, then
    // the compile time project directory, then the working directory. This keeps
    // binaries built elsewhere (CI / isolated builds) usable in place.
    let root = if let Ok(p) = std::env::var("SWAYRTC_ROOT") {
        std::path::PathBuf::from(p)
    } else {
        let compiled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(std::path::PathBuf::from);
        match compiled {
            Some(p) if p.join(".secrets/host-token").exists() => p,
            _ => std::env::current_dir().context("project root")?,
        }
    };
    let token = tokio::fs::read_to_string(root.join(".secrets/host-token"))
        .await
        .with_context(|| format!("reading {}/.secrets/host-token", root.display()))?
        .trim()
        .to_string();
    let url = std::env::var("SWAYRTC_SIGNALING_URL").unwrap_or_else(|_| "ws://127.0.0.1:8777/ws/host".into());

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    // Public IPv4 advertisement: SWAYRTC_PUBLIC_IP=off disables it (same-host
    // tests have no NAT hairpin), an explicit address pins it, otherwise we
    // discover and refresh the set of egress addresses in the background.
    let public_ips: PublicIps = Arc::new(RwLock::new(Vec::new()));
    let public_ip_supervisor = match std::env::var("SWAYRTC_PUBLIC_IP").as_deref() {
        Ok("off") | Ok("0") | Ok("none") => {
            log_info!("event=public_ip.disabled");
            None
        }
        Ok(value) if value.parse::<Ipv4Addr>().is_ok() => {
            let ip: Ipv4Addr = value.parse().expect("checked above");
            note_public_ip(&public_ips, ip);
            log_info!("event=public_ip.configured ip={ip}");
            None
        }
        _ => Some(spawn_public_ip_discovery(
            public_ips.clone(),
            shutdown_rx.clone(),
        )),
    };

    // ICE servers: STUN always, Cloudflare TURN as a fallback from /api/ice.
    let ice = Arc::new(IceConfigCache::new(
        http_base_from_env(&url),
        token.clone(),
    ));
    // Warm the cache before serving so the first peer is never STUN-only by
    // accident (a failure here only logs and falls back).  Isolated
    // (audit B-6): a panic in the /api/ice parse path must degrade to
    // STUN-only, not unwind through main() and kill startup.
    let _ = ice.servers_isolated().await;
    let ice_supervisor = ice.spawn_maintenance(shutdown_rx.clone());

    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<Event>();
    let (frames, _frames_rx) = broadcast::channel::<Arc<Frame>>(FRAME_CHANNEL_CAPACITY);
    let gop = Arc::new(Mutex::new(GopCache::default()));
    let (capture, capture_desired) = CaptureManager::new(frames, gop);
    // Isolated (audit B-7): a panic in the synchronous webrtc-rs
    // initialization inside Host::new becomes a startup error via `?`,
    // failing startup cleanly instead of unwinding through main().
    let mut host = Host::new_isolated(capture.clone(), evt_tx, public_ips, ice)?;
    // Must outlive every CaptureManager clone; kills a stray group on panic/exit.
    let _capture_guard = CaptureKiller { capture: capture.clone() };
    // Warm start: bring the capture pipeline up before anyone connects, so the
    // first viewer gets a frame immediately instead of paying the encoder and
    // GPU setup (measured as a ~0.5 s stall on the first frames).
    capture.start();
    // Live supervision (audit C-9): capture_supervisor is itself a task, so
    // a panic in it (spawn pre_exec, process handling, anything the parser
    // isolation does not cover) used to end capture silently for the rest
    // of the process lifetime — its JoinHandle was only used for abort()
    // at exit.  supervise_task respawns it on any exit; the first run uses
    // the original desired receiver, respawns subscribe afresh (the
    // current wanted state is replayed by watch semantics).
    let supervisor = {
        let sup_capture = capture.clone();
        let mut first_rx = Some(capture_desired);
        tokio::spawn(supervise_task(
            "capture_supervisor",
            shutdown_rx.clone(),
            move || {
                let rx = match first_rx.take() {
                    Some(rx) => rx,
                    None => sup_capture.desired.subscribe(),
                };
                tokio::spawn(capture_supervisor(rx, sup_capture.clone()))
            },
        ))
    };

    log_info!(
        "event=host.start pid={} url={url} debug={} viewer_grace_ms={} disconnected_grace_ms={} failed_grace_ms={}",
        std::process::id(),
        debug_enabled(),
        host.viewer_grace.as_millis(),
        host.disconnected_grace.as_millis(),
        host.failed_grace.as_millis()
    );

    let mut backoff = SIGNAL_BACKOFF_MIN;
    let mut attempt: u64 = 0;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        attempt += 1;
        log_info!("event=signaling.connecting attempt={attempt} url={url}");
        let connected = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => None,
            result = isolated("signaling_connect", connect_signaling(&url, &token)) => Some(result),
        };
        let Some(result) = connected else {
            log_info!("event=shutdown.during_connect");
            break;
        };
        // A panic inside the handshake parse is a failed connect attempt,
        // not a reason to unwind main() and kill the host.
        let result = match result {
            Ok(inner) => inner,
            Err(message) => Err(anyhow::anyhow!("signaling connect panicked: {message}")),
        };
        match result {
            Ok(ws) => {
                log_info!("event=signaling.connected attempt={attempt}");
                let started = Instant::now();
                let end = host.run_session(ws, &mut evt_rx, &mut shutdown_rx).await;
                log_info!("event=signaling.session_end reason={}", end.reason());
                if matches!(end, SessionEnd::Shutdown) {
                    break;
                }
                host.on_signaling_down(end.reason()).await;
                // Only a session that actually stayed up resets the backoff, so a
                // server that accepts then instantly drops us cannot hot-loop.
                if started.elapsed() > Duration::from_secs(5) {
                    backoff = SIGNAL_BACKOFF_MIN;
                }
            }
            Err(e) => log_info!("event=signaling.connect_failed attempt={attempt} error={e:#}"),
        }
        let delay = backoff + Duration::from_millis((attempt * 37) % 250);
        log_info!("event=signaling.retry_in delay_ms={}", delay.as_millis());
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        backoff = (backoff * 2).min(SIGNAL_BACKOFF_MAX);
    }

    supervisor.abort();
    if let Some(handle) = public_ip_supervisor {
        handle.abort();
    }
    ice_supervisor.abort();
    host.shutdown().await;
    log_info!("event=host.exit");
    Ok(())
}

#[cfg(test)]
mod panic_isolation_tests {
    use super::*;

    #[tokio::test]
    async fn isolated_passes_through_value() {
        let value = isolated("test", async { 42 }).await;
        assert_eq!(value, Ok(42));
    }

    #[tokio::test]
    async fn isolated_catches_srtp_like_panic_and_work_continues() {
        // Same shape as the webrtc-srtp generic-array panic (32 vs 16):
        // the panic must surface as Err, not unwind the worker, and the
        // runtime must keep serving subsequent futures afterwards.
        let result: Result<(), String> = isolated("test", async {
            panic!("assertion `left == right` failed, left: 32, right: 16");
        })
        .await;
        let message = result.expect_err("panic must be converted to Err");
        assert!(message.contains("left: 32"), "payload preserved: {message}");
        let after = isolated("test", async { "alive" }).await;
        assert_eq!(after, Ok("alive"));
        let spawned = tokio::spawn(async { 7 }).await;
        assert_eq!(spawned.expect("runtime still runs tasks"), 7);
    }

    #[tokio::test]
    async fn ice_servers_panic_degrades_to_stun_only() {
        // Audit B-6: a panic in the /api/ice fetch/parse path at startup
        // must not unwind through main(); servers_isolated degrades to
        // the STUN-only fallback instead.
        let cache = Arc::new(IceConfigCache::new(
            Some("http://127.0.0.1:9".to_string()),
            "token".to_string(),
        ));
        let servers = cache
            .servers_or_stun_on_panic(async {
                panic!("ice parse boom");
            })
            .await;
        assert_eq!(servers, default_stun_servers());
        // The fallback is cached with a fetch timestamp, so the next
        // caller serves STUN at once instead of re-entering the
        // panicking fetch immediately.
        let cached = cache.servers_isolated().await;
        assert_eq!(cached, default_stun_servers());
    }

    #[tokio::test]
    async fn ice_servers_isolated_passes_through_without_http_base() {
        // No /api/ice base configured: servers_isolated returns the
        // STUN list through the normal (non-panic) path.
        let cache = Arc::new(IceConfigCache::new(None, "token".to_string()));
        assert_eq!(cache.servers_isolated().await, default_stun_servers());
    }

    #[tokio::test]
    async fn retry_pending_guard_clears_flag_when_holder_task_panics() {
        // The wedge this guards against: the one-shot retry task dies by
        // panic before reaching its flag-clearing store, retry_pending
        // stays set, and schedule_retry early-returns for the rest of
        // the process lifetime.  The guard's Drop must clear the flag
        // during the unwind instead.
        let cache = Arc::new(IceConfigCache::new(None, "token".to_string()));
        cache.retry_pending.store(true, Ordering::SeqCst);
        let guard_cache = cache.clone();
        let handle = tokio::spawn(async move {
            let _guard = RetryPendingGuard::new(guard_cache);
            panic!("retry task boom");
        });
        let joined = handle.await;
        assert!(joined.expect_err("task must panic").is_panic());
        assert!(
            !cache.retry_pending.load(Ordering::SeqCst),
            "Drop must clear retry_pending even on panic unwind"
        );
    }

    #[test]
    fn retry_pending_guard_release_clears_flag() {
        // Normal path: release() clears the flag immediately (the retry
        // refresh runs with the flag already clear, so its own failure
        // can schedule the next retry).
        let cache = Arc::new(IceConfigCache::new(None, "token".to_string()));
        cache.retry_pending.store(true, Ordering::SeqCst);
        RetryPendingGuard::new(cache.clone()).release();
        assert!(!cache.retry_pending.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn scheduled_retry_runs_clears_flag_and_can_reschedule() {
        // End-to-end through the production spawn: the flag is set while
        // the retry is pending, a duplicate schedule is a no-op, the
        // retry refresh runs (no http base -> STUN fallback installed),
        // the flag clears, and a later failure can schedule again.
        let cache = Arc::new(IceConfigCache::new(None, "token".to_string()));
        cache.schedule_retry_with_delay(Duration::from_millis(10));
        assert!(cache.retry_pending.load(Ordering::SeqCst));
        cache.schedule_retry_with_delay(Duration::from_millis(10));
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.retry_pending.load(Ordering::SeqCst) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !cache.retry_pending.load(Ordering::SeqCst),
            "retry must run and clear the flag"
        );
        assert_eq!(cache.servers_isolated().await, default_stun_servers());
        cache.schedule_retry_with_delay(Duration::from_millis(10));
        assert!(
            cache.retry_pending.load(Ordering::SeqCst),
            "a later failure must be able to schedule a fresh retry"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.retry_pending.load(Ordering::SeqCst) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!cache.retry_pending.load(Ordering::SeqCst));
    }

    #[test]
    fn isolated_sync_catches_panic_and_reports_false() {
        assert!(isolated_sync("test", || {}));
        assert!(!isolated_sync("test", || panic!("parser boom")));
    }

    #[test]
    fn isolated_sync_result_passes_through_value_and_catches_panic() {
        let value = isolated_sync_result("test", || 42);
        assert_eq!(value, Ok(42));
        let caught: std::result::Result<(), String> =
            isolated_sync_result("test", || panic!("init boom"));
        let message = caught.expect_err("panic must be converted to Err");
        assert!(message.contains("init boom"), "payload preserved: {message}");
    }

    #[test]
    fn host_new_panic_becomes_startup_error() {
        // Audit B-7: a panic inside the synchronous Host::new
        // initialization must surface as an ordinary startup error
        // through the production conversion path, not unwind.
        let caught = isolated_sync_result("test", || -> Result<Host> {
            panic!("codec registration boom");
        });
        let err = Host::from_caught_new(caught)
            .err()
            .expect("panicked construction must fail startup");
        assert!(
            format!("{err:#}").contains("host initialization panicked"),
            "error names the isolation: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("codec registration boom"),
            "panic payload preserved: {err:#}"
        );
    }

    #[test]
    fn host_new_isolated_constructs_host() {
        // The non-panic path must pass the real construction through
        // unchanged (same wiring main() uses at startup).
        let (frames, _frames_rx) = broadcast::channel::<Arc<Frame>>(FRAME_CHANNEL_CAPACITY);
        let gop = Arc::new(Mutex::new(GopCache::default()));
        let (capture, _capture_desired) = CaptureManager::new(frames, gop);
        let (evt_tx, _evt_rx) = mpsc::unbounded_channel::<Event>();
        let public_ips: PublicIps = Arc::new(RwLock::new(Vec::new()));
        let ice = Arc::new(IceConfigCache::new(None, "token".to_string()));
        let host = Host::new_isolated(capture, evt_tx, public_ips, ice)
            .expect("isolated construction must succeed");
        assert!(host.state == HostState::Idle);
        assert_eq!(host.gen, 0);
        assert!(host.peer.is_none());
    }

    #[test]
    fn poisoned_public_ips_lock_recovers_instead_of_wedging() {
        // Poison the RwLock the way a panicking callback would, then prove
        // the helpers used by on_ice_candidate / discover_public_ips keep
        // serving the last known set instead of panicking (audit C-11).
        let store: PublicIps = Arc::new(RwLock::new(Vec::new()));
        note_public_ip(&store, Ipv4Addr::new(203, 0, 113, 7));
        let poison_store = store.clone();
        let _ = std::panic::catch_unwind(move || {
            let _guard = poison_store.write().unwrap();
            panic!("poison the lock");
        });
        assert!(store.read().is_err(), "lock must actually be poisoned");
        let seen: Vec<Ipv4Addr> = read_or_recover("test", store.read())
            .iter()
            .map(|(ip, _)| *ip)
            .collect();
        assert_eq!(seen, vec![Ipv4Addr::new(203, 0, 113, 7)]);
        note_public_ip(&store, Ipv4Addr::new(203, 0, 113, 8));
        assert_eq!(read_or_recover("test", store.read()).len(), 2);
    }

    #[test]
    fn poisoned_mutex_recovers_via_lock_or_recover() {
        let map: Arc<Mutex<HashMap<u64, u64>>> = Arc::new(Mutex::new(HashMap::new()));
        let poison_map = map.clone();
        let _ = std::panic::catch_unwind(move || {
            let _guard = poison_map.lock().unwrap();
            panic!("poison the lock");
        });
        assert!(map.lock().is_err());
        {
            let mut guard = lock_or_recover("test", map.lock());
            guard.insert(1, 42);
        }
        assert_eq!(lock_or_recover("test", map.lock()).get(&1), Some(&42));
    }

    #[tokio::test]
    async fn supervise_task_respawns_a_panicking_task() {
        // Audit C-9: the supervisor must come back after a panic, not die
        // silently with capture stopped for the process lifetime.
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let runs = Arc::new(AtomicU64::new(0));
        let runs_in = runs.clone();
        let supervisor = tokio::spawn(supervise_task("test", shutdown_rx, move || {
            let runs = runs_in.clone();
            tokio::spawn(async move {
                if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("supervisor boom");
                }
            })
        }));
        // First run panics; a second run must be spawned by the supervisor.
        let deadline = Instant::now() + Duration::from_secs(5);
        while runs.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(runs.load(Ordering::SeqCst) >= 2, "panicked task must be respawned");
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), supervisor)
            .await
            .expect("supervisor must exit on shutdown")
            .expect("supervisor task must not panic");
    }

    #[tokio::test]
    async fn supervised_public_ip_discovery_exits_on_shutdown() {
        // Audit C-12 wiring: the discovery supervisor must observe the
        // shutdown watch and stop (aborting the in-flight discovery loop)
        // instead of outliving the host loop.
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let store: PublicIps = Arc::new(RwLock::new(Vec::new()));
        let supervisor = spawn_public_ip_discovery(store, shutdown_rx);
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), supervisor)
            .await
            .expect("discovery supervisor must exit on shutdown")
            .expect("discovery supervisor task must not panic");
    }

    #[tokio::test]
    async fn supervised_ice_maintenance_exits_on_shutdown() {
        // Audit C-12 wiring: same shutdown contract for the ICE maintenance
        // supervisor (its inner loop sleeps ICE_CONFIG_REFRESH first, so
        // only the supervisor's shutdown arm can end it promptly).
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let cache = Arc::new(IceConfigCache::new(None, "token".to_string()));
        let supervisor = cache.spawn_maintenance(shutdown_rx);
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), supervisor)
            .await
            .expect("ice maintenance supervisor must exit on shutdown")
            .expect("ice maintenance supervisor task must not panic");
    }

    #[test]
    fn panic_message_extracts_str_and_string_payloads() {
        let str_payload: Box<dyn std::any::Any + Send> = Box::new("boom");
        assert_eq!(panic_message(&*str_payload), "boom");
        let string_payload: Box<dyn std::any::Any + Send> = Box::new(String::from("bang"));
        assert_eq!(panic_message(&*string_payload), "bang");
        let other_payload: Box<dyn std::any::Any + Send> = Box::new(123_i32);
        assert_eq!(panic_message(&*other_payload), "non-string panic payload");
    }
}
