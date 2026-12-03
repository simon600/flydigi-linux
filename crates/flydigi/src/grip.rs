//! The Apex 6 Pro's grip voice coils as a 1 kHz waveform stream.
//!
//! Protocol from openflydigi (`flydigi/gpa6.py`, `flydigi/waveform.py`,
//! `docs/findings-apex6.md`, MIT), which recovered it from Flydigi's
//! xHaptics engine; `tests/fixtures/` holds that engine's frames.
//!
//! ```text
//! setup  0x53 [1, 0x02, 0]           both trigger motors off
//!        0x53 [1, 0x12, 2, 0x40, 0]  both grips to streaming
//! data   0x57 [0x80 | 4/8/16 enables | selector, 8 × (trigger, left, right)]
//!        every 8 ms; a sample is quantised to 0..=255 around 128
//! stop   0x53 [1, 0x02, 0], 0x53 [1, 0x12, 0]
//! then   replay the active profile's motor modes, read fresh from RAM 6
//!        (A1 for the slot, A3 chunks of RAM 6, layout 2): left trigger,
//!        right trigger, left grip, right grip
//! ```
//!
//! Mode writes aren't acknowledged (the engine doesn't wait either). Checked
//! on an Apex 6 Pro (firmware 9.0.6.8, receiver): left and right reach their
//! own grip, and full scale is as strong as the firmware's full rumble.
//! While a stream runs the firmware's own rumble is silent.

use crate::apex6::build;
use std::time::Duration;

pub const RATE: u32 = 1000;
pub const SAMPLES: usize = 8;
pub const PERIOD: Duration = Duration::from_millis(8);

const CMD_MODE: u8 = 0x53;
const CMD_WAVEFORM: u8 = 0x57;
const CMD_CONFIG_STATE: u8 = 0xA1;
const CMD_RAM_QUERY: u8 = 0xA3;

const TARGET_TRIGGERS: u8 = 0x02;
const TARGET_GRIPS: u8 = 0x12;
const RAM_MOTORS: u8 = 6;
const MOTOR_MAP_LEN: usize = 64;
const MOTOR_CHUNK: u8 = 20;

/// A runtime motor mode write (hidraw packet)
pub fn mode(target: u8, mode: u8, params: &[u8]) -> Vec<u8> {
    let mut payload = vec![1, target, mode];
    payload.extend_from_slice(params);
    build(CMD_MODE, &payload)
}

/// Triggers off, grips to streaming
pub fn stream_setup() -> [Vec<u8>; 2] {
    [mode(TARGET_TRIGGERS, 0, &[]), mode(TARGET_GRIPS, 2, &[0x40, 0])]
}

/// Triggers and grips off (the motor modes are replayed after)
pub fn stream_stop() -> [Vec<u8>; 2] {
    [mode(TARGET_TRIGGERS, 0, &[]), mode(TARGET_GRIPS, 0, &[])]
}

/// One sample, -1.0..=1.0, as the engine quantises it (f32 steps included)
pub fn quantize(sample: f32) -> u8 {
    if !sample.is_finite() {
        return 128;
    }
    let x = sample.clamp(-1.0, 1.0);
    let scaled = ((x + 1.0f32) * 127.5f32) as f64;
    (scaled + 0.5).floor().clamp(0.0, 255.0) as u8
}

/// The 32-byte body of a waveform frame: eight samples per column (trigger,
/// left, right), missing or disabled ones at rest (128)
pub fn waveform_body(columns: [&[f32]; 3], enabled: [bool; 3], selector: u8) -> Vec<u8> {
    let mut payload = vec![0x80 | (selector & 3)];
    for (bit, on) in [4u8, 8, 16].into_iter().zip(enabled) {
        if on {
            payload[0] |= bit;
        }
    }
    // More than eight: the newest eight, as the engine takes them
    let columns = columns.map(|c| &c[c.len().saturating_sub(SAMPLES)..]);
    for i in 0..SAMPLES {
        for (column, on) in columns.iter().zip(enabled) {
            payload.push(match column.get(i) {
                Some(&s) if on => quantize(s),
                _ => 128,
            });
        }
    }
    build(CMD_WAVEFORM, &payload)[1..].to_vec()
}

