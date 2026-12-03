use clap::{Parser, Subcommand, ValueEnum};
use flydigi::apex6::{Apex6, Lighting};
use flydigi::layout::{self, Shape};
use flydigi::{Dock, Rgb};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "flydigi-ctl",
    author,
    version,
    about = "Control flydigi-daemon (grip haptics, targeting, settings) and Flydigi Apex 6 / CD2 dock lighting"
)]
struct Cli {
    /// Talk directly to hardware over hidraw instead of flydigi-daemon (for `status`)
    #[arg(long, global = true)]
    direct: bool,

    /// Socket path override (defaults to $XDG_RUNTIME_DIR/flydigi-daemon.sock)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Print machine-readable JSON
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Show controller state, battery, grip haptics, targeting, and settings
    Status,
    /// Toggle PipeWire audio haptics on or off (persisted to config.toml)
    Audio {
        /// on | off
        value: OnOff,
    },
    /// Change an audio or rumble tuning setting live (e.g. `audio.bed 0.2`, `rumble.gain 1.2`)
    Set {
        /// Setting key (e.g. audio.enabled, audio.gain, audio.cutoff_hz, audio.bed, rumble.gain)
        key: String,
        /// New value (number or true/false)
        value: String,
    },
    /// Override or reset which audio stream is captured for grip haptics
    Target {
        #[command(subcommand)]
        mode: TargetArg,
    },
    /// Re-read config.toml without restarting the daemon
    Reload,
    /// Stream state changes from flydigi-daemon as they happen
    Listen,
    /// Set Apex 6 controller lighting directly (`#rrggbb` or `off`)
    Color {
        /// Hex colour (e.g. #8aadf4) or `off`
        color: String,
        /// Brightness 0-100 (ignored for `off`)
        #[arg(short, long, default_value_t = 100)]
        brightness: u8,
    },
    /// Set Flydigi CD2 charging dock lighting directly (`#rrggbb` or `off`, with optional shape)
    Dock {
        /// Primary hex colour (e.g. #8aadf4) or `off`
        color: String,
        /// Pattern shape for the 162-LED hex grid
        #[arg(short, long, value_enum, default_value_t = DockShapeArg::Full)]
        shape: DockShapeArg,
        /// Secondary / background colour (default: #000000)
        #[arg(short = 'b', long, default_value = "#000000")]
        background: String,
        /// Outline thickness in rings (for `--shape outline`)
        #[arg(short, long, default_value_t = 1)]
        width: u8,
        /// Comma-separated palette of hex colours (for rings, stripes, dots, gradient)
        #[arg(long, value_delimiter = ',')]
        colors: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Subcommand, Debug)]
enum TargetArg {
    /// Return to automatic targeting (configured `[games].mode`)
    Auto,
    /// Capture the default PipeWire output sink (all system audio)
    Sink,
    /// Stop capturing audio until changed
    Off,
    /// Capture the PipeWire output stream of a specific PID
    Pid { pid: u32 },
    /// Capture the newest PipeWire output stream matching a name substring
    Stream { name: String },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DockShapeArg {
    Full,
    Outline,
    Rings,
    Stripes,
    Dots,
    Gradient,
}

impl From<DockShapeArg> for Shape {
    fn from(s: DockShapeArg) -> Self {
        match s {
            DockShapeArg::Full => Shape::Full,
            DockShapeArg::Outline => Shape::Outline,
            DockShapeArg::Rings => Shape::Rings,
            DockShapeArg::Stripes => Shape::Stripes,
            DockShapeArg::Dots => Shape::Dots,
            DockShapeArg::Gradient => Shape::Gradient,
        }
    }
}

fn default_socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("flydigi-daemon.sock")
}

struct Daemon {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Daemon {
    fn connect(path: &PathBuf) -> Result<Self, String> {
        let stream = UnixStream::connect(path)
            .map_err(|e| format!("cannot reach flydigi-daemon at {} ({e})", path.display()))?;
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        Ok(Self { writer: stream, reader })
    }

