//! Unix socket at $XDG_RUNTIME_DIR/flydigi-daemon.sock: one JSON request per
//! line, one `{"ok", "message", "data"}` response each, in order, and every
//! client gets `{"event": "state_changed", "data": ...}` on each change.
//!
//! ```text
//! {"command": "status"}
//! {"command": "set", "key": "audio.enabled", "value": false}   applied live, saved to config.toml
//! {"command": "set", "key": "audio.bed", "value": 0.2}
//! {"command": "target", "mode": "auto"}                        follow focus backend / config
//! {"command": "target", "mode": "sink"}                        capture default output sink
//! {"command": "target", "mode": "off"}                         stop capturing
//! {"command": "target", "mode": "pid", "value": 12345}         capture stream of PID 12345
//! {"command": "target", "mode": "stream", "value": "elden"}    capture stream matching substring
//! {"command": "reload"}                                        re-read config.toml
//! ```

use crate::audio::{Audio, AudioTarget};
use crate::config::Live;
use crate::focus::FocusHandle;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub connected: bool,
    pub online: bool,
    pub model: String,
    /// 0..=10 as the pad reports it
    pub battery: Option<u8>,
    pub charging: bool,
    pub streaming: bool,
    /// The pad's button remaps the daemon applies ("m1", "x")
    pub mapping: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct Request {
    command: String,
    key: Option<String>,
    mode: Option<String>,
    value: Option<Value>,
}

pub struct Hub {
    status: Mutex<Status>,
    clients: Mutex<Vec<UnixStream>>,
    live: Live,
    config_path: PathBuf,
    audio: Option<Arc<Audio>>,
    focus: Option<FocusHandle>,
    /// eventfd: readable when a client changed something the main loop
    /// acts on (audio haptics switched), so it doesn't need a timeout
    wake: OwnedFd,
}

pub fn default_socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("flydigi-daemon.sock")
}

impl Hub {
    pub fn new(live: Live, config_path: PathBuf, audio: Option<Arc<Audio>>, focus: Option<FocusHandle>) -> Arc<Hub> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(fd >= 0, "eventfd: {}", std::io::Error::last_os_error());
        let wake = unsafe { OwnedFd::from_raw_fd(fd) };
        let hub = Arc::new(Hub {
            status: Mutex::default(),
            clients: Mutex::default(),
            live,
            config_path,
            audio,
            focus,
            wake,
        });
        if let Some(a) = &hub.audio {
            let weak = Arc::downgrade(&hub);
            a.on_change(Arc::new(move || {
                if let Some(h) = weak.upgrade() {
                    h.broadcast();
                }
            }));
        }
        hub
    }

    /// Change the status; clients hear about it when something changed
    pub fn update(&self, f: impl FnOnce(&mut Status)) {
        let changed = {
            let mut s = self.status.lock().unwrap();
            let before = s.clone();
            f(&mut s);
            *s != before
        };
        if changed {
            self.broadcast();
        }
    }

    fn state(&self) -> Value {
        let s = self.status.lock().unwrap().clone();
        json!({
            "connected": s.connected,
            "online": s.online,
            "model": s.model,
            "battery": s.battery.map(|b| (b.min(10) as u32) * 10),
            "charging": s.charging,
            "streaming": s.streaming,
            "mapping": s.mapping.iter().map(|(from, to)| json!({ "from": from, "to": to })).collect::<Vec<_>>(),
            "game": self.audio.as_ref().and_then(|a| a.capturing()),
            "audio_available": self.audio.is_some(),
            "target_mode": self.audio.as_ref().map_or_else(|| "disabled".to_string(), |a| a.target_mode()),
            "focus_backend": self.audio.as_ref().map_or_else(|| "disabled".to_string(), |a| a.focus_backend()),
            "settings": self.live.settings(),
        })
    }

    /// Readable after a client changed settings
    pub fn wake_fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    pub fn drain_wake(&self) {
        let mut n = 0u64;
        unsafe { libc::read(self.wake.as_raw_fd(), (&mut n as *mut u64).cast(), 8) };
    }

    fn poke(&self) {
        let one = 1u64;
        unsafe { libc::write(self.wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }

    pub fn broadcast(&self) {
        let line = json!({ "event": "state_changed", "data": self.state() }).to_string() + "\n";
        self.clients.lock().unwrap().retain_mut(|c| c.write_all(line.as_bytes()).is_ok());
    }

    fn handle(&self, req: Request) -> Value {
        let reply = |ok: bool, message: String, data: Option<Value>| {
            let mut v = json!({ "ok": ok, "message": message });
            if let Some(d) = data {
                v["data"] = d;
            }
            v
        };
        match req.command.as_str() {
            "status" => reply(true, "ok".into(), Some(self.state())),
            "set" => {
                let (Some(key), Some(value)) = (req.key, req.value) else {
                    return reply(false, "set takes key and value".into(), None);
                };
                match self.live.set(&self.config_path, &key, &value) {
                    Ok(stored) => {
                        if key == "audio.enabled" {
                            if let Some(a) = &self.audio {
                                a.retarget();
                            }
                        }
                        self.poke();
                        self.broadcast();
                        reply(true, "ok".into(), Some(json!({ "key": key, "value": stored })))
                    }
                    Err(e) => reply(false, e, None),
                }
            }
            "target" => {
                let Some(a) = &self.audio else {
                    return reply(false, "audio capture is not available".into(), None);
                };
                let mode = req.mode.as_deref().unwrap_or("");
                match parse_target_request(mode, req.value.as_ref()) {
                    Ok(override_target) => {
                        let label = override_target.as_ref().map_or_else(|| "auto".into(), AudioTarget::describe);
                        info!("IPC target = {label}");
                        a.set_override(override_target);
                        self.poke();
                        reply(true, "ok".into(), Some(json!({ "target_mode": a.target_mode() })))
                    }
                    Err(e) => reply(false, e, None),
                }
            }
            "reload" => {
                self.live.reload(&self.config_path);
                if let Some(f) = &self.focus {
                    f.reload();
                }
                if let Some(a) = &self.audio {
                    a.retarget();
                }
                self.poke();
                self.broadcast();
                reply(true, "ok".into(), None)
            }
            other => reply(false, format!("unknown command {other}"), None),
        }
    }
}

fn parse_target_request(mode: &str, value: Option<&Value>) -> Result<Option<AudioTarget>, String> {
    match mode {
        "auto" => Ok(None),
        "sink" => Ok(Some(AudioTarget::Sink)),
        "off" | "none" => Ok(Some(AudioTarget::Off)),
        "pid" => {
            let pid = value
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&p| p > 0)
                .ok_or_else(|| "target mode 'pid' requires a positive integer value".to_string())?;
            Ok(Some(AudioTarget::Pid(pid)))
        }
        "stream" => {
            let name = value
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "target mode 'stream' requires a non-empty string value".to_string())?;
            Ok(Some(AudioTarget::Stream(name.to_string())))
        }
        other => Err(format!("unknown target mode '{other}' (expected auto, sink, off, pid, or stream)")),
    }
}

