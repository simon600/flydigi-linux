//! A virtual HID device through `/dev/uhid` (`linux/uhid.h`).
//!
//! Every event is one packed `struct uhid_event` of 4380 bytes: a u32 type,
//! then the request's union member. Offsets below were checked against the
//! kernel header with `offsetof`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};

const EVENT_SIZE: usize = 4380;
const DATA_MAX: usize = 4096;

const UHID_DESTROY: u32 = 1;
const UHID_START: u32 = 2;
const UHID_STOP: u32 = 3;
const UHID_OPEN: u32 = 4;
const UHID_CLOSE: u32 = 5;
const UHID_OUTPUT: u32 = 6;
const UHID_GET_REPORT: u32 = 9;
const UHID_GET_REPORT_REPLY: u32 = 10;
const UHID_CREATE2: u32 = 11;
const UHID_INPUT2: u32 = 12;
const UHID_SET_REPORT: u32 = 13;
const UHID_SET_REPORT_REPLY: u32 = 14;

pub const BUS_USB: u16 = 0x03;

/// What the device is created as
pub struct Spec<'a> {
    pub name: &'a str,
    pub phys: &'a str,
    pub uniq: &'a str,
    pub bus: u16,
    pub vendor: u32,
    pub product: u32,
    pub version: u32,
    pub descriptor: &'a [u8],
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// A driver bound / unbound
    Start,
    Stop,
    /// Someone opened / closed the device (hidraw users count)
    Open,
    Close,
    /// An output report written by a user (hidraw write); the first byte is
    /// the report number as written (0 for unnumbered reports)
    Output(Vec<u8>),
    GetReport { id: u32, rnum: u8 },
    SetReport { id: u32, rnum: u8 },
    Other(u32),
}

pub struct Device {
    file: File,
}

fn put(buf: &mut [u8], at: usize, bytes: &[u8]) {
    buf[at..at + bytes.len()].copy_from_slice(bytes);
}

fn put_str(buf: &mut [u8], at: usize, max: usize, s: &str) {
    let b = s.as_bytes();
    let n = b.len().min(max - 1);
    buf[at..at + n].copy_from_slice(&b[..n]);
}

impl Device {
    pub fn create(spec: &Spec) -> io::Result<Self> {
        if spec.descriptor.len() > DATA_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "report descriptor too long"));
        }
        let file = OpenOptions::new().read(true).write(true).open("/dev/uhid")?;
        let mut ev = vec![0u8; EVENT_SIZE];
        put(&mut ev, 0, &UHID_CREATE2.to_ne_bytes());
        put_str(&mut ev, 4, 128, spec.name);
        put_str(&mut ev, 132, 64, spec.phys);
        put_str(&mut ev, 196, 64, spec.uniq);
        put(&mut ev, 260, &(spec.descriptor.len() as u16).to_ne_bytes());
        put(&mut ev, 262, &spec.bus.to_ne_bytes());
        put(&mut ev, 264, &spec.vendor.to_ne_bytes());
        put(&mut ev, 268, &spec.product.to_ne_bytes());
        put(&mut ev, 272, &spec.version.to_ne_bytes());
        put(&mut ev, 280, spec.descriptor);
        let mut dev = Device { file };
        dev.send(&ev)?;
        Ok(dev)
    }

    fn send(&mut self, ev: &[u8]) -> io::Result<()> {
        self.file.write_all(ev)
    }

    /// Feed an input report (as the device would send it, without a report
    /// number for unnumbered reports)
    pub fn input(&mut self, data: &[u8]) -> io::Result<()> {
        let n = data.len().min(DATA_MAX);
        let mut ev = vec![0u8; EVENT_SIZE];
        put(&mut ev, 0, &UHID_INPUT2.to_ne_bytes());
        put(&mut ev, 4, &(n as u16).to_ne_bytes());
        put(&mut ev, 6, &data[..n]);
        self.send(&ev)
    }

    /// The next event (blocks unless polled first)
    pub fn read_event(&mut self) -> io::Result<Event> {
        let mut ev = vec![0u8; EVENT_SIZE];
        let n = self.file.read(&mut ev)?;
        if n < 4 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short uhid event"));
        }
        let u32_at = |at: usize| u32::from_ne_bytes([ev[at], ev[at + 1], ev[at + 2], ev[at + 3]]);
        Ok(match u32_at(0) {
            UHID_START => Event::Start,
            UHID_STOP => Event::Stop,
            UHID_OPEN => Event::Open,
            UHID_CLOSE => Event::Close,
            UHID_OUTPUT => {
                let size = (u16::from_ne_bytes([ev[4100], ev[4101]]) as usize).min(DATA_MAX);
                Event::Output(ev[4..4 + size].to_vec())
            }
            UHID_GET_REPORT => Event::GetReport { id: u32_at(4), rnum: ev[8] },
            UHID_SET_REPORT => Event::SetReport { id: u32_at(4), rnum: ev[8] },
            other => Event::Other(other),
        })
    }

    /// Answer a GET_REPORT with an errno (we have no feature reports)
    pub fn refuse_get_report(&mut self, id: u32, errno: u16) -> io::Result<()> {
        let mut ev = vec![0u8; EVENT_SIZE];
        put(&mut ev, 0, &UHID_GET_REPORT_REPLY.to_ne_bytes());
        put(&mut ev, 4, &id.to_ne_bytes());
        put(&mut ev, 8, &errno.to_ne_bytes());
        self.send(&ev)
    }

    pub fn refuse_set_report(&mut self, id: u32, errno: u16) -> io::Result<()> {
        let mut ev = vec![0u8; EVENT_SIZE];
        put(&mut ev, 0, &UHID_SET_REPORT_REPLY.to_ne_bytes());
        put(&mut ev, 4, &id.to_ne_bytes());
        put(&mut ev, 8, &errno.to_ne_bytes());
        self.send(&ev)
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let mut ev = vec![0u8; EVENT_SIZE];
        put(&mut ev, 0, &UHID_DESTROY.to_ne_bytes());
        let _ = self.send(&ev);
    }
}
