//! The Apex 6's button mapping, as stored in the active profile slot (RAM 5,
//! an `XMUL` v1.8 / v1.9 block), and reading RAM blocks over A3.
//!
//! Format from openflydigi (`flydigi/gpa6_profile.py`, `gpa6_config.py`,
//! `gpa6_actions.py`, MIT); `tests/fixtures/` holds its recordings and its
//! decoder's results. Only what a host needs to reproduce plain remaps is
//! decoded: layer 0's per-button activator lists. Everything else (macros,
//! zones, curves, the TLV tail) is walked over, not interpreted.
//!
//! ```text
//! [len u16][crc16 u16]                 optional envelope (CRC16-CCITT over the rest)
//! "XMUL" [4] version u32 (8 / 9) ... [24] layer count, layers from [28]:
//!   layer:    id, -, maps u16, macros u16, -, then
//!   maps ×    source, count, -, -, then count × activator (type u8, target [4])
//!   macros ×  6-byte header ([4] = actions) + actions × 7
//!   2 × trigger zone (present u8, [count u8, count × 6])
//!   2 × stick zone   (present u8, [mode u8, count u8, 8 × 7])
//! ```
//!
//! A plain remap is one activator of type 0 ("simple") whose target is a
//! gamepad button (kind 0): `00 00 <button> 00 00`. Third-party mode (the
//! claim) hands the host the raw buttons, so the host applies these itself.

use crate::apex6::build;

const CMD_RAM_QUERY: u8 = 0xA3;
pub const RAM_MAPPING: u8 = 5;
const CHUNK: u8 = 16;
/// A3's chunk index is one byte
const MAX_RAM: usize = 256 * CHUNK as usize;

/// Button ids (profile sources and gamepad targets). "m5" / "m6" are the
/// Apex 6's LM / RM.
pub const BUTTONS: [&str; 22] = [
    "a", "b", "x", "y", "lb", "rb", "back", "start", "ls", "rs", "up", "down", "left", "right", "c", "z", "m1", "m2",
    "m3", "m4", "lm", "rm",
];

/// What a button does in layer 0 of the active profile
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// Acts as this gamepad button (an index into `BUTTONS`; ids past it are
    /// kept so they can be reported)
    Button(u8),
    /// Bound to nothing
    Nothing,
    /// Anything else (timing, turbo, keyboard, mouse, macro, layer switch...)
    Other,
}

/// Layer 0's overrides: (source button id, what it does)
pub fn layer0(blob: &[u8]) -> Result<Vec<(u8, Binding)>, String> {
    let data = unwrap(blob)?;
    if data.len() < 28 {
        return Err("truncated XMUL header".into());
    }
    let version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    if version != 8 && version != 9 {
        return Err(format!("unsupported XMUL version {version}"));
    }
    let layers = data[24];
    if !(1..=4).contains(&layers) {
        return Err("invalid XMUL layer count".into());
    }
    let mut pos = 28usize;
    let mut take = |n: usize| -> Result<&[u8], String> {
        let slice = data.get(pos..pos + n).ok_or("truncated XMUL layer")?;
        pos += n;
        Ok(slice)
    };
    for _ in 0..layers {
        let header = take(8)?;
        let (id, maps, macros) = (header[0], u16::from_le_bytes([header[2], header[3]]), u16::from_le_bytes([header[4], header[5]]));
        let mut entries = Vec::new();
        for _ in 0..maps {
            let entry = take(4)?;
            let (source, count) = (entry[0], entry[1] as usize);
            if source > 21 || count > 5 {
                return Err("unsupported XMUL activator entry".into());
            }
            let acts = take(count * 5)?;
            let binding = match acts {
                [] => Binding::Nothing,
                [0, 0, button, 0, 0] => Binding::Button(*button),
                _ => Binding::Other,
            };
            entries.push((source, binding));
        }
        for _ in 0..macros {
            let header = take(6)?;
            take(header[4] as usize * 7)?;
        }
        for _ in 0..2 {
            if take(1)?[0] == 1 {
                let count = take(1)?[0] as usize;
                take(count * 6)?;
            }
        }
        for _ in 0..2 {
            if take(1)?[0] == 1 {
                take(2)?;
                take(8 * 7)?;
            }
        }
        if id == 0 {
            return Ok(entries);
        }
    }
    Ok(Vec::new())
}

