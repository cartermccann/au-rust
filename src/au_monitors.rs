//! Event-driven X11 monitor & lid hotplug daemon via Linux NETLINK_KOBJECT_UEVENT.
//! Zero polling: blocks in kernel recv() with 0 wakeups/sec while idle.

use std::env;
use std::ffi::c_void;
use std::process::Command;
use std::time::{Duration, Instant};

const AF_NETLINK: i32 = 16;
const SOCK_DGRAM: i32 = 2;
const SOCK_CLOEXEC: i32 = 0o2000000;
const NETLINK_KOBJECT_UEVENT: i32 = 15;
const POLLIN: i16 = 0x0001;

#[repr(C)]
struct SockAddrNl {
    nl_family: u16,
    nl_pad: u16,
    nl_pid: u32,
    nl_groups: u32,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

extern "C" {
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn bind(fd: i32, addr: *const SockAddrNl, addrlen: u32) -> i32;
    fn recv(fd: i32, buf: *mut c_void, len: usize, flags: i32) -> isize;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn getpid() -> i32;
}

fn is_display_or_lid_event(buf: &[u8]) -> bool {
    let mut is_drm = false;
    let mut is_change = false;
    let mut is_lid = false;
    for part in buf.split(|&b| b == 0) {
        if part == b"SUBSYSTEM=drm" {
            is_drm = true;
        } else if part == b"ACTION=change" || part == b"ACTION=add" || part == b"ACTION=remove" {
            is_change = true;
        } else if part.windows(3).any(|w| w == b"LID" || w == b"lid") {
            is_lid = true;
        }
    }
    (is_drm && is_change) || is_lid
}

fn run_apply(script: &str) {
    let _ = Command::new(script).arg("apply").status();
}

fn main() {
    let home = env::var("HOME").unwrap_or_else(|_| "/home/cjm".to_string());
    let script = format!("{home}/.config/x11/monitors");

    let fd = unsafe { socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT) };
    if fd < 0 {
        eprintln!("au-monitors: failed to open netlink socket");
        std::process::exit(1);
    }

    let addr = SockAddrNl {
        nl_family: AF_NETLINK as u16,
        nl_pad: 0,
        nl_pid: unsafe { getpid() as u32 },
        nl_groups: 1, // kernel uevents
    };
    if unsafe { bind(fd, &addr, std::mem::size_of::<SockAddrNl>() as u32) } < 0 {
        eprintln!("au-monitors: failed to bind netlink socket");
        std::process::exit(1);
    }

    let mut buf = [0u8; 8192];
    let mut pending_since: Option<Instant> = None;
    let debounce = Duration::from_millis(450);

    loop {
        let timeout_ms = match pending_since {
            Some(t) => {
                let elapsed = t.elapsed();
                if elapsed >= debounce {
                    pending_since = None;
                    run_apply(&script);
                    -1
                } else {
                    (debounce - elapsed).as_millis().max(1) as i32
                }
            }
            None => -1, // sleep forever until kernel uevent arrives
        };

        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 && (pfd.revents & POLLIN) != 0 {
            let n = unsafe { recv(fd, buf.as_mut_ptr() as *mut c_void, buf.len(), 0) };
            if n > 0 && is_display_or_lid_event(&buf[..n as usize]) {
                pending_since = Some(Instant::now());
            }
        } else if rc == 0 && pending_since.is_some() {
            pending_since = None;
            run_apply(&script);
        }
    }
}
