# flydigi-linux

Linux host daemon, CLI, and Rust protocol library for the **Flydigi Apex 6 / 6 Pro** controller (`37d7:2502`) and **CD2 charging dock** (`37d7:6001`).

## Features

- **Virtual Flydigi UHID bridge (`flydigi-daemon`)**: Claims the Apex 6 in cooperative third-party mode (`0x1C`) and exposes a virtual Flydigi pad (`37d7:2501`) over `/dev/uhid` for Steam / Proton / SDL while keeping the real `37d7:2502` hidraw interface free for tools like [`openflydigi`](https://github.com/mkaliaha/openflydigi) (using compatible advisory `flock`).
- **Onboard button-remap restoration**: Third-party mode bypasses the controller's onboard button remaps. The daemon decodes layer 0 of the active profile (`XMUL` in RAM 5), mirrors plain button-to-button remaps (including `M1–M4` and `LM/RM`) into the input stream, and automatically refreshes when you switch profiles or edit them in `openflydigi`.
- **PipeWire audio + rumble grip haptics**: Linux equivalent of Flydigi's xHaptics engine — streams 1 kHz voice-coil waveforms (`0x57`) mixing Steam/SDL rumble with low-passed game audio (4th-order Butterworth, AGC, noise gate, and transient hit emphasis), then cleanly restores the active profile's motor modes from RAM 6 when idle.
- **Compositor-agnostic game audio targeting**:
  - Automatically uses **Hyprland** window focus when running under Hyprland (zero-polling `poll()` on `.socket2.sock`).
  - Automatically falls back on **KDE, GNOME, Sway, Gamescope/SteamOS, X11** to **PipeWire + `/proc`** game-stream detection (`media.role=Game`, Steam/Proton `SteamAppId`/`SteamGameId`, Wine `.exe`, and configurable app patterns).
  - Supports **default sink** capture (`mode = "sink"`) or live manual overrides via IPC (`flydigi-ctl target ...`).
- **Docking & sleep resilience**: Never writes to a silent/docking controller (avoiding the 5-second Linux kernel hidraw stall), drops the virtual pad when the controller sleeps, and passively detects wake-up via its xpad `evdev` node.
- **CLI & RGB control (`flydigi-ctl`)**: Live status, audio haptics toggle, DSP tuning, target overrides, event streaming, plus direct Apex 6 solid/off lighting and CD2 dock patterns (`full`, `outline`, `rings`, `stripes`, `dots`, `gradient`).
- **Standalone Rust protocol crate (`flydigi`)**: Clean, fixture-tested hidraw library for Apex 6 and CD2 dock.

---

## Requirements

- Linux with `/dev/uhid` support
- PipeWire (optional for `--no-audio` rumble-only mode; `libpipewire` dev headers required to build `flydigi-daemon`)
- Rust toolchain (`cargo`)

---

## Installation

### 1. Build and install binaries

```sh
cargo install --path crates/flydigi-daemon --root ~/.local
cargo install --path crates/flydigi-ctl --root ~/.local
```

### 2. Install udev rules

```sh
sudo install -m644 contrib/70-flydigi-daemon.rules /etc/udev/rules.d/
sudo udevadm control --reload
sudo udevadm trigger --action=add /sys/devices/virtual/misc/uhid
sudo udevadm trigger --subsystem-match=hidraw
```

### 3. Hide the real `37d7:2502` from SDL / Steam

So Steam and Proton only bind the virtual pad (`37d7:2501`) and don't fight `flydigi-daemon` for the real device, set these environment variables in your session environment (e.g. `~/.config/environment.d/flydigi.conf` or UWSM `~/.config/uwsm/env`):

```sh
SDL_GAMECONTROLLER_IGNORE_DEVICES=0x37d7/0x2502
SDL_JOYSTICK_BLACKLIST_DEVICES=0x37d7/0x2502
```

> **Important:** With these environment variables set, SDL/Steam will only see the controller while `flydigi-daemon` is running.
>
> **Wayland note:** For Proton games launched with `PROTON_ENABLE_WAYLAND=1`, disable Steam Input for that game so it binds the virtual controller cleanly.

### 4. Enable the systemd user service

```sh
install -Dm644 contrib/flydigi-daemon.service ~/.config/systemd/user/flydigi-daemon.service
install -Dm644 contrib/config.toml.example ~/.config/flydigi-daemon/config.toml
systemctl --user daemon-reload
systemctl --user enable --now flydigi-daemon.service
```

---

## CLI Usage (`flydigi-ctl`)

```sh
# Daemon status (add --json for scripts/bars, or --direct to query hardware without daemon)
flydigi-ctl status
flydigi-ctl status --json
flydigi-ctl --direct status

# Toggle audio haptics (persisted to ~/.config/flydigi-daemon/config.toml)
flydigi-ctl audio on
flydigi-ctl audio off

# Live-tune DSP / rumble settings
flydigi-ctl set audio.bed 0.2
flydigi-ctl set audio.gain 1.2
flydigi-ctl set audio.cutoff_hz 110
flydigi-ctl set rumble.gain 1.0

# Override which audio stream is captured
flydigi-ctl target auto                  # configured [games].mode (default)
flydigi-ctl target sink                  # default output sink (all system audio)
flydigi-ctl target stream eldenring      # match PipeWire stream by name
flydigi-ctl target pid 12345             # match specific PID
flydigi-ctl target off                   # stop capturing

# Reload config.toml or stream live state events
flydigi-ctl reload
flydigi-ctl listen

# Direct Apex 6 controller lighting
flydigi-ctl color '#8aadf4' --brightness 80
flydigi-ctl color off

# Direct CD2 charging dock lighting (solid or hex-grid shapes)
flydigi-ctl dock '#8aadf4'
flydigi-ctl dock '#8aadf4' --shape outline --background '#1e2030' --width 2
flydigi-ctl dock '#8aadf4' --shape gradient --colors '#8aadf4,#c6a0f6,#f5a97f'
flydigi-ctl dock off
```

---

## IPC Socket Protocol

`flydigi-daemon` listens on `$XDG_RUNTIME_DIR/flydigi-daemon.sock` using newline-delimited JSON. Every connected client also receives `{"event": "state_changed", "data": ...}` pushes whenever state changes.

Requests:
- `{"command": "status"}`
- `{"command": "set", "key": "audio.enabled", "value": true}`
- `{"command": "target", "mode": "auto" | "sink" | "off" | "pid" | "stream", "value": ...}`
- `{"command": "reload"}`

---

## Credits & License

Licensed under the [MIT License](LICENSE).

Hardware protocol documentation (`GPA6`, `XMUL`, `LGHT`, `0x57` grip waveforms, and CD2 dock framing) and reference test fixtures in `crates/flydigi/tests/fixtures/` are derived from [openflydigi](https://github.com/mkaliaha/openflydigi) (MIT).
