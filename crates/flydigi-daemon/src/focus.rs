//! Pluggable game targeting for audio haptics.
//!
//! Runs on its own thread using pure `std` + `libc::poll` (no async runtime):
//! - `auto` (default): uses Hyprland window focus when Hyprland is available,
//!   otherwise falls back to PipeWire + `/proc` game-stream auto-detection.
//! - `hyprland`: Hyprland focused-window tracking only (`.socket2.sock` +
//!   `j/activewindow`, 150 ms debounce, zero CPU when idle).
//! - `pipewire`: compositor-agnostic PipeWire + `/proc` game-stream matching.
//! - `sink`: capture the default PipeWire output sink monitor.
//! - `manual`: idle until targeted explicitly via IPC (`flydigi-ctl target ...`).

use crate::audio::{Audio, AudioTarget};
use crate::config::{Games, TargetMode};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const DEBOUNCE: Duration = Duration::from_millis(150);
const QUERY_TIMEOUT: Duration = Duration::from_millis(1000);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// Handle to wake the focus thread when `[games]` config is reloaded
#[derive(Clone)]
pub struct FocusHandle {
    wake: Arc<OwnedFd>,
}

impl FocusHandle {
    pub fn reload(&self) {
        let one = 1u64;
        unsafe { libc::write(self.wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
}

pub fn spawn(audio: Arc<Audio>, games: Arc<Mutex<Games>>) -> io::Result<FocusHandle> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
    let thread_wake = wake.clone();
    std::thread::Builder::new().name("focus".into()).spawn(move || {
        run(audio, games, thread_wake);
    })?;
    Ok(FocusHandle { wake })
}

fn drain_eventfd(fd: &OwnedFd) {
    let mut n = 0u64;
    while unsafe { libc::read(fd.as_raw_fd(), (&mut n as *mut u64).cast(), 8) } > 0 {}
}

/// Sleep for `duration`, waking early if `wake` fires (returns true if woken)
fn wait_or_reload(wake: &OwnedFd, duration: Option<Duration>) -> bool {
    let mut pfd = libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let timeout = match duration {
        Some(d) => d.as_millis().min(i32::MAX as u128) as i32,
        None => -1,
    };
    let ret = unsafe { libc::poll(&mut pfd, 1, timeout) };
    if ret > 0 && pfd.revents & libc::POLLIN != 0 {
        drain_eventfd(wake);
        return true;
    }
    false
}

/// Hints that the session is Hyprland even if its socket isn't up yet
fn hyprland_expected() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || std::env::var("XDG_CURRENT_DESKTOP")
            .map(|d| d.to_ascii_lowercase().contains("hyprland"))
            .unwrap_or(false)
}

fn run(audio: Arc<Audio>, games: Arc<Mutex<Games>>, wake: Arc<OwnedFd>) {
    loop {
        let mode = games.lock().unwrap().mode;
        match mode {
            TargetMode::Pipewire => {
                info!("audio targeting: pipewire (compositor-agnostic)");
                audio.set_focus_backend("pipewire");
                audio.set_auto_target(AudioTarget::AutoPipewire);
                wait_or_reload(&wake, None);
            }
            TargetMode::Sink => {
                info!("audio targeting: default sink");
                audio.set_focus_backend("sink");
                audio.set_auto_target(AudioTarget::Sink);
                wait_or_reload(&wake, None);
            }
            TargetMode::Manual => {
                info!("audio targeting: manual (waiting for IPC target)");
                audio.set_focus_backend("manual");
                audio.set_auto_target(AudioTarget::Off);
                wait_or_reload(&wake, None);
            }
            TargetMode::Hyprland => {
                audio.set_focus_backend("hyprland");
                match hyprland_instance_dir() {
                    Some(dir) => watch_hyprland(&dir, &audio, &games, &wake),
                    None => {
                        debug!("Hyprland socket unavailable; retrying");
                        wait_or_reload(&wake, Some(RECONNECT_DELAY));
                    }
                }
            }
            TargetMode::Auto => {
                if let Some(dir) = hyprland_instance_dir() {
                    info!("audio targeting: hyprland");
                    audio.set_focus_backend("hyprland");
                    watch_hyprland(&dir, &audio, &games, &wake);
                } else if hyprland_expected() {
                    // Brief grace window if daemon started right as Hyprland was coming up
                    debug!("Hyprland expected but socket not ready; waiting briefly");
                    if wait_or_reload(&wake, Some(RECONNECT_DELAY)) {
                        continue;
                    }
                    if let Some(dir) = hyprland_instance_dir() {
                        info!("audio targeting: hyprland");
                        audio.set_focus_backend("hyprland");
                        watch_hyprland(&dir, &audio, &games, &wake);
                    } else {
                        info!("audio targeting: pipewire fallback (Hyprland socket unavailable)");
                        audio.set_focus_backend("pipewire");
                        audio.set_auto_target(AudioTarget::AutoPipewire);
                        wait_or_reload(&wake, None);
                    }
                } else {
                    info!("audio targeting: pipewire (no Hyprland session)");
                    audio.set_focus_backend("pipewire");
                    audio.set_auto_target(AudioTarget::AutoPipewire);
                    wait_or_reload(&wake, None);
                }
            }
        }
    }
}

/// Directory of the running Hyprland instance (`$XDG_RUNTIME_DIR/hypr/<sig>`)
fn hyprland_instance_dir() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").ok()?).join("hypr");
    if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        let dir = base.join(sig);
        if dir.join(".socket.sock").exists() && dir.join(".socket2.sock").exists() {
            return Some(dir);
        }
    }
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(&base).ok()?.flatten() {
        let dir = entry.path();
        if !dir.join(".socket.sock").exists() || !dir.join(".socket2.sock").exists() {
            continue;
        }
        let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else { continue };
        if newest.as_ref().is_none_or(|(t, _)| mtime > *t) {
            newest = Some((mtime, dir));
        }
    }
    newest.map(|(_, dir)| dir)
}

