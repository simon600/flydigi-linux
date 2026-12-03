//! The Flydigi Apex 6 / 6 Pro controller's lighting (`37d7:2502`, over the
//! 2.4 GHz receiver or a cable).
//!
//! Protocol from openflydigi (`docs/findings-apex6.md`, github.com/mkaliaha/openflydigi),
//! checked here on an Apex 6 Pro through its receiver. The vendor HID
//! interface (usage page 0xFFA0) takes unnumbered 32-byte reports:
//!
//! ```text
//! request  [0] 0x00 (hidraw placeholder) then the 32-byte body:
//!          [0] 0x5A [1] 0xA5 [2] cmd [3] payload len + 2 [4..] payload, zero padded
//!          [31] 8-bit sum over [2, 31)
//! reply    [0] 0x5A [1] 0xA5 [2] cmd, then
//!          normal: [3] 0x01 [4] 0x00 [5..] payload ([3] 0x00: error code at [5])
//!          RAM commands (A3/A4): [3..] payload
//!          8-bit sum over [2, checksum) right after the payload or at [31]
//! ```
//!
//! **Lighting is a config block, not a frame**: RAM 4 of the active profile
//! slot holds an `LGHT` v2 block (off, solid, breathing, gradient, streaming,
//! default), which the controller animates itself. A3 reports the block's
//! slot, length and CRC32; A4 writes a whole block (begin, 16-byte chunks,
//! commit). Each profile slot has its own lighting, and an A4 write can
//! persist without the explicit save (A7): writes may reach flash, so callers
//! compare the CRC32 first.
//!
//! The pad shares this interface with SDL (Steam), which acquires it and then
//! streams input reports (0xEF); those and SDL's replies are skipped while
//! waiting. With the receiver plugged in but the pad asleep, nothing answers.

use crate::{Error, Result, Rgb, VID};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const PID: u16 = 0x2502;

const MAGIC: [u8; 2] = [0x5A, 0xA5];
const BODY_LEN: usize = 32;
const REPLY_TIMEOUT: Duration = Duration::from_millis(600);
const CHUNK: usize = 16;

const CMD_INFO: u8 = 0x01;
/// Status: [0] claimed, [4] third-party access allowed (SDL reads [4])
pub const CMD_STATUS: u8 = 0x10;
/// SDL's rumble: [0] low-frequency (strong) level, [1] high-frequency (weak), [2..4] triggers
pub const CMD_RUMBLE: u8 = 0x12;
/// Cooperative claim ("third-party takeover"): [0] 1 acquire / 0 release, [1..21] owner tag.
/// While claimed the pad streams input reports (0xEF); it lets go on its own
/// after a while, so owners repeat it (SDL: every 30 s).
pub const CMD_TAKEOVER: u8 = 0x1C;
/// The vendor input report, streamed while claimed
pub const CMD_INPUT: u8 = 0xEF;
const CMD_RAM_QUERY: u8 = 0xA3;
const CMD_RAM_WRITE: u8 = 0xA4;

const RAM_LIGHTING: u8 = 4;
/// A3's chunk index is one byte of 16-byte chunks
const MAX_RAM: usize = 256 * CHUNK;

/// `LGHT` modes
pub const MODE_OFF: u8 = 0;
pub const MODE_SOLID: u8 = 1;

/// The `/dev/hidrawN` of the first Apex 6's vendor interface (usage page 0xFFA0;
/// the pad also has keyboard/mouse and a 0xFFEE interface)
pub fn find() -> Option<PathBuf> {
    let want = format!("HID_ID=0003:{:08X}:{:08X}", VID as u32, PID as u32);
    let mut nodes: Vec<String> = fs::read_dir("/sys/class/hidraw")
        .ok()?
        .flatten()
        .filter(|e| {
            let dev = e.path().join("device");
            let ours = fs::read_to_string(dev.join("uevent"))
                .map(|u| u.lines().any(|l| l.eq_ignore_ascii_case(&want)))
                .unwrap_or(false);
            ours && fs::read(dev.join("report_descriptor")).map(|d| d.starts_with(&[0x06, 0xA0, 0xFF])).unwrap_or(false)
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    nodes.sort();
    nodes.first().map(|n| Path::new("/dev").join(n))
}

/// Whether a hidraw uevent's DEVPATH belongs to an Apex 6 (any of its interfaces)
pub fn is_apex6_devpath(devpath: &str) -> bool {
    devpath.to_ascii_uppercase().contains(&format!(":{VID:04X}:{PID:04X}."))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    /// 149 Apex 6, 150 Apex 6 Pro, 152 Apex 6 Pro Phantom Blade Zero
    pub device_type: u8,
    pub wireless: bool,
    /// 0..=10
    pub battery: u8,
    pub charging: bool,
    pub has_led: bool,
}

impl Info {
    pub fn model(&self) -> &'static str {
        match self.device_type {
            149 => "Apex 6",
            150 => "Apex 6 Pro",
            152 => "Apex 6 Pro Phantom Blade Zero",
            _ => "Apex 6 (unknown model)",
        }
    }
}

/// A RAM block's fingerprint (A3 query)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamInfo {
    /// Active profile slot, 0..=3
    pub slot: u8,
    pub len: u16,
    pub crc32: u32,
}

