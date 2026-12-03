//! `~/.config/flydigi-daemon/config.toml` (optional; defaults without it).
//! SIGHUP (`systemctl --user reload flydigi-daemon`) re-reads it: `[audio]`
//! and `[rumble]` apply at once, `[games]` at the next focus change. The
//! socket's `set` changes one value live and writes it back into the file
//! (`toml_edit`: comments and layout stay).

use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub audio: AudioTuning,
    pub rumble: RumbleTuning,
    pub games: Games,
}

/// The focused game's audio on the grips
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct AudioTuning {
    /// Audio haptics: the game's audio and its rumble on the grip stream.
    /// Off: no capture, and rumble goes to the pad as it is (the firmware's)
    pub enabled: bool,
    /// Multiplier on top of the automatic gain
    pub gain: f32,
    /// The grips get the audio below this (Hz)
    pub cutoff_hz: f32,
    /// The automatic gain brings the recent (~2 s) bass peak to this share of full scale
    pub target: f32,
    /// ...by at most this much
    pub max_gain: f32,
    /// Gate: audio counts above the larger of `gate` (absolute, before any
    /// gain) and `gate_relative` × the recent peak
    pub gate: f32,
    pub gate_relative: f32,
    /// Steady sound (music, engine drone) plays at this share of a hit
    pub bed: f32,
    /// A hit fades over this long (ms)
    pub hit_decay_ms: f32,
    /// A jump counts as a hit only when it reaches this share of the game's
    /// long-term loudness (its loudest bass over ~30 s), so quiet sounds in a
    /// quiet stretch (menu clicks) stay steady sound; 0 = any jump counts
    pub hit_threshold: f32,
}

impl Default for AudioTuning {
    fn default() -> Self {
        Self {
            enabled: true,
            gain: 1.0,
            cutoff_hz: 100.0,
            target: 0.8,
            max_gain: 30.0,
            gate: 0.01,
            gate_relative: 0.1,
            bed: 0.25,
            hit_decay_ms: 80.0,
            hit_threshold: 0.15,
        }
    }
}

/// Steam's / the game's rumble as grip tones
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct RumbleTuning {
    /// Tone for the strong (low-frequency) motor level, left grip (Hz)
    pub strong_hz: f32,
    /// Tone for the weak (high-frequency) motor level, right grip (Hz)
    pub weak_hz: f32,
    /// Multiplier on the levels (255 = full scale at 1.0)
    pub gain: f32,
}

impl Default for RumbleTuning {
    fn default() -> Self {
        Self { strong_hz: 80.0, weak_hz: 160.0, gain: 1.0 }
    }
}

/// How `flydigi-daemon` chooses which PipeWire audio to capture for grip haptics
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetMode {
    /// Use Hyprland window focus when Hyprland is running, else PipeWire game-stream auto-detection
    #[default]
    Auto,
    /// Hyprland focused-window tracking only
    Hyprland,
    /// Compositor-agnostic PipeWire + /proc game-stream detection
    Pipewire,
    /// Capture the default PipeWire output sink monitor (all system audio)
    Sink,
    /// Capture nothing until targeted explicitly via IPC (`flydigi-ctl target ...`)
    Manual,
}

/// What counts as a game for audio haptics
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Games {
    /// Targeting backend: auto | hyprland | pipewire | sink | manual
    pub mode: TargetMode,
    /// Hyprland window tags that mark a game
    pub tags: Vec<String>,
    /// Hyprland content types that mark a game
    pub content_types: Vec<String>,
    /// Hyprland window classes that count as games without a tag
    pub classes: Vec<String>,
    /// Case-insensitive PipeWire node/app name substrings that count as games
    /// in `pipewire` / `auto` fallback mode
    pub apps: Vec<String>,
}

impl Default for Games {
    fn default() -> Self {
        Self {
            mode: TargetMode::Auto,
            tags: vec!["games".into()],
            content_types: vec!["game".into()],
            classes: Vec::new(),
            apps: Vec::new(),
        }
    }
}

