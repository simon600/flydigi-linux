//! The grip stream: Steam's rumble and the focused game's audio.
//!
//! While a stream runs the firmware's own rumble is silent, so the daemon
//! keeps rumble off the pad and plays it on the grips itself: the strong
//! (low-frequency) level as a low tone on the left grip, the weak one as a
//! higher tone on the right, the way the firmware's rumble lands. Full level
//! (255) is full scale, which felt as strong as the firmware's full rumble.
//! The game's audio (`audio`) is added on top, and the sum goes through a
//! soft limiter.
//!
//! The session opens on rumble or game sound and closes after a quiet
//! spell: closing replays the profile's motor modes (a few round trips).
//!
//! Nothing is written while the pad is quiet (asleep, docked, out of
//! range): a write to a pad that has gone holds hidraw's global lock for the
//! kernel's 5 s USB timeout, stalling every other hidraw device (the Nollie's
//! fans blink). Packets pause; a pad that went away is forgotten without the
//! stop writes (powering off resets its motors) and restored when it's back.

use crate::audio::Audio;
use crate::config::RumbleTuning;
use crate::pad::Pad;
use flydigi::grip;
use std::f32::consts::TAU;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Quiet this long: close the session and give the motors back
const IDLE_STOP: Duration = Duration::from_secs(5);
/// Behind by more than this (a blocked loop): skip ahead instead of bursting
const MAX_LAG: Duration = Duration::from_millis(40);
const REPLY_TIMEOUT: Duration = Duration::from_millis(1500);

pub struct Grip {
    streaming: bool,
    next_packet: Instant,
    /// Target levels 0..=1 (strong, weak) and where the last packet ended
    target: (f32, f32),
    level: (f32, f32),
    phase: (f32, f32),
    quiet_since: Option<Instant>,
    started: Option<Instant>,
    packets: u64,
    /// Grips set to streaming and not restored since
    dirty: bool,
    tuning: Arc<Mutex<RumbleTuning>>,
}

impl Grip {
    pub fn new(tuning: Arc<Mutex<RumbleTuning>>) -> Self {
        Grip {
            streaming: false,
            next_packet: Instant::now(),
            target: (0.0, 0.0),
            level: (0.0, 0.0),
            phase: (0.0, 0.0),
            quiet_since: None,
            started: None,
            packets: 0,
            dirty: false,
            tuning,
        }
    }

    /// Steam's rumble levels (0..=255)
    pub fn rumble(&mut self, strong: u8, weak: u8) {
        self.target = (strong as f32 / 255.0, weak as f32 / 255.0);
    }

    /// Open the session when there's rumble or game sound, close it after a
    /// quiet spell, send the packets that are due. `alive`: the pad streams
    /// input right now (nothing is written otherwise)
    pub fn update(&mut self, pad: &mut Pad, audio: Option<&Audio>, alive: bool) -> io::Result<()> {
        let now = Instant::now();
        if !alive {
            // Paused: keep time moving so it doesn't burst when the pad is back
            self.next_packet = now;
            return Ok(());
        }
        let busy = self.target != (0.0, 0.0) || audio.is_some_and(|a| a.active());
        if busy {
            self.quiet_since = None;
            if !self.streaming {
                self.start(pad, now)?;
            }
        } else if self.streaming {
            let since = *self.quiet_since.get_or_insert(now);
            if now - since >= IDLE_STOP && self.level == (0.0, 0.0) {
                return self.stop(pad);
            }
        } else if self.dirty {
            // A session the pad went away from: give the motors back
            return self.restore_motors(pad, "after the pad came back");
        }
        self.tick(pad, audio, now)
    }

    /// The pad went away mid-session: drop it without writing
    pub fn forget(&mut self) {
        if self.streaming {
            info!("pad quiet: grip stream dropped ({} packets)", self.packets);
            self.streaming = false;
            self.quiet_since = None;
        }
    }

    /// Stop writes are due (the pad streams; daemon exit)
    pub fn needs_stop(&self) -> bool {
        self.streaming || self.dirty
    }

    fn start(&mut self, pad: &mut Pad, now: Instant) -> io::Result<()> {
        for packet in grip::stream_setup() {
            pad.send(&packet)?;
        }
        self.streaming = true;
        self.dirty = true;
        self.next_packet = now;
        self.level = (0.0, 0.0);
        self.started = Some(now);
        self.packets = 0;
        info!("grip stream started");
        Ok(())
    }

    pub fn streaming(&self) -> bool {
        self.streaming
    }

    /// When the next packet is due (None: not streaming)
    pub fn due(&self) -> Option<Instant> {
        self.streaming.then_some(self.next_packet)
    }

