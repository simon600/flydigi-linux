//! The Flydigi CD2 charging dock (`37d7:6001`, the Apex / Vader dock) over
//! hidraw; the Apex 6 controller's lighting is in [`apex6`].
//!
//! Protocol from openflydigi (`PROTOCOL.md` §10, github.com/mkaliaha/openflydigi),
//! checked here on firmware 0.0.3.9. One vendor HID interface (usage page
//! 0xFFA0), 64-byte reports, no report ids:
//!
//! ```text
//! request  [0] 0x00 [1] 0x5A [2] 0xA5 [3] cmd [4] len [5..] payload
//!          len = 2 + payload, checksum at [3 + len] = 8-bit sum over [3, 3 + len)
//! reply    [0] 0x5A [1] 0xA5 [2] cmd [3] len [4..] payload
//! ```
//!
//! Replies are matched on the command byte only (Flydigi check no reply
//! checksum either). The dock also pushes an unsolicited status report (239)
//! about once a second, which is skipped while waiting.
//!
//! **The dock has no effect generator**: it loops frames it was given, 162 LEDs
//! per frame. Command 97 opens a transfer of the LED config (6-byte header,
//! palette, frames) and 98 carries it in 50-byte packs, each acknowledged
//! (~9 ms a pack). The header's frame count must match the frames sent: frame
//! memory isn't cleared, and a short header plays leftovers.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub mod apex6;
pub mod grip;
pub mod profile;
pub mod layout;

pub const VID: u16 = 0x37D7;
pub const PID: u16 = 0x6001;
pub const LED_COUNT: usize = 162;

const MAGIC: [u8; 2] = [0x5A, 0xA5];
const PACKET_LEN: usize = 32;
const PACK_PACKET_LEN: usize = 64;
const PACK_BYTES: usize = 50;
const REPLY_TIMEOUT: Duration = Duration::from_millis(1000);

const CMD_HEARTBEAT: u8 = 1;
const CMD_READ_LED: u8 = 20;
const CMD_WRITE_LED_START: u8 = 97;
const CMD_WRITE_LED_PACK: u8 = 98;

