//! Fast, single-binary X11 status bar daemon for dwm (status2d + statuscmd).
//! Reads /proc, /sys, and local time in-process (0 forks) and talks directly to X11.

use std::env;
use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

const DELIMITER: &str = "^c#2a3040^│^d^";
const NUM_BLOCKS: usize = 17;

const SIG_BLOCK: c_int = 0;
const SIGUSR1: c_int = 10;
const SFD_NONBLOCK: c_int = 0o4000;
const SFD_CLOEXEC: c_int = 0o2000000;
const POLLIN: i16 = 0x0001;

#[repr(C)]
struct SigSet {
    val: [c_ulong; 16],
}

#[repr(C)]
struct SignalFdSigInfo {
    ssi_signo: u32,
    ssi_errno: i32,
    ssi_code: i32,
    ssi_pid: u32,
    ssi_uid: u32,
    ssi_fd: i32,
    ssi_tid: u32,
    ssi_band: u32,
    ssi_overrun: u32,
    ssi_trapno: u32,
    ssi_status: i32,
    ssi_int: i32,
    _pad: [u8; 80],
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct Tm {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
    tm_gmtoff: c_long,
    tm_zone: *const c_char,
}

extern "C" {
    fn __libc_current_sigrtmin() -> c_int;
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn sigaddset(set: *mut SigSet, signum: c_int) -> c_int;
    fn sigprocmask(how: c_int, set: *const SigSet, oldset: *mut SigSet) -> c_int;
    fn signalfd(fd: c_int, mask: *const SigSet, flags: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn setsid() -> c_int;
    fn time(t: *mut c_long) -> c_long;
    fn localtime_r(timep: *const c_long, result: *mut Tm) -> *mut Tm;
    fn strftime(s: *mut c_char, max: usize, fmt: *const c_char, tm: *const Tm) -> usize;

    fn XOpenDisplay(name: *const c_char) -> *mut c_void;
    fn XDefaultRootWindow(dpy: *mut c_void) -> c_ulong;
    fn XStoreName(dpy: *mut c_void, w: c_ulong, name: *const c_char) -> c_int;
    fn XFlush(dpy: *mut c_void) -> c_int;
}

struct CpuState {
    prev_total: u64,
    prev_idle: u64,
}

struct BarState {
    home: PathBuf,
    session_dir: String,
    cpu: CpuState,
    outputs: [String; NUM_BLOCKS],
    last_run: [Option<Instant>; NUM_BLOCKS],
    intervals: [u64; NUM_BLOCKS],
}

fn spawn_detached(prog: &str, args: &[&str]) {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

fn run_capture(prog: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn proc_comm_exists(target: &str) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(ent.path().join("comm")) {
            if comm.trim() == target {
                return true;
            }
        }
    }
    false
}

fn pidfile_alive(path: &Path) -> bool {
    let Ok(s) = fs::read_to_string(path) else {
        return false;
    };
    let Some(tok) = s.split_whitespace().next() else {
        return false;
    };
    let Ok(pid) = tok.parse::<i32>() else {
        return false;
    };
    pid > 1 && unsafe { kill(pid, 0) == 0 }
}

/// Extract a simple JSON string field value `"key":"val"` without spawning jq.
fn json_str(json: &str, key: &str) -> String {
    let pat = format!("\"{key}\":");
    let Some(idx) = json.find(&pat) else {
        return String::new();
    };
    let rest = json[idx + pat.len()..].trim_start();
    if !rest.starts_with('"') {
        return String::new();
    }
    let mut out = String::new();
    let mut chars = rest[1..].chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(esc) = chars.next() {
                out.push(esc);
            }
        } else if c == '"' {
            break;
        } else {
            out.push(c);
        }
    }
    out
}

impl BarState {
    fn new() -> Self {
        let home = PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/home/cjm".into()));
        let session_dir = env::var("AUSEKLIS_SESSION_DIR").unwrap_or_default();
        // Signal indices 1..=16 map to array indices 0..16
        let intervals = [
            5,   // 1  music
            900, // 2  updates (ausma)
            10,  // 3  caffeine (0-fork)
            10,  // 4  night (0-fork)
            2,   // 5  live rec/dict (0-fork)
            30,  // 6  tailscale
            30,  // 7  bluetooth
            2,   // 8  cpu (0-fork)
            5,   // 9  mem (0-fork)
            15,  // 10 battery (0-fork)
            15,  // 11 network
            5,   // 12 mic
            5,   // 13 volume
            10,  // 14 notifications
            10,  // 15 date/clock (0-fork)
            0,   // 16 power (static, 0-fork)
            60,  // 17 rize status (reads cache + /proc)
        ];
        Self {
            home,
            session_dir,
            cpu: CpuState {
                prev_total: 0,
                prev_idle: 0,
            },
            outputs: Default::default(),
            last_run: [None; NUM_BLOCKS],
            intervals,
        }
    }

