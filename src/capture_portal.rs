use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{anyhow, Context, Result};
use tracing::{info, warn};
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::MatchRule;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

pub const PORTAL_APP_ID: &str = "io.github.georgesak.SteamOSChromoting";

const SOURCE_TYPE_MONITOR: u32 = 1;
const SOURCE_TYPE_VIRTUAL: u32 = 4;

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let n = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("steamos_crd_{prefix}_{}_{}", std::process::id(), n)
}

fn rd_token_file_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/steamos-chromoting/rd_portal_token"))
}

fn sc_token_file_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/steamos-chromoting/portal_token"))
}

fn load_restore_token(path: Option<PathBuf>) -> Option<String> {
    let path = path?;
    let tok = fs::read_to_string(path).ok()?;
    let trimmed = tok.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn save_restore_token(path: Option<PathBuf>, token: &str) {
    if token.trim().is_empty() {
        return;
    }
    if let Some(path) = path {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, token.trim());
    }
}

fn clear_restore_token(path: Option<PathBuf>) {
    if let Some(p) = path {
        let _ = fs::remove_file(p);
    }
}

fn expected_request_path(conn: &Connection, handle_token: &str) -> Result<OwnedObjectPath> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| anyhow!("D-Bus connection missing unique_name"))?;
    let sanitized = unique.as_str().trim_start_matches(':').replace('.', "_");
    let path_str = format!("/org/freedesktop/portal/desktop/request/{sanitized}/{handle_token}");
    Ok(ObjectPath::try_from(path_str.as_str())?.into())
}

fn subscribe_portal_response(conn: &Connection, handle_token: &str) -> Result<MessageIterator> {
    let req_path = expected_request_path(conn, handle_token)?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")?
        .member("Response")?
        .path(req_path.as_ref())?
        .build();
    MessageIterator::for_match_rule(rule, conn, Some(16))
        .context("Failed to subscribe to portal Request.Response signal")
}

fn wait_portal_response(
    iter: &mut MessageIterator,
) -> Result<(u32, HashMap<String, OwnedValue>)> {
    for msg in iter.by_ref() {
        let msg = msg.context("Error reading portal Response signal")?;
        let header = msg.header();
        if header.member().map(|m| m.as_str()) == Some("Response") {
            let body: (u32, HashMap<String, OwnedValue>) = msg
                .body()
                .deserialize()
                .context("Failed to deserialize portal Response body")?;
            return Ok(body);
        }
    }
    Err(anyhow!("D-Bus signal stream closed before portal Response arrived"))
}

fn extract_session_handle(res: &HashMap<String, OwnedValue>) -> Result<OwnedObjectPath> {
    let val = res
        .get("session_handle")
        .ok_or_else(|| anyhow!("Missing session_handle in CreateSession response"))?;
    let session_handle_str: String = val
        .try_clone()?
        .try_into()
        .or_else(|_| -> Result<String> {
            let p: OwnedObjectPath = val.try_clone()?.try_into()?;
            Ok(p.to_string())
        })?;
    Ok(ObjectPath::try_from(session_handle_str.as_str())?.into())
}

fn extract_first_stream_node_id(res: &HashMap<String, OwnedValue>) -> Result<u32> {
    let streams_val = res
        .get("streams")
        .ok_or_else(|| anyhow!("No streams returned in portal Start response"))?
        .try_clone()?;

    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = streams_val
        .try_into()
        .context("Failed to decode portal streams array")?;
    let (node_id, _) = streams
        .first()
        .ok_or_else(|| anyhow!("Portal returned empty streams list"))?;
    Ok(*node_id)
}

fn close_session_handle(conn: &Connection, session_path: &OwnedObjectPath) {
    if let Ok(sess_proxy) = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        session_path.as_ref(),
        "org.freedesktop.portal.Session",
    ) {
        let _: std::result::Result<(), _> = sess_proxy.call("Close", &());
    }
}

fn register_host_app_id(conn: &Connection) -> bool {
    let Ok(reg_proxy) = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.host.portal.Registry",
    ) else {
        warn!("Failed to create org.freedesktop.host.portal.Registry proxy");
        return false;
    };

    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    match reg_proxy.call::<_, _, ()>("Register", &(PORTAL_APP_ID, empty_opts)) {
        Ok(()) => {
            info!("Registered host portal app_id '{PORTAL_APP_ID}'");
            true
        }
        Err(e) => {
            warn!(
                "Could not register host portal app_id '{PORTAL_APP_ID}' (ensure ~/.local/share/applications/{PORTAL_APP_ID}.desktop exists and xdg-desktop-portal >= 1.20): {e:#}"
            );
            false
        }
    }
}