/// The hidraw packet for eight grip samples (triggers left alone)
pub fn waveform(left: &[f32], right: &[f32]) -> Vec<u8> {
    let mut packet = vec![0];
    packet.extend(waveform_body([&[], left, right], [false, true, true], 0));
    packet
}

/// A1: active slot, the slots' CRC16s and the global one
pub fn config_state_request() -> Vec<u8> {
    build(CMD_CONFIG_STATE, &[])
}

/// The active slot from an A1 reply (None: not an A1 reply)
pub fn parse_config_state(report: &[u8]) -> Option<u8> {
    if report.len() < 32 || report[..3] != [0x5A, 0xA5, CMD_CONFIG_STATE] || report[3..5] != [1, 0] {
        return None;
    }
    let ok = |at: usize| report[2..at].iter().fold(0u8, |a, b| a.wrapping_add(*b)) == report[at];
    (ok(16) || ok(31)).then_some(report[5])
}

/// A3 read of a 20-byte chunk of the motor map (RAM 6)
pub fn motor_map_request(index: u8) -> Vec<u8> {
    build(CMD_RAM_QUERY, &[0, RAM_MOTORS, index, MOTOR_CHUNK])
}

#[derive(Debug, PartialEq, Eq)]
pub enum Chunk {
    Data(Vec<u8>),
    /// A reply for this request that doesn't fit (status, slot, length, index)
    Refused,
}

/// A motor map chunk from an A3 reply; None when it isn't one for `index`
pub fn parse_motor_chunk(report: &[u8], slot: u8, index: u8) -> Option<Chunk> {
    if report.len() < 32 || report[..3] != [0x5A, 0xA5, CMD_RAM_QUERY] {
        return None;
    }
    let p = &report[3..];
    if p[2] != RAM_MOTORS || p[6] != index {
        return None;
    }
    let size = p[7] as usize;
    let end = 3 + 8 + size;
    if !(1..=MOTOR_CHUNK as usize).contains(&size) || end > 31 {
        return Some(Chunk::Refused);
    }
    let ok = |at: usize| report[2..at].iter().fold(0u8, |a, b| a.wrapping_add(*b)) == report[at];
    if !(ok(end) || ok(31)) {
        return None;
    }
    if p[..6] != [0, 0, RAM_MOTORS, slot, MOTOR_MAP_LEN as u8, 0] {
        return Some(Chunk::Refused);
    }
    Some(Chunk::Data(p[8..8 + size].to_vec()))
}

pub const MOTOR_MAP_CHUNKS: u8 = MOTOR_MAP_LEN.div_ceil(MOTOR_CHUNK as usize) as u8;

/// The motor mode writes that restore a motor map (layout 2), in the
/// engine's replay order: left trigger, right trigger, left grip, right grip
pub fn motor_restore(map: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if map.len() < 32 || map[0] != 2 {
        return Err("unsupported motor map layout".into());
    }
    let entries: [(u8, usize, &[usize]); 4] =
        [(0, 1, &[0, 10, 3]), (1, 12, &[0, 10, 3]), (0x10, 23, &[0, 1]), (0x11, 25, &[0, 1])];
    entries
        .iter()
        .map(|&(target, offset, widths)| {
            let m = map[offset] as usize;
            let width = *widths.get(m).ok_or(format!("unsupported motor mode {m} for target {target:#x}"))?;
            Ok(mode(target, m as u8, &map[offset + 1..offset + 1 + width]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizes_like_the_engine() {
        assert_eq!(quantize(-2.0), 0);
        assert_eq!(quantize(-0.5), 64);
        assert_eq!(quantize(0.0), 128);
        assert_eq!(quantize(0.5), 191);
        assert_eq!(quantize(1.0), 255);
    }

    #[test]
    fn grip_packet_leaves_triggers() {
        let p = waveform(&[1.0; 8], &[-1.0; 8]);
        assert_eq!(p.len(), 33);
        assert_eq!(&p[..6], &[0, 0x5A, 0xA5, 0x57, 27, 0x98]);
        assert_eq!(&p[6..9], &[128, 255, 0]);
    }
}
