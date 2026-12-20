use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use tracing::{debug, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMode {
    GamingMode,
    DesktopX11 {
        display: String,
        xauthority: Option<String>,
    },
    DesktopWayland {
        dbus_addr: Option<String>,
    },
    Transitioning,
}

impl SessionMode {
    pub fn label(&self) -> &'static str {
        match self {
            SessionMode::GamingMode => "Gaming Mode (Gamescope)",
            SessionMode::DesktopX11 { .. } => "Desktop Mode (KDE Plasma X11)",
            SessionMode::DesktopWayland { .. } => "Desktop Mode (KDE Plasma Wayland)",
            SessionMode::Transitioning => "Switching SteamOS Session Mode...",
        }
    }
}

fn read_proc_environ(pid: u32) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let path = format!("/proc/{pid}/environ");
    if let Ok(bytes) = fs::read(path) {
        for entry in bytes.split(|&b| b == 0) {
            if let Ok(s) = std::str::from_utf8(entry) {
                if let Some((k, v)) = s.split_once('=') {
                    map.insert(k.to_string(), v.to_string());
                }
            }
        }
    }
    map
}

/// Reads the real UID of a process from `/proc/<pid>/status`.
/// Note: On SteamOS, `gamescope` and `kwin_wayland` carry `cap_sys_nice` file capabilities,
/// which sets `dumpable=0` and makes `/proc/<pid>` directory metadata appear owned by `root` (0)
/// even when running as `deck` (1000). Reading `Uid:` from `/proc/<pid>/status` handles this cleanly!
fn proc_real_uid(proc_path: &Path) -> Option<u32> {
    let status = fs::read_to_string(proc_path.join("status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let ruid_str = rest.split_whitespace().next()?;
            return ruid_str.parse::<u32>().ok();
        }
    }
    None
}

fn discover_xauth_candidates(my_uid: u32, disp_num: &str, explicit: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |p: String| {
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };

    if let Some(exp) = explicit {
        push_unique(exp.to_string());
    }

    // Check running Xorg / Xwayland command lines for `-auth <file>` matching this display
    if let Ok(entries) = fs::read_dir("/proc") {
        let disp_arg = format!(":{disp_num}");
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(pid_str) = fname.to_str() else { continue };
            if pid_str.parse::<u32>().is_err() {
                continue;
            }
            let path = entry.path();
            let Ok(comm) = fs::read_to_string(path.join("comm")) else { continue };
            let comm = comm.trim();
            if !matches!(comm, "Xwayland" | "Xorg" | "X") {
                continue;
            }
            let Ok(cmdline) = fs::read(path.join("cmdline")) else { continue };
            let args: Vec<&str> = cmdline
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .filter_map(|s| std::str::from_utf8(s).ok())
                .collect();
            let matches_disp = args.iter().any(|&a| a == disp_arg);
            if matches_disp {
                for win in args.windows(2) {
                    if win[0] == "-auth" {
                        push_unique(win[1].to_string());
                    }
                }
            }
        }
    }

    // Collect user-owned xauth_* files in /run/user/<uid> and /tmp ordered newest first
    let mut timed: Vec<(SystemTime, String)> = Vec::new();
    let run_dir = format!("/run/user/{my_uid}");
    for dir in [run_dir.as_str(), "/tmp"] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if !s.starts_with("xauth_") && !s.starts_with(".xauth") {
                    continue;
                }
                if let Ok(m) = entry.metadata() {
                    if m.uid() != my_uid {
                        continue;
                    }
                    let mtime = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    timed.push((mtime, entry.path().to_string_lossy().into_owned()));
                }
            }
        }
    }
    timed.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in timed {
        push_unique(p);
    }

    if let Some(home) = std::env::var_os("HOME") {
        let fallback = Path::new(&home).join(".Xauthority");
        if fallback.exists() {
            push_unique(fallback.to_string_lossy().into_owned());
        }
    }

    out
}

fn discover_user_xauthority(my_uid: u32) -> Option<String> {
    discover_xauth_candidates(my_uid, "0", None).into_iter().next()
}

fn read_u16_be(buf: &[u8], pos: &mut usize) -> Option<u16> {
    if *pos + 2 > buf.len() {
        return None;
    }
    let val = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Some(val)
}

fn read_xauth_field<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = read_u16_be(buf, pos)? as usize;
    if *pos + len > buf.len() {
        return None;
    }
    let slice = &buf[*pos..*pos + len];
    *pos += len;
    Some(slice)
}

