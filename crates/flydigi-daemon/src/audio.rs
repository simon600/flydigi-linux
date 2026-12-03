//! Game audio capture and DSP for the Apex 6 Pro's grip voice coils.
//!
//! A PipeWire thread captures the target audio stream at its native channel
//! layout, folds it to left / right (centre and LFE to both), low-passes it
//! (4th-order Butterworth) and decimates it to the grips' 1 kHz. An automatic
//! gain follows the recent bass peak and a gate keeps quiet sound off the
//! grips. Transients (hits) stand out above steady sound (music, engines).
//!
//! Targeting supports:
//! - `AudioTarget::Pid(pid)`: focused game PID (e.g. Hyprland focus or manual)
//! - `AudioTarget::AutoPipewire`: compositor-agnostic game detection via
//!   PipeWire metadata (`media.role=Game`, `.exe` / Wine streams, `games.apps`)
//!   and `/proc/<pid>/environ` (`SteamAppId=` / `SteamGameId=`)
//! - `AudioTarget::Sink`: default PipeWire output sink monitor
//! - `AudioTarget::Stream(needle)`: newest output stream matching a name
//! - `AudioTarget::Off`: no capture

use crate::config::{AudioTuning, Games};
use pipewire as pw;
use pw::spa;
use pw::spa::sys as spa_sys;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Grip sample rate
const OUT_RATE: f64 = 1000.0;
/// The automatic gain's peak decays over ~2 s
const AGC_DECAY: f32 = 0.9995;
/// The long-term loudness the hit threshold is measured against: ~30 s
const LONG_DECAY: f32 = 0.999_967;
/// Onsets: fast (~30 ms release) against slow (~330 ms) envelope. Above
/// `SLOW_MARGIN` × slow a hit begins; at (`SLOW_MARGIN` + `HIT_RANGE`) × slow
/// (twice the recent level) it's a full one
const FAST_RELEASE: f32 = 0.03;
/// Both follow peaks (rising faster than they fall), the slow one ~100 ms up
const SLOW_ATTACK: f32 = 0.01;
const SLOW: f32 = 0.003;
const SLOW_MARGIN: f32 = 1.2;
const HIT_RANGE: f32 = 0.8;
/// Envelope attack / release per 1 kHz sample, gate fade per sample (~20 ms)
const ATTACK: f32 = 0.5;
const RELEASE: f32 = 0.007;
const GATE_FADE: f32 = 0.05;
/// More than this queued (a stalled consumer): keep the newest `KEEP`
const QUEUE_MAX: usize = 64;
const QUEUE_KEEP: usize = 24;
/// The gate counts as open this long after it was last open
const ACTIVE_HOLD: Duration = Duration::from_millis(200);

/// What the PipeWire thread should capture when audio haptics are enabled
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioTarget {
    /// No capture
    Off,
    /// Newest output stream belonging to this PID
    Pid(u32),
    /// Compositor-agnostic PipeWire + /proc game-stream detection
    AutoPipewire,
    /// Default output sink monitor (all system audio)
    Sink,
    /// Newest output stream whose node/app name matches this case-insensitive substring
    Stream(String),
}

impl AudioTarget {
    pub fn describe(&self) -> String {
        match self {
            AudioTarget::Off => "off".into(),
            AudioTarget::Pid(pid) => format!("pid:{pid}"),
            AudioTarget::AutoPipewire => "pipewire".into(),
            AudioTarget::Sink => "sink".into(),
            AudioTarget::Stream(name) => format!("stream:{name}"),
        }
    }
}

#[derive(Default)]
struct Queue {
    samples: VecDeque<(f32, f32)>,
    last_open: Option<Instant>,
}

pub struct Shared {
    queue: Mutex<Queue>,
    wake_tx: RawFd,
    tuning: Arc<Mutex<AudioTuning>>,
    games: Arc<Mutex<Games>>,
    /// The game stream being captured (its display name), for the socket
    capturing: Mutex<Option<String>>,
    /// Called when `capturing` or target state changes
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Automatic target from the focus backend
    auto_target: Mutex<AudioTarget>,
    /// Manual override from IPC (`None` = follow `auto_target`)
    override_target: Mutex<Option<AudioTarget>>,
    /// Active focus backend name ("hyprland", "pipewire", "sink", "manual")
    focus_backend: Mutex<String>,
}

enum Msg {
    Reconcile(AudioTarget),
}

pub struct Audio {
    shared: Arc<Shared>,
    tx: pw::channel::Sender<Msg>,
    wake_rx: RawFd,
}