impl Config {
    /// Out-of-range values clamped to something that still works
    fn sanitise(mut self) -> Self {
        let a = &mut self.audio;
        a.gain = a.gain.clamp(0.0, 10.0);
        a.cutoff_hz = a.cutoff_hz.clamp(20.0, 400.0);
        a.target = a.target.clamp(0.0, 1.0);
        a.max_gain = a.max_gain.clamp(1.0, 1000.0);
        a.gate = a.gate.clamp(0.0, 1.0);
        a.gate_relative = a.gate_relative.clamp(0.0, 1.0);
        a.bed = a.bed.clamp(0.0, 1.0);
        a.hit_decay_ms = a.hit_decay_ms.clamp(1.0, 2000.0);
        a.hit_threshold = a.hit_threshold.clamp(0.0, 1.0);
        let r = &mut self.rumble;
        r.strong_hz = r.strong_hz.clamp(10.0, 400.0);
        r.weak_hz = r.weak_hz.clamp(10.0, 400.0);
        r.gain = r.gain.clamp(0.0, 4.0);
        self
    }
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("flydigi-daemon/config.toml")
}

/// The file's config; defaults when it doesn't exist
pub fn load(path: &Path) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str::<Config>(&text).map(Config::sanitise).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The settings threads read while running
#[derive(Clone)]
pub struct Live {
    pub audio: Arc<Mutex<AudioTuning>>,
    pub rumble: Arc<Mutex<RumbleTuning>>,
    pub games: Arc<Mutex<Games>>,
}

impl Live {
    pub fn new(config: &Config) -> Self {
        Live {
            audio: Arc::new(Mutex::new(config.audio.clone())),
            rumble: Arc::new(Mutex::new(config.rumble.clone())),
            games: Arc::new(Mutex::new(config.games.clone())),
        }
    }

    /// The settings the socket shows and `set` takes
    pub fn settings(&self) -> serde_json::Value {
        let a = self.audio.lock().unwrap().clone();
        let r = self.rumble.lock().unwrap().clone();
        // Four decimals: the f32 values, not their f64 noise
        let n = |v: f32| ((v as f64) * 10_000.0).round() / 10_000.0;
        serde_json::json!({
            "audio": {
                "enabled": a.enabled, "gain": n(a.gain), "cutoff_hz": n(a.cutoff_hz), "target": n(a.target),
                "max_gain": n(a.max_gain), "gate": n(a.gate), "gate_relative": n(a.gate_relative), "bed": n(a.bed),
                "hit_decay_ms": n(a.hit_decay_ms), "hit_threshold": n(a.hit_threshold),
            },
            "rumble": { "strong_hz": n(r.strong_hz), "weak_hz": n(r.weak_hz), "gain": n(r.gain) },
        })
    }

    /// Change one setting (`audio.bed`, `rumble.gain`, `audio.enabled`, ...)
    /// live and write it into the file; out-of-range values are clamped
    pub fn set(&self, path: &Path, key: &str, value: &serde_json::Value) -> Result<serde_json::Value, String> {
        let (section, name) = key.split_once('.').ok_or_else(|| format!("unknown setting {key}"))?;
        let mut c = Config {
            audio: self.audio.lock().unwrap().clone(),
            rumble: self.rumble.lock().unwrap().clone(),
            games: self.games.lock().unwrap().clone(),
        };
        let number = || value.as_f64().map(|v| v as f32).ok_or_else(|| format!("{key} takes a number"));
        match (section, name) {
            ("audio", "enabled") => c.audio.enabled = value.as_bool().ok_or("audio.enabled takes true / false")?,
            ("audio", "gain") => c.audio.gain = number()?,
            ("audio", "cutoff_hz") => c.audio.cutoff_hz = number()?,
            ("audio", "target") => c.audio.target = number()?,
            ("audio", "max_gain") => c.audio.max_gain = number()?,
            ("audio", "gate") => c.audio.gate = number()?,
            ("audio", "gate_relative") => c.audio.gate_relative = number()?,
            ("audio", "bed") => c.audio.bed = number()?,
            ("audio", "hit_decay_ms") => c.audio.hit_decay_ms = number()?,
            ("audio", "hit_threshold") => c.audio.hit_threshold = number()?,
            ("rumble", "strong_hz") => c.rumble.strong_hz = number()?,
            ("rumble", "weak_hz") => c.rumble.weak_hz = number()?,
            ("rumble", "gain") => c.rumble.gain = number()?,
            _ => return Err(format!("unknown setting {key}")),
        }
        let c = c.sanitise();
        *self.audio.lock().unwrap() = c.audio.clone();
        *self.rumble.lock().unwrap() = c.rumble.clone();
        let stored = self.settings()[section][name].clone();
        if let Err(e) = save(path, section, name, &stored) {
            warn!("{key} applied but not saved: {e}");
        }
        info!("{key} = {stored}");
        Ok(stored)
    }