/// Parses an `.Xauthority` binary file (libXau format) and returns `(auth_name, auth_data)` pairs
/// matching `disp_num` (exact display match prioritized before wildcard entries).
fn parse_xauth_cookies(path: &Path, disp_num: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let mut pos = 0;
    let mut exact = Vec::new();
    let mut wildcard = Vec::new();

    while pos < bytes.len() {
        let Some(family) = read_u16_be(&bytes, &mut pos) else { break };
        let Some(_addr) = read_xauth_field(&bytes, &mut pos) else { break };
        let Some(num) = read_xauth_field(&bytes, &mut pos) else { break };
        let Some(name) = read_xauth_field(&bytes, &mut pos) else { break };
        let Some(data) = read_xauth_field(&bytes, &mut pos) else { break };

        // FamilyLocal (256), FamilyWild (65535, used by KWin Xwayland), or Internet/LocalHost (0)
        if (family == 256 || family == 65535 || family == 0) && !name.is_empty() && !data.is_empty() {
            if num == disp_num.as_bytes() {
                exact.push((name.to_vec(), data.to_vec()));
            } else if num.is_empty() {
                wildcard.push((name.to_vec(), data.to_vec()));
            }
        }
    }

    exact.extend(wildcard);
    exact
}

/// Performs a bounded non-blocking X11 handshake probe so lazy/on-demand Xwayland sockets
/// (such as KWin Wayland's `:0` when no X11 client is active) never hang `RustConnection::connect`.
fn probe_x11_socket_responsive(sock_path: &str, timeout_ms: i32) -> bool {
    let Ok(mut unix) = UnixStream::connect(sock_path) else {
        return false;
    };
    if unix.set_nonblocking(true).is_err() {
        return false;
    }
    // Minimal 12-byte little-endian X11.0 setup request (no auth payload)
    let setup_req: [u8; 12] = [b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    if unix.write_all(&setup_req).is_err() {
        return false;
    }
    let mut pfd = libc::pollfd {
        fd: unix.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    rc > 0 && (pfd.revents & libc::POLLIN) != 0
}

/// Returns the path to Xvfb's dedicated `MIT-MAGIC-COOKIE-1` Xauthority file.
pub fn xvfb_xauthority_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os("STEAMOS_CRD_XAUTHORITY").filter(|s| !s.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("steamos-crd/xvfb.Xauthority");
    }
    let my_uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/run/user/{my_uid}/steamos-crd/xvfb.Xauthority"))
}

/// Connects to our private Xvfb display authenticating strictly with its dedicated Xauthority file.
pub fn connect_xvfb_display(display: &str) -> anyhow::Result<(RustConnection, usize)> {
    let trimmed = display.trim_start_matches(':');
    let (disp_num, screen_str) = trimmed.split_once('.').unwrap_or((trimmed, "0"));
    let screen_num: usize = screen_str.parse().unwrap_or(0);
    let sock_path = format!("/tmp/.X11-unix/X{disp_num}");

    if !Path::new(&sock_path).exists() {
        anyhow::bail!("Xvfb socket {sock_path} does not exist yet");
    }
    if !probe_x11_socket_responsive(&sock_path, 250) {
        anyhow::bail!("Xvfb display {display} ({sock_path}) did not respond within 250ms");
    }

    let xauth_path = xvfb_xauthority_path();
    let cookies = parse_xauth_cookies(&xauth_path, disp_num);
    if cookies.is_empty() {
        if std::env::var("STEAMOS_CRD_ALLOW_UNAUTH_XVFB").ok().as_deref() == Some("1") {
            let unix = UnixStream::connect(&sock_path)?;
            let (stream, _) = DefaultStream::from_unix_stream(unix)?;
            let conn = RustConnection::connect_to_stream(stream, screen_num)?;
            return Ok((conn, screen_num));
        }
        anyhow::bail!("Xvfb Xauthority cookie not ready at {}", xauth_path.display());
    }

    let mut last_err = None;
    for (auth_name, auth_data) in cookies {
        match UnixStream::connect(&sock_path) {
            Ok(unix) => match DefaultStream::from_unix_stream(unix) {
                Ok((stream, _)) => match RustConnection::connect_to_stream_with_auth_info(
                    stream,
                    screen_num,
                    auth_name,
                    auth_data,
                ) {
                    Ok(conn) => return Ok((conn, screen_num)),
                    Err(e) => last_err = Some(anyhow::anyhow!(e)),
                },
                Err(e) => last_err = Some(anyhow::anyhow!(e)),
            },
            Err(e) => last_err = Some(anyhow::anyhow!(e)),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        anyhow::anyhow!(
            "Failed to authenticate to Xvfb display {display} using {}",
            xauth_path.display()
        )
    }))
}

