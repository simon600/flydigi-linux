//! Flydigi Apex 6 host daemon.
//!
//! A virtual Flydigi pad for Steam. The daemon claims the
//! real pad (cooperative "third-party takeover", which starts its full input
//! stream) and creates a virtual copy through `/dev/uhid` with the same HID
//! descriptor, reporting the Apex 5's product id (`37d7:2501`). Steam's SDL
//! Flydigi driver takes either id and names the model from the device type
//! the pad reports (150: Apex 6), so the real `37d7:2502` can be hidden from
//! SDL (`SDL_GAMECONTROLLER_IGNORE_DEVICES`) while openflydigi and
//! openrgb-daemon keep talking to it directly.
//!
//! Real → virtual: every report (input stream and replies) as is.
//! Virtual → real: SDL's requests, normalised to full frames, except its
//! claim (answered here: we hold the real claim) and its rumble, which the
//! daemon plays on the grip stream itself (`grip`): the firmware's rumble is
//! silent while a stream runs, and the stream is where game audio joins.
//!
//! The grips also play the focused game's audio (`audio`, `focus`): its
//! own PipeWire stream, low-passed, mixed with the rumble. With audio
//! haptics off (`audio.enabled`, also from the socket) nothing is captured
//! and SDL's rumble goes to the pad as it is: the firmware's own rumble.
//! State and settings over `$XDG_RUNTIME_DIR/flydigi-daemon.sock` (`ipc`).
//!
//! Third-party mode skips the pad's own button remaps, so the daemon reads
//! them from the active profile and applies them to the reports (`remap`):
//! when the virtual pad comes up, and again when the block's CRC32 changes
//! (checked with each claim renewal).
//!
//! The virtual pad exists while the real one streams input: it goes away
//! when the pad sleeps or the receiver is unplugged, as a wireless pad would.
//!
//! Nothing is written to the pad unless it streamed input in the last
//! 50 ms (it sends ~590 reports a second while claimed). Docking makes the
//! receiver stop answering for ~5 s and then re-enumerate: a write in that
//! window waits out the kernel's 5 s USB timeout holding hidraw's global
//! lock, stalling every other hidraw device (the Nollie's fans blink). The
//! pad goes silent first, so writes stop before the window. Once quiet, the
//! pad is claimed again only when its ordinary gamepad node (xpad, only
//! read) shows it awake, or at start.

mod audio;
mod config;
mod focus;
mod grip;
mod hotplug;
mod ipc;
mod pad;
mod remap;
mod uhid;

use clap::Parser;
use flydigi::apex6;
use pad::Pad;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn, Level};
use tracing_subscriber::FmtSubscriber;

const OWNER: &str = "flydigi-daemon";
/// Claim renewal while the pad streams (SDL renews every 30 s)
const HEARTBEAT: Duration = Duration::from_secs(20);
/// Input within this: the pad is there and writes may go out
const FRESH: Duration = Duration::from_millis(50);
/// At most one claim per this, when the gamepad node shows the pad awake
const REACQUIRE_EVERY: Duration = Duration::from_secs(2);
/// Without a gamepad node to watch: claim attempts this far apart
const BLIND_RETRY: Duration = Duration::from_secs(30);
/// No input for this long: the pad sleeps; drop the virtual pad
const ASLEEP_AFTER: Duration = Duration::from_secs(5);
/// Without a uevent socket: look for the pad this often
const REOPEN_EVERY: Duration = Duration::from_secs(2);
/// udev opens a new node up to us a moment after the kernel announces it
const OPEN_RETRIES: u32 = 10;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(100);
const EIO: u16 = 5;

static STOP: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_hup(_: libc::c_int) {
    RELOAD.store(true, Ordering::SeqCst);
}

/// SIGHUP seen: re-read the config
fn reload_if_asked(live: &config::Live, path: &std::path::Path, audio: Option<&Arc<audio::Audio>>, focus: Option<&focus::FocusHandle>) {
    if RELOAD.swap(false, Ordering::SeqCst) {
        live.reload(path);
        if let Some(f) = focus {
            f.reload();
        }
        if let Some(a) = audio {
            a.retarget();
        }
    }
}

