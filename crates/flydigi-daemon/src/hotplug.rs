//! Waiting for the Apex 6 to appear without polling: the kernel's uevent
//! socket announces hidraw nodes (logi-daemon's approach), and only an Apex 6
//! one is worth trying to open.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub fn open_uevent_socket() -> Option<OwnedFd> {
    let fd = unsafe {
        libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, libc::NETLINK_KOBJECT_UEVENT)
    };
    if fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_groups = 1; // kernel uevent multicast group
    let rc = unsafe {
        libc::bind(fd.as_raw_fd(), &addr as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_nl>() as u32)
    };
    (rc == 0).then_some(fd)
}

/// Reads the pending uevents; true if one added an Apex 6 hidraw node (or
/// some were lost, so one may have)
pub fn apex6_added(fd: &OwnedFd) -> bool {
    let mut added = false;
    let mut buf = vec![0u8; 8192];
    loop {
        let len = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_DONTWAIT) };
        if len < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                // Events were dropped (they pile up while the pad is in use)
                Some(libc::ENOBUFS) => {
                    added = true;
                    continue;
                }
                _ => return added,
            }
        }
        let msg = &buf[..len as usize];
        let mut fields = msg.split(|&b| b == 0);
        let (mut add, mut hidraw, mut ours) = (false, false, false);
        for field in &mut fields {
            match field {
                b"ACTION=add" => add = true,
                b"SUBSYSTEM=hidraw" => hidraw = true,
                f if f.starts_with(b"DEVPATH=") => {
                    ours = flydigi::apex6::is_apex6_devpath(&String::from_utf8_lossy(&f[8..]));
                }
                _ => {}
            }
        }
        added |= add && hidraw && ours;
    }
}

/// Waits until `fd` is readable; false on a signal (stop / reload)
pub fn wait(fd: &OwnedFd) -> bool {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut p, 1, -1) > 0 }
}