fn screencast_available_source_types(conn: &Connection) -> u32 {
    let Ok(proxy) = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    ) else {
        return SOURCE_TYPE_MONITOR;
    };
    proxy
        .get_property::<u32>("AvailableSourceTypes")
        .unwrap_or(SOURCE_TYPE_MONITOR)
}

fn is_wayland_session_headless(conn: &Connection) -> bool {
    if let Ok(kwin_proxy) = Proxy::new(conn, "org.kde.KWin", "/KWin", "org.kde.KWin") {
        if let Ok(active_output) = kwin_proxy.call::<_, _, String>("activeOutputName", &()) {
            let trimmed = active_output.trim();
            return trimmed.is_empty() || trimmed.starts_with("Placeholder");
        }
    }

    let mut saw_connector = false;
    let mut saw_connected = false;
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("card")
                || !name_str.contains('-')
                || name_str.contains("Writeback")
            {
                continue;
            }
            if let Ok(status) = fs::read_to_string(entry.path().join("status")) {
                saw_connector = true;
                if status.trim() == "connected" {
                    saw_connected = true;
                    break;
                }
            }
        }
    }

    saw_connector && !saw_connected
}

enum RemoteDesktopAttempt {
    Success((OwnedObjectPath, OwnedFd, u32)),
    Unavailable(anyhow::Error),
    UserCancelled(anyhow::Error),
    Failed(anyhow::Error),
}