impl Audio {
    pub fn spawn(tuning: Arc<Mutex<AudioTuning>>, games: Arc<Mutex<Games>>) -> io::Result<Audio> {
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            wake_tx: fds[1],
            tuning,
            games,
            capturing: Mutex::new(None),
            on_change: Mutex::new(None),
            auto_target: Mutex::new(AudioTarget::Off),
            override_target: Mutex::new(None),
            focus_backend: Mutex::new("starting".into()),
        });
        let (tx, rx) = pw::channel::channel();
        let thread_shared = shared.clone();
        std::thread::Builder::new().name("pipewire".into()).spawn(move || {
            if let Err(e) = run(thread_shared, rx) {
                warn!("PipeWire capture stopped: {e}");
            }
        })?;
        Ok(Audio { shared, tx, wake_rx: fds[0] })
    }

    /// Update the automatic target from the focus backend
    pub fn set_auto_target(&self, target: AudioTarget) {
        let changed = {
            let mut cur = self.shared.auto_target.lock().unwrap();
            if *cur == target {
                false
            } else {
                *cur = target;
                true
            }
        };
        if changed {
            self.retarget();
        }
    }

    /// Update the reported focus backend name
    pub fn set_focus_backend(&self, backend: &str) {
        let changed = {
            let mut cur = self.shared.focus_backend.lock().unwrap();
            if cur.as_str() == backend {
                false
            } else {
                *cur = backend.to_string();
                true
            }
        };
        if changed {
            self.notify_change();
        }
    }

    pub fn focus_backend(&self) -> String {
        self.shared.focus_backend.lock().unwrap().clone()
    }

    /// Manual target override from IPC (`None` = return to automatic targeting)
    pub fn set_override(&self, target: Option<AudioTarget>) {
        *self.shared.override_target.lock().unwrap() = target;
        self.retarget();
        self.notify_change();
    }

    /// Human-readable target mode for the IPC status payload
    pub fn target_mode(&self) -> String {
        match self.shared.override_target.lock().unwrap().as_ref() {
            None => "auto".into(),
            Some(t) => t.describe(),
        }
    }

    /// Re-apply the effective target (after `audio.enabled`, config reload, or target change)
    pub fn retarget(&self) {
        let on = self.shared.tuning.lock().unwrap().enabled;
        let effective = if !on {
            AudioTarget::Off
        } else if let Some(ov) = self.shared.override_target.lock().unwrap().clone() {
            ov
        } else {
            self.shared.auto_target.lock().unwrap().clone()
        };
        let _ = self.tx.send(Msg::Reconcile(effective));
    }

    /// The captured game stream's name
    pub fn capturing(&self) -> Option<String> {
        self.shared.capturing.lock().unwrap().clone()
    }

    /// Called whenever `capturing`, `focus_backend`, or `target_mode` changes
    pub fn on_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.shared.on_change.lock().unwrap() = Some(f);
    }

    fn notify_change(&self) {
        if let Some(f) = self.shared.on_change.lock().unwrap().clone() {
            f();
        }
    }

    /// Readable when the gate opened
    pub fn wake_fd(&self) -> RawFd {
        self.wake_rx
    }

    pub fn drain_wake(&self) {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(self.wake_rx, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }

    /// Whether the game is making sound worth playing
    pub fn active(&self) -> bool {
        let q = self.shared.queue.lock().unwrap();
        q.last_open.is_some_and(|t| t.elapsed() < ACTIVE_HOLD)
    }

    /// The next samples for a packet (missing ones silent)
    pub fn take(&self, n: usize) -> Vec<(f32, f32)> {
        let gain = self.shared.tuning.lock().unwrap().gain;
        let mut q = self.shared.queue.lock().unwrap();
        (0..n).map(|_| q.samples.pop_front().map_or((0.0, 0.0), |(l, r)| (l * gain, r * gain))).collect()
    }
}