/// Connects to an X11 display without mutating process-global `$XAUTHORITY`, automatically
/// authenticating with SDDM / KWin Xwayland cookies when required and falling back to unauthenticated
/// connections for Gamescope and Xvfb.
pub fn connect_x11_display(
    display: &str,
    explicit_xauth: Option<&str>,
) -> Option<(RustConnection, usize)> {
    let trimmed = display.trim_start_matches(':');
    let (disp_num, screen_str) = trimmed.split_once('.').unwrap_or((trimmed, "0"));
    let screen_num: usize = screen_str.parse().unwrap_or(0);
    let sock_path = format!("/tmp/.X11-unix/X{disp_num}");

    if !probe_x11_socket_responsive(&sock_path, 250) {
        let disp = display;
        warn!("X11 display {disp} ({sock_path}) did not respond within 250ms; skipping");
        return None;
    }

    let my_uid = unsafe { libc::getuid() };
    let candidate_files = discover_xauth_candidates(my_uid, disp_num, explicit_xauth);

    let mut cookies: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for file in &candidate_files {
        for pair in parse_xauth_cookies(Path::new(file), disp_num) {
            if !cookies.contains(&pair) {
                cookies.push(pair);
            }
        }
    }

    for (auth_name, auth_data) in cookies {
        if let Ok(unix) = UnixStream::connect(&sock_path) {
            if let Ok((stream, _)) = DefaultStream::from_unix_stream(unix) {
                if let Ok(conn) = RustConnection::connect_to_stream_with_auth_info(
                    stream,
                    screen_num,
                    auth_name,
                    auth_data,
                ) {
                    return Some((conn, screen_num));
                }
            }
        }
    }

    if let Ok(unix) = UnixStream::connect(&sock_path) {
        if let Ok((stream, _)) = DefaultStream::from_unix_stream(unix) {
            if let Ok(conn) = RustConnection::connect_to_stream(stream, screen_num) {
                return Some((conn, screen_num));
            }
        }
    }

    None
}

/// Discovers all active X11 display sockets in `/tmp/.X11-unix` other than our persistent Xvfb
/// display (e.g., both `:0` Steam GamepadUI and `:1` active game/app Xwayland in Gaming Mode,
/// or `:0`/`:1` in Desktop Mode).
pub fn discover_session_x11_displays(xvfb_display: &str) -> Vec<String> {
    let xvfb_num = xvfb_display
        .trim_start_matches(':')
        .split('.')
        .next()
        .unwrap_or("20");

    let mut nums: Vec<u32> = Vec::new();
    if let Ok(entries) = fs::read_dir("/tmp/.X11-unix") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(s) = fname.to_str() else { continue };
            let Some(num_str) = s.strip_prefix('X') else { continue };
            if num_str == xvfb_num {
                continue;
            }
            if let Ok(n) = num_str.parse::<u32>() {
                nums.push(n);
            }
        }
    }

    nums.sort_unstable();
    nums.dedup();
    nums.into_iter().map(|n| format!(":{n}")).collect()
}