fn negotiate_remote_desktop(
    conn: &Connection,
    source_type: u32,
    clear_token_on_other_err: bool,
) -> RemoteDesktopAttempt {
    let rd_proxy = match Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
    ) {
        Ok(p) => p,
        Err(e) => {
            return RemoteDesktopAttempt::Unavailable(
                anyhow!(e).context("Failed to create RemoteDesktop portal proxy"),
            )
        }
    };

    let sc_proxy = match Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    ) {
        Ok(p) => p,
        Err(e) => {
            return RemoteDesktopAttempt::Unavailable(
                anyhow!(e).context("Failed to create ScreenCast portal proxy"),
            )
        }
    };

    // 1. RemoteDesktop.CreateSession
    let req_tok_1 = next_token("rd_create");
    let sess_tok = next_token("rd_sess");
    let mut iter_1 = match subscribe_portal_response(conn, &req_tok_1) {
        Ok(it) => it,
        Err(e) => return RemoteDesktopAttempt::Failed(e),
    };

    let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
    create_opts.insert("handle_token", Value::from(req_tok_1.as_str()));
    create_opts.insert("session_handle_token", Value::from(sess_tok.as_str()));

    if let Err(e) = rd_proxy.call::<_, _, OwnedObjectPath>("CreateSession", &(create_opts,)) {
        return RemoteDesktopAttempt::Unavailable(
            anyhow!(e).context("RemoteDesktop.CreateSession D-Bus call failed"),
        );
    }

    let (rc1, res1) = match wait_portal_response(&mut iter_1) {
        Ok(r) => r,
        Err(e) => return RemoteDesktopAttempt::Failed(e),
    };
    if rc1 != 0 {
        return RemoteDesktopAttempt::Failed(anyhow!(
            "RemoteDesktop.CreateSession rejected with code {rc1}"
        ));
    }

    let session_path = match extract_session_handle(&res1) {
        Ok(p) => p,
        Err(e) => return RemoteDesktopAttempt::Failed(e),
    };

    let mut user_cancelled = false;
    let mut run_after_create = || -> Result<(OwnedFd, u32)> {
        // 2. RemoteDesktop.SelectDevices (types=3 KEYBOARD|POINTER, persist_mode=2)
        // Note: KDE RemoteDesktopPortal::SelectDevices rejects types==0, and per the XDG
        // RemoteDesktop v2 spec, persist_mode/restore_token belong on SelectDevices.
        let req_tok_2 = next_token("rd_devices");
        let mut iter_2 = subscribe_portal_response(conn, &req_tok_2)?;

        let cached_token = load_restore_token(rd_token_file_path());
        let mut select_dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_dev_opts.insert("handle_token", Value::from(req_tok_2.as_str()));
        select_dev_opts.insert("types", Value::U32(3)); // 1 = KEYBOARD, 2 = POINTER
        select_dev_opts.insert("persist_mode", Value::U32(2));
        if let Some(ref tok) = cached_token {
            info!("Using cached Desktop Wayland RemoteDesktop restore_token");
            select_dev_opts.insert("restore_token", Value::from(tok.as_str()));
        }

        let _: OwnedObjectPath = rd_proxy
            .call("SelectDevices", &(session_path.as_ref(), select_dev_opts))
            .context("RemoteDesktop.SelectDevices failed")?;

        let (rc2, _) = wait_portal_response(&mut iter_2)?;
        if rc2 != 0 {
            anyhow::bail!("RemoteDesktop.SelectDevices rejected with code {rc2}");
        }

        // 3. ScreenCast.SelectSources on the same RemoteDesktop session
        // (do NOT pass persist_mode or restore_token here per XDG RemoteDesktop spec;
        // pass exact SOURCE_TYPE_VIRTUAL (4) for headless virtual outputs because
        // xdg-desktop-portal-kde checks `session->types() == ScreenCastPortal::Virtual`)
        let req_tok_3 = next_token("rd_sources");
        let mut iter_3 = subscribe_portal_response(conn, &req_tok_3)?;

        let mut select_src_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_src_opts.insert("handle_token", Value::from(req_tok_3.as_str()));
        select_src_opts.insert("types", Value::U32(source_type));
        select_src_opts.insert("multiple", Value::Bool(false));
        select_src_opts.insert("cursor_mode", Value::U32(2)); // 2 = EMBEDDED cursor

        let _: OwnedObjectPath = sc_proxy
            .call("SelectSources", &(session_path.as_ref(), select_src_opts))
            .context("ScreenCast.SelectSources (on RemoteDesktop session) failed")?;

        let (rc3, _) = wait_portal_response(&mut iter_3)?;
        if rc3 != 0 {
            anyhow::bail!("ScreenCast.SelectSources rejected with code {rc3}");
        }

        // 4. RemoteDesktop.Start (unattended when kde-authorized is set for PORTAL_APP_ID)
        let req_tok_4 = next_token("rd_start");
        let mut iter_4 = subscribe_portal_response(conn, &req_tok_4)?;

        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(req_tok_4.as_str()));

        let source_label = if source_type == SOURCE_TYPE_VIRTUAL {
            "VIRTUAL"
        } else {
            "MONITOR"
        };
        info!(
            "Requesting RemoteDesktop.Start (source_type={source_label}, unattended if pre-authorized for '{PORTAL_APP_ID}')..."
        );
        let _: OwnedObjectPath = rd_proxy
            .call("Start", &(session_path.as_ref(), "", start_opts))
            .context("RemoteDesktop.Start failed")?;

        let (rc4, res4) = wait_portal_response(&mut iter_4)?;
        if rc4 != 0 {
            if rc4 == 1 {
                if cached_token.is_some() {
                    warn!("Clearing rejected RemoteDesktop restore_token after user cancellation");
                    clear_restore_token(rd_token_file_path());
                }
                user_cancelled = true;
                anyhow::bail!("RemoteDesktop.Start cancelled by user (code 1)");
            }
            if clear_token_on_other_err && cached_token.is_some() {
                warn!("Clearing rejected RemoteDesktop restore_token so next attempt can re-prompt cleanly");
                clear_restore_token(rd_token_file_path());
            }
            anyhow::bail!("RemoteDesktop.Start failed with code {rc4} (source_type={source_type})");
        }

        if let Some(tok_val) = res4.get("restore_token") {
            if let Ok(tok_str) = <String>::try_from(tok_val.try_clone()?) {
                save_restore_token(rd_token_file_path(), &tok_str);
                info!("Saved persistent Desktop Wayland RemoteDesktop restore_token");
            }
        }

        let node_id = extract_first_stream_node_id(&res4)?;

        // 5. ScreenCast.OpenPipeWireRemote
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let pw_zfd: zbus::zvariant::OwnedFd = sc_proxy
            .call("OpenPipeWireRemote", &(session_path.as_ref(), empty_opts))
            .context("ScreenCast.OpenPipeWireRemote failed")?;
        let pipewire_fd: OwnedFd = pw_zfd.into();

        info!("Negotiated Desktop Wayland RemoteDesktop+ScreenCast stream on PipeWire node {node_id}");
        Ok((pipewire_fd, node_id))
    };

    match run_after_create() {
        Ok((pipewire_fd, node_id)) => {
            RemoteDesktopAttempt::Success((session_path, pipewire_fd, node_id))
        }
        Err(e) => {
            close_session_handle(conn, &session_path);
            if user_cancelled {
                RemoteDesktopAttempt::UserCancelled(e)
            } else {
                RemoteDesktopAttempt::Failed(e)
            }
        }
    }
}