    fn read(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("flydigi-daemon closed the connection".into());
        }
        serde_json::from_str(&line).map_err(|e| format!("invalid reply from daemon: {e}"))
    }

    /// Send one request and return its `data`, skipping pushed `state_changed` events
    fn request(&mut self, request: Value) -> Result<Value, String> {
        writeln!(self.writer, "{request}").map_err(|e| e.to_string())?;
        loop {
            let msg = self.read()?;
            if msg.get("event").is_some() {
                continue;
            }
            if msg["ok"].as_bool() != Some(true) {
                return Err(msg["message"].as_str().unwrap_or("request failed").to_string());
            }
            return Ok(msg.get("data").cloned().unwrap_or(Value::Null));
        }
    }
}

fn parse_rgb(s: &str) -> Result<Rgb, String> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return Err(format!("invalid colour '{s}' (expected #rrggbb or off)"));
    }
    let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("invalid colour '{s}'"))?;
    let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("invalid colour '{s}'"))?;
    let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("invalid colour '{s}'"))?;
    Ok([r, g, b])
}

fn parse_setting_value(s: &str) -> Result<Value, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "on" => Ok(Value::Bool(true)),
        "false" | "off" => Ok(Value::Bool(false)),
        other => other
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .and_then(|v| serde_json::Number::from_f64(v).map(Value::Number))
            .ok_or_else(|| format!("invalid value '{s}' (expected number or true/false)")),
    }
}

fn print_status(d: &Value) {
    let connected = d["connected"].as_bool().unwrap_or(false);
    let online = d["online"].as_bool().unwrap_or(false);
    let model = d["model"].as_str().unwrap_or("");
    let state = match (connected, online) {
        (false, _) => "disconnected",
        (true, false) => "asleep / docked",
        (true, true) => "online",
    };
    if model.is_empty() {
        println!("Controller:    {state}");
    } else {
        println!("Controller:    {model} ({state})");
    }
    if let Some(bat) = d["battery"].as_u64() {
        let chg = if d["charging"].as_bool().unwrap_or(false) { " (charging)" } else { "" };
        println!("Battery:       {bat}%{chg}");
    }
    let audio_avail = d["audio_available"].as_bool().unwrap_or(false);
    let audio_on = d["settings"]["audio"]["enabled"].as_bool().unwrap_or(false);
    let streaming = d["streaming"].as_bool().unwrap_or(false);
    let backend = d["focus_backend"].as_str().unwrap_or("-");
    let target_mode = d["target_mode"].as_str().unwrap_or("auto");
    let game = d["game"].as_str().unwrap_or("none");
    println!(
        "Audio haptics: {} (streaming: {}, backend: {backend}, target: {target_mode})",
        if !audio_avail { "unavailable" } else if audio_on { "on" } else { "off" },
        if streaming { "yes" } else { "no" }
    );
    println!("Capturing:     {game}");
    if let Some(maps) = d["mapping"].as_array() {
        if !maps.is_empty() {
            let list: Vec<String> = maps
                .iter()
                .filter_map(|m| Some(format!("{} -> {}", m["from"].as_str()?, m["to"].as_str()?)))
                .collect();
            println!("Remaps:        {}", list.join(", "));
        }
    }
    if let Some(a) = d["settings"]["audio"].as_object() {
        println!(
            "Audio tuning:  gain={} cutoff={}Hz bed={} decay={}ms hit_threshold={}",
            a.get("gain").unwrap_or(&Value::Null),
            a.get("cutoff_hz").unwrap_or(&Value::Null),
            a.get("bed").unwrap_or(&Value::Null),
            a.get("hit_decay_ms").unwrap_or(&Value::Null),
            a.get("hit_threshold").unwrap_or(&Value::Null),
        );
    }
    if let Some(r) = d["settings"]["rumble"].as_object() {
        println!(
            "Rumble tuning: gain={} strong={}Hz weak={}Hz",
            r.get("gain").unwrap_or(&Value::Null),
            r.get("strong_hz").unwrap_or(&Value::Null),
            r.get("weak_hz").unwrap_or(&Value::Null),
        );
    }
}