/// Transposed direct form II biquad
#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    /// RBJ low-pass
    fn lowpass(rate: f64, cutoff: f64, q: f64) -> Self {
        let w = std::f64::consts::TAU * cutoff / rate;
        let alpha = w.sin() / (2.0 * q);
        let cos = w.cos();
        let a0 = 1.0 + alpha;
        Biquad {
            b0: (1.0 - cos) / 2.0 / a0,
            b1: (1.0 - cos) / a0,
            b2: (1.0 - cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// 4th-order Butterworth: two biquads
#[derive(Clone, Copy, Default)]
struct Lowpass([Biquad; 2]);

impl Lowpass {
    fn new(rate: f64, cutoff: f64) -> Self {
        Lowpass([Biquad::lowpass(rate, cutoff, 0.541_196_1), Biquad::lowpass(rate, cutoff, 1.306_563)])
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.0[0].run(x);
        self.0[1].run(y)
    }
}

/// Per-channel weights onto left / right
fn weights(position: u32, index: usize) -> (f32, f32) {
    match position {
        spa_sys::SPA_AUDIO_CHANNEL_MONO => (1.0, 1.0),
        spa_sys::SPA_AUDIO_CHANNEL_FL => (1.0, 0.0),
        spa_sys::SPA_AUDIO_CHANNEL_FR => (0.0, 1.0),
        spa_sys::SPA_AUDIO_CHANNEL_FC => (0.5, 0.5),
        spa_sys::SPA_AUDIO_CHANNEL_LFE => (0.7, 0.7),
        spa_sys::SPA_AUDIO_CHANNEL_SL | spa_sys::SPA_AUDIO_CHANNEL_RL => (0.7, 0.0),
        spa_sys::SPA_AUDIO_CHANNEL_SR | spa_sys::SPA_AUDIO_CHANNEL_RR => (0.0, 0.7),
        spa_sys::SPA_AUDIO_CHANNEL_RC => (0.35, 0.35),
        // Unpositioned: first two as a stereo pair, the rest to both
        _ => match index {
            0 => (1.0, 0.0),
            1 => (0.0, 1.0),
            _ => (0.35, 0.35),
        },
    }
}

/// What a capture stream does with its buffers
struct Dsp {
    shared: Arc<Shared>,
    rate: f64,
    weights: Vec<(f32, f32)>,
    cutoff: f32,
    filters: [Lowpass; 2],
    /// Fractional decimation: an output sample per `rate / 1000` input frames
    acc: f64,
    envelope: f32,
    gate_open: bool,
    gate: f32,
    peak: f32,
    /// Loudest bass over ~30 s (the hit threshold's reference)
    long_peak: f32,
    fast: f32,
    slow: f32,
    punch: f32,
}

impl Dsp {
    fn new(shared: Arc<Shared>) -> Self {
        Dsp {
            shared,
            rate: 0.0,
            weights: Vec::new(),
            cutoff: 0.0,
            filters: Default::default(),
            acc: 0.0,
            envelope: 0.0,
            gate_open: false,
            gate: 0.0,
            peak: 0.0,
            long_peak: 0.0,
            fast: 0.0,
            slow: 0.0,
            punch: 0.0,
        }
    }

    fn set_format(&mut self, info: &spa::param::audio::AudioInfoRaw) {
        let channels = info.channels() as usize;
        let position = info.position();
        self.rate = info.rate() as f64;
        // Not normalised: surround sums run hot, the grip mix limits them
        self.weights = (0..channels).map(|i| weights(position[i], i)).collect();
        self.cutoff = 0.0; // filters built on the first buffer, from the tuning
        self.acc = 0.0;
        info!("capturing {channels} channels at {} Hz", self.rate);
    }

    /// The bed share for steady sound, 1 at a hit's attack, fading back
    fn emphasis(&mut self, level: f32, t: &AudioTuning) -> f32 {
        self.fast += (level - self.fast) * if level > self.fast { ATTACK } else { FAST_RELEASE };
        self.slow += (level - self.slow) * if level > self.slow { SLOW_ATTACK } else { SLOW };
        let mut hit = ((self.fast - SLOW_MARGIN * self.slow) / (HIT_RANGE * self.slow).max(1e-6)).clamp(0.0, 1.0);
        self.long_peak = level.max(self.long_peak * LONG_DECAY);
        if self.fast < t.hit_threshold * self.long_peak {
            hit = 0.0;
        }
        self.punch = hit.max(self.punch * (-1.0 / t.hit_decay_ms).exp());
        t.bed + (1.0 - t.bed) * self.punch
    }

    fn process(&mut self, samples: &[f32]) {
        let channels = self.weights.len();
        if channels == 0 || self.rate <= 0.0 {
            return;
        }
        let t = self.shared.tuning.lock().unwrap().clone();
        if t.cutoff_hz != self.cutoff {
            self.filters = [Lowpass::new(self.rate, t.cutoff_hz as f64); 2];
            self.cutoff = t.cutoff_hz;
        }
        let mut out = Vec::with_capacity(samples.len() / channels / 40 + 1);
        let mut opened = false;
        for frame in samples.chunks_exact(channels) {
            let (mut l, mut r) = (0.0f32, 0.0f32);
            for (x, w) in frame.iter().zip(&self.weights) {
                l += x * w.0;
                r += x * w.1;
            }
            let l = self.filters[0].run(l as f64) as f32;
            let r = self.filters[1].run(r as f64) as f32;
            self.acc += OUT_RATE;
            if self.acc < self.rate {
                continue;
            }
            self.acc -= self.rate;
            // At 1 kHz: envelope, recent peak, gate, gain
            let level = l.abs().max(r.abs());
            let k = if level > self.envelope { ATTACK } else { RELEASE };
            self.envelope += (level - self.envelope) * k;
            self.peak = level.max(self.peak * AGC_DECAY);
            let open_at = t.gate.max(t.gate_relative * self.peak);
            if !self.gate_open && self.envelope > open_at {
                self.gate_open = true;
                opened = true;
            } else if self.gate_open && self.envelope < open_at / 2.0 {
                self.gate_open = false;
            }
            self.gate += ((self.gate_open as u8 as f32) - self.gate) * GATE_FADE;
            let agc = t.target / self.peak.max(t.target / t.max_gain).max(1e-6);
            let gain = agc * self.gate * self.emphasis(level, &t);
            out.push((l * gain, r * gain));
        }
        let mut q = self.shared.queue.lock().unwrap();
        q.samples.extend(out);
        if q.samples.len() > QUEUE_MAX {
            let drop = q.samples.len() - QUEUE_KEEP;
            q.samples.drain(..drop);
        }
        if self.gate_open {
            q.last_open = Some(Instant::now());
        }
        drop(q);
        if opened {
            let _ = unsafe { libc::write(self.shared.wake_tx, [1u8].as_ptr().cast(), 1) };
        }
    }
}

#[derive(Debug, Clone)]
struct NodeMeta {
    name: String,
    app_name: String,
    media_role: String,
    binary: String,
}

struct NodeEntry {
    _proxy: pw::node::Node,
    _listener: pw::node::NodeListener,
    /// The node's own process id, else its client's
    pid: Option<u32>,
    client: Option<u32>,
    serial: Option<u64>,
    meta: NodeMeta,
}

struct ClientEntry {
    _proxy: pw::client::Client,
    _listener: pw::client::ClientListener,
    pid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureKey {
    Node(u32),
    Sink,
}

struct Capture {
    key: CaptureKey,
    name: String,
    _stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<Dsp>,
}

struct State {
    nodes: HashMap<u32, NodeEntry>,
    clients: HashMap<u32, ClientEntry>,
    /// Cache of whether `/proc/<pid>/environ` indicates a Steam/Proton game
    steam_pid_cache: HashMap<u32, bool>,
    target: AudioTarget,
    capture: Option<Capture>,
    missing_logged: Option<String>,
}

fn run(shared: Arc<Shared>, rx: pw::channel::Receiver<Msg>) -> Result<(), pw::Error> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let state = Rc::new(RefCell::new(State {
        nodes: HashMap::new(),
        clients: HashMap::new(),
        steam_pid_cache: HashMap::new(),
        target: AudioTarget::Off,
        capture: None,
        missing_logged: None,
    }));

    let reconcile = {
        let state = state.clone();
        let core = core.clone();
        let shared = shared.clone();
        Rc::new(move || reconcile(&state, &core, &shared))
    };

    let registry_weak = registry.downgrade();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let state = state.clone();
            let reconcile = reconcile.clone();
            move |obj| {
                if obj.type_ == pw::types::ObjectType::Client {
                    let Some(registry) = registry_weak.upgrade() else { return };
                    let Ok(proxy) = registry.bind::<pw::client::Client, _>(obj) else { return };
                    let id = obj.id;
                    let listener = proxy
                        .add_listener_local()
                        .info({
                            let state = state.clone();
                            let reconcile = reconcile.clone();
                            move |info| {
                                let Some(pid) = info.props().and_then(pid_of) else { return };
                                let changed = {
                                    let mut st = state.borrow_mut();
                                    match st.clients.get_mut(&id) {
                                        Some(c) if c.pid != Some(pid) => {
                                            c.pid = Some(pid);
                                            true
                                        }
                                        _ => false,
                                    }
                                };
                                if changed {
                                    reconcile();
                                }
                            }
                        })
                        .register();
                    state.borrow_mut().clients.insert(id, ClientEntry { _proxy: proxy, _listener: listener, pid: None });
                    return;
                }
                if obj.type_ != pw::types::ObjectType::Node {
                    return;
                }
                let Some(props) = obj.props else { return };
                if props.get("media.class") != Some("Stream/Output/Audio") {
                    return;
                }
                let name = props.get("node.name").unwrap_or_default().to_string();
                // Filter chains' outputs and our own stream aren't games
                if name.starts_with("effect_output.") || name == "flydigi-haptics" {
                    return;
                }
                let app_name = props.get("application.name").unwrap_or_default().to_string();
                let media_role = props.get("media.role").unwrap_or_default().to_string();
                let binary = props.get("application.process.binary").unwrap_or_default().to_string();
                let Some(registry) = registry_weak.upgrade() else { return };
                let Ok(proxy) = registry.bind::<pw::node::Node, _>(obj) else { return };
                let id = obj.id;
                let serial = props.get("object.serial").and_then(|s| s.parse().ok());
                let client = props.get("client.id").and_then(|s| s.parse().ok());
                let listener = proxy
                    .add_listener_local()
                    .info({
                        let state = state.clone();
                        let reconcile = reconcile.clone();
                        move |info| {
                            let Some(props) = info.props() else { return };
                            let pid = pid_of(props);
                            let client: Option<u32> = props.get("client.id").and_then(|s| s.parse().ok());
                            let app_name = props.get("application.name").map(str::to_string);
                            let media_role = props.get("media.role").map(str::to_string);
                            let binary = props.get("application.process.binary").map(str::to_string);
                            let changed = {
                                let mut st = state.borrow_mut();
                                match st.nodes.get_mut(&id) {
                                    Some(n) => {
                                        let mut dirty = false;
                                        if pid.is_some() && n.pid != pid {
                                            n.pid = pid;
                                            dirty = true;
                                        }
                                        if client.is_some() && n.client != client {
                                            n.client = client;
                                            dirty = true;
                                        }
                                        if let Some(a) = app_name {
                                            if n.meta.app_name != a {
                                                n.meta.app_name = a;
                                                dirty = true;
                                            }
                                        }
                                        if let Some(r) = media_role {
                                            if n.meta.media_role != r {
                                                n.meta.media_role = r;
                                                dirty = true;
                                            }
                                        }
                                        if let Some(b) = binary {
                                            if n.meta.binary != b {
                                                n.meta.binary = b;
                                                dirty = true;
                                            }
                                        }
                                        dirty
                                    }
                                    None => false,
                                }
                            };
                            if changed {
                                reconcile();
                            }
                        }
                    })
                    .register();
                state.borrow_mut().nodes.insert(
                    id,
                    NodeEntry {
                        _proxy: proxy,
                        _listener: listener,
                        pid: None,
                        client,
                        serial,
                        meta: NodeMeta { name, app_name, media_role, binary },
                    },
                );
                reconcile();
            }
        })
        .global_remove({
            let state = state.clone();
            let reconcile = reconcile.clone();
            move |id| {
                let removed = {
                    let mut st = state.borrow_mut();
                    if let Some(c) = st.clients.remove(&id) {
                        if let Some(pid) = c.pid {
                            st.steam_pid_cache.remove(&pid);
                        }
                    }
                    let removed_node = st.nodes.remove(&id);
                    if let Some(n) = &removed_node {
                        if let Some(pid) = n.pid {
                            st.steam_pid_cache.remove(&pid);
                        }
                    }
                    if st.capture.as_ref().is_some_and(|c| c.key == CaptureKey::Node(id)) {
                        st.capture = None;
                        info!("game audio stream {id} gone");
                    }
                    removed_node.is_some()
                };
                if removed {
                    reconcile();
                }
            }
        })
        .register();

    let _rx = rx.attach(mainloop.loop_(), {
        let state = state.clone();
        let reconcile = reconcile.clone();
        move |msg| match msg {
            Msg::Reconcile(target) => {
                {
                    let mut st = state.borrow_mut();
                    if st.target != target {
                        st.target = target;
                        st.missing_logged = None;
                    }
                }
                reconcile();
            }
        }
    });

    mainloop.run();
    Ok(())
}

fn pid_of(props: &spa::utils::dict::DictRef) -> Option<u32> {
    props.get("application.process.id").or(props.get("pipewire.sec.pid")).and_then(|s| s.parse().ok())
}

/// A node's process id: its own, else its client's (Wine's native streams)
fn node_pid(st: &State, n: &NodeEntry) -> Option<u32> {
    n.pid.or_else(|| n.client.and_then(|c| st.clients.get(&c)).and_then(|c| c.pid))
}

/// Check `/proc/<pid>/environ` for `SteamAppId=` or `SteamGameId=`
fn pid_is_steam_game(pid: u32) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    environ_is_steam_game(&bytes)
}