    /// Re-read the file (SIGHUP); a broken file leaves the running settings
    pub fn reload(&self, path: &Path) {
        match load(path) {
            Ok(c) => {
                *self.audio.lock().unwrap() = c.audio;
                *self.rumble.lock().unwrap() = c.rumble;
                *self.games.lock().unwrap() = c.games;
                info!("config reloaded from {}", path.display());
            }
            Err(e) => warn!("config not reloaded: {e}"),
        }
    }
}

/// One value into the file, keeping its comments and layout
fn save(path: &Path, section: &str, name: &str, value: &serde_json::Value) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{}: {e}", path.display()))?;
    let item = match value {
        serde_json::Value::Bool(b) => toml_edit::value(*b),
        // Three decimals: slider positions, not float noise
        v => toml_edit::value((v.as_f64().unwrap_or(0.0) * 1000.0).round() / 1000.0),
    };
    if !doc.contains_table(section) {
        doc[section] = toml_edit::table();
    }
    // Keep the trailing comment / spacing of an existing value
    match doc[section].get_mut(name).and_then(|i| i.as_value_mut()) {
        Some(old) => {
            let decor = old.decor().clone();
            let mut new = item.into_value().map_err(|_| "not a value")?;
            *new.decor_mut() = decor;
            *old = new;
        }
        None => doc[section][name] = item,
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_keeps_defaults() {
        let c: Config = toml::from_str("[audio]\nbed = 0.1\n").unwrap();
        assert_eq!(c.audio.bed, 0.1);
        assert_eq!(c.audio.cutoff_hz, 100.0);
        assert_eq!(c.rumble, RumbleTuning::default());
        assert_eq!(c.games.tags, vec!["games".to_string()]);
    }

    #[test]
    fn clamps_nonsense() {
        let c = toml::from_str::<Config>("[audio]\ncutoff_hz = 5000\ntarget = 3\n").unwrap().sanitise();
        assert_eq!(c.audio.cutoff_hz, 400.0);
        assert_eq!(c.audio.target, 1.0);
    }

    #[test]
    fn set_keeps_comments_and_applies() {
        let dir = std::env::temp_dir().join(format!("flydigi-config-{}", std::process::id()));
        let path = dir.join("config.toml");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "# top\n[audio]\n# the bed\nbed = 0.25 # share\ngain = 1.0\n").unwrap();
        let live = Live::new(&load(&path).unwrap());
        assert_eq!(live.set(&path, "audio.bed", &serde_json::json!(0.1234)).unwrap(), serde_json::json!(0.1234));
        assert_eq!(live.audio.lock().unwrap().bed, 0.1234);
        live.set(&path, "audio.enabled", &serde_json::json!(false)).unwrap();
        live.set(&path, "rumble.gain", &serde_json::json!(9)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# top") && text.contains("# the bed") && text.contains("bed = 0.123 # share"), "{text}");
        assert!(text.contains("enabled = false"));
        assert!(text.contains("[rumble]") && text.contains("gain = 4"), "{text}");
        assert!(live.set(&path, "audio.nope", &serde_json::json!(1)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_file_is_defaults() {
        let c = load(Path::new("/nonexistent/flydigi-daemon.toml")).unwrap();
        assert_eq!(c.audio, AudioTuning::default());
    }
}