    fn tick(&mut self, pad: &mut Pad, audio: Option<&Audio>, now: Instant) -> io::Result<()> {
        if !self.streaming || now < self.next_packet {
            return Ok(());
        }
        if now - self.next_packet > MAX_LAG {
            self.next_packet = now;
        }
        let (mut left, mut right) = self.samples();
        if let Some(audio) = audio {
            for (i, (l, r)) in audio.take(grip::SAMPLES).into_iter().enumerate() {
                left[i] = limit(left[i] + l);
                right[i] = limit(right[i] + r);
            }
        }
        pad.send(&grip::waveform(&left, &right))?;
        self.packets += 1;
        self.next_packet += grip::PERIOD;
        Ok(())
    }

    /// Eight samples per grip, ramping from the last levels to the target
    /// over the packet (no clicks on level changes)
    fn samples(&mut self) -> ([f32; grip::SAMPLES], [f32; grip::SAMPLES]) {
        let mut left = [0.0; grip::SAMPLES];
        let mut right = [0.0; grip::SAMPLES];
        let n = grip::SAMPLES as f32;
        let t = self.tuning.lock().unwrap().clone();
        let step = (TAU * t.strong_hz / grip::RATE as f32, TAU * t.weak_hz / grip::RATE as f32);
        for i in 0..grip::SAMPLES {
            let k = (i + 1) as f32 / n;
            let a = (self.level.0 + (self.target.0 - self.level.0) * k, self.level.1 + (self.target.1 - self.level.1) * k);
            left[i] = (a.0 * t.gain).min(1.0) * self.phase.0.sin();
            right[i] = (a.1 * t.gain).min(1.0) * self.phase.1.sin();
            self.phase = ((self.phase.0 + step.0) % TAU, (self.phase.1 + step.1) % TAU);
        }
        self.level = self.target;
        (left, right)
    }

    /// Stop streaming and replay the profile's motor modes, read fresh
    pub fn stop(&mut self, pad: &mut Pad) -> io::Result<()> {
        if !self.needs_stop() {
            return Ok(());
        }
        let was = self.streaming;
        self.streaming = false;
        self.quiet_since = None;
        let ran = self.started.map(|t| t.elapsed().as_secs_f32()).unwrap_or(0.0);
        let when = if was { format!("after {ran:.1}s ({} packets)", self.packets) } else { "(left over)".into() };
        self.restore_motors(pad, &when)
    }

    fn restore_motors(&mut self, pad: &mut Pad, when: &str) -> io::Result<()> {
        for packet in grip::stream_stop() {
            pad.send(&packet)?;
        }
        match restore(pad)? {
            Ok(()) => info!("grip stream stopped {when}, motor modes restored"),
            Err(why) => warn!("grip stream stopped {when}, motor modes not restored: {why}"),
        }
        self.dirty = false;
        Ok(())
    }
}

/// Linear up to the knee, then bending smoothly towards full scale
fn limit(x: f32) -> f32 {
    const KNEE: f32 = 0.7;
    let a = x.abs();
    if a <= KNEE {
        return x;
    }
    let room = 1.0 - KNEE;
    (KNEE + room * ((a - KNEE) / room).tanh()).copysign(x)
}

/// The engine's restore: active slot (A1), the motor map (RAM 6 in 20-byte
/// chunks), then the four motor modes. The outer error is the transport,
/// the inner one a pad that didn't answer as expected.
fn restore(pad: &mut Pad) -> io::Result<Result<(), String>> {
    let Some(slot) = pad.ask(&grip::config_state_request(), REPLY_TIMEOUT, |r| grip::parse_config_state(r))? else {
        return Ok(Err("no A1 reply".into()));
    };
    let mut map = Vec::new();
    for index in 0..grip::MOTOR_MAP_CHUNKS {
        match pad.ask(&grip::motor_map_request(index), REPLY_TIMEOUT, |r| grip::parse_motor_chunk(r, slot, index))? {
            Some(grip::Chunk::Data(d)) => map.extend(d),
            Some(grip::Chunk::Refused) => return Ok(Err(format!("motor map chunk {index} refused"))),
            None => return Ok(Err(format!("no reply for motor map chunk {index}"))),
        }
    }
    let packets = match grip::motor_restore(&map) {
        Ok(p) => p,
        Err(e) => return Ok(Err(e)),
    };
    for packet in packets {
        pad.send(&packet)?;
    }
    Ok(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::limit;

    #[test]
    fn limiter_is_linear_then_bounded() {
        assert_eq!(limit(0.5), 0.5);
        assert_eq!(limit(-0.7), -0.7);
        assert!(limit(1.0) < 1.0 && limit(1.0) > 0.9);
        assert!(limit(5.0) <= 1.0 && limit(-5.0) >= -1.0);
        assert!(limit(0.9) > limit(0.8));
    }
}