pub fn detect_active_session() -> SessionMode {
    let my_uid = unsafe { libc::getuid() };

    let mut gamescope_pid: Option<u32> = None;
    let mut kwin_x11_pid: Option<u32> = None;
    let mut kwin_wayland_pid: Option<u32> = None;

    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(pid_str) = fname.to_str() else { continue };
            let Ok(pid) = pid_str.parse::<u32>() else { continue };

            let path = entry.path();
            let comm = match fs::read_to_string(path.join("comm")) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let comm = comm.trim();
            let is_gs = comm.starts_with("gamescope");
            if !is_gs && !matches!(comm, "kwin_x11" | "kwin_wayland") {
                continue;
            }

            if proc_real_uid(&path) != Some(my_uid) {
                continue;
            }

            if is_gs {
                gamescope_pid = Some(pid);
            } else if comm == "kwin_x11" {
                kwin_x11_pid = Some(pid);
            } else if comm == "kwin_wayland" {
                kwin_wayland_pid = Some(pid);
            }
        }
    }

    let is_desktop_running = kwin_x11_pid.is_some() || kwin_wayland_pid.is_some();

    if let Some(gs_pid) = gamescope_pid {
        if !is_desktop_running {
            debug!("Detected Gaming Mode (gamescope pid={gs_pid})");
            return SessionMode::GamingMode;
        }
    }

    if let Some(kx_pid) = kwin_x11_pid {
        let env = read_proc_environ(kx_pid);
        let display = env.get("DISPLAY").cloned().unwrap_or_else(|| ":0".to_string());
        let xauthority = env
            .get("XAUTHORITY")
            .cloned()
            .or_else(|| discover_user_xauthority(my_uid));
        if Path::new(&format!("/tmp/.X11-unix/X{}", display.trim_start_matches(':'))).exists() {
            return SessionMode::DesktopX11 {
                display,
                xauthority,
            };
        }
    }

    if let Some(kw_pid) = kwin_wayland_pid {
        let env = read_proc_environ(kw_pid);
        let dbus_addr = env
            .get("DBUS_SESSION_BUS_ADDRESS")
            .cloned()
            .or_else(|| Some(format!("unix:path=/run/user/{my_uid}/bus")));
        return SessionMode::DesktopWayland { dbus_addr };
    }

    SessionMode::Transitioning
}