/// One-shot JSON query on Hyprland's `.socket.sock`
fn hyprland_request_json(dir: &Path, command: &str) -> Result<serde_json::Value, String> {
    let mut stream = UnixStream::connect(dir.join(".socket.sock")).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(QUERY_TIMEOUT));
    let _ = stream.set_write_timeout(Some(QUERY_TIMEOUT));
    stream.write_all(command.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(4096);
    stream.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    serde_json::from_slice(&buf).map_err(|e| format!("bad json: {e}"))
}

/// Hyprland window tags from `j/activewindow` (trailing `*` from window rules stripped)
fn window_tags(window: &serde_json::Value) -> Vec<String> {
    window["tags"]
        .as_array()
        .map(|tags| tags.iter().filter_map(|t| t.as_str()).map(|t| t.trim_end_matches('*').to_string()).collect())
        .unwrap_or_default()
}

/// The focused game's process id, None when the window isn't a game
fn game_pid(window: &serde_json::Value, games: &Games) -> Option<u32> {
    let s = |key: &str| window[key].as_str().unwrap_or_default().to_string();
    let game = window_tags(window).iter().any(|t| games.tags.contains(t))
        || games.content_types.contains(&s("contentType"))
        || games.classes.contains(&s("class"));
    game.then(|| window["pid"].as_u64()).flatten().map(|p| p as u32)
}