/// Static lighting for the active profile slot
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lighting {
    Off,
    /// Colour and brightness 0..=100
    Solid(Rgb, u8),
}

impl Lighting {
    /// The RAM 4 block: length + CRC16 envelope around `LGHT` v2
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = match *self {
            Lighting::Off => vec![MODE_OFF],
            Lighting::Solid([r, g, b], brightness) => vec![MODE_SOLID, r, g, b, brightness.min(100)],
        };
        // Lighting does not react to vibration
        payload.push(0);
        let mut body = b"LGHT".to_vec();
        body.extend(2u16.to_le_bytes());
        body.extend((payload.len() as u32).to_le_bytes());
        body.extend(sum16(&body).to_le_bytes());
        body.extend(&payload);
        body.extend(sum16(&payload).to_le_bytes());
        let mut block = ((body.len() + 4) as u16).to_le_bytes().to_vec();
        block.extend(crc16_ccitt(&body).to_le_bytes());
        block.extend(body);
        block
    }
}

fn sum16(data: &[u8]) -> u16 {
    data.iter().fold(0u16, |a, b| a.wrapping_add(*b as u16))
}

/// CRC16-CCITT: polynomial 0x1021, initial 0xFFFF, no final XOR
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

/// The standard reflected IEEE CRC32 (zlib)
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// The hidraw write: placeholder report id, then the 32-byte body
pub fn build(cmd: u8, payload: &[u8]) -> Vec<u8> {
    debug_assert!(payload.len() <= 27);
    let mut buf = vec![0u8; 1 + BODY_LEN];
    let body = &mut buf[1..];
    body[..2].copy_from_slice(&MAGIC);
    body[2] = cmd;
    body[3] = payload.len() as u8 + 2;
    body[4..4 + payload.len()].copy_from_slice(payload);
    body[31] = checksum(body);
    buf
}

/// The claim request ("third-party takeover") with a zero-padded owner tag
pub fn takeover(acquire: bool, owner: &str) -> Vec<u8> {
    let mut payload = [0u8; 21];
    payload[0] = acquire as u8;
    let tag = owner.as_bytes();
    let n = tag.len().min(20);
    payload[1..1 + n].copy_from_slice(&tag[..n]);
    build(CMD_TAKEOVER, &payload)
}

/// The 8-bit sum a request body carries at [31]
pub fn checksum(body: &[u8]) -> u8 {
    body[2..31].iter().fold(0u8, |a, b| a.wrapping_add(*b))
}

/// The payload of a reply to `cmd` (`len` bytes), None when `data` isn't one.
/// RAM commands (`ram`) carry the payload straight after the command byte.
fn parse(data: &[u8], cmd: u8, len: usize, ram: bool) -> Option<std::result::Result<Vec<u8>, u8>> {
    if data.len() < 4 || data[..2] != MAGIC || data[2] != cmd {
        return None;
    }
    let (start, error) = if ram { (3, false) } else { (5, data[3] == 0) };
    let end = start + if error { 1 } else { len };
    if end > data.len() {
        return None;
    }
    let sum_ok = |at: usize| at < data.len() && data[2..at].iter().fold(0u8, |a, b| a.wrapping_add(*b)) == data[at];
    if !(sum_ok(end) || (end <= 31 && sum_ok(31))) {
        return None;
    }
    if error {
        return Some(Err(data[start]));
    }
    if !ram && data[3..5] != [1, 0] {
        return None;
    }
    Some(Ok(data[start..end].to_vec()))
}

pub struct Apex6 {
    file: File,
    path: PathBuf,
    /// The receiver drops a packet identical to the one just before it (for
    /// about a second): a repeat gets a different request sent first
    last_sent: Vec<u8>,
}