/// XMUL may be bare or inside its length + CRC16 envelope
fn unwrap(blob: &[u8]) -> Result<&[u8], String> {
    if blob.starts_with(b"XMUL") {
        return Ok(blob);
    }
    if blob.len() < 8 || &blob[4..8] != b"XMUL" {
        return Err("missing XMUL magic".into());
    }
    let len = u16::from_le_bytes([blob[0], blob[1]]) as usize;
    let crc = u16::from_le_bytes([blob[2], blob[3]]);
    if len != blob.len() || crc16_ccitt(&blob[4..]) != crc {
        return Err("XMUL envelope length / CRC16 mismatch".into());
    }
    Ok(&blob[4..])
}

fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// A RAM block's fingerprint (A3 query)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamInfo {
    pub slot: u8,
    pub len: u16,
    pub crc32: u32,
}

/// A3 query: the active slot's block `ram`: slot, length, CRC32
pub fn ram_info_request(ram: u8) -> Vec<u8> {
    build(CMD_RAM_QUERY, &[1, ram])
}

/// A3 RAM replies carry the payload right after the command byte; the
/// checksum follows the payload or sits at [31]
fn ram_payload(report: &[u8], size: usize) -> Option<&[u8]> {
    if report.len() < 32 || report[..3] != [0x5A, 0xA5, CMD_RAM_QUERY] {
        return None;
    }
    let end = 3 + size;
    if end > 31 {
        return None;
    }
    let ok = |at: usize| report[2..at].iter().fold(0u8, |a, b| a.wrapping_add(*b)) == report[at];
    (ok(end) || ok(31)).then(|| &report[3..end])
}

pub fn parse_ram_info(report: &[u8], ram: u8) -> Option<RamInfo> {
    let p = ram_payload(report, 10)?;
    if p[..3] != [1, 0, ram] || p[3] > 3 {
        return None;
    }
    Some(RamInfo { slot: p[3], len: u16::from_le_bytes([p[4], p[5]]), crc32: u32::from_le_bytes([p[6], p[7], p[8], p[9]]) })
}

pub fn chunks(info: &RamInfo) -> u8 {
    (info.len as usize).div_ceil(CHUNK as usize).min(MAX_RAM / CHUNK as usize) as u8
}

/// A3 read: chunk `index` (16 bytes) of block `ram`
pub fn ram_chunk_request(ram: u8, index: u8) -> Vec<u8> {
    build(CMD_RAM_QUERY, &[0, ram, index, CHUNK])
}

/// The bytes of chunk `index` from an A3 reply (None: not that chunk)
pub fn parse_ram_chunk(report: &[u8], ram: u8, info: &RamInfo, index: u8) -> Option<Vec<u8>> {
    if report.len() < 11 || report[..3] != [0x5A, 0xA5, CMD_RAM_QUERY] {
        return None;
    }
    let size = report[10] as usize;
    let p = ram_payload(report, 8 + size)?;
    let len = info.len.to_le_bytes();
    if p[..7] != [0, 0, ram, info.slot, len[0], len[1], index] {
        return None;
    }
    // The last chunk comes trimmed to the block's end, or padded to 16
    let want = (info.len as usize - index as usize * CHUNK as usize).min(CHUNK as usize);
    (size == want || size == CHUNK as usize).then(|| p[8..8 + want].to_vec())
}

/// Whether a block read in chunks is the one `info` described
pub fn verify(info: &RamInfo, data: &[u8]) -> bool {
    data.len() == info.len as usize && crate::apex6::crc32(data) == info.crc32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_frame_like_openflydigi() {
        // openflydigi lifecycle fixture: A3 06 00 06 00 14 (RAM 6, chunk 0, 20 bytes)
        assert_eq!(&ram_chunk_request(5, 2)[1..9], &[0x5A, 0xA5, 0xA3, 6, 0, 5, 2, 16]);
        assert_eq!(&ram_info_request(5)[1..7], &[0x5A, 0xA5, 0xA3, 4, 1, 5]);
    }

    #[test]
    fn parses_chunk_replies() {
        let info = RamInfo { slot: 1, len: 20, crc32: 0 };
        let mut r = vec![0x5A, 0xA5, 0xA3, 0, 0, 5, 1, 20, 0, 1, 4, 9, 8, 7, 6];
        let sum = r[2..].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        r.push(sum);
        r.resize(32, 0);
        assert_eq!(parse_ram_chunk(&r, 5, &info, 1), Some(vec![9, 8, 7, 6]));
        assert_eq!(parse_ram_chunk(&r, 5, &info, 0), None);
        assert_eq!(parse_ram_chunk(&r, 4, &info, 1), None);
    }
}