    // ---- 0-fork in-process blocks ----

    fn read_rize(&self) -> String {
        let running = proc_comm_exists("rize");
        let run_dir = env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
        let cache = Path::new(&run_dir).join("rize-status.json");
        // Refresh Rize API cache every ~5 min if API key exists
        if self.home.join(".config/credentials/rize-api-key").exists() {
            let stale = fs::metadata(&cache)
                .and_then(|m| m.modified())
                .map(|t| t.elapsed().map(|d| d.as_secs() >= 300).unwrap_or(true))
                .unwrap_or(true);
            if stale {
                spawn_detached("t3-rize-sync", &["status"]);
            }
        }
        if let Ok(j) = fs::read_to_string(&cache) {
            let stype = json_str(&j, "session_type");
            if !stype.is_empty() && stype != "null" {
                let lbl = match stype.as_str() {
                    "focus" => "Focus",
                    "break" => "Break",
                    "meeting" => "Meet",
                    other => other,
                };
                return format!("^c#b0abd6^󱎫 {lbl}^d^");
            }
            if let Some(idx) = j.find("\"tracked_seconds\":") {
                let rest = j[idx + 18..].trim_start();
                let num_s: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(sec) = num_s.parse::<u64>() {
                    if sec >= 60 {
                        let hrs = sec as f64 / 3600.0;
                        return format!("^c#b0abd6^󱎫 {hrs:.1}h^d^");
                    }
                }
            }
        }
        if running {
            "^c#b0abd6^󱎫^d^".into()
        } else {
            "^c#545c6e^󱎫^d^".into()
        }
    }

    fn read_caffeine(&self) -> String {
        let p = Path::new(&self.session_dir).join("caffeine.pid");
        if !self.session_dir.is_empty() && pidfile_alive(&p) {
            "^c#d8d1ab^󰅶^d^".into()
        } else {
            "^c#545c6e^󰛊^d^".into()
        }
    }