impl Apex6 {
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Apex6 { file, path: path.to_path_buf(), last_sent: Vec::new() })
    }

    /// Open the first Apex 6 found
    pub fn open_first() -> Result<Self> {
        Self::open(&find().ok_or(Error::NotFound)?)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Advisory flock around each write, matching `flydigi-daemon` and `openflydigi`
    fn write_locked(&mut self, packet: &[u8]) -> Result<()> {
        let fd = self.file.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let result = self.file.write_all(packet);
        unsafe { libc::flock(fd, libc::LOCK_UN) };
        Ok(result?)
    }

    fn command(&mut self, cmd: u8, payload: &[u8], len: usize, ram: bool) -> Result<Vec<u8>> {
        let packet = build(cmd, payload);
        if packet == self.last_sent {
            // Interleave a read that differs from it (the global settings' fingerprint
            // when repeating an info request)
            let _ = if cmd == CMD_INFO {
                self.command(CMD_RAM_QUERY, &[1, 1], 10, true)
            } else {
                self.command(CMD_INFO, &[], 25, false)
            };
        }
        self.write_locked(&packet)?;
        self.last_sent = packet;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let mut buf = [0u8; 64];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Timeout(cmd));
            }
            let mut pfd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ret = unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.into());
            }
            if ret == 0 {
                continue;
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::ENODEV).into());
            }
            let n = self.file.read(&mut buf)?;
            // Input reports (0xEF) and other programs' replies are skipped
            match parse(&buf[..n], cmd, len, ram) {
                Some(Ok(p)) => return Ok(p),
                Some(Err(code)) => return Err(Error::Refused { cmd, why: format!("error {code}") }),
                None => {}
            }
        }
    }

    /// RAM commands, retried when unanswered (firmware 9.0.6.8 drops the odd reply)
    fn ram_command(&mut self, cmd: u8, payload: &[u8], len: usize) -> Result<Vec<u8>> {
        let mut tries = 0;
        loop {
            match self.command(cmd, payload, len, true) {
                Err(Error::Timeout(_)) if tries < 2 => tries += 1,
                other => return other,
            }
        }
    }

    pub fn info(&mut self) -> Result<Info> {
        let p = self.command(CMD_INFO, &[], 25, false)?;
        Ok(Info {
            device_type: p[0],
            wireless: p[1] == 1,
            battery: p[6] & 0x0F,
            charging: p[6] >> 4 != 0,
            has_led: p[24] & 0b10 != 0,
        })
    }

    /// The active slot's lighting block: slot, length and CRC32
    pub fn lighting_info(&mut self) -> Result<RamInfo> {
        let p = self.ram_command(CMD_RAM_QUERY, &[1, RAM_LIGHTING], 10)?;
        if p[..3] != [1, 0, RAM_LIGHTING] || p[3] > 3 {
            return Err(Error::Refused { cmd: CMD_RAM_QUERY, why: format!("query reply {:02x?}", &p[..4]) });
        }
        Ok(RamInfo {
            slot: p[3],
            len: u16::from_le_bytes([p[4], p[5]]),
            crc32: u32::from_le_bytes([p[6], p[7], p[8], p[9]]),
        })
    }

    /// Write a lighting block to the active slot unless it already holds it.
    /// Returns whether it wrote.
    pub fn set_lighting(&mut self, lighting: Lighting) -> Result<bool> {
        let block = lighting.encode();
        let crc = crc32(&block);
        let before = self.lighting_info()?;
        if before.len as usize == block.len() && before.crc32 == crc {
            return Ok(false);
        }
        self.write_ram(RAM_LIGHTING, &block, before.slot)?;
        let after = self.lighting_info()?;
        if (after.slot, after.len as usize, after.crc32) != (before.slot, block.len(), crc) {
            return Err(Error::Refused { cmd: CMD_RAM_WRITE, why: format!("read back {after:?}") });
        }
        Ok(true)
    }

    /// A4: begin (length, CRC32), offset-addressed 16-byte chunks, commit;
    /// aborted on any failure
    fn write_ram(&mut self, ram: u8, data: &[u8], slot: u8) -> Result<()> {
        assert!(!data.is_empty() && data.len() <= MAX_RAM);
        let len = (data.len() as u16).to_le_bytes();
        let crc = crc32(data).to_le_bytes();
        let result = (|| {
            let mut begin = vec![0, ram];
            begin.extend(len);
            begin.extend(crc);
            self.ack(&begin, ram, slot, Some((data.len(), crc32(data))))?;
            for (i, chunk) in data.chunks(CHUNK).enumerate() {
                let offset = i * CHUNK;
                let mut p = vec![1];
                p.extend((offset as u16).to_le_bytes());
                p.push(chunk.len() as u8);
                p.extend(chunk);
                let (acked, _) = self.ack(&p, ram, slot, None)?;
                if acked != offset + chunk.len() {
                    return Err(Error::Refused { cmd: CMD_RAM_WRITE, why: format!("chunk at {offset} acked {acked}") });
                }
            }
            let mut commit = vec![2];
            commit.extend(len);
            commit.extend(crc);
            self.ack(&commit, ram, slot, Some((data.len(), crc32(data))))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.command(CMD_RAM_WRITE, &[3], 10, true);
        }
        result
    }

    /// One A4 step: checks the echoed op, status, RAM and slot (and length /
    /// CRC32 when `expect`); returns the acknowledged length and CRC32.
    /// Chunks are idempotent and retried; begin and commit are not replayed.
    fn ack(&mut self, payload: &[u8], ram: u8, slot: u8, expect: Option<(usize, u32)>) -> Result<(usize, u32)> {
        let p = if payload[0] == 1 {
            self.ram_command(CMD_RAM_WRITE, payload, 10)?
        } else {
            self.command(CMD_RAM_WRITE, payload, 10, true)?
        };
        if p[..4] != [payload[0], 0, ram, slot] {
            return Err(Error::Refused { cmd: CMD_RAM_WRITE, why: format!("step {} acked {:02x?}", payload[0], &p[..4]) });
        }
        let got = (u16::from_le_bytes([p[4], p[5]]) as usize, u32::from_le_bytes([p[6], p[7], p[8], p[9]]));
        if let Some(want) = expect {
            if got != want {
                return Err(Error::Refused { cmd: CMD_RAM_WRITE, why: format!("step {} acked {got:?}, sent {want:?}", payload[0]) });
            }
        }
        Ok(got)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    // Vendor fixtures (openflydigi tests/fixtures/apex6-config.json)
    #[test]
    fn off_block_matches_vendor() {
        let block = Lighting::Off.encode();
        assert_eq!(block, hex("1400ab3f4c474854020002000000330100000000"));
        assert_eq!(crc32(&block), 1682020632);
    }

    #[test]
    fn solid_block_matches_vendor() {
        let block = Lighting::Solid([13, 87, 254], 67).encode();
        assert_eq!(block, hex("1800b1524c4748540200060000003701010d57fe4300a601"));
        assert_eq!(crc32(&block), 4140784938);
    }

    #[test]
    fn request_framing() {
        let p = build(CMD_RAM_QUERY, &[1, RAM_LIGHTING]);
        assert_eq!(p.len(), 33);
        assert_eq!(&p[..7], &[0, 0x5A, 0xA5, 0xA3, 4, 1, 4]);
        assert_eq!(p[32], (0xA3u32 + 4 + 1 + 4) as u8);
    }

    // openflydigi tests/fixtures/apex6-takeover.json (Apex 6 Pro 9.0.6.8, receiver)
    #[test]
    fn takeover_matches_capture() {
        assert_eq!(takeover(true, "OpenFlydigi-test"), hex("005aa51c17014f70656e466c79646967692d74657374000000000000000000007b"));
        assert_eq!(takeover(false, "OpenFlydigi-test"), hex("005aa51c17004f70656e466c79646967692d74657374000000000000000000007a"));
        let granted = hex("5aa51c010001000000000000000000000000000000000000000000000000001e");
        assert_eq!(parse(&granted, CMD_TAKEOVER, 1, false), Some(Ok(vec![1])));
    }

    #[test]
    fn parses_replies() {
        // Seen on an Apex 6 Pro: architecture reply, padded checksum at [31]
        let mut arch = vec![0u8; 32];
        arch[..10].copy_from_slice(&[0x5A, 0xA5, 0x07, 1, 0, 0x16, 0, 0x13, 0, 0x0A]);
        arch[31] = 0x3B;
        assert_eq!(parse(&arch, 0x07, 6, false), Some(Ok(vec![0x16, 0, 0x13, 0, 0x0A, 0])));
        assert_eq!(parse(&arch, 0x01, 6, false), None);
        // Compact RAM reply, checksum right after the payload
        let mut ram = vec![0x5A, 0xA5, 0xA3, 1, 0, 4, 2, 0x14, 0, 1, 2, 3, 4];
        ram.push(ram[2..].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
        assert_eq!(parse(&ram, 0xA3, 10, true), Some(Ok(ram[3..13].to_vec())));
        // Error reply
        let mut err = vec![0x5A, 0xA5, 0xA0, 0, 0, 7];
        err.push(err[2..].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
        assert_eq!(parse(&err, 0xA0, 2, false), Some(Err(7)));
        // An input report isn't a reply
        assert_eq!(parse(&[0x5A, 0xA5, 0xEF, 0, 0, 0], 0xA3, 10, true), None);
    }

    #[test]
    fn devpath_matches_apex6_only() {
        assert!(is_apex6_devpath("/devices/.../5-4.3:1.2/0003:37D7:2502.0051/hidraw/hidraw30"));
        assert!(!is_apex6_devpath("/devices/.../5-4.4:1.0/0003:37D7:6001.002F/hidraw/hidraw1"));
    }
}