/// Watch Hyprland's `.socket2.sock` using pure `libc::poll`; returns if the
/// socket closes or `[games].mode` changed away from Hyprland/Auto
fn watch_hyprland(dir: &Path, audio: &Audio, games: &Arc<Mutex<Games>>, wake: &OwnedFd) {
    let stream = match UnixStream::connect(dir.join(".socket2.sock")) {
        Ok(s) => s,
        Err(e) => {
            debug!("Hyprland event socket unavailable ({e}); retrying");
            wait_or_reload(wake, Some(RECONNECT_DELAY));
            return;
        }
    };
    if let Err(e) = stream.set_nonblocking(true) {
        warn!("Hyprland socket nonblocking failed: {e}");
        return;
    }

    let mut current: Option<Option<u32>> = None;
    let mut deadline: Option<Instant> = Some(Instant::now());
    let mut pending = Vec::<u8>::with_capacity(1024);
    let mut buf = [0u8; 4096];

    loop {
        let timeout = match deadline {
            Some(t) => t.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(i32::MAX as u128) as i32,
            None => -1,
        };
        let mut fds = [
            libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ret < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            warn!("Hyprland poll failed: {}", io::Error::last_os_error());
            return;
        }

        if fds[1].revents & libc::POLLIN != 0 {
            drain_eventfd(wake);
            let mode = games.lock().unwrap().mode;
            if !matches!(mode, TargetMode::Auto | TargetMode::Hyprland) {
                return;
            }
            // Config reloaded while staying on Hyprland: re-evaluate the focused window
            deadline = Some(Instant::now());
        }

        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            warn!("Hyprland event socket closed; reconnecting");
            wait_or_reload(wake, Some(RECONNECT_DELAY));
            return;
        }

        if fds[0].revents & libc::POLLIN != 0 {
            loop {
                match (&stream).read(&mut buf) {
                    Ok(0) => {
                        warn!("Hyprland event socket closed; reconnecting");
                        wait_or_reload(wake, Some(RECONNECT_DELAY));
                        return;
                    }
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);
                        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                            let line = String::from_utf8_lossy(&pending[..pos]);
                            if let Some((name, _)) = line.split_once(">>") {
                                if name == "activewindowv2" {
                                    deadline = Some(Instant::now() + DEBOUNCE);
                                }
                            }
                            pending.drain(..=pos);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        warn!("Hyprland event read failed ({e}); reconnecting");
                        wait_or_reload(wake, Some(RECONNECT_DELAY));
                        return;
                    }
                }
            }
        }

        if deadline.is_some_and(|t| Instant::now() >= t) {
            deadline = None;
            match hyprland_request_json(dir, "j/activewindow") {
                Ok(window) => {
                    let pid = game_pid(&window, &games.lock().unwrap().clone());
                    if current != Some(pid) {
                        match pid {
                            Some(p) => info!("game in focus: {} (pid {p})", window["class"].as_str().unwrap_or("?")),
                            None if current.flatten().is_some() => info!("game out of focus"),
                            None => {}
                        }
                        audio.set_auto_target(pid.map_or(AudioTarget::Off, AudioTarget::Pid));
                        current = Some(pid);
                    }
                }
                Err(e) => warn!("activewindow query failed: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_only() {
        let game: serde_json::Value =
            serde_json::from_str(r#"{"class":"steam_app_570","pid":4242,"tags":["games*"],"contentType":"game"}"#).unwrap();
        let g = Games::default();
        assert_eq!(game_pid(&game, &g), Some(4242));
        let tagged: serde_json::Value = serde_json::from_str(r#"{"pid":7,"tags":["games"]}"#).unwrap();
        assert_eq!(game_pid(&tagged, &g), Some(7));
        let browser: serde_json::Value = serde_json::from_str(r#"{"class":"chromium","pid":99,"tags":[]}"#).unwrap();
        assert_eq!(game_pid(&browser, &g), None);
        assert_eq!(game_pid(&serde_json::json!({}), &g), None);
        let listed = Games { classes: vec!["chromium".into()], ..Games::default() };
        assert_eq!(game_pid(&browser, &listed), Some(99));
    }

    #[test]
    fn strips_rule_star_from_tags() {
        let v: serde_json::Value = serde_json::from_str(r#"{"tags":["games*","float"]}"#).unwrap();
        assert_eq!(window_tags(&v), vec!["games", "float"]);
    }
}