/// ChargerLedType: what the header says it plays. The dock plays the frames
/// whatever it says; Space Station's reader shows it.
pub const MODE_CLOSE: u8 = 0;
pub const MODE_SOLID: u8 = 1;
pub const MODE_CUSTOM: u8 = 3;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("dock not found")]
    NotFound,
    #[error("no reply to command {0}")]
    Timeout(u8),
    #[error("dock stopped acknowledging at pack {index} of {total}")]
    PackNotAcked { index: usize, total: usize },
    #[error("{0} frames don't fit the one-byte frame count")]
    TooManyFrames(usize),
    #[error("command {cmd:#04x} refused: {why}")]
    Refused { cmd: u8, why: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    /// The hidraw node went away (unplugged)
    pub fn is_gone(&self) -> bool {
        matches!(self, Error::NotFound)
            || matches!(self, Error::Io(io) if io.raw_os_error() == Some(libc::ENODEV)
                || io.raw_os_error() == Some(libc::ENOENT)
                || io.kind() == std::io::ErrorKind::NotConnected)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub type Rgb = [u8; 3];

/// The `/dev/hidrawN` of the first dock, from `/sys/class/hidraw/*/device/uevent`
pub fn find() -> Option<PathBuf> {
    let want = format!("HID_ID=0003:{:08X}:{:08X}", VID as u32, PID as u32);
    let mut nodes: Vec<String> = fs::read_dir("/sys/class/hidraw")
        .ok()?
        .flatten()
        .filter(|e| {
            fs::read_to_string(e.path().join("device/uevent"))
                .map(|u| u.lines().any(|l| l.eq_ignore_ascii_case(&want)))
                .unwrap_or(false)
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    nodes.sort();
    nodes.first().map(|n| Path::new("/dev").join(n))
}

/// Whether a hidraw uevent's DEVPATH belongs to a dock (`.../0003:37D7:6001.002F/hidraw/hidraw1`)
pub fn is_dock_devpath(devpath: &str) -> bool {
    devpath.to_ascii_uppercase().contains(&format!(":{VID:04X}:{PID:04X}."))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub device_type: u8,
    pub firmware: String,
}

/// The LED header as the dock reports it (command 20; never the frames)
#[derive(Debug, Clone, PartialEq)]
pub struct LedHeader {
    pub mode: u8,
    pub brightness: u8,
    pub period: u8,
    pub direction: u8,
    pub colours: Vec<Rgb>,
}

/// An LED config to upload: header fields, palette and the frames it loops
#[derive(Debug, Clone)]
pub struct LedConfig {
    pub mode: u8,
    /// 1..=100
    pub brightness: u8,
    /// Frame step in 20 ms units
    pub period: u8,
    pub direction: u8,
    pub colours: Vec<Rgb>,
    pub frames: Vec<[Rgb; LED_COUNT]>,
}

impl LedConfig {
    /// One frame of one colour; black is the "close" mode
    pub fn solid(rgb: Rgb) -> Self {
        let mode = if rgb == [0, 0, 0] { MODE_CLOSE } else { MODE_SOLID };
        LedConfig { mode, brightness: 100, period: 1, direction: 0, colours: Vec::new(), frames: vec![[rgb; LED_COUNT]] }
    }

    /// One still frame: "close" when all black, "solid" when one colour,
    /// else "custom"
    pub fn still(frame: [Rgb; LED_COUNT]) -> Self {
        let mode = if frame.iter().all(|c| *c == [0, 0, 0]) {
            MODE_CLOSE
        } else if frame.iter().all(|c| *c == frame[0]) {
            MODE_SOLID
        } else {
            MODE_CUSTOM
        };
        LedConfig { mode, brightness: 100, period: 1, direction: 0, colours: Vec::new(), frames: vec![frame] }
    }

    /// `ConfigParser.ParseFrameLedConfigToArray`: frame count, period,
    /// brightness, mode, direction, colour count, palette, frames
    pub fn serialise(&self) -> Result<Vec<u8>> {
        if self.frames.len() > 255 {
            return Err(Error::TooManyFrames(self.frames.len()));
        }
        let mut out = vec![
            self.frames.len() as u8,
            self.period,
            self.brightness.clamp(1, 100),
            self.mode,
            self.direction,
            self.colours.len() as u8,
        ];
        out.extend(self.colours.iter().flatten());
        for frame in &self.frames {
            out.extend(frame.iter().flatten());
        }
        Ok(out)
    }
}

fn build(cmd: u8, payload: &[u8], size: usize) -> Vec<u8> {
    let len = 2 + payload.len();
    debug_assert!(3 + len < size);
    let mut buf = vec![0u8; size];
    buf[1..3].copy_from_slice(&MAGIC);
    buf[3] = cmd;
    buf[4] = len as u8;
    buf[5..5 + payload.len()].copy_from_slice(payload);
    buf[3 + len] = buf[3..3 + len].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    buf
}

fn is_reply(data: &[u8], cmd: u8) -> bool {
    data.len() > 3 && data[..2] == MAGIC && data[2] == cmd
}

pub struct Dock {
    file: File,
    path: PathBuf,
}

impl Dock {
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Dock { file, path: path.to_path_buf() })
    }

    /// Open the first dock found
    pub fn open_first() -> Result<Self> {
        Self::open(&find().ok_or(Error::NotFound)?)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn command(&mut self, cmd: u8, payload: &[u8], size: usize) -> Result<Vec<u8>> {
        self.file.write_all(&build(cmd, payload, size))?;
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
            // Status reports (239) and other programs' replies are skipped
            if is_reply(&buf[..n], cmd) {
                return Ok(buf[..n].to_vec());
            }
        }
    }

    pub fn info(&mut self) -> Result<Info> {
        let d = self.command(CMD_HEARTBEAT, &[], PACKET_LEN)?;
        let fw = |b: u8| [b >> 4, b & 0xF];
        let [a, b] = fw(*d.get(16).unwrap_or(&0));
        let [c, e] = fw(*d.get(17).unwrap_or(&0));
        Ok(Info { device_type: d.get(6).copied().unwrap_or(0), firmware: format!("{a}.{b}.{c}.{e}") })
    }

    pub fn led_header(&mut self) -> Result<LedHeader> {
        let d = self.command(CMD_READ_LED, &[], PACKET_LEN)?;
        let at = |i: usize| d.get(i).copied().unwrap_or(0);
        let count = at(8) as usize;
        let colours = if count < 10 {
            (0..count).map(|i| [at(9 + i * 3), at(10 + i * 3), at(11 + i * 3)]).collect()
        } else {
            Vec::new()
        };
        Ok(LedHeader { mode: at(4), brightness: at(5), period: at(6), direction: at(7), colours })
    }

    /// Upload a whole LED config (start + acknowledged packs). Returns the pack count.
    pub fn write_led_config(&mut self, config: &LedConfig) -> Result<usize> {
        let blob = config.serialise()?;
        let packs: Vec<&[u8]> = blob.chunks(PACK_BYTES).collect();
        let total = packs.len();
        let [th, tl] = (total as u16).to_be_bytes();
        self.command(CMD_WRITE_LED_START, &[0x0A, 0, 0, th, tl], PACKET_LEN)?;
        for (index, pack) in packs.iter().enumerate() {
            let [ih, il] = (index as u16).to_be_bytes();
            let mut payload = vec![th, tl, ih, il, pack.len() as u8];
            payload.extend_from_slice(pack);
            self.command(CMD_WRITE_LED_PACK, &payload, PACK_PACKET_LEN).map_err(|e| match e {
                Error::Timeout(_) => Error::PackNotAcked { index, total },
                other => other,
            })?;
        }
        Ok(total)
    }

    /// The whole dock in one colour (black: off)
    pub fn set_static(&mut self, rgb: Rgb) -> Result<usize> {
        self.write_led_config(&LedConfig::solid(rgb))
    }

    /// One still frame, a colour per LED (frame order: `layout::leds`)
    pub fn set_frame(&mut self, frame: [Rgb; LED_COUNT]) -> Result<usize> {
        self.write_led_config(&LedConfig::still(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_packet() {
        let p = build(CMD_HEARTBEAT, &[], PACKET_LEN);
        assert_eq!(&p[..6], &[0x00, 0x5A, 0xA5, 0x01, 0x02, 0x03]);
        assert_eq!(p.len(), 32);
    }

    #[test]
    fn start_packet_matches_openflydigi() {
        // 10 packs: payload 0A 00 00 00 0A, len 7, checksum over [3, 10)
        let p = build(CMD_WRITE_LED_START, &[0x0A, 0, 0, 0, 10], PACKET_LEN);
        assert_eq!(&p[3..11], &[97, 7, 0x0A, 0, 0, 0, 10, (97u32 + 7 + 10 + 10) as u8]);
    }

    #[test]
    fn solid_blob_is_one_frame() {
        let blob = LedConfig::solid([1, 2, 3]).serialise().unwrap();
        assert_eq!(blob.len(), 6 + 486);
        assert_eq!(&blob[..6], &[1, 1, 100, MODE_SOLID, 0, 0]);
        assert_eq!(&blob[6..9], &[1, 2, 3]);
        assert_eq!(blob.chunks(PACK_BYTES).count(), 10);
        assert_eq!(LedConfig::solid([0, 0, 0]).serialise().unwrap()[3], MODE_CLOSE);
    }

    #[test]
    fn last_pack_fits_its_packet() {
        // 5-byte pack head + 50 data bytes: len 57, checksum at [60] of 64
        let p = build(CMD_WRITE_LED_PACK, &[0u8; 55], PACK_PACKET_LEN);
        assert_eq!(p[4], 57);
    }

    #[test]
    fn devpath_matches_dock_only() {
        assert!(is_dock_devpath("/devices/pci0000:00/.../5-4.4:1.0/0003:37D7:6001.002F/hidraw/hidraw1"));
        assert!(!is_dock_devpath("/devices/.../0003:3434:0B50.0010/hidraw/hidraw3"));
    }
}
