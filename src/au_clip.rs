//! Single Rust X11 clipboard tool:
//! - `au-clip daemon`: event-driven XFixes clipboard history daemon (0% idle CPU, <2 MB RSS)
//! - `au-clip menu`:   instant native Rofi clipboard history picker (<3ms startup)

use std::env;
use std::ffi::{c_int, c_uchar, c_uint, c_ulong, c_void, CString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;

const MAX_ITEMS: usize = 60;
const MAX_BYTES: usize = 256 * 1024;
const SELECTION_NOTIFY: c_int = 31;
const XFIXES_SET_SELECTION_OWNER_MASK: c_ulong = 1 << 0;

#[repr(C)]
struct XFixesSelectionNotifyEvent {
    ev_type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    window: c_ulong,
    subtype: c_int,
    owner: c_ulong,
    selection: c_ulong,
    timestamp: c_ulong,
    selection_timestamp: c_ulong,
}

#[repr(C)]
struct XSelectionEvent {
    ev_type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    requestor: c_ulong,
    selection: c_ulong,
    target: c_ulong,
    property: c_ulong,
    time: c_ulong,
}

extern "C" {
    fn XOpenDisplay(name: *const i8) -> *mut c_void;
    fn XDefaultRootWindow(dpy: *mut c_void) -> c_ulong;
    fn XCreateSimpleWindow(
        dpy: *mut c_void,
        parent: c_ulong,
        x: c_int,
        y: c_int,
        w: c_uint,
        h: c_uint,
        bw: c_uint,
        border: c_ulong,
        bg: c_ulong,
    ) -> c_ulong;
    fn XInternAtom(dpy: *mut c_void, name: *const i8, only_if_exists: c_int) -> c_ulong;
    fn XFixesQueryExtension(dpy: *mut c_void, ev_base: *mut c_int, err_base: *mut c_int) -> c_int;
    fn XFixesSelectSelectionInput(dpy: *mut c_void, win: c_ulong, sel: c_ulong, mask: c_ulong);
    fn XConvertSelection(
        dpy: *mut c_void,
        selection: c_ulong,
        target: c_ulong,
        property: c_ulong,
        requestor: c_ulong,
        time: c_ulong,
    ) -> c_int;
    fn XGetWindowProperty(
        dpy: *mut c_void,
        win: c_ulong,
        prop: c_ulong,
        offset: i64,
        length: i64,
        delete: c_int,
        req_type: c_ulong,
        actual_type: *mut c_ulong,
        actual_fmt: *mut c_int,
        nitems: *mut c_ulong,
        bytes_after: *mut c_ulong,
        prop_return: *mut *mut c_uchar,
    ) -> c_int;
    fn XFree(data: *mut c_void) -> c_int;
    fn XFlush(dpy: *mut c_void) -> c_int;
    fn XNextEvent(dpy: *mut c_void, event: *mut c_void) -> c_int;
}

fn history_path() -> PathBuf {
    let base = env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".cache")
        });
    base.join("au-clip.history")
}

fn load_history(path: &PathBuf) -> Vec<Vec<u8>> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    raw.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .take(MAX_ITEMS)
        .map(|s| s.to_vec())
        .collect()
}

fn save_history(path: &PathBuf, items: &[Vec<u8>]) {
    let mut tmp = path.clone();
    tmp.set_extension("history.tmp");
    if let Ok(mut f) = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp) {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        for it in items {
            let _ = f.write_all(it);
            let _ = f.write_all(&[0]);
        }
        let _ = f.flush();
        let _ = fs::rename(&tmp, path);
    }
}