/// Checks whether a remote Chrome Remote Desktop client is currently connected to `chrome-remote-desktop-host`.
/// Standalone diagnostics can force active capture via `STEAMOS_CRD_ALWAYS_ACTIVE=1` or
/// `/run/user/<uid>/steamos-crd/force_active`, while an unregistered or stopped host stays idle.
pub fn is_crd_client_connected() -> bool {
    if std::env::var("STEAMOS_CRD_ALWAYS_ACTIVE").ok().as_deref() == Some("1") {
        return true;
    }

    let my_uid = unsafe { libc::getuid() };
    if Path::new(&format!("/run/user/{my_uid}/steamos-crd/force_active")).exists() {
        return true;
    }

    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };

    let media_inodes = collect_webrtc_media_socket_inodes();

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else { continue };
        if pid_str.parse::<u32>().is_err() {
            continue;
        }
        let path = entry.path();
        let exe_or_comm = fs::read_to_string(path.join("comm")).unwrap_or_default();
        let comm = exe_or_comm.trim();
        if comm != "chrome-remote-d" && comm != "remoting_me2me_" {
            continue;
        }
        if proc_real_uid(&path) != Some(my_uid) {
            continue;
        }

        let fd_dir = path.join("fd");
        if let Ok(fds) = fs::read_dir(fd_dir) {
            for fd in fds.flatten() {
                if let Ok(target) = fs::read_link(fd.path()) {
                    let t_str = target.to_string_lossy();
                    if let Some(rest) = t_str.strip_prefix("socket:[") {
                        if let Some(inode_str) = rest.strip_suffix(']') {
                            if let Ok(inode) = inode_str.parse::<u64>() {
                                if media_inodes.contains(&inode) {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    false
}

fn parse_proc_net_endpoint(tok: &str) -> Option<(&str, u16)> {
    let (addr_hex, port_hex) = tok.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    Some((addr_hex, port))
}

fn is_loopback_hex_ip(addr_hex: &str) -> bool {
    let b = addr_hex.as_bytes();
    match b.len() {
        // IPv4 127.0.0.0/8 in little-endian procfs hex ends with "7F" (e.g. 0100007F = 127.0.0.1)
        8 => b[6..8].eq_ignore_ascii_case(b"7F"),
        // IPv6 ::1 (little-endian word order on x86_64/aarch64 or canonical) and ::ffff:127.0.0.1
        32 => {
            b.eq_ignore_ascii_case(b"00000000000000000000000001000000")
                || b.eq_ignore_ascii_case(b"00000000000000000000000000000001")
                || (b[..24].eq_ignore_ascii_case(b"0000000000000000FFFF0000")
                    && b[30..32].eq_ignore_ascii_case(b"7F"))
        }
        _ => false,
    }
}

fn parse_udp_media_inode(line: &str) -> Option<u64> {
    let mut cols = line.split_whitespace();
    let _sl = cols.next()?;
    let (local_ip, local_port) = parse_proc_net_endpoint(cols.next()?)?;
    let (rem_ip, rem_port) = parse_proc_net_endpoint(cols.next()?)?;
    let _st = cols.next()?;
    let _queues = cols.next()?;
    let _tr = cols.next()?;
    let _retrnsmt = cols.next()?;
    let _uid = cols.next()?;
    let _timeout = cols.next()?;
    let inode = cols.next()?.parse::<u64>().ok()?;
    if inode == 0 {
        return None;
    }
    if is_loopback_hex_ip(local_ip) || is_loopback_hex_ip(rem_ip) {
        return None;
    }
    // Exclude mDNS (5353) and LLMNR (5355) discovery sockets
    if matches!(local_port, 5353 | 5355) || matches!(rem_port, 5353 | 5355) {
        return None;
    }
    // Exclude DNS (53) and HTTP/QUIC signaling (80, 443)
    if matches!(rem_port, 53 | 80 | 443) {
        return None;
    }
    Some(inode)
}

fn parse_tcp_media_inode(line: &str) -> Option<u64> {
    let mut cols = line.split_whitespace();
    let _sl = cols.next()?;
    let (local_ip, _local_port) = parse_proc_net_endpoint(cols.next()?)?;
    let (rem_ip, rem_port) = parse_proc_net_endpoint(cols.next()?)?;
    let st = cols.next()?;
    // Only TCP_ESTABLISHED ("01") connections can carry active WebRTC ICE-TCP / TURN-TCP media
    if st != "01" {
        return None;
    }
    let _queues = cols.next()?;
    let _tr = cols.next()?;
    let _retrnsmt = cols.next()?;
    let _uid = cols.next()?;
    let _timeout = cols.next()?;
    let inode = cols.next()?.parse::<u64>().ok()?;
    if inode == 0 {
        return None;
    }
    if is_loopback_hex_ip(local_ip) || is_loopback_hex_ip(rem_ip) {
        return None;
    }
    // Exclude persistent Google FTL/HTTPS/XMPP signaling and DNS ports
    if matches!(rem_port, 53 | 80 | 443 | 5222 | 5228) {
        return None;
    }
    Some(inode)
}

fn collect_webrtc_media_socket_inodes() -> HashSet<u64> {
    let mut set = HashSet::new();
    for path in ["/proc/net/udp", "/proc/net/udp6"] {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines().skip(1) {
                if let Some(inode) = parse_udp_media_inode(line) {
                    set.insert(inode);
                }
            }
        }
    }
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines().skip(1) {
                if let Some(inode) = parse_tcp_media_inode(line) {
                    set.insert(inode);
                }
            }
        }
    }
    set
}

static GAMESCOPE_COMPOSITE_ACTIVE: AtomicBool = AtomicBool::new(false);

fn is_gamescope_running(my_uid: u32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else { continue };
        if pid_str.parse::<u32>().is_err() {
            continue;
        }
        let path = entry.path();
        let Ok(comm) = fs::read_to_string(path.join("comm")) else {
            continue;
        };
        if !comm.trim().starts_with("gamescope") {
            continue;
        }
        if proc_real_uid(&path) == Some(my_uid) {
            return true;
        }
    }
    false
}

/// Toggles `GAMESCOPE_COMPOSITE_FORCE` on `:0` so Steam Overlay and Quick Access Menu (`...`)
/// are merged into Gamescope's PipeWire stream while a remote client is connected, and restores
/// hardware plane bypass (`0`) when disconnected.
pub fn set_gamescope_composite_force(enable: bool) {
    if !enable && !GAMESCOPE_COMPOSITE_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let my_uid = unsafe { libc::getuid() };
    if !is_gamescope_running(my_uid) {
        GAMESCOPE_COMPOSITE_ACTIVE.store(false, Ordering::Relaxed);
        return;
    }
    let Some((conn, screen_num)) = connect_x11_display(":0", None) else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atom_cookie) = conn.intern_atom(false, b"GAMESCOPE_COMPOSITE_FORCE") else {
        return;
    };
    let Ok(atom_reply) = atom_cookie.reply() else {
        return;
    };
    let val: u32 = if enable { 1 } else { 0 };
    if conn
        .change_property32(
            PropMode::REPLACE,
            root,
            atom_reply.atom,
            AtomEnum::CARDINAL,
            &[val],
        )
        .is_ok()
    {
        let _ = conn.sync();
        GAMESCOPE_COMPOSITE_ACTIVE.store(enable, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_tcp_media_inode, parse_udp_media_inode, parse_xauth_cookies};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn encode_xauth_record(family: u16, addr: &[u8], disp: &[u8], name: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&family.to_be_bytes());
        for field in [addr, disp, name, data] {
            out.extend_from_slice(&(field.len() as u16).to_be_bytes());
            out.extend_from_slice(field);
        }
        out
    }

    #[test]
    fn parse_xauth_cookies_handles_family_local_and_wild_and_prioritizes_exact_display() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("steamos-crd-xauth-test-{nonce}"));
        let name = b"MIT-MAGIC-COOKIE-1";
        let wild_data = vec![0xAA; 16];
        let local_data = vec![0xBB; 16];
        let other_data = vec![0xCC; 16];
        let any_disp_data = vec![0xDD; 16];

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&encode_xauth_record(65535, b"", b"", name, &any_disp_data));
        bytes.extend_from_slice(&encode_xauth_record(256, b"steamdeck", b"0", name, &other_data));
        bytes.extend_from_slice(&encode_xauth_record(65535, b"", b"20", name, &wild_data));
        bytes.extend_from_slice(&encode_xauth_record(256, b"steamdeck", b"20", name, &local_data));
        fs::write(&path, &bytes).unwrap();

        let cookies = parse_xauth_cookies(&path, "20");
        let _ = fs::remove_file(&path);

        assert_eq!(cookies.len(), 3);
        assert_eq!(cookies[0], (name.to_vec(), wild_data));
        assert_eq!(cookies[1], (name.to_vec(), local_data));
        assert_eq!(cookies[2], (name.to_vec(), any_disp_data));
    }

    #[test]
    fn udp_filter_accepts_webrtc_ice_and_rejects_quic_mdns_dns_loopback() {
        // Bound ephemeral WebRTC ICE UDP socket on 0.0.0.0:52341 (CC75)
        let ice_udp = "  12: 00000000:CC75 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 91234 2 0000000000000000 0";
        assert_eq!(parse_udp_media_inode(ice_udp), Some(91234));

        // Connected TURN UDP socket to 142.250.80.1:19302 (4B66)
        let turn_udp = "  14: 1B64010A:DC01 0150FA8E:4B66 01 00000000:00000000 00:00000000 00000000  1000        0 91235 2 0000000000000000 0";
        assert_eq!(parse_udp_media_inode(turn_udp), Some(91235));

        // QUIC signaling UDP socket to Google APIs port 443 (01BB) -> rejected
        let quic_443 = "  15: 1B64010A:EC46 0476D9AC:01BB 01 00000000:00000000 00:00000000 00000000  1000        0 91236 2 0000000000000000 0";
        assert_eq!(parse_udp_media_inode(quic_443), None);

        // mDNS socket bound on port 5353 (14E9) -> rejected
        let mdns = "1170: 00000000:14E9 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 53336 2 0000000014ff64c6 0";
        assert_eq!(parse_udp_media_inode(mdns), None);

        // DNS query socket to port 53 (0035) -> rejected
        let dns = "  18: 1B64010A:C001 08080808:0035 01 00000000:00000000 00:00000000 00000000  1000        0 53339 2 0000000000000000 0";
        assert_eq!(parse_udp_media_inode(dns), None);

        // Local loopback 127.0.0.1 (0100007F) IPC socket -> rejected
        let loopback = " 826: 0100007F:8B91 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 50967 2 00000000f37649d2 0";
        assert_eq!(parse_udp_media_inode(loopback), None);
    }

    #[test]
    fn tcp_filter_accepts_turn_tcp_and_rejects_https_signaling_and_listeners() {
        // Established TURN-TCP session on port 3478 (0D96) -> accepted
        let turn_tcp = "   1: 1B64010A:CA10 0150FA8E:0D96 01 00000000:00000000 00:00000000 00000000  1000        0 88001 2 0000000000000000 20 4 31 10 0";
        assert_eq!(parse_tcp_media_inode(turn_tcp), Some(88001));

        // Idle persistent HTTPS/FTL signaling connection on port 443 (01BB) -> rejected
        let ftl_443 = "   3: 1B64010A:EC46 0476D9AC:01BB 01 00000000:00000000 02:000004A8 00000000  1000        0 323367 2 0000000092146f9d 20 4 31 10 72";
        assert_eq!(parse_tcp_media_inode(ftl_443), None);

        // Non-established / TIME_WAIT ("06") TURN-TCP socket -> rejected
        let time_wait = "   4: 1B64010A:CA10 0150FA8E:0D96 06 00000000:00000000 00:00000000 00000000  1000        0 88002 2 0000000000000000 20 4 31 10 0";
        assert_eq!(parse_tcp_media_inode(time_wait), None);
    }
}