fn environ_is_steam_game(bytes: &[u8]) -> bool {
    bytes.split(|&b| b == 0).any(|entry| {
        (entry.starts_with(b"SteamAppId=") && entry.len() > b"SteamAppId=".len() && entry != b"SteamAppId=0")
            || (entry.starts_with(b"SteamGameId=") && entry.len() > b"SteamGameId=".len() && entry != b"SteamGameId=0")
    })
}

/// Whether a PipeWire output stream looks like a game without compositor focus info
fn matches_game_heuristic(meta: &NodeMeta, is_steam_pid: bool, apps: &[String]) -> bool {
    if meta.name.starts_with("effect_output.") || meta.name == "flydigi-haptics" || meta.app_name == "flydigi-daemon" {
        return false;
    }
    if meta.media_role.eq_ignore_ascii_case("game") {
        return true;
    }
    let is_wine_or_exe = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.ends_with(".exe") || lower == "wine64-preloader" || lower == "wine-preloader"
    };
    if is_wine_or_exe(&meta.name) || is_wine_or_exe(&meta.app_name) || is_wine_or_exe(&meta.binary) {
        return true;
    }
    if is_steam_pid {
        return true;
    }
    apps.iter().filter(|a| !a.is_empty()).any(|needle| {
        let n = needle.to_ascii_lowercase();
        meta.name.to_ascii_lowercase().contains(&n)
            || meta.app_name.to_ascii_lowercase().contains(&n)
            || meta.binary.to_ascii_lowercase().contains(&n)
    })
}