fn negotiate_screencast(conn: &Connection, source_types: u32) -> Result<(OwnedObjectPath, OwnedFd, u32)> {
    let proxy = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .context("Failed to create ScreenCast portal proxy")?;

    // 1. CreateSession
    let req_tok_1 = next_token("create");
    let sess_tok = next_token("sess");
    let mut iter_1 = subscribe_portal_response(conn, &req_tok_1)?;

    let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
    create_opts.insert("handle_token", Value::from(req_tok_1.as_str()));
    create_opts.insert("session_handle_token", Value::from(sess_tok.as_str()));

    let _: OwnedObjectPath = proxy
        .call("CreateSession", &(create_opts,))
        .context("ScreenCast.CreateSession failed")?;

    let (rc1, res1) = wait_portal_response(&mut iter_1)?;
    if rc1 != 0 {
        anyhow::bail!("ScreenCast.CreateSession rejected with code {rc1}");
    }

    let session_path = extract_session_handle(&res1)?;

    let run_after_create = || -> Result<(OwnedFd, u32)> {
        // 2. SelectSources (types=1 MONITOR, cursor_mode=2 EMBEDDED, persist_mode=2 persistent)
        let req_tok_2 = next_token("select");
        let mut iter_2 = subscribe_portal_response(conn, &req_tok_2)?;

        let cached_token = load_restore_token(sc_token_file_path());
        let mut select_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_opts.insert("handle_token", Value::from(req_tok_2.as_str()));
        select_opts.insert("types", Value::U32(source_types));
        select_opts.insert("multiple", Value::Bool(false));
        select_opts.insert("cursor_mode", Value::U32(2)); // 2 = EMBEDDED cursor
        select_opts.insert("persist_mode", Value::U32(2)); // 2 = persist until explicitly revoked
        if let Some(ref tok) = cached_token {
            info!("Using cached Desktop Wayland portal restore_token");
            select_opts.insert("restore_token", Value::from(tok.as_str()));
        }

        let _: OwnedObjectPath = proxy
            .call("SelectSources", &(session_path.as_ref(), select_opts))
            .context("ScreenCast.SelectSources failed")?;

        let (rc2, _) = wait_portal_response(&mut iter_2)?;
        if rc2 != 0 {
            anyhow::bail!("ScreenCast.SelectSources rejected with code {rc2}");
        }

        // 3. Start
        let req_tok_3 = next_token("start");
        let mut iter_3 = subscribe_portal_response(conn, &req_tok_3)?;

        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(req_tok_3.as_str()));

        info!("Requesting ScreenCast.Start (approve once on KDE Desktop if first-time Wayland setup)...");
        let _: OwnedObjectPath = proxy
            .call("Start", &(session_path.as_ref(), "", start_opts))
            .context("ScreenCast.Start failed")?;

        let (rc3, res3) = wait_portal_response(&mut iter_3)?;
        if rc3 != 0 {
            // Clear stale restore_token if user cancelled or token became invalid
            if cached_token.is_some() {
                warn!("Clearing rejected portal restore_token so next attempt can re-prompt cleanly");
                clear_restore_token(sc_token_file_path());
            }
            anyhow::bail!("ScreenCast.Start cancelled/rejected with code {rc3}");
        }

        if let Some(tok_val) = res3.get("restore_token") {
            if let Ok(tok_str) = <String>::try_from(tok_val.try_clone()?) {
                save_restore_token(sc_token_file_path(), &tok_str);
                info!("Saved persistent Desktop Wayland portal restore_token");
            }
        }

        let node_id = extract_first_stream_node_id(&res3)?;

        // 4. OpenPipeWireRemote
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let pw_zfd: zbus::zvariant::OwnedFd = proxy
            .call("OpenPipeWireRemote", &(session_path.as_ref(), empty_opts))
            .context("ScreenCast.OpenPipeWireRemote failed")?;
        let pipewire_fd: OwnedFd = pw_zfd.into();

        info!("Negotiated Desktop Wayland ScreenCast stream on PipeWire node {node_id}");
        Ok((pipewire_fd, node_id))
    };

    match run_after_create() {
        Ok((pipewire_fd, node_id)) => Ok((session_path, pipewire_fd, node_id)),
        Err(e) => {
            close_session_handle(conn, &session_path);
            Err(e)
        }
    }
}