/// Listen on its own thread, one thread per client
pub fn spawn(path: &Path, hub: Arc<Hub>) -> std::io::Result<()> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)?;
    info!("IPC listening on {}", path.display());
    std::thread::Builder::new().name("ipc".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let hub = hub.clone();
            let _ = std::thread::Builder::new().name("ipc-client".into()).spawn(move || serve(stream, hub));
        }
    })?;
    Ok(())
}

fn serve(stream: UnixStream, hub: Arc<Hub>) {
    let Ok(events) = stream.try_clone() else { return };
    hub.clients.lock().unwrap().push(events);
    let Ok(mut out) = stream.try_clone() else { return };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(req) => hub.handle(req),
            Err(e) => json!({ "ok": false, "message": format!("bad request: {e}") }),
        };
        // Responses and events share the stream: one write each, under the clients lock
        let line = response.to_string() + "\n";
        let _guard = hub.clients.lock().unwrap();
        if out.write_all(line.as_bytes()).is_err() {
            break;
        }
    }
    debug!("IPC client left");
}

impl Drop for Hub {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(default_socket_path()) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("socket not removed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn parses_target_modes() {
        assert_eq!(parse_target_request("auto", None).unwrap(), None);
        assert_eq!(parse_target_request("sink", None).unwrap(), Some(AudioTarget::Sink));
        assert_eq!(parse_target_request("off", None).unwrap(), Some(AudioTarget::Off));
        assert_eq!(parse_target_request("pid", Some(&json!(4242))).unwrap(), Some(AudioTarget::Pid(4242)));
        assert_eq!(parse_target_request("pid", Some(&json!("4242"))).unwrap(), Some(AudioTarget::Pid(4242)));
        assert_eq!(
            parse_target_request("stream", Some(&json!("eldenring"))).unwrap(),
            Some(AudioTarget::Stream("eldenring".into()))
        );
        assert!(parse_target_request("pid", Some(&json!(0))).is_err());
        assert!(parse_target_request("stream", Some(&json!(""))).is_err());
        assert!(parse_target_request("bogus", None).is_err());
    }

    #[test]
    fn status_keeps_backwards_compatible_fields() {
        let live = Live::new(&Config::default());
        let hub = Hub::new(live, PathBuf::from("/nonexistent/config.toml"), None, None);
        let resp = hub.handle(Request { command: "status".into(), key: None, mode: None, value: None });
        assert_eq!(resp["ok"], json!(true));
        let d = &resp["data"];
        for field in [
            "connected",
            "online",
            "model",
            "battery",
            "charging",
            "streaming",
            "mapping",
            "game",
            "audio_available",
            "target_mode",
            "focus_backend",
            "settings",
        ] {
            assert!(d.get(field).is_some(), "missing field {field}");
        }
    }
}