fn run_direct_status(as_json: bool) -> Result<(), String> {
    let pad = match Apex6::open_first() {
        Ok(mut dev) => match dev.info() {
            Ok(info) => json!({
                "connected": true,
                "path": dev.path().display().to_string(),
                "model": info.model(),
                "wireless": info.wireless,
                "battery": (info.battery.min(10) as u32) * 10,
                "charging": info.charging,
                "has_led": info.has_led,
            }),
            Err(flydigi::Error::Timeout(_)) => json!({
                "connected": true,
                "asleep": true,
                "path": dev.path().display().to_string(),
            }),
            Err(e) => json!({ "connected": false, "error": e.to_string() }),
        },
        Err(flydigi::Error::NotFound) => json!({ "connected": false }),
        Err(e) => json!({ "connected": false, "error": e.to_string() }),
    };

    let dock = match Dock::open_first() {
        Ok(mut dev) => match dev.info() {
            Ok(info) => json!({
                "connected": true,
                "path": dev.path().display().to_string(),
                "device_type": info.device_type,
                "firmware": info.firmware,
            }),
            Err(e) => json!({ "connected": true, "path": dev.path().display().to_string(), "error": e.to_string() }),
        },
        Err(flydigi::Error::NotFound) => json!({ "connected": false }),
        Err(e) => json!({ "connected": false, "error": e.to_string() }),
    };

    let out = json!({ "controller": pad, "dock": dock });
    if as_json {
        println!("{out}");
    } else {
        if out["controller"]["connected"].as_bool() == Some(true) {
            if out["controller"]["asleep"].as_bool() == Some(true) {
                println!("Controller: asleep / docked ({})", out["controller"]["path"].as_str().unwrap_or(""));
            } else {
                let chg = if out["controller"]["charging"].as_bool().unwrap_or(false) { " (charging)" } else { "" };
                let link = if out["controller"]["wireless"].as_bool().unwrap_or(false) { "wireless" } else { "wired" };
                println!(
                    "Controller: {} ({link}, battery {}%{chg})",
                    out["controller"]["model"].as_str().unwrap_or("Apex 6"),
                    out["controller"]["battery"].as_u64().unwrap_or(0),
                );
            }
        } else {
            println!("Controller: not found");
        }
        if out["dock"]["connected"].as_bool() == Some(true) {
            println!(
                "CD2 Dock:   firmware {} ({})",
                out["dock"]["firmware"].as_str().unwrap_or("?"),
                out["dock"]["path"].as_str().unwrap_or(""),
            );
        } else {
            println!("CD2 Dock:   not found");
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<(), String> {
    let sock = cli.socket.unwrap_or_else(default_socket_path);
    match cli.command {
        Commands::Status if cli.direct => run_direct_status(cli.json),
        Commands::Status => {
            let mut d = Daemon::connect(&sock)?;
            let data = d.request(json!({ "command": "status" }))?;
            if cli.json {
                println!("{data}");
            } else {
                print_status(&data);
            }
            Ok(())
        }
        Commands::Audio { value } => {
            let mut d = Daemon::connect(&sock)?;
            let on = matches!(value, OnOff::On);
            let data = d.request(json!({ "command": "set", "key": "audio.enabled", "value": on }))?;
            if cli.json {
                println!("{data}");
            } else {
                println!("audio.enabled = {on}");
            }
            Ok(())
        }
        Commands::Set { key, value } => {
            let parsed = parse_setting_value(&value)?;
            let mut d = Daemon::connect(&sock)?;
            let data = d.request(json!({ "command": "set", "key": key, "value": parsed }))?;
            if cli.json {
                println!("{data}");
            } else {
                println!("{} = {}", data["key"].as_str().unwrap_or(&key), data["value"]);
            }
            Ok(())
        }
        Commands::Target { mode } => {
            let req = match mode {
                TargetArg::Auto => json!({ "command": "target", "mode": "auto" }),
                TargetArg::Sink => json!({ "command": "target", "mode": "sink" }),
                TargetArg::Off => json!({ "command": "target", "mode": "off" }),
                TargetArg::Pid { pid } => json!({ "command": "target", "mode": "pid", "value": pid }),
                TargetArg::Stream { name } => json!({ "command": "target", "mode": "stream", "value": name }),
            };
            let mut d = Daemon::connect(&sock)?;
            let data = d.request(req)?;
            if cli.json {
                println!("{data}");
            } else {
                println!("target = {}", data["target_mode"].as_str().unwrap_or("?"));
            }
            Ok(())
        }
        Commands::Reload => {
            let mut d = Daemon::connect(&sock)?;
            d.request(json!({ "command": "reload" }))?;
            if cli.json {
                println!("{}", json!({ "ok": true }));
            } else {
                println!("reloaded");
            }
            Ok(())
        }
        Commands::Listen => {
            let mut d = Daemon::connect(&sock)?;
            let initial = d.request(json!({ "command": "status" }))?;
            if cli.json {
                println!("{}", json!({ "event": "status", "data": initial }));
            } else {
                print_status(&initial);
                println!("--- listening for changes ---");
            }
            loop {
                let msg = d.read()?;
                if cli.json {
                    println!("{msg}");
                } else if let Some(data) = msg.get("data") {
                    let game = data["game"].as_str().unwrap_or("none");
                    let online = data["online"].as_bool().unwrap_or(false);
                    let streaming = data["streaming"].as_bool().unwrap_or(false);
                    let target = data["target_mode"].as_str().unwrap_or("auto");
                    let bat = data["battery"].as_u64().map_or("-".into(), |b| format!("{b}%"));
                    println!("online={online} battery={bat} streaming={streaming} target={target} game={game}");
                }
            }
        }
        Commands::Color { color, brightness } => {
            let lighting = if color.eq_ignore_ascii_case("off") {
                Lighting::Off
            } else {
                Lighting::Solid(parse_rgb(&color)?, brightness.min(100))
            };
            let mut pad = Apex6::open_first().map_err(|e| e.to_string())?;
            let wrote = pad.set_lighting(lighting).map_err(|e| e.to_string())?;
            if cli.json {
                println!("{}", json!({ "ok": true, "written": wrote }));
            } else if wrote {
                println!("controller lighting updated");
            } else {
                println!("controller lighting already set (unchanged)");
            }
            Ok(())
        }
        Commands::Dock { color, shape, background, width, colors } => {
            let mut dock = Dock::open_first().map_err(|e| e.to_string())?;
            let packs = if color.eq_ignore_ascii_case("off") {
                dock.set_static([0, 0, 0]).map_err(|e| e.to_string())?
            } else {
                let fg = parse_rgb(&color)?;
                let bg = parse_rgb(&background)?;
                let palette: Vec<Rgb> = colors.iter().map(|c| parse_rgb(c)).collect::<Result<_, _>>()?;
                let frame = layout::render_shape(shape.into(), fg, bg, width, &palette);
                dock.set_frame(frame).map_err(|e| e.to_string())?
            };
            if cli.json {
                println!("{}", json!({ "ok": true, "packs": packs }));
            } else {
                println!("dock lighting updated ({packs} packs)");
            }
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("flydigi-ctl: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colours() {
        assert_eq!(parse_rgb("#8aadf4").unwrap(), [0x8a, 0xad, 0xf4]);
        assert_eq!(parse_rgb("ff00aa").unwrap(), [0xff, 0x00, 0xaa]);
        assert!(parse_rgb("#fff").is_err());
        assert!(parse_rgb("nope").is_err());
    }

    #[test]
    fn parses_setting_values() {
        assert_eq!(parse_setting_value("on").unwrap(), Value::Bool(true));
        assert_eq!(parse_setting_value("false").unwrap(), Value::Bool(false));
        assert_eq!(parse_setting_value("0.25").unwrap(), json!(0.25));
        assert!(parse_setting_value("abc").is_err());
    }
}
