//! The real Apex 6: its vendor hidraw node (usage page 0xFFA0, unnumbered
//! 32-byte reports in both directions).

use flydigi::apex6;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const REPORT_LEN: usize = 32;

/// The vendor interface's report descriptor on an Apex 6 Pro (receiver,
/// firmware 9.0.6.8): 32-byte input and output, no report ids
pub const DESCRIPTOR: [u8; 34] = [
    0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x03, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x20,
    0x81, 0x02, 0x09, 0x05, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x20, 0x91, 0x02, 0xC0,
];

/// The receiver drops a request identical to the one before it for about a second
const REPEAT_WINDOW: Duration = Duration::from_millis(1200);
/// A write taking longer than this has stalled hidraw for everyone (see grip.rs)
const SLOW_WRITE: Duration = Duration::from_millis(200);

pub struct Pad {
    file: File,
    path: PathBuf,
    last_sent: Vec<u8>,
    last_sent_at: Instant,
    /// Reports read while waiting for a reply, handed out by `read` first
    backlog: VecDeque<[u8; REPORT_LEN]>,
}

impl Pad {
    pub fn open_first() -> io::Result<Self> {
        let path = apex6::find().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no Apex 6 receiver or cable"))?;
        let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&path)?;
        Ok(Pad { file, path, last_sent: Vec::new(), last_sent_at: Instant::now(), backlog: VecDeque::new() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// The pad's ordinary gamepad input node (xpad), read to notice it
    /// waking without writing to it: an `event*` with absolute axes on the
    /// same USB device as the vendor interface
    pub fn input_node(&self) -> Option<PathBuf> {
        let node = self.path.file_name()?;
        // hidrawN/device = the HID device; its parent the USB interface, that one's the USB device
        let usb = std::fs::canonicalize(Path::new("/sys/class/hidraw").join(node).join("device/../..")).ok()?;
        for iface in std::fs::read_dir(&usb).ok()?.flatten() {
            let Ok(inputs) = std::fs::read_dir(iface.path().join("input")) else { continue };
            for input in inputs.flatten() {
                let abs = std::fs::read_to_string(input.path().join("capabilities/abs")).unwrap_or_default();
                if abs.trim() == "0" || abs.trim().is_empty() {
                    continue;
                }
                for entry in std::fs::read_dir(input.path()).ok()?.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with("event") {
                        return Some(Path::new("/dev/input").join(name));
                    }
                }
            }
        }
        None
    }

    /// The report descriptor the kernel has for this node
    pub fn descriptor(&self) -> Option<Vec<u8>> {
        let node = self.path.file_name()?;
        std::fs::read(Path::new("/sys/class/hidraw").join(node).join("device/report_descriptor")).ok()
    }

    /// Write one request (hidraw placeholder + 32-byte body). Takes the
    /// node's flock for the write, the advisory lock openflydigi takes around
    /// its multi-packet transfers, so ours never land in the middle of one.
    pub fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        // Waveform frames repeat (silence) and must keep their 8 ms cadence
        let waveform = packet.get(3) == Some(&0x57);
        if !waveform && packet == self.last_sent.as_slice() && self.last_sent_at.elapsed() < REPEAT_WINDOW {
            // Something different first, or the receiver swallows the repeat
            let other = if packet[3] == 0x01 { apex6::CMD_STATUS } else { 0x01 };
            self.write_locked(&apex6::build(other, &[]))?;
        }
        self.write_locked(packet)?;
        self.last_sent = packet.to_vec();
        self.last_sent_at = Instant::now();
        Ok(())
    }

    fn write_locked(&mut self, packet: &[u8]) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let started = Instant::now();
        let result = self.file.write_all(packet);
        unsafe { libc::flock(fd, libc::LOCK_UN) };
        let took = started.elapsed();
        if took > SLOW_WRITE {
            tracing::warn!("write {:#04x} to the pad took {} ms (pad gone mid-write?)", packet.get(3).copied().unwrap_or(0), took.as_millis());
        }
        result
    }

    /// Send a request and wait for the report `reply` accepts; everything
    /// else read meanwhile (input, other programs' replies) stays queued
    pub fn ask<T>(&mut self, packet: &[u8], timeout: Duration, mut reply: impl FnMut(&[u8; REPORT_LEN]) -> Option<T>) -> io::Result<Option<T>> {
        self.send(packet)?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let mut pfd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ret = unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32) };
            if ret < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            while let Some(report) = self.read_device()? {
                if let Some(t) = reply(&report) {
                    return Ok(Some(t));
                }
                self.backlog.push_back(report);
            }
        }
    }

    /// The next 32-byte report, None when nothing is waiting
    pub fn read(&mut self) -> io::Result<Option<[u8; REPORT_LEN]>> {
        if let Some(r) = self.backlog.pop_front() {
            return Ok(Some(r));
        }
        self.read_device()
    }

    fn read_device(&mut self) -> io::Result<Option<[u8; REPORT_LEN]>> {
        let mut buf = [0u8; 64];
        match self.file.read(&mut buf) {
            Ok(0) => Err(io::Error::from_raw_os_error(libc::ENODEV)),
            Ok(n) => {
                let mut report = [0u8; REPORT_LEN];
                let n = n.min(REPORT_LEN);
                report[..n].copy_from_slice(&buf[..n]);
                Ok(Some(report))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A request from SDL as the real pad expects it: SDL writes a report number
/// (0, or 3 for the Apex 5's product id) and skips the length and checksum
/// for the bare queries (`03 5A A5 10`). Returns the hidraw write
/// (placeholder + 32-byte body), None when it isn't a Flydigi request.
pub fn normalise(output: &[u8]) -> Option<Vec<u8>> {
    let body = if output.first() == Some(&0x5A) { output } else { output.get(1..)? };
    if body.len() < 3 || body[..2] != [0x5A, 0xA5] {
        return None;
    }
    let mut packet = vec![0u8; 1 + REPORT_LEN];
    let n = body.len().min(REPORT_LEN);
    packet[1..1 + n].copy_from_slice(&body[..n]);
    let frame = &mut packet[1..];
    if frame[3] == 0 {
        frame[3] = 2;
    }
    frame[31] = apex6::checksum(frame);
    Some(packet)
}

/// A reply to SDL's claim, as the pad sends it: granted
pub fn takeover_granted() -> [u8; REPORT_LEN] {
    let mut r = [0u8; REPORT_LEN];
    r[..6].copy_from_slice(&[0x5A, 0xA5, apex6::CMD_TAKEOVER, 1, 0, 1]);
    r[31] = apex6::checksum(&r);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_sdl_queries() {
        // SDL's status query with the Apex 5 report number
        let p = normalise(&[0x03, 0x5A, 0xA5, 0x10]).unwrap();
        assert_eq!(p, apex6::build(apex6::CMD_STATUS, &[]));
        // Unnumbered (report number 0) rumble keeps its payload
        let p = normalise(&[0x00, 0x5A, 0xA5, 0x12, 6, 0x80, 0x40, 0, 0, 0, 0]).unwrap();
        assert_eq!(&p[..9], &[0, 0x5A, 0xA5, 0x12, 6, 0x80, 0x40, 0, 0]);
        assert_eq!(p[32], (0x12u32 + 6 + 0x80 + 0x40) as u8);
        assert!(normalise(&[0x00, 0x01, 0x02]).is_none());
    }

    #[test]
    fn granted_reply_matches_capture() {
        // openflydigi tests/fixtures/apex6-takeover.json granted_reply_hex
        let want = "5aa51c010001000000000000000000000000000000000000000000000000001e";
        let got: String = takeover_granted().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, want);
    }
}