    fn read_night(&self) -> String {
        if !self.session_dir.is_empty() {
            let p = Path::new(&self.session_dir).join("night.on");
            if let Ok(s) = fs::read_to_string(&p) {
                let k = s.trim();
                if !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()) {
                    return format!("^c#e0a96d^󰖔 {k}K^d^");
                }
                return "^c#e0a96d^󰖔^d^".into();
            }
        }
        if proc_comm_exists("gammastep") {
            "^c#e0a96d^󰖔^d^".into()
        } else {
            "^c#545c6e^󰖔^d^".into()
        }
    }

    fn read_live(&self) -> String {
        let mut out = String::new();
        if proc_comm_exists("gpu-screen-reco") || proc_comm_exists("gpu-screen-recorder") {
            out.push_str("^c#e07c7c^󰑊 REC^d^");
        }
        let dstate = self.home.join(".local/state/parakeet-dictation");
        if pidfile_alive(&dstate.join("recorder.pid"))
            || pidfile_alive(&dstate.join("live-recorder.pid"))
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("^c#e07c7c^󰍬 DICT^d^");
        }
        out
    }

    fn read_cpu(&mut self) -> String {
        let mut pct = 0u64;
        if let Ok(s) = fs::read_to_string("/proc/stat") {
            if let Some(line) = s.lines().next() {
                let mut vals = line
                    .split_whitespace()
                    .skip(1)
                    .filter_map(|v| v.parse::<u64>().ok());
                let u = vals.next().unwrap_or(0);
                let n = vals.next().unwrap_or(0);
                let sys = vals.next().unwrap_or(0);
                let idle = vals.next().unwrap_or(0);
                let iow = vals.next().unwrap_or(0);
                let irq = vals.next().unwrap_or(0);
                let sirq = vals.next().unwrap_or(0);
                let steal = vals.next().unwrap_or(0);
                let total = u + n + sys + idle + iow + irq + sirq + steal;
                let busy_idle = idle + iow;
                if self.cpu.prev_total > 0 && total > self.cpu.prev_total {
                    let dt = total - self.cpu.prev_total;
                    let di = busy_idle.saturating_sub(self.cpu.prev_idle);
                    pct = (100 * dt.saturating_sub(di)) / dt;
                }
                self.cpu.prev_total = total;
                self.cpu.prev_idle = busy_idle;
            }
        }
        let col = if pct >= 85 {
            "#e07c7c"
        } else if pct >= 60 {
            "#d8d1ab"
        } else {
            "#7fbcc8"
        };
        format!("^c{col}^ {pct}%^d^")
    }

    fn read_mem(&self) -> String {
        let mut total = 0u64;
        let mut avail = 0u64;
        if let Ok(s) = fs::read_to_string("/proc/meminfo") {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                }
                if total > 0 && avail > 0 {
                    break;
                }
            }
        }
        let used_gb = total.saturating_sub(avail) as f64 / 1_048_576.0;
        format!("^c#8ab6e0^ {used_gb:.1}G^d^")
    }

    fn read_bat(&self) -> String {
        let dir = Path::new("/sys/class/power_supply/BAT1");
        let Ok(cap_s) = fs::read_to_string(dir.join("capacity")) else {
            return String::new();
        };
        let cap: u32 = cap_s.trim().parse().unwrap_or(0);
        let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
        let prof = fs::read_to_string("/sys/firmware/acpi/platform_profile").unwrap_or_default();
        let badge = match prof.trim() {
            "performance" => " ^c#e0a96d^󰓅^d^",
            "low-power" | "quiet" | "cool" => " ^c#d8d1ab^󰌪^d^",
            _ => "",
        };
        match status.trim() {
            "Charging" => format!("^c#a3c9ba^󰂄 {cap}%^d^{badge}"),
            "Full" => format!("^c#8fb8a8^󰁹 {cap}%^d^{badge}"),
            _ if cap <= 15 => format!("^c#e07c7c^󰂃 {cap}%^d^{badge}"),
            _ if cap <= 30 => format!("^c#d8d1ab^󰁼 {cap}%^d^{badge}"),
            _ => format!("^c#8fb8a8^󰁹 {cap}%^d^{badge}"),
        }
    }

    fn read_date(&self) -> String {
        let mut now: c_long = 0;
        let mut tm = Tm {
            tm_sec: 0,
            tm_min: 0,
            tm_hour: 0,
            tm_mday: 0,
            tm_mon: 0,
            tm_year: 0,
            tm_wday: 0,
            tm_yday: 0,
            tm_isdst: 0,
            tm_gmtoff: 0,
            tm_zone: ptr::null(),
        };
        let mut d_buf = [0u8; 48];
        let mut t_buf = [0u8; 24];
        unsafe {
            time(&mut now);
            localtime_r(&now, &mut tm);
            let dfmt = b"%a %d %b\0";
            let tfmt = b"%H:%M\0";
            let dlen = strftime(
                d_buf.as_mut_ptr() as *mut c_char,
                d_buf.len(),
                dfmt.as_ptr() as *const c_char,
                &tm,
            );
            let tlen = strftime(
                t_buf.as_mut_ptr() as *mut c_char,
                t_buf.len(),
                tfmt.as_ptr() as *const c_char,
                &tm,
            );
            let ds = std::str::from_utf8(&d_buf[..dlen]).unwrap_or("");
            let ts = std::str::from_utf8(&t_buf[..tlen]).unwrap_or("");
            format!("^b#172230^^c#8ab6e0^  󰸗 {ds}  ^b#6fa3d6^^c#0a0c10^  󰥔 {ts}  ^d^")
        }
    }

    // ---- External CLI blocks (parsed directly in Rust, no sh/awk/jq) ----

    fn read_music(&self) -> String {
        let Some(status) = run_capture("playerctl", &["status"]) else {
            return String::new();
        };
        let status = status.trim();
        if status == "Stopped" || status.is_empty() {
            return String::new();
        }
        let Some(meta) = run_capture("playerctl", &["metadata", "--format", "{{artist}} - {{title}}"])
        else {
            return String::new();
        };
        let meta = meta.trim();
        if meta.is_empty() {
            return String::new();
        }
        let short: String = meta.chars().take(34).collect();
        if status == "Paused" {
            format!("^c#6f7378^󰏤 {short}^d^")
        } else {
            format!("^c#b0abd6^󰎈 ^c#e2e6ec^{short}^d^")
        }
    }

    fn read_updates(&self) -> String {
        let Some(j) = run_capture("ausma", &["status"]) else {
            return String::new();
        };
        let txt = json_str(&j, "text");
        if txt.is_empty() {
            return String::new();
        }
        let cls = json_str(&j, "class");
        let col = if cls.contains("error") || cls.contains("fail") || cls.contains("crit") {
            "#e07c7c"
        } else if cls.contains("pending")
            || cls.contains("update")
            || cls.contains("warn")
            || cls.contains("attention")
            || cls.contains("news")
        {
            "#d8d1ab"
        } else if cls.contains("busy") || cls.contains("sync") || cls.contains("running") {
            "#7fbcc8"
        } else {
            "#8ab6e0"
        };
        format!("^c{col}^󰚰 {txt}^d^")
    }

    fn read_tailscale(&self) -> String {
        let Some(j) = run_capture("auseklis-tailscale", &["status"]) else {
            return String::new();
        };
        let cls = json_str(&j, "class");
        let txt = json_str(&j, "text");
        match cls.as_str() {
            "exit" => format!("^c#d8d1ab^󰖂 {txt}^d^"),
            "on" => "^c#8fb8a8^󰖂 TS^d^".into(),
            _ => "^c#545c6e^󰖂^d^".into(),
        }
    }

    fn read_bt(&self) -> String {
        let Some(show) = run_capture("bluetoothctl", &["show"]) else {
            return String::new();
        };
        if !show.contains("Powered: yes") {
            return "^c#545c6e^󰂲^d^".into();
        }
        let count = run_capture("bluetoothctl", &["devices", "Connected"])
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0);
        if count > 0 {
            format!("^c#6fa3d6^󰂱 {count}^d^")
        } else {
            "^c#6f7378^󰂯^d^".into()
        }
    }

    fn read_net(&self) -> String {
        let Some(out) = run_capture("nmcli", &["-t", "-f", "TYPE,STATE,CONNECTION", "dev"]) else {
            return String::new();
        };
        for line in out.lines() {
            let mut p = line.splitn(3, ':');
            let ty = p.next().unwrap_or("");
            let st = p.next().unwrap_or("");
            let conn = p.next().unwrap_or("");
            if st == "connected" {
                return match ty {
                    "wifi" => format!("^c#96cbd5^󰖩 ^c#d6d9dc^{conn}^d^"),
                    "ethernet" => "^c#96cbd5^󰈀 eth^d^".into(),
                    _ => format!("^c#96cbd5^󰈀 {ty}^d^"),
                };
            }
        }
        "^c#e07c7c^󰖪 off^d^".into()
    }

    fn read_mic(&self) -> String {
        let Some(out) = run_capture("wpctl", &["get-volume", "@DEFAULT_AUDIO_SOURCE@"]) else {
            return String::new();
        };
        if out.contains("MUTED") {
            "^c#e07c7c^󰍭^d^".into()
        } else {
            "^c#a3c9ba^󰍬^d^".into()
        }
    }

    fn read_vol(&self) -> String {
        let Some(out) = run_capture("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"]) else {
            return String::new();
        };
        if out.contains("MUTED") {
            return "^c#e07c7c^󰖁 mute^d^".into();
        }
        let val = out
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0);
        let pct = (val * 100.0 + 0.5) as u32;
        let ic = if pct >= 50 { "󰕾" } else { "󰖀" };
        format!("^c#6fa3d6^{ic} {pct}%^d^")
    }

    fn read_notif(&self) -> String {
        let Some(paused) = run_capture("dunstctl", &["is-paused"]) else {
            return String::new();
        };
        if paused.trim() == "true" {
            return "^c#e07c7c^󰂛 dnd^d^".into();
        }
        let n: u32 = run_capture("dunstctl", &["count", "history"])
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if n > 0 {
            format!("^c#d8d1ab^󰂚 {n}^d^")
        } else {
            "^c#6f7378^󰂚^d^".into()
        }
    }

    fn update_block(&mut self, idx: usize) {
        self.outputs[idx] = match idx {
            0 => self.read_music(),
            1 => self.read_updates(),
            2 => self.read_caffeine(),
            3 => self.read_night(),
            4 => self.read_live(),
            5 => self.read_tailscale(),
            6 => self.read_bt(),
            7 => self.read_cpu(),
            8 => self.read_mem(),
            9 => self.read_bat(),
            10 => self.read_net(),
            11 => self.read_mic(),
            12 => self.read_vol(),
            13 => self.read_notif(),
            14 => self.read_date(),
            15 => "^c#e07c7c^⏻^d^".into(),
            16 => self.read_rize(),
            _ => String::new(),
        };
        self.last_run[idx] = Some(Instant::now());
    }

    fn handle_click(&mut self, sig: usize, btn: i32) {
        match (sig, btn) {
            (1, 1) => spawn_detached("playerctl", &["play-pause"]),
            (1, 2) => spawn_detached("playerctl", &["previous"]),
            (1, 3) => spawn_detached("playerctl", &["next"]),
            (2, 1) => spawn_detached("au-popup", &["ausma", "108", "32", "ausma"]),
            (2, 3) => spawn_detached("auseklis-updates", &["menu"]),
            (3, 1) => {
                let _ = Command::new("auseklis-mode")
                    .args(["toggle", "caffeine"])
                    .status();
            }
            (4, 1) => spawn_detached("au-night", &[]),
            (4, 3) => {
                let _ = Command::new("auseklis-mode")
                    .args(["toggle", "night"])
                    .status();
            }
            (5, 1) => {
                if proc_comm_exists("gpu-screen-reco") || proc_comm_exists("gpu-screen-recorder") {
                    spawn_detached("auseklis-mode", &["toggle", "record"]);
                } else {
                    spawn_detached("auseklis-mode", &["toggle", "dictation"]);
                }
            }
            (6, 1) => spawn_detached("auseklis-tailscale", &["menu"]),
            (6, 3) => {
                let _ = Command::new("auseklis-tailscale").arg("toggle").status();
            }
            (7, 1) => spawn_detached("au-bt", &[]),
            (7, 3) => spawn_detached("blueman-manager", &[]),
            (8, 1) | (9, 1) => spawn_detached("au-popup", &["btop", "120", "36", "btop"]),
            (10, 1) => spawn_detached("au-profile", &[]),
            (10, 3) => {
                if let Some(cur) = run_capture("powerprofilesctl", &["get"]) {
                    let next = match cur.trim() {
                        "power-saver" => "balanced",
                        "balanced" => "performance",
                        _ => "power-saver",
                    };
                    let _ = Command::new("powerprofilesctl")
                        .args(["set", next])
                        .status();
                    spawn_detached(
                        "notify-send",
                        &["-t", "1500", "-h", "string:x-dunst-stack-tag:pp", "Power profile", next],
                    );
                }
            }
            (11, 1) => spawn_detached("au-wifi", &[]),
            (11, 3) => spawn_detached("nm-connection-editor", &[]),
            (12, 1) => {
                let _ = Command::new("wpctl")
                    .args(["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
                    .status();
            }
            (12, 3) => spawn_detached("au-audio", &[]),
            (13, 1) => spawn_detached("au-audio", &[]),
            (13, 2) => spawn_detached("pavucontrol", &[]),
            (13, 3) => {
                let _ = Command::new("wpctl")
                    .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
                    .status();
            }
            (13, 4) => {
                let _ = Command::new("wpctl")
                    .args(["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", "5%+"])
                    .status();
            }
            (13, 5) => {
                let _ = Command::new("wpctl")
                    .args(["set-volume", "@DEFAULT_AUDIO_SINK@", "5%-"])
                    .status();
            }
            (14, 1) => spawn_detached("au", &["notifications"]),
            (14, 3) => {
                let _ = Command::new("dunstctl")
                    .args(["set-paused", "toggle"])
                    .status();
            }
            (15, 1) => spawn_detached("auseklis-calendar", &[]),
            (16, 1) => spawn_detached("au-power", &[]),
            (17, 1) => spawn_detached("au-rize", &[]),
            (17, 3) => spawn_detached("rize", &[]),
            _ => {}
        }
    }

    fn format_status(&self) -> String {
        // Explicit visual order (keeps RTMIN+1..17 signal numbers stable)
        const ORDER: [usize; NUM_BLOCKS] = [
            0, 1, 16, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
        ];
        let mut s = String::with_capacity(512);
        let mut first = true;
        for &i in &ORDER {
            let out = &self.outputs[i];
            if out.is_empty() {
                continue;
            }
            if !first {
                s.push_str(DELIMITER);
            }
            first = false;
            // dwm-statuscmd signal marker byte (1..=17) wrapping each clickable block.
            // Inner padding widens both visual breathing room and clickable hit targets.
            let sig_byte = (i + 1) as u8 as char;
            let pad = if i == 14 { " " } else { "  " };
            s.push(sig_byte);
            s.push_str(pad);
            s.push_str(out);
            s.push_str(pad);
            s.push(sig_byte);
        }
        s
    }
}

fn run_bench() {
    let mut state = BarState::new();
    let t0 = Instant::now();
    for _ in 0..10 {
        let _ = state.read_cpu();
        let _ = state.read_mem();
        let _ = state.read_bat();
        let _ = state.read_caffeine();
        let _ = state.read_night();
        let _ = state.read_live();
        let _ = state.read_date();
    }
    let fast_us = t0.elapsed().as_micros();

    let t1 = Instant::now();
    for i in 0..NUM_BLOCKS {
        state.update_block(i);
    }
    let full_ms = t1.elapsed().as_millis();

    println!(
        "10x fast Rust blocks (70 reads, 0 forks): {:.2} ms ({:.3} ms/tick)",
        fast_us as f64 / 1000.0,
        fast_us as f64 / 10_000.0
    );
    println!("1 full Rust bar refresh cycle (all 16 blocks): {full_ms} ms");
}

fn main() {
    if env::args().nth(1).as_deref() == Some("--bench") {
        run_bench();
        return;
    }

    let rtmin = unsafe { __libc_current_sigrtmin() };
    let mut mask = SigSet { val: [0; 16] };
    unsafe {
        sigemptyset(&mut mask);
        sigaddset(&mut mask, SIGUSR1);
        for sig in 1..=NUM_BLOCKS as c_int {
            sigaddset(&mut mask, rtmin + sig);
        }
        sigprocmask(SIG_BLOCK, &mask, ptr::null_mut());
    }
    let sfd = unsafe { signalfd(-1, &mask, SFD_CLOEXEC | SFD_NONBLOCK) };
    if sfd < 0 {
        eprintln!("au-bar: signalfd failed");
        std::process::exit(1);
    }

    let dpy = unsafe { XOpenDisplay(ptr::null()) };
    if dpy.is_null() {
        eprintln!("au-bar: cannot open X display");
        std::process::exit(1);
    }
    let root = unsafe { XDefaultRootWindow(dpy) };

    let mut state = BarState::new();
    for i in 0..NUM_BLOCKS {
        state.update_block(i);
    }
    let mut last_rendered = String::new();
    let push_status = |s: &str, last: &mut String| {
        if s != last.as_str() {
            if let Ok(cs) = CString::new(s) {
                unsafe {
                    XStoreName(dpy, root, cs.as_ptr());
                    XFlush(dpy);
                }
                last.clear();
                last.push_str(s);
            }
        }
    };
    push_status(&state.format_status(), &mut last_rendered);

    loop {
        // Compute exact sleep until the next due block (zero wasted wakeups)
        let now = Instant::now();
        let mut min_wait = Duration::from_secs(60);
        for i in 0..NUM_BLOCKS {
            let iv = state.intervals[i];
            if iv == 0 {
                continue;
            }
            let due = Duration::from_secs(iv);
            let elapsed = state.last_run[i].map(|t| now.saturating_duration_since(t)).unwrap_or(due);
            if elapsed >= due {
                min_wait = Duration::ZERO;
                break;
            }
            let rem = due - elapsed;
            if rem < min_wait {
                min_wait = rem;
            }
        }

        let mut pfd = PollFd {
            fd: sfd,
            events: POLLIN,
            revents: 0,
        };
        let timeout_ms = min_wait.as_millis().min(60_000) as c_int;
        let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };

        let mut dirty = false;
        if rc > 0 && (pfd.revents & POLLIN) != 0 {
            let mut info: SignalFdSigInfo = unsafe { std::mem::zeroed() };
            let sz = std::mem::size_of::<SignalFdSigInfo>();
            while unsafe { read(sfd, &mut info as *mut _ as *mut c_void, sz) } == sz as isize {
                let signo = info.ssi_signo as c_int;
                if signo == SIGUSR1 {
                    for i in 0..NUM_BLOCKS {
                        state.update_block(i);
                    }
                    dirty = true;
                } else if signo > rtmin && signo <= rtmin + NUM_BLOCKS as c_int {
                    let sig = (signo - rtmin) as usize;
                    if info.ssi_int > 0 {
                        state.handle_click(sig, info.ssi_int);
                    }
                    state.update_block(sig - 1);
                    dirty = true;
                }
            }
        }

        let now = Instant::now();
        for i in 0..NUM_BLOCKS {
            let iv = state.intervals[i];
            if iv == 0 {
                continue;
            }
            let due = Duration::from_secs(iv);
            if state.last_run[i].map(|t| now.saturating_duration_since(t) >= due).unwrap_or(true) {
                state.update_block(i);
                dirty = true;
            }
        }

        if dirty {
            push_status(&state.format_status(), &mut last_rendered);
        }
    }
}