fn matches_stream_needle(meta: &NodeMeta, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let n = needle.to_ascii_lowercase();
    meta.name.to_ascii_lowercase().contains(&n)
        || meta.app_name.to_ascii_lowercase().contains(&n)
        || meta.binary.to_ascii_lowercase().contains(&n)
}

/// Reconcile, then tell the socket when the captured stream changed
fn reconcile(state: &Rc<RefCell<State>>, core: &pw::core::CoreRc, shared: &Arc<Shared>) {
    reconcile_capture(state, core, shared);
    let now = state.borrow().capture.as_ref().map(|c| c.name.clone());
    let changed = {
        let mut cur = shared.capturing.lock().unwrap();
        let changed = *cur != now;
        *cur = now;
        changed
    };
    if changed {
        if let Some(f) = shared.on_change.lock().unwrap().clone() {
            f();
        }
    }
}

/// Capture the matching output stream (or default sink); drop a capture that no longer fits
fn reconcile_capture(state: &Rc<RefCell<State>>, core: &pw::core::CoreRc, shared: &Arc<Shared>) {
    let apps = shared.games.lock().unwrap().apps.clone();
    let mut st = state.borrow_mut();

    // Populate Steam PID cache for AutoPipewire before immutable borrows
    if matches!(st.target, AudioTarget::AutoPipewire) {
        let pids: Vec<u32> = st.nodes.values().filter_map(|n| node_pid(&st, n)).collect();
        for pid in pids {
            st.steam_pid_cache.entry(pid).or_insert_with(|| pid_is_steam_game(pid));
        }
    }

    let want: Option<CaptureKey> = match &st.target {
        AudioTarget::Off => None,
        AudioTarget::Sink => Some(CaptureKey::Sink),
        AudioTarget::Pid(pid) => st
            .nodes
            .iter()
            .filter(|(_, n)| n.serial.is_some() && node_pid(&st, n) == Some(*pid))
            .max_by_key(|(_, n)| n.serial)
            .map(|(id, _)| CaptureKey::Node(*id)),
        AudioTarget::AutoPipewire => st
            .nodes
            .iter()
            .filter(|(_, n)| {
                if n.serial.is_none() {
                    return false;
                }
                let steam = node_pid(&st, n).and_then(|p| st.steam_pid_cache.get(&p).copied()).unwrap_or(false);
                matches_game_heuristic(&n.meta, steam, &apps)
            })
            .max_by_key(|(_, n)| n.serial)
            .map(|(id, _)| CaptureKey::Node(*id)),
        AudioTarget::Stream(needle) => st
            .nodes
            .iter()
            .filter(|(_, n)| n.serial.is_some() && matches_stream_needle(&n.meta, needle))
            .max_by_key(|(_, n)| n.serial)
            .map(|(id, _)| CaptureKey::Node(*id)),
    };

    if st.capture.as_ref().map(|c| c.key) == want {
        return;
    }
    if st.capture.take().is_some() {
        debug!("audio capture stopped");
    }
    let Some(key) = want else {
        match &st.target {
            AudioTarget::Pid(pid) => {
                let tag = format!("pid:{pid}");
                if st.missing_logged.as_deref() != Some(tag.as_str()) {
                    info!("no audio stream from pid {pid} yet");
                    st.missing_logged = Some(tag);
                }
            }
            AudioTarget::Stream(needle) => {
                let tag = format!("stream:{needle}");
                if st.missing_logged.as_deref() != Some(tag.as_str()) {
                    info!("no audio stream matching '{needle}' yet");
                    st.missing_logged = Some(tag);
                }
            }
            _ => {}
        }
        return;
    };

    match key {
        CaptureKey::Sink => match capture_sink(core, shared.clone()) {
            Ok((stream, listener)) => {
                info!("capturing default output sink");
                st.capture = Some(Capture { key, name: "default-sink".into(), _stream: stream, _listener: listener });
            }
            Err(e) => warn!("can't capture default sink: {e}"),
        },
        CaptureKey::Node(id) => {
            let node = &st.nodes[&id];
            let serial = node.serial.unwrap_or_default().to_string();
            let raw_name = if !node.meta.name.is_empty() {
                node.meta.name.clone()
            } else {
                node.meta.app_name.clone()
            };
            let pid = node_pid(&st, node).unwrap_or_default();
            match capture_node(core, &serial, shared.clone()) {
                Ok((stream, listener)) => {
                    info!("capturing game audio: {raw_name} (node {id}, pid {pid})");
                    let name = raw_name.trim_end_matches(".exe").to_string();
                    st.capture = Some(Capture { key, name, _stream: stream, _listener: listener });
                }
                Err(e) => warn!("can't capture node {id}: {e}"),
            }
        }
    }
}