fn run_daemon() {
    let path = history_path();
    let mut items = load_history(&path);

    unsafe {
        let dpy = XOpenDisplay(ptr::null());
        if dpy.is_null() {
            eprintln!("au-clip: cannot open X display");
            std::process::exit(1);
        }
        let mut ev_base: c_int = 0;
        let mut err_base: c_int = 0;
        if XFixesQueryExtension(dpy, &mut ev_base, &mut err_base) == 0 {
            eprintln!("au-clip: XFixes extension unavailable");
            std::process::exit(1);
        }
        let root = XDefaultRootWindow(dpy);
        let win = XCreateSimpleWindow(dpy, root, 0, 0, 1, 1, 0, 0, 0);

        let c_clip = CString::new("CLIPBOARD").unwrap();
        let c_utf8 = CString::new("UTF8_STRING").unwrap();
        let c_prop = CString::new("AU_CLIP_DATA").unwrap();
        let clip = XInternAtom(dpy, c_clip.as_ptr(), 0);
        let utf8 = XInternAtom(dpy, c_utf8.as_ptr(), 0);
        let prop = XInternAtom(dpy, c_prop.as_ptr(), 0);

        XFixesSelectSelectionInput(dpy, win, clip, XFIXES_SET_SELECTION_OWNER_MASK);
        XFlush(dpy);

        let mut ev = [0u64; 24];
        while XNextEvent(dpy, ev.as_mut_ptr() as *mut c_void) == 0 {
            let ev_type = *(ev.as_ptr() as *const c_int);
            if ev_type == ev_base {
                let sev = &*(ev.as_ptr() as *const XFixesSelectionNotifyEvent);
                if sev.selection == clip && sev.owner != 0 && sev.owner != win {
                    XConvertSelection(dpy, clip, utf8, prop, win, 0);
                    XFlush(dpy);
                }
            } else if ev_type == SELECTION_NOTIFY {
                let sev = &*(ev.as_ptr() as *const XSelectionEvent);
                if sev.property != 0 && sev.selection == clip {
                    let mut actual_type: c_ulong = 0;
                    let mut actual_fmt: c_int = 0;
                    let mut n: c_ulong = 0;
                    let mut after: c_ulong = 0;
                    let mut data: *mut c_uchar = ptr::null_mut();
                    let rc = XGetWindowProperty(
                        dpy,
                        win,
                        prop,
                        0,
                        (MAX_BYTES / 4) as i64,
                        1,
                        0,
                        &mut actual_type,
                        &mut actual_fmt,
                        &mut n,
                        &mut after,
                        &mut data,
                    );
                    if rc == 0 && !data.is_null() {
                        if actual_fmt == 8 && n > 0 && after == 0 {
                            let slice = std::slice::from_raw_parts(data, n as usize);
                            if slice.len() <= MAX_BYTES
                                && slice.iter().any(|b| !b.is_ascii_whitespace())
                            {
                                if let Some(pos) = items.iter().position(|x| x.as_slice() == slice)
                                {
                                    if pos != 0 {
                                        let existing = items.remove(pos);
                                        items.insert(0, existing);
                                        save_history(&path, &items);
                                    }
                                } else {
                                    items.insert(0, slice.to_vec());
                                    if items.len() > MAX_ITEMS {
                                        items.truncate(MAX_ITEMS);
                                    }
                                    save_history(&path, &items);
                                }
                            }
                        }
                        XFree(data as *mut c_void);
                    }
                }
            }
        }
    }
}

fn run_menu() {
    let path = history_path();
    let items = load_history(&path);
    if items.is_empty() {
        return;
    }

    let mut preview = String::with_capacity(items.len() * 48);
    for it in &items {
        let text = String::from_utf8_lossy(it);
        let mut one = String::with_capacity(text.len().min(104));
        let mut prev_ws = true;
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !prev_ws {
                    one.push(' ');
                    prev_ws = true;
                }
            } else {
                one.push(ch);
                prev_ws = false;
            }
            if one.chars().count() >= 100 {
                one.push('…');
                break;
            }
        }
        preview.push_str(one.trim_end());
        preview.push('\n');
    }

    let Ok(mut child) = Command::new("rofi")
        .args(["-dmenu", "-i", "-format", "i", "-p", " 󰅌 clip "])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return;
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(preview.as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let Ok(idx) = String::from_utf8_lossy(&out.stdout).trim().parse::<usize>() else {
        return;
    };
    if let Some(entry) = items.get(idx) {
        if let Ok(mut xc) = Command::new("xclip")
            .args(["-selection", "clipboard"])
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = xc.stdin.take() {
                let _ = stdin.write_all(entry);
            }
            let _ = xc.wait();
        }
    }
}

fn main() {
    match env::args().nth(1).as_deref() {
        Some("menu") => run_menu(),
        Some("daemon") | None => run_daemon(),
        Some(other) => {
            eprintln!("usage: au-clip [daemon|menu] (got {other})");
            std::process::exit(2);
        }
    }
}
