//! Wait until no other process (e.g. kmscon) holds DRM master on /dev/dri/card0.
//!
//! Used by /etc/ly/x-kmscon before exec'ing Xorg so elogind TakeDevice(/dev/dri/card0)
//! never races with kmscon's asynchronous setBackground teardown (which caused
//! "systemd-logind: failed to take device /dev/dri/card0: Device or resource busy"
//! and XcbConnectionFailed on cold boot).

use std::ffi::c_int;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::thread;
use std::time::{Duration, Instant};

const DRM_IOCTL_AUTH_MAGIC: usize = 0x4004_6411;
const EACCES: i32 = 13;

extern "C" {
    fn ioctl(fd: c_int, req: usize, ...) -> c_int;
}

fn send_set_background() {
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b]setBackground\x07");
    let _ = out.flush();
}

/// Returns true if /dev/dri/card0 has no active DRM master (opening it grants
/// master to our fd, so DRM_IOCTL_AUTH_MAGIC fails with EINVAL rather than EACCES).
fn drm_master_is_free(path: &str) -> bool {
    let Ok(f) = OpenOptions::new().read(true).write(true).open(path) else {
        // If we cannot open the node directly, don't block forever.
        return true;
    };
    let mut magic: u32 = 0;
    let rc = unsafe { ioctl(f.as_raw_fd(), DRM_IOCTL_AUTH_MAGIC, &mut magic) };
    if rc == 0 {
        return true;
    }
    let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    err != EACCES
}

fn main() {
    let dev = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/dev/dri/card0".to_string());
    let timeout = Duration::from_millis(4000);
    let poll_iv = Duration::from_millis(50);
    let resend_iv = Duration::from_millis(500);

    send_set_background();
    // Give kmscon a brief head start before the first open().
    thread::sleep(Duration::from_millis(120));

    let start = Instant::now();
    let mut last_send = start;
    while start.elapsed() < timeout {
        if drm_master_is_free(&dev) {
            // Brief settle pause so kernel/elogind see our closed fd cleanly.
            thread::sleep(Duration::from_millis(50));
            return;
        }
        if last_send.elapsed() >= resend_iv {
            send_set_background();
            last_send = Instant::now();
        }
        thread::sleep(poll_iv);
    }
}