fn capture_node(
    core: &pw::core::CoreRc,
    serial: &str,
    shared: Arc<Shared>,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<Dsp>), pw::Error> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Production",
        *pw::keys::NODE_NAME => "flydigi-haptics",
        *pw::keys::APP_NAME => "flydigi-daemon",
        "target.object" => serial,
        // Keep the game's channels (we fold them ourselves, LFE included)
        "stream.dont-remix" => "true",
        // Gone target: stop, don't fall back to the default source (the mic)
        "node.dont-reconnect" => "true",
    };
    connect_capture(core, props, shared)
}

fn capture_sink(
    core: &pw::core::CoreRc,
    shared: Arc<Shared>,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<Dsp>), pw::Error> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Production",
        *pw::keys::NODE_NAME => "flydigi-haptics",
        *pw::keys::APP_NAME => "flydigi-daemon",
        "stream.capture.sink" => "true",
        "stream.dont-remix" => "true",
    };
    connect_capture(core, props, shared)
}

fn connect_capture(
    core: &pw::core::CoreRc,
    props: pw::properties::PropertiesBox,
    shared: Arc<Shared>,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<Dsp>), pw::Error> {
    let stream = pw::stream::StreamRc::new(core.clone(), "flydigi-haptics", props)?;
    let listener = stream
        .add_local_listener_with_user_data(Dsp::new(shared))
        .param_changed(|_, dsp, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param) else { return };
            if media_type != spa::param::format::MediaType::Audio || media_subtype != spa::param::format::MediaSubtype::Raw {
                return;
            }
            let mut info = spa::param::audio::AudioInfoRaw::new();
            if info.parse(param).is_ok() {
                dsp.set_format(&info);
            }
        })
        .process(|stream, dsp| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data() else { return };
            let end = (offset + size).min(bytes.len());
            let samples: Vec<f32> =
                bytes[offset.min(end)..end].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            dsp.process(&samples);
        })
        .register()?;

    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&values).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    Ok((stream, listener))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUTOFF: f64 = 100.0;

    fn test_shared(tuning: AudioTuning, wake_tx: RawFd) -> Arc<Shared> {
        Arc::new(Shared {
            queue: Mutex::default(),
            wake_tx,
            tuning: Arc::new(Mutex::new(tuning)),
            games: Arc::new(Mutex::new(Games::default())),
            capturing: Mutex::new(None),
            on_change: Mutex::new(None),
            auto_target: Mutex::new(AudioTarget::Off),
            override_target: Mutex::new(None),
            focus_backend: Mutex::new("test".into()),
        })
    }

    #[test]
    fn lowpass_passes_bass_and_cuts_highs() {
        let rate = 48_000.0;
        let gain_at = |hz: f64| {
            let mut f = Lowpass::new(rate, CUTOFF);
            let mut peak = 0.0f64;
            for n in 0..(rate as usize) {
                let y = f.run((std::f64::consts::TAU * hz * n as f64 / rate).sin());
                if n > rate as usize / 2 {
                    peak = peak.max(y.abs());
                }
            }
            peak
        };
        assert!(gain_at(50.0) > 0.95);
        assert!((gain_at(CUTOFF) - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.03);
        assert!(gain_at(1000.0) < 0.001);
    }

    /// The 1 kHz output for a 48 kHz mono signal, default tuning
    fn run_dsp(signal: &[f32]) -> Vec<f32> {
        run_dsp_with(signal, AudioTuning::default())
    }

    fn run_dsp_with(signal: &[f32], tuning: AudioTuning) -> Vec<f32> {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
        let shared = test_shared(tuning, fds[1]);
        let mut dsp = Dsp::new(shared.clone());
        dsp.rate = 48_000.0;
        dsp.weights = vec![(1.0, 1.0)];
        let mut out = Vec::new();
        for chunk in signal.chunks(1024) {
            dsp.process(chunk);
            out.extend(shared.queue.lock().unwrap().samples.drain(..).map(|s| s.0));
        }
        out
    }

    fn peak(out: &[f32], from: usize, to: usize) -> f32 {
        out[from..to].iter().fold(0.0, |m, x| m.max(x.abs()))
    }

    #[test]
    fn hits_stand_out_of_a_steady_bed() {
        let signal: Vec<f32> = (0..48_000 * 5)
            .map(|n| {
                let t = n as f32 / 48_000.0;
                let amp = if (3.0..3.15).contains(&t) { 0.2 } else { 0.1 };
                amp * (std::f32::consts::TAU * 50.0 * t).sin()
            })
            .collect();
        let out = run_dsp(&signal);
        let bed = peak(&out, 2500, 2950);
        let hit = peak(&out, 3000, 3150);
        let after = peak(&out, 4500, 4950);
        assert!(hit > 0.6, "hit {hit}");
        assert!(bed < 0.35 * hit, "bed {bed} vs hit {hit}");
        assert!(after < 0.35 * hit, "bed after the hit {after}");
    }

    #[test]
    fn quiet_clicks_after_gameplay_are_not_hits() {
        let signal: Vec<f32> = (0..48_000 * 7)
            .map(|n| {
                let t = n as f32 / 48_000.0;
                let amp = if t < 3.0 { 0.5 } else if (6.0..6.06).contains(&t) { 0.03 } else { 0.0 };
                amp * (std::f32::consts::TAU * 50.0 * t).sin()
            })
            .collect();
        let with = peak(&run_dsp_with(&signal, AudioTuning::default()), 6000, 6200);
        let without = peak(&run_dsp_with(&signal, AudioTuning { hit_threshold: 0.0, ..AudioTuning::default() }), 6000, 6200);
        assert!(without > 0.0, "the click should play at all");
        assert!(with < 0.4 * without, "click: {with} with the threshold, {without} without");
    }

    #[test]
    fn folds_surround_to_stereo() {
        assert_eq!(weights(spa_sys::SPA_AUDIO_CHANNEL_FL, 0), (1.0, 0.0));
        assert_eq!(weights(spa_sys::SPA_AUDIO_CHANNEL_LFE, 3), (0.7, 0.7));
        assert_eq!(weights(0, 1), (0.0, 1.0));
    }

    #[test]
    fn gate_keeps_quiet_audio_off_and_wakes_once() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
        let shared = test_shared(AudioTuning::default(), fds[1]);
        let mut dsp = Dsp::new(shared.clone());
        dsp.rate = 48_000.0;
        dsp.weights = vec![(1.0, 0.0), (0.0, 1.0)];
        let tone = |amp: f32| -> Vec<f32> {
            (0..48_000)
                .flat_map(|n| {
                    let x = amp * (std::f32::consts::TAU * 60.0 * n as f32 / 48_000.0).sin();
                    [x, x]
                })
                .collect()
        };
        dsp.process(&tone(0.002));
        let quiet: f32 = shared.queue.lock().unwrap().samples.iter().map(|s| s.0.abs()).fold(0.0, f32::max);
        assert!(quiet < 1e-4, "quiet audio leaked: {quiet}");
        let mut buf = [0u8; 8];
        assert!(unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), 8) } < 0);
        let mut loud = 0.0f32;
        for chunk in tone(0.5).chunks(2048) {
            dsp.process(chunk);
            loud = shared.queue.lock().unwrap().samples.drain(..).fold(loud, |m, s| m.max(s.0.abs()));
        }
        assert!(loud > 0.6, "loud onset gated: {loud}");
        assert_eq!(unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), 8) }, 1);
        dsp.process(&tone(0.5));
        assert!(shared.queue.lock().unwrap().samples.len() <= QUEUE_MAX);
    }

    #[test]
    fn game_stream_heuristics_match_games_and_ignore_apps() {
        let meta = |name: &str, app: &str, role: &str, bin: &str| NodeMeta {
            name: name.into(),
            app_name: app.into(),
            media_role: role.into(),
            binary: bin.into(),
        };
        assert!(matches_game_heuristic(&meta("eldenring.exe", "eldenring.exe", "", "wine64-preloader"), false, &[]));
        assert!(matches_game_heuristic(&meta("Hollow Knight", "Hollow Knight", "Game", "hollow_knight"), false, &[]));
        assert!(matches_game_heuristic(&meta("FMOD", "Silksong", "", "silksong"), true, &[]));
        assert!(!matches_game_heuristic(&meta("Chromium", "Chromium", "", "chrome"), false, &[]));
        assert!(!matches_game_heuristic(&meta("Discord", "Discord", "Communication", "Discord"), false, &[]));
        assert!(!matches_game_heuristic(&meta("flydigi-haptics", "flydigi-daemon", "Production", "flydigi-daemon"), true, &[]));
        assert!(matches_game_heuristic(&meta("pcsx2-qt", "PCSX2", "", "pcsx2-qt"), false, &["pcsx2".into()]));
    }

    #[test]
    fn parses_steam_environ() {
        assert!(environ_is_steam_game(b"HOME=/home/u\0SteamAppId=1245620\0USER=u\0"));
        assert!(environ_is_steam_game(b"SteamGameId=570\0"));
        assert!(!environ_is_steam_game(b"SteamAppId=0\0HOME=/home/u\0"));
        assert!(!environ_is_steam_game(b"HOME=/home/u\0WAYLAND_DISPLAY=wayland-1\0"));
    }
}
