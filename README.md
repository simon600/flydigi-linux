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

### Controller prerequisite

- **Enable "Allow third-party access"** on your Apex 6 (stored in the controller's global settings; can be toggled via [`openflydigi`](https://github.com/mkaliaha/openflydigi) or Flydigi Space Station). Without this enabled, the controller refuses cooperative third-party takeover (`0x1C`) and will not stream full vendor input reports.

### System & build dependencies

- Linux with `/dev/uhid` support
- PipeWire (runtime audio capture is optional via `--no-audio`, but `libpipewire` dev headers + `clang` are needed to compile `flydigi-daemon` because `pipewire-rs` uses `bindgen`)
- Rust toolchain (`cargo`)

Distro build packages:

- **Arch / CachyOS**: `sudo pacman -S pipewire clang pkgconf`
- **Fedora**: `sudo dnf install pipewire-devel clang pkgconf`
- **Debian / Ubuntu**: `sudo apt install libpipewire-0.3-dev clang libclang-dev pkg-config`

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

So Steam and Proton only bind the virtual pad (`37d7:2501`) and don't fight `flydigi-daemon` for the real device, set these environment variables in your session environment (e.g. `~/.config/environment.d/flydigi.conf` or UWSM `~/.config/uwsm/env`) and log back in:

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

## Configuration

`~/.config/flydigi-daemon/config.toml` is optional — defaults apply if omitted. See [contrib/config.toml.example](contrib/config.toml.example) for every option (`[audio]`, `[rumble]`, and `[games]`).

Key `[games]` targeting modes:
- `mode = "auto"` *(default)*: uses Hyprland window focus if Hyprland is running, otherwise falls back to PipeWire + `/proc` game-stream auto-detection.
- `mode = "hyprland"`: Hyprland active-window tracking only (`tags`, `content_types`, `classes`).
- `mode = "pipewire"`: compositor-agnostic PipeWire + `/proc` game detection (`media.role=Game`, Steam/Proton `SteamAppId`/`SteamGameId`, Wine `.exe`, plus custom `apps = [...]` substrings for emulators or non-Steam titles).
- `mode = "sink"`: captures the default PipeWire output sink (all system audio, like Windows xHaptics).
- `mode = "manual"`: captures nothing until set via `flydigi-ctl target ...`.

Apply config edits live without restarting: `flydigi-ctl reload` (or `systemctl --user reload flydigi-daemon`).

---

## CLI Usage (`flydigi-ctl`)

```sh
# Daemon status (add --json for scripts/bars, or --direct to query hardware without daemon)
flydigi-ctl status
flydigi-ctl status --json
flydigi-ctl status --direct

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

## Verification & Troubleshooting

Check that the daemon started, chose the expected targeting backend, and sees the pad:

```sh
flydigi-ctl status
journalctl --user -u flydigi-daemon.service -n 30 --no-pager
```

Common checks:
- **`no access to /dev/uhid`**: Verify `/etc/udev/rules.d/70-flydigi-daemon.rules` is installed and reloaded (`getfacl /dev/uhid` should list your user).
- **Controller shows `asleep / docked` even while awake**: Confirm **Allow third-party access** is enabled on the controller.
- **Game audio not captured on a non-Steam / native title**: Check `flydigi-ctl status` (`Capturing:`), add a substring of the game's PipeWire stream name to `apps = [...]` under `[games]`, or test immediately with `flydigi-ctl target sink` / `flydigi-ctl target stream <name>`.
- **Hardware check without the daemon**: `flydigi-ctl status --direct` queries the Apex 6 and CD2 dock directly over hidraw.

---

## Limitations & Coexistence

- **Button remapping scope**: Plain layer-0 button-to-button remaps (including `M1–M4` and `LM/RM`) and disabled buttons are mirrored. Timing/turbo triggers, keyboard/mouse bindings, macros, and shift layers are left untouched.
- **Coexisting with `openflydigi`**: You can edit controller settings, profiles, and button remaps in `openflydigi` while `flydigi-daemon` runs (writes coordinate via `flock`, and remaps refresh automatically on the next 20 s heartbeat). Avoid running `openflydigi`'s grip waveform/vibration tests or DualSense relay at the same time (they compete for the grip stream), and note that `openflydigi`'s live input testers may not see inputs while the pad is claimed.
- **Controller lighting (`flydigi-ctl color`)**: Updates the active profile slot's `LGHT` block (solid or off). Writes are CRC32-checked and skipped when unchanged to avoid unnecessary flash wear.
- **CD2 dock lighting (`flydigi-ctl dock`)**: Uploading a frame replaces Flydigi's built-in "Default" dock animation; only Flydigi Space Station on Windows can restore that factory animation.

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