fn parse_hex(s: &str) -> Result<u16, String> {
    u16::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}

#[derive(Parser, Debug)]
#[command(author, version, about = "Flydigi Apex 6 host daemon: a virtual Flydigi pad for Steam in front of the claimed real one")]
struct Args {
    /// Product id of the virtual pad, hex (2501: the Apex 5's, so the real 2502 can be ignored by SDL)
    #[arg(long, default_value = "2501", value_parser = parse_hex)]
    product: u16,

    /// Log every request passed to the pad
    #[arg(long)]
    debug: bool,

    /// Config file (default: ~/.config/flydigi-daemon/config.toml; optional)
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Rumble only: don't capture game audio (overrides audio.enabled)
    #[arg(long)]
    no_audio: bool,
}

fn main() {
    let args = Args::parse();
    let level = if args.debug { Level::DEBUG } else { Level::INFO };
    // Plain text under systemd (journald has its own timestamps and colours)
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let _ = tracing::subscriber::set_global_default(FmtSubscriber::builder().with_max_level(level).with_ansi(tty).finish());
    unsafe {
        libc::signal(libc::SIGINT, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_hup as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }

    let config_path = args.config.clone().unwrap_or_else(config::default_path);
    let config = config::load(&config_path).unwrap_or_else(|e| {
        warn!("config: {e}; using defaults");
        config::Config::default()
    });
    let live = config::Live::new(&config);

    // Spawned even with audio haptics off: they can be switched on from the socket
    let mut focus_handle: Option<focus::FocusHandle> = None;
    let audio = if args.no_audio {
        info!("game audio off (--no-audio)");
        None
    } else {
        match audio::Audio::spawn(live.audio.clone(), live.games.clone()).map(Arc::new) {
            Ok(a) => {
                match focus::spawn(a.clone(), live.games.clone()) {
                    Ok(h) => focus_handle = Some(h),
                    Err(e) => warn!("no focus tracking: {e}"),
                }
                Some(a)
            }
            Err(e) => {
                warn!("no game audio: {e}");
                None
            }
        }
    };

    let hub = ipc::Hub::new(live.clone(), config_path.clone(), audio.clone(), focus_handle.clone());
    if let Err(e) = ipc::spawn(&ipc::default_socket_path(), hub.clone()) {
        warn!("no socket: {e}");
    }

    // Created before the first look, so a pad appearing in between isn't missed
    let uevents = hotplug::open_uevent_socket();
    if uevents.is_none() {
        warn!("no uevent socket: looking for the pad every {}s", REOPEN_EVERY.as_secs());
    }
    let mut waiting_logged = false;
    let mut announced = false;
    while !STOP.load(Ordering::SeqCst) {
        reload_if_asked(&live, &config_path, audio.as_ref(), focus_handle.as_ref());
        match open_pad(announced) {
            Ok(pad) => {
                waiting_logged = false;
                info!("Apex 6 at {}", pad.path().display());
                hub.update(|s| s.connected = true);
                if let Err(e) = Bridge::new(
                    pad,
                    args.product,
                    audio.clone(),
                    focus_handle.clone(),
                    live.clone(),
                    config_path.clone(),
                    hub.clone(),
                )
                .run()
                {
                    warn!("pad lost: {e}");
                }
                hub.update(|s| {
                    s.connected = false;
                    s.online = false;
                    s.streaming = false;
                });
            }
            Err(e) => {
                if !waiting_logged {
                    info!("waiting for the Apex 6 ({e})");
                    waiting_logged = true;
                }
                announced = false;
                match &uevents {
                    // Sleeps until a hidraw node appears or a signal (stop, reload)
                    Some(fd) => {
                        if hotplug::wait(fd) {
                            announced = hotplug::apex6_added(fd);
                        }
                    }
                    None => sleep_unless_stopped(REOPEN_EVERY),
                }
            }
        }
    }
    info!("stopped");
}

/// The pad's vendor node; just announced, udev may not have opened it up to
/// us yet, so a few tries
fn open_pad(announced: bool) -> io::Result<Pad> {
    let tries = if announced { OPEN_RETRIES } else { 1 };
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for attempt in 0..tries {
        match Pad::open_first() {
            Ok(pad) => return Ok(pad),
            Err(e) => last = e,
        }
        if attempt + 1 < tries {
            std::thread::sleep(OPEN_RETRY_DELAY);
        }
    }
    Err(last)
}

fn sleep_unless_stopped(d: Duration) {
    let end = Instant::now() + d;
    while !STOP.load(Ordering::SeqCst) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Bridge {
    pad: Pad,
    product: u16,
    descriptor: Vec<u8>,
    virt: Option<uhid::Device>,
    last_input: Option<Instant>,
    next_acquire: Instant,
    next_heartbeat: Instant,
    /// The pad's xpad node: activity there while quiet = it woke up
    wake: Option<File>,
    /// A claim is due as soon as allowed (start, the pad woke up)
    wake_pending: bool,
    rumble: (u8, u8),
    reports_in: u64,
    grip: grip::Grip,
    /// The pad's own remaps, and the mapping block they came from
    remap: remap::Remap,
    mapping_info: Option<flydigi::profile::RamInfo>,
    /// The pad just came up: read its mapping after this pass
    mapping_due: bool,
    audio: Option<Arc<audio::Audio>>,
    focus: Option<focus::FocusHandle>,
    live: config::Live,
    config_path: PathBuf,
    hub: Arc<ipc::Hub>,
    /// Audio haptics as last seen (`audio.enabled`)
    audio_on: bool,
}

impl Bridge {
    fn new(
        pad: Pad,
        product: u16,
        audio: Option<Arc<audio::Audio>>,
        focus: Option<focus::FocusHandle>,
        live: config::Live,
        config_path: PathBuf,
        hub: Arc<ipc::Hub>,
    ) -> Self {
        let descriptor = match pad.descriptor() {
            Some(d) if d == pad::DESCRIPTOR => d,
            Some(d) => {
                warn!("unexpected vendor descriptor ({} bytes), using it as is", d.len());
                d
            }
            None => pad::DESCRIPTOR.to_vec(),
        };
        let now = Instant::now();
        let wake = pad.input_node().and_then(|path| {
            match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) {
                Ok(f) => {
                    info!("watching {} for the pad waking", path.display());
                    Some(f)
                }
                Err(e) => {
                    warn!("can't watch {} ({e}): claim retries every {}s", path.display(), BLIND_RETRY.as_secs());
                    None
                }
            }
        });
        Bridge {
            pad,
            product,
            descriptor,
            virt: None,
            last_input: None,
            next_acquire: now,
            next_heartbeat: now + HEARTBEAT,
            wake,
            wake_pending: true,
            rumble: (0, 0),
            reports_in: 0,
            grip: grip::Grip::new(live.rumble.clone()),
            audio,
            focus,
            live,
            config_path,
            hub,
            audio_on: true,
            remap: remap::Remap::default(),
            mapping_info: None,
            mapping_due: false,
        }
    }

    fn run(&mut self) -> io::Result<()> {
        let result = self.serve();
        // Leave the pad as we found it, if it's there to hear it
        if result.is_ok() && self.alive(Instant::now()) {
            if let Err(e) = self.grip.stop(&mut self.pad) {
                warn!("grip stream stop failed: {e}");
            }
            let _ = self.pad.send(&apex6::takeover(false, OWNER));
        }
        if self.virt.take().is_some() {
            info!("virtual pad removed");
        }
        self.hub.update(|s| s.online = false);
        result
    }

    fn serve(&mut self) -> io::Result<()> {
        while !STOP.load(Ordering::SeqCst) {
            reload_if_asked(&self.live, &self.config_path, self.audio.as_ref(), self.focus.as_ref());
            let now = Instant::now();
            self.keep_claim(now)?;

            let mut fds = vec![libc::pollfd { fd: self.pad.fd(), events: libc::POLLIN, revents: 0 }];
            if let Some(a) = &self.audio {
                fds.push(libc::pollfd { fd: a.wake_fd(), events: libc::POLLIN, revents: 0 });
            }
            let wake_at = fds.len();
            if let Some(w) = &self.wake {
                fds.push(libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            }
            let virt_at = fds.len();
            if let Some(v) = &self.virt {
                fds.push(libc::pollfd { fd: v.fd(), events: libc::POLLIN, revents: 0 });
            }
            let hub_at = fds.len();
            fds.push(libc::pollfd { fd: self.hub.wake_fd(), events: libc::POLLIN, revents: 0 });
            let timeout = match self.next_deadline(now) {
                // Rounded up: waking a hair early would spin until it's due
                Some(t) => t.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(i32::MAX as u128) as i32,
                None => -1,
            };
            let ret = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if ret < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            // Every pass: replies awaited by the grip session leave the rest queued
            self.pump_pad()?;
            if std::mem::take(&mut self.mapping_due) {
                self.load_mapping()?;
            }
            if self.wake.is_some() && fds[wake_at].revents & libc::POLLIN != 0 {
                self.pump_wake();
            }
            if fds.len() > virt_at && fds[virt_at].revents & libc::POLLIN != 0 {
                self.pump_steam()?;
            }
            if let Some(a) = &self.audio {
                a.drain_wake();
            }
            if fds[hub_at].revents & libc::POLLIN != 0 {
                self.hub.drain_wake();
            }
            let alive = self.alive(Instant::now());
            self.follow_audio_switch(alive)?;
            self.grip.update(&mut self.pad, self.audio.as_deref(), alive)?;
            let streaming = self.grip.streaming();
            self.hub.update(|s| s.streaming = streaming);
        }
        Ok(())
    }

    /// Audio haptics switched (socket, reload): off stops the grip stream
    /// (rumble goes to the firmware from now on), on takes rumble back
    fn follow_audio_switch(&mut self, alive: bool) -> io::Result<()> {
        let on = self.live.audio.lock().unwrap().enabled;
        if on == self.audio_on {
            return Ok(());
        }
        self.audio_on = on;
        info!("audio haptics {}", if on { "on" } else { "off: rumble goes to the pad's firmware" });
        if on {
            self.grip.rumble(self.rumble.0, self.rumble.1);
        } else {
            self.grip.rumble(0, 0);
            if alive {
                self.grip.stop(&mut self.pad)?;
                // The firmware picks up where the game's rumble is now
                if self.rumble != (0, 0) {
                    let mut packet = vec![0u8; 33];
                    packet[1..7].copy_from_slice(&[0x5A, 0xA5, apex6::CMD_RUMBLE, 6, self.rumble.0, self.rumble.1]);
                    packet[32] = apex6::checksum(&packet[1..]);
                    self.pad.send(&packet)?;
                }
            } else {
                self.grip.forget();
            }
        }
        Ok(())
    }

    /// When something is due without an event to wake for: the next grip
    /// packet, claim renewal, the pad counting as asleep, a claim attempt.
    /// None: wait for events only (input, Steam, game sound, the socket,
    /// the gamepad node, a signal)
    fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let mut next = self.grip.due();
        let mut consider = |t: Instant| next = Some(next.map_or(t, |n: Instant| n.min(t)));
        if self.alive(now) {
            consider(self.next_heartbeat);
            // The pad going quiet pauses a grip stream (its packets wake anyway)
        }
        if let Some(t) = self.last_input {
            if self.virt.is_some() {
                consider(t + ASLEEP_AFTER);
            }
        }
        if self.wake_pending || self.wake.is_none() {
            consider(self.next_acquire);
        }
        next
    }

    /// Read the active profile's button remaps when the mapping block isn't
    /// the one already read (A3 fingerprint first: one round trip when
    /// unchanged). A pad that doesn't answer keeps the last mapping.
    fn load_mapping(&mut self) -> io::Result<()> {
        use flydigi::profile;
        if !self.alive(Instant::now()) {
            return Ok(());
        }
        const TIMEOUT: Duration = Duration::from_millis(600);
        let ram = profile::RAM_MAPPING;
        let Some(info) = self.pad.ask(&profile::ram_info_request(ram), TIMEOUT, |r| profile::parse_ram_info(r, ram))? else {
            warn!("button mapping: the pad didn't answer");
            return Ok(());
        };
        if self.mapping_info == Some(info) {
            return Ok(());
        }
        let mut data = Vec::with_capacity(info.len as usize);
        for index in 0..profile::chunks(&info) {
            match self.pad.ask(&profile::ram_chunk_request(ram, index), TIMEOUT, |r| profile::parse_ram_chunk(r, ram, &info, index))? {
                Some(chunk) => data.extend(chunk),
                None => {
                    warn!("button mapping: no reply for chunk {index}");
                    return Ok(());
                }
            }
        }
        if !profile::verify(&info, &data) {
            warn!("button mapping: CRC32 mismatch (changed while reading?), next renewal tries again");
            return Ok(());
        }
        match profile::layer0(&data) {
            Ok(entries) => {
                let remap = remap::Remap::from_layer0(&entries);
                info!("button mapping (profile {}): {}", info.slot + 1, remap.summary());
                if !remap.skipped.is_empty() {
                    info!("left alone (not plain remaps): {}", remap.skipped.join(", "));
                }
                let described = remap.described.clone();
                self.hub.update(|s| s.mapping = described);
                self.remap = remap;
                self.mapping_info = Some(info);
            }
            Err(e) => warn!("button mapping not decoded: {e}"),
        }
        Ok(())
    }

    /// The pad streamed input within the last 50 ms: writes may go out
    fn alive(&self, now: Instant) -> bool {
        self.last_input.is_some_and(|t| now - t < FRESH)
    }

    /// Renew the claim while the pad streams; once it's quiet, claim only
    /// when the gamepad node shows it awake (never a timed write into a pad
    /// that may be docking); drop the virtual pad after a while
    fn keep_claim(&mut self, now: Instant) -> io::Result<()> {
        if self.alive(now) {
            if now >= self.next_heartbeat {
                self.pad.send(&apex6::takeover(true, OWNER))?;
                // Battery for the socket (SDL asks too, but only while Steam runs)
                self.pad.send(&apex6::build(0x01, &[]))?;
                // The profile's remaps changed (openflydigi, a slot switch)?
                self.load_mapping()?;
                self.next_heartbeat = now + HEARTBEAT;
            }
            return Ok(());
        }
        let quiet = self.last_input.map_or(Duration::MAX, |t| now - t);
        if quiet >= ASLEEP_AFTER && self.virt.take().is_some() {
            info!("pad quiet for {}s (asleep, docked?): virtual pad removed", ASLEEP_AFTER.as_secs());
            self.hub.update(|s| s.online = false);
            self.rumble = (0, 0);
            self.grip.rumble(0, 0);
            self.grip.forget();
        }
        if self.wake.is_none() && now >= self.next_acquire {
            self.wake_pending = true;
        }
        if self.wake_pending && now >= self.next_acquire {
            self.pad.send(&apex6::takeover(true, OWNER))?;
            self.wake_pending = false;
            self.next_acquire = now + if self.wake.is_some() { REACQUIRE_EVERY } else { BLIND_RETRY };
            self.next_heartbeat = now + HEARTBEAT;
        }
        Ok(())
    }

    /// Activity on the gamepad node: if the pad is quiet, it just woke up
    fn pump_wake(&mut self) {
        let Some(w) = &mut self.wake else { return };
        let mut buf = [0u8; 24 * 32];
        loop {
            match w.read(&mut buf) {
                Ok(n) if n > 0 => continue,
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    debug!("gamepad node gone ({e})");
                    self.wake = None;
                    break;
                }
            }
        }
        if !self.alive(Instant::now()) && !self.wake_pending {
            debug!("gamepad node active while quiet: claiming");
            self.wake_pending = true;
        }
    }

    fn pump_pad(&mut self) -> io::Result<()> {
        while let Some(mut report) = self.pad.read()? {
            let input = report[..3] == [0x5A, 0xA5, apex6::CMD_INPUT];
            if input {
                self.remap.apply(&mut report);
            }
            if input {
                self.last_input = Some(Instant::now());
                self.reports_in += 1;
                if self.virt.is_none() {
                    self.create_virtual()?;
                }
            } else if report[..2] == [0x5A, 0xA5] {
                debug!("pad reply {:#04x}: {}", report[2], hex(&report));
                // Info (ours or SDL's): model and battery for the socket
                if report[2] == 0x01 && report[3..5] == [1, 0] {
                    let p = &report[5..];
                    let info = apex6::Info { device_type: p[0], wireless: p[1] == 1, battery: p[6] & 0x0F, charging: p[6] >> 4 != 0, has_led: true };
                    let model = info.model().to_string();
                    self.hub.update(|s| {
                        s.model = model;
                        s.battery = Some(info.battery);
                        s.charging = info.charging;
                    });
                }
            }
            if let Some(v) = &mut self.virt {
                v.input(&report)?;
            }
        }
        Ok(())
    }

    fn create_virtual(&mut self) -> io::Result<()> {
        let spec = uhid::Spec {
            name: "Flydigi APEX 6",
            phys: "flydigi-daemon/uhid",
            uniq: "Flydigi APEX 6",
            bus: uhid::BUS_USB,
            vendor: flydigi::VID as u32,
            product: self.product as u32,
            version: 0x0100,
            descriptor: &self.descriptor,
        };
        match uhid::Device::create(&spec) {
            Ok(v) => {
                info!("pad streaming: virtual pad created ({:04x}:{:04x})", flydigi::VID, self.product);
                self.virt = Some(v);
                self.hub.update(|s| s.online = true);
                // Model and battery right away, the button mapping after this pass
                if self.alive(Instant::now()) {
                    self.pad.send(&apex6::build(0x01, &[]))?;
                }
                self.mapping_due = true;
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                warn!("no access to /dev/uhid (udev rule missing?): {e}");
                STOP.store(true, Ordering::SeqCst);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn pump_steam(&mut self) -> io::Result<()> {
        let Some(v) = &mut self.virt else { return Ok(()) };
        match v.read_event()? {
            uhid::Event::Output(data) => {
                let Some(packet) = pad::normalise(&data) else {
                    debug!("ignored output {}", hex(&data));
                    return Ok(());
                };
                match packet[3] {
                    apex6::CMD_TAKEOVER => {
                        // We hold the real claim; SDL only needs an answer
                        debug!("SDL claim {} (answered here)", if packet[5] == 1 { "acquire" } else { "release" });
                        v.input(&pad::takeover_granted())?;
                    }
                    apex6::CMD_RUMBLE => {
                        let levels = (packet[5], packet[6]);
                        if levels != self.rumble {
                            if self.rumble == (0, 0) {
                                info!("rumble from Steam: strong {} weak {}", levels.0, levels.1);
                            } else {
                                debug!("rumble from Steam: strong {} weak {}", levels.0, levels.1);
                            }
                            self.rumble = levels;
                        }
                        if self.audio_on {
                            self.grip.rumble(levels.0, levels.1);
                        } else if self.alive(Instant::now()) {
                            // Audio haptics off: the firmware's own rumble
                            self.pad.send(&packet)?;
                        }
                    }
                    cmd if self.alive(Instant::now()) => {
                        debug!("SDL request {cmd:#04x} -> pad");
                        self.pad.send(&packet)?;
                    }
                    // A pad that went silent may be docking: SDL asks again
                    cmd => debug!("SDL request {cmd:#04x} dropped: pad quiet"),
                }
            }
            uhid::Event::GetReport { id, rnum } => {
                debug!("GET_REPORT {rnum} refused");
                v.refuse_get_report(id, EIO)?;
            }
            uhid::Event::SetReport { id, rnum } => {
                debug!("SET_REPORT {rnum} refused");
                v.refuse_set_report(id, EIO)?;
            }
            uhid::Event::Open => info!("virtual pad opened (Steam / a game)"),
            uhid::Event::Close => {
                info!("virtual pad closed");
                self.rumble = (0, 0);
                self.grip.rumble(0, 0);
            }
            other => debug!("uhid {other:?}"),
        }
        Ok(())
    }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}