pub struct PortalScreenCastSession {
    _conn: Connection,
    session_path: OwnedObjectPath,
    pub pipewire_fd: OwnedFd,
    pub node_id: u32,
}

impl PortalScreenCastSession {
    pub fn negotiate(dbus_addr: Option<&str>) -> Result<Self> {
        let conn = match dbus_addr.map(str::trim).filter(|s| !s.is_empty()) {
            Some(addr) => zbus::blocking::connection::Builder::address(addr)
                .with_context(|| format!("Invalid session D-Bus address '{addr}'"))?
                .build()
                .context("Failed to connect to explicit session D-Bus for ScreenCast portal")?,
            None => Connection::session()
                .context("Failed to connect to session D-Bus for ScreenCast portal")?,
        };

        // Must be called before any org.freedesktop.portal.* calls on this D-Bus connection.
        register_host_app_id(&conn);

        let avail_types = screencast_available_source_types(&conn);
        let supports_virtual = (avail_types & SOURCE_TYPE_VIRTUAL) != 0;
        let headless = is_wayland_session_headless(&conn);
        let rd_candidates: Vec<u32> = if headless && supports_virtual {
            info!(
                "Headless Wayland session detected (no physical output active); requesting 1920x1080 virtual output"
            );
            vec![SOURCE_TYPE_VIRTUAL, SOURCE_TYPE_MONITOR]
        } else if supports_virtual {
            vec![SOURCE_TYPE_MONITOR, SOURCE_TYPE_VIRTUAL]
        } else {
            vec![SOURCE_TYPE_MONITOR]
        };
        let sc_fallback_types = if headless && supports_virtual {
            SOURCE_TYPE_VIRTUAL
        } else if supports_virtual {
            SOURCE_TYPE_MONITOR | SOURCE_TYPE_VIRTUAL
        } else {
            SOURCE_TYPE_MONITOR
        };

        let mut negotiated = None;
        let mut last_err = None;
        for (idx, &src_type) in rd_candidates.iter().enumerate() {
            let is_last = idx + 1 == rd_candidates.len();
            match negotiate_remote_desktop(&conn, src_type, is_last) {
                RemoteDesktopAttempt::Success(res) => {
                    negotiated = Some(res);
                    break;
                }
                RemoteDesktopAttempt::Unavailable(err) => {
                    warn!(
                        "RemoteDesktop portal unavailable ({err:#}); falling back to standalone ScreenCast"
                    );
                    negotiated = Some(negotiate_screencast(&conn, sc_fallback_types)?);
                    break;
                }
                RemoteDesktopAttempt::UserCancelled(err) => {
                    return Err(err);
                }
                RemoteDesktopAttempt::Failed(err) => {
                    if !is_last {
                        warn!(
                            "RemoteDesktop capture with source_type={src_type} failed ({err:#}); falling back to alternate source type..."
                        );
                    }
                    last_err = Some(err);
                }
            }
        }

        let (session_path, pipewire_fd, node_id) = match negotiated {
            Some(res) => res,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    anyhow!("RemoteDesktop portal negotiation failed for all source types")
                }))
            }
        };

        Ok(Self {
            _conn: conn,
            session_path,
            pipewire_fd,
            node_id,
        })
    }

    pub fn close_session(&self) {
        close_session_handle(&self._conn, &self.session_path);
    }
}

impl Drop for PortalScreenCastSession {
    fn drop(&mut self) {
        self.close_session();
    }
}
